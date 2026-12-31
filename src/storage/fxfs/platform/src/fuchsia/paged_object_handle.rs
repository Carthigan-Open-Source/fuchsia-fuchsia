// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::fuchsia::file::FlushType;
use crate::fuchsia::pager::{
    MarkDirtyRange, Pager, PagerBacked, PagerVmoStatsOptions, VmoDirtyRange,
};
use crate::fuchsia::volume::FxVolume;
use anyhow::{Context, Error, anyhow, bail, ensure};
use fidl_fuchsia_io as fio;
use fuchsia_async::unblock;
use fuchsia_sync::Mutex;
use fxfs::errors::FxfsError;
use fxfs::filesystem::{MAX_FILE_SIZE, TruncateGuard};
use fxfs::log::*;
use fxfs::object_handle::{ObjectHandle, ObjectProperties, ReadObjectHandle};
use fxfs::object_store::allocator::{Allocator, Reservation, ReservationOwner};
use fxfs::object_store::data_object_handle::FsverityDriverInfo;
use fxfs::object_store::transaction::{
    LockKey, Options, ReservationOptions, TRANSACTION_METADATA_MAX_AMOUNT, Transaction, lock_keys,
};
use fxfs::object_store::{
    AttributeId, DataObjectHandle, LocalHandleOwner, ObjectStore, PagedFlushTrigger,
    PagedWriteKind, RangeType, StoreObjectHandle, Timestamp,
};
use fxfs::range::RangeExt;
use refaults_vmo::{AtomicBitVec, Growable, PageFaultCounter};
use scopeguard::defer;
use std::future::Future;
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use storage_device::buffer::{Buffer, BufferFuture};
use storage_units::{BlockSize, PageSize, page_size};
use vfs::temp_clone::TempClonable;

/// How much data each sync transaction in a given flush will cover.
pub const FLUSH_BATCH_SIZE: u64 = 524_288;
/// Number of committed flush batches between incremental `page_in_barrier()` + `writeback_end()`
/// calls (16 * 512 KiB = 8 MiB). Amortizes the global epoch barrier while making cleaned pages
/// evictable and updating dirty-byte accounting incrementally during large flushes.
const WRITEBACK_END_BATCH_INTERVAL: usize = 16;
/// The amount of dirty bytes to trigger a background flush. This needs to be at least double the
/// `FLUSH_BATCH_SIZE` because bytes can be reserved and unreserved which are split into separate
/// batches and this value needs to ensure that at least one of the two dirty page states has enough
/// for a full batch. Just using the minimum is a bit aggressive though, going higher.
pub const BACKGROUND_FLUSH_THRESHOLD: u64 = FLUSH_BATCH_SIZE * 20;

/// Refaults are only tracked in the first `MAX_TRACKED_PAGES` pages of a file, which caps the
/// size of `pages_supplied` at 1 MiB (32 GiB of file data for 4 KiB pages) regardless of the
/// (possibly sparse) logical size of the file.
const MAX_TRACKED_PAGES: u64 = 1024 * 1024 * 8;

/// An expanding write will: mark a page as dirty, write to the page, and then update the content
/// size. If a flush is triggered during an expanding write then query_dirty_ranges may return pages
/// that have been marked dirty but are beyond the stream size. Those extra pages can't be cleaned
/// during the flush and will have to be cleaned in a later flush. The initial flush will consume
/// the transaction metadata space that the extra pages were supposed to be part of leaving no
/// transaction metadata space for the extra pages in the next flush if no additional pages are
/// dirtied. `SPARE_SIZE` is extra metadata space that gets reserved be able to flush the extra
/// pages if this situation occurs.
const SPARE_SIZE: u64 = TRANSACTION_METADATA_MAX_AMOUNT;

// Since marking pages dirty takes the `inner` lock, and `inner.take()` for flushing must also, the
// call to `inner.take()` is like an interaction with the kernel, and can be considered an atomic
// query of the number of dirty page requests received so far. The collecting of ranges can also be
// considered an atomic interaction with the kernel, even though it is a series of calls, because of
// how the request never actually queries about the same range twice and it doesn't matter if they
// are received out of order. We call `inner.take()` before collecting ranges and then again if the
// values in the collection don't match. This makes for 3 atomic steps where interactions can race
// change the kernel state in between them. These two callbacks allow us to place actions between
// the atomic steps in order to coerce whatever ordering we want.
#[cfg(test)]
use crate::fuchsia::testing::TestCallback;
#[cfg(test)]
pub(crate) static CALLBACK_BEFORE_RANGE_COLLECTION: TestCallback = TestCallback::new();
#[cfg(test)]
static CALLBACK_AFTER_RANGE_COLLECTION: TestCallback = TestCallback::new();
#[cfg(test)]
static CALLBACK_AFTER_SIZE_CAPTURE: TestCallback = TestCallback::new();
#[cfg(test)]
static CALLBACK_AFTER_READ_UNCACHED: TestCallback = TestCallback::new();
#[cfg(test)]
static CALLBACK_RECLAIM_BEFORE_RANGE_COLLECTION: TestCallback = TestCallback::new();
#[cfg(test)]
static CALLBACK_RECLAIM_AFTER_RANGE_COLLECTION: TestCallback = TestCallback::new();

/// Requirements for a handle owner that backs a [`PagedObjectHandle`].
pub trait PagerOwner: LocalHandleOwner {
    /// Whether `PagedObjectHandle` owns and updates object timestamps (`crtime`, `mtime`,
    /// `ctime`) on writes, truncates, and attribute flushes. Set to `false` for owners whose
    /// timestamps are managed externally (for example, `FxRemoteVolume`, where the remote
    /// client is the sole writer of `mtime` and `ctime`).
    const MANAGE_TIMESTAMPS: bool = true;

    fn pager(&self) -> &Pager;
    fn report_pager_clean(&self, byte_count: u64);
    fn page_fault_counter(&self) -> &PageFaultCounter;
}

pub struct PagedObjectHandle<O: PagerOwner = FxVolume> {
    inner: Mutex<Inner>,
    vmo: TempClonable<zx::Vmo>,
    handle: DataObjectHandle<O>,
    pages_supplied: AtomicBitVec<Growable>,
    /// Approximate lock-free count of dirty bytes for this handle (including pages in-flight
    /// during a flush). Used by dirty-ceiling backpressure and dirtiest-file selection without
    /// locking `inner`.
    dirty_bytes: AtomicU64,
    /// Count of in-flight `vmo.set_stream_size()` calls made while holding `truncate_guard`.
    /// Needed so re-entrant pager dirty callbacks bypass dirty-ceiling gating and cannot deadlock
    /// with background writeback waiting on `truncate_guard`.
    in_stream_size_update: AtomicUsize,
}

#[derive(Clone, Copy, Debug, Default)]
struct DirtyPages {
    /// Pages that need a reservation in the allocator to write them back and mark them clean.
    reserved: u64,

    /// Pages that do not need a reservation in the allocator to mark them clean.
    unreserved: u64,
}

impl DirtyPages {
    fn total(&self) -> u64 {
        self.reserved + self.unreserved
    }
}

impl std::ops::AddAssign for DirtyPages {
    fn add_assign(&mut self, rhs: Self) {
        self.unreserved += rhs.unreserved;
        self.reserved += rhs.reserved;
    }
}

impl std::ops::Sub for DirtyPages {
    type Output = Self;
    fn sub(self, rhs: Self) -> Self::Output {
        Self {
            reserved: self.reserved - rhs.reserved,
            unreserved: self.unreserved - rhs.unreserved,
        }
    }
}

impl std::ops::SubAssign for DirtyPages {
    fn sub_assign(&mut self, rhs: Self) {
        *self = *self - rhs;
    }
}

impl std::ops::Add for DirtyPages {
    type Output = Self;
    fn add(self, rhs: Self) -> Self::Output {
        Self {
            reserved: self.reserved + rhs.reserved,
            unreserved: self.unreserved + rhs.unreserved,
        }
    }
}

#[derive(Debug)]
struct Inner {
    dirty_crtime: DirtyTimestamp,
    dirty_mtime: DirtyTimestamp,

    /// The number of pages that have been marked dirty by the kernel and need to be cleaned.
    dirty_pages: DirtyPages,

    /// The amount of extra space currently reserved. See `SPARE_SIZE`.
    spare: u64,

    /// Stores whether the file needs to be shrunk or trimmed during the next flush.
    pending_shrink: PendingShrink,

    /// True if the VMO stream size grew beyond the on-disk size (or grew past a pending
    /// shrink) and must be flushed even if there are no dirty pages or dirty timestamps.
    dirty_size: bool,

    /// This bit is set at the top of enable_verity(). Once this bit is set, all future calls to
    /// mark_dirty(), truncate(), and allocate() will fail. This ensures that the contents and size
    /// of the file do not change while the merkle tree is being computed or thereon after.
    read_only: bool,

    /// True if the file is currently being flushed. There can be only one task flushing at a time.
    flushing: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum PendingShrink {
    None,

    /// The file needs to be shrunk during the next flush. After shrinking the file, the file may
    /// then also need to be trimmed.
    ShrinkTo(u64),

    /// The file needs to be trimmed during the next flush.
    NeedsTrim,
}

// DirtyTimestamp tracks a dirty timestamp and handles flushing. Whilst we're flushing, we need to
// hang on to the timestamp in case anything queries it, but once we've finished, we can discard it
// so long as it hasn't been written again.
#[derive(Clone, Copy, Debug)]
enum DirtyTimestamp {
    None,
    Some(Timestamp),
    PendingFlush(Timestamp),
}

impl DirtyTimestamp {
    // If we have a timestamp, move to the PendingFlush state.
    fn begin_flush(&mut self, update_to_now: bool) -> Option<Timestamp> {
        if update_to_now {
            let now = Timestamp::now();
            *self = DirtyTimestamp::PendingFlush(now);
            Some(now)
        } else {
            match self {
                DirtyTimestamp::None => None,
                DirtyTimestamp::Some(t) => {
                    let t = *t;
                    *self = DirtyTimestamp::PendingFlush(t);
                    Some(t)
                }
                DirtyTimestamp::PendingFlush(t) => Some(*t),
            }
        }
    }

    // We finished a flush, so discard it if no further update was made.
    fn end_flush(&mut self) {
        if let DirtyTimestamp::PendingFlush(_) = self {
            *self = DirtyTimestamp::None;
        }
    }

    fn timestamp(&self) -> Option<Timestamp> {
        match self {
            DirtyTimestamp::None => None,
            DirtyTimestamp::Some(t) => Some(*t),
            DirtyTimestamp::PendingFlush(t) => Some(*t),
        }
    }

    fn needs_flush(&self) -> bool {
        !matches!(self, DirtyTimestamp::None)
    }
}

impl std::convert::From<Option<Timestamp>> for DirtyTimestamp {
    fn from(value: Option<Timestamp>) -> Self {
        if let Some(t) = value { DirtyTimestamp::Some(t) } else { DirtyTimestamp::None }
    }
}

/// Returns the amount of space that should be reserved to be able to flush `page_count` pages.
fn reservation_needed(page_count: u64, page_size: PageSize) -> u64 {
    let pages_per_transaction = FLUSH_BATCH_SIZE / page_size;
    let transaction_count = page_count.div_ceil(pages_per_transaction);
    transaction_count * TRANSACTION_METADATA_MAX_AMOUNT + page_count * page_size
}

/// Returns the number of pages spanned by `range`. `range` must be page aligned.
fn page_count(range: Range<u64>, page_size: PageSize) -> u64 {
    debug_assert!(range.start <= range.end);
    debug_assert!(page_size.is_aligned(&range), "range not page aligned: {range:?}");
    (range.end - range.start) / page_size
}

/// Computes the dirty page counts to put back and the number of pages cleaned when reconciling
/// `marked_dirty` (taken before range collection) against `actual_dirty` (observed in the VMO).
///
/// Pages dirtied as CoW before `allocate` can transition into `overwrite_ranges` as unreserved
/// dirty pages. Surplus `marked_dirty.reserved` is allowed to cover `actual_dirty.unreserved` so
/// those pages stay tracked while releasing their unneeded CoW reservation.
fn reconcile_dirty_pages(marked_dirty: DirtyPages, actual_dirty: DirtyPages) -> (DirtyPages, u64) {
    let keep_reserved = std::cmp::min(marked_dirty.reserved, actual_dirty.reserved);
    let keep_unreserved = std::cmp::min(
        actual_dirty.unreserved,
        marked_dirty.unreserved + (marked_dirty.reserved - keep_reserved),
    );
    let keep = DirtyPages { reserved: keep_reserved, unreserved: keep_unreserved };
    let cleaned_pages = marked_dirty.total() - keep.total();
    (keep, cleaned_pages)
}

impl Inner {
    fn new(read_only: bool) -> Mutex<Self> {
        Mutex::new(Self {
            dirty_crtime: DirtyTimestamp::None,
            dirty_mtime: DirtyTimestamp::None,
            dirty_pages: DirtyPages { reserved: 0, unreserved: 0 },
            spare: 0,
            pending_shrink: PendingShrink::None,
            dirty_size: false,
            read_only,
            flushing: false,
        })
    }

    fn reservation(&self, page_size: PageSize) -> u64 {
        reservation_needed(self.dirty_pages.reserved, page_size) + self.spare
    }

    /// Takes all the dirty pages with reservations and returns (<DirtyPages>, <Reservation>).
    fn take(
        &mut self,
        allocator: Arc<Allocator>,
        store_object_id: u64,
        page_size: PageSize,
    ) -> (DirtyPages, Reservation) {
        let reservation = allocator.reserve_with(Some(store_object_id), |_| 0);
        reservation.add(self.reservation(page_size));
        self.spare = 0;
        (std::mem::take(&mut self.dirty_pages), reservation)
    }

    /// Takes all the dirty pages and adds to the reservation.
    fn move_to(&mut self, reservation: &Reservation, page_size: PageSize) -> DirtyPages {
        reservation.add(self.reservation(page_size));
        self.spare = 0;
        std::mem::take(&mut self.dirty_pages)
    }

    /// Put back some dirty pages taking from reservation as required.
    fn put_back(
        &mut self,
        dirty_pages: DirtyPages,
        reservation: &Reservation,
        page_size: PageSize,
    ) {
        if dirty_pages.reserved > 0 {
            let before = self.reservation(page_size);
            self.dirty_pages += dirty_pages;
            let needed = reservation_needed(self.dirty_pages.reserved, page_size);
            self.spare = std::cmp::min(reservation.amount() + before - needed, SPARE_SIZE);
            reservation.forget_some(needed + self.spare - before);
        } else {
            self.dirty_pages += dirty_pages;
        }
    }

    /// Return the reservation to the allocator, and return the number of currently dirty pages.
    fn forget_dirty_pages(
        &mut self,
        allocator: Arc<Allocator>,
        store_object_id: u64,
        page_size: PageSize,
    ) -> DirtyPages {
        allocator.release_reservation(Some(store_object_id), self.reservation(page_size));
        self.spare = 0;
        std::mem::take(&mut self.dirty_pages)
    }

    fn end_flush(&mut self) {
        self.dirty_mtime.end_flush();
        self.dirty_crtime.end_flush();
    }

    fn needs_flush(&self) -> bool {
        // There should be no need to call `was_file_modified_since_last_call` because we check
        // `dirty_pages`, `pending_shrink`, and `dirty_size` here (growing truncates set
        // `dirty_size` even when `O::MANAGE_TIMESTAMPS` is false).
        self.dirty_crtime.needs_flush()
            || self.dirty_mtime.needs_flush()
            || self.dirty_pages.total() > 0
            || self.pending_shrink != PendingShrink::None
            || self.dirty_size
            || self.flushing
    }
}

struct FlushState {
    /// Allocator reservation for space on disk.
    reservation: Reservation,

    /// The number of pages recorded through `MarkDirty` calls that this flush knows about.
    marked_dirty_pages: DirtyPages,

    /// The number of pages we expect to flush, from the collected flush batches.
    pages_to_flush: DirtyPages,

    /// The number of pages we have actually flushed.
    pages_flushed: DirtyPages,

    /// Number of flushed pages already reported clean incrementally (after `page_in_barrier()`
    /// and `writeback_end()`). Subtracted in `finish()` so incremental clean reports are not
    /// double-counted.
    pages_reported_clean: u64,

    /// The number of dirty pages we won't be flushing either because they're beyond the current end
    /// of the file or we're not flushing all the pages. The reserved pages need to save their
    /// reservation.
    dirty_pages_not_to_flush: DirtyPages,

    /// The type of the flush.
    flush_type: FlushType,

    /// The stage of this flush.
    flush_step: FlushStep,

    /// True when extra pages were taken because of races where after capturing the initial
    /// reservation and dirty page counts more pages got marked dirty while collecting the batches
    /// from the kernel.
    has_extra_reserved: bool,
}

/// The current step that the flush state has been progressed to.
#[derive(Debug, PartialEq)]
enum FlushStep {
    /// The state has a reservation and taken the dirty pages.
    HasDirtyPageReservation,

    /// The state knows how many pages were found dirty, so it knows how many to flush, and not to
    /// flush, but it does not have enough dirty pages to proceed.
    CollectedBatchesShortDirtyPages,

    /// The state knows how many pages were found dirty, so it knows how many to flush, and not to
    /// flush. It is ready to proceed flushing pages, but it may not have successfully flushed any.
    ReadyToFlush,
}

impl FlushState {
    fn new(
        reservation: Reservation,
        marked_dirty_pages: DirtyPages,
        flush_type: FlushType,
    ) -> Self {
        Self {
            reservation,
            marked_dirty_pages,
            pages_to_flush: Default::default(),
            pages_flushed: Default::default(),
            pages_reported_clean: 0,
            dirty_pages_not_to_flush: Default::default(),
            flush_type,
            flush_step: FlushStep::HasDirtyPageReservation,
            has_extra_reserved: false,
        }
    }

    fn reservation(&self) -> &Reservation {
        &self.reservation
    }

    fn flush_type(&self) -> FlushType {
        self.flush_type
    }

    /// Set the number of dirty pages that expect to be cleaned by the current flush batches,
    /// and the number of reserved pages found past the end of the file. Returns Err if there are
    /// insufficient marked dirty pages or reservation for the flush batches. The use of Result here
    /// is to enforce result checking and error handling.
    fn set_flush_batch_count(
        &mut self,
        dirty_pages_to_flush: DirtyPages,
        dirty_pages_not_to_flush: DirtyPages,
    ) -> Result<(), ()> {
        assert_eq!(self.pages_to_flush.total(), 0, "This should only be called once.");
        assert_eq!(self.flush_step, FlushStep::HasDirtyPageReservation);
        self.pages_to_flush = dirty_pages_to_flush;
        self.dirty_pages_not_to_flush = dirty_pages_not_to_flush;

        // Need to ensure that we are flushing not only the correct number of total pages, but also
        // the correct number of reserved pages to ensure that we have enough reservation. The
        // reservation should also cover the reserved pages not to flush.
        if self.pages_to_flush.reserved + self.dirty_pages_not_to_flush.reserved
            > self.marked_dirty_pages.reserved
            || self.pages_to_flush.unreserved + self.dirty_pages_not_to_flush.unreserved
                > self.marked_dirty_pages.unreserved
        {
            self.flush_step = FlushStep::CollectedBatchesShortDirtyPages;
            Err(())
        } else {
            self.flush_step = FlushStep::ReadyToFlush;
            Ok(())
        }
    }

    /// Take the reservation and dirty pages again. This is called if `set_flush_batch_count()`
    /// takes too many pages for the `marked_dirty_pages` count to handle. It may take too much,
    /// but such will be put back before the end of the flush. This asserts if the total dirty pages
    /// don't meet or exceed the required amount.
    fn take_extra_dirty_pages(&mut self, inner: &mut Inner, page_size: PageSize) {
        assert_eq!(self.flush_step, FlushStep::CollectedBatchesShortDirtyPages);
        self.flush_step = FlushStep::ReadyToFlush;
        self.has_extra_reserved = true;
        self.marked_dirty_pages += inner.move_to(&self.reservation, page_size);

        assert!(
            self.reservation.amount()
                >= reservation_needed(self.pages_to_flush.reserved, page_size)
                && self.marked_dirty_pages.total()
                    >= self.pages_to_flush.total() + self.dirty_pages_not_to_flush.total(),
            "reservation: {}, needed: {}, dirty_pages: {:?}, pages_to_flush: {:?}",
            self.reservation.amount(),
            reservation_needed(self.pages_to_flush.reserved, page_size),
            self.marked_dirty_pages,
            self.pages_to_flush,
        );
    }

    /// Add batches of pages that have been flushed.
    fn did_flush_pages(&mut self, flushed_pages: DirtyPages) {
        assert_eq!(self.flush_step, FlushStep::ReadyToFlush);
        self.pages_flushed += flushed_pages;
    }

    /// Records pages already reported clean to the pager owner per-batch so `finish()` only
    /// reports the remaining delta.
    fn did_report_clean(&mut self, pages: u64) {
        self.pages_reported_clean += pages;
    }

    /// Puts back the dirty pages and reservations that were not used as part of this flush and
    /// returns the remaining number of pages to mark clean (excluding those already reported via
    /// `did_report_clean()`). The total includes both pages that were properly cleaned as well as
    /// dirty pages that are in excess and should be marked clean as they no longer exist, likely
    /// due to truncation.
    fn finish(self, inner: &Mutex<Inner>, page_size: PageSize) -> u64 {
        assert!(
            self.pages_to_flush.total() >= self.pages_flushed.total(),
            "Should not clean more than it planned to clean."
        );
        if self.flush_step != FlushStep::ReadyToFlush {
            // If we didn't get this far then we don't have the complete state of the world and we
            // haven't begun flushing anything. Put everything back where we found it, and report no
            // progress.
            if self.marked_dirty_pages.total() > 0 {
                let mut inner = inner.lock();
                inner.put_back(self.marked_dirty_pages, &self.reservation, page_size);
            }

            return 0;
        }

        let new_dirty_pages = if self.flush_type == FlushType::LastChance {
            // No more pages can be flushed now. Data loss is possible, but returning reservations.
            DirtyPages::default()
        } else if self.pages_flushed.reserved == self.pages_to_flush.reserved
            && self.pages_flushed.unreserved == self.pages_to_flush.unreserved
            && !self.has_extra_reserved
        {
            // In this (common) case, there was no race and we succeeded in flushing
            // all the pages we expected to, so the number of pages we keep are the ones we
            // elected not to flush.
            self.dirty_pages_not_to_flush
        } else if self.pages_flushed.unreserved > self.marked_dirty_pages.unreserved {
            // It's possible that pages can be marked dirty as COW but then get allocated before
            // collecting the ranges, creating a mismatch. This allows for that shift to happen
            // without underflow.
            DirtyPages {
                reserved: self.marked_dirty_pages.total()
                    - self.pages_flushed.total()
                    - self.dirty_pages_not_to_flush.unreserved,
                unreserved: self.dirty_pages_not_to_flush.unreserved,
            }
        } else {
            // In this path, just subtract whatever we successfully flushed. With races or failed
            // writes there is no way of knowing how many dirty pages should or should not be there.
            self.marked_dirty_pages - self.pages_flushed
        };

        if new_dirty_pages.total() > 0 {
            let mut inner = inner.lock();
            inner.put_back(new_dirty_pages, &self.reservation, page_size);
        }

        // Report any remaining delta not already reported per-batch.
        let total_cleaned = self.marked_dirty_pages.total() - new_dirty_pages.total();
        debug_assert!(total_cleaned >= self.pages_reported_clean);
        total_cleaned.saturating_sub(self.pages_reported_clean)
    }
}

impl<O: PagerOwner> PagedObjectHandle<O> {
    pub fn new(handle: DataObjectHandle<O>, vmo: zx::Vmo) -> Self {
        let verified_file = handle.is_verified_file();
        let size = handle.get_size();
        let pages_supplied =
            AtomicBitVec::new(page_size().align_up_to_blocks(size).min(MAX_TRACKED_PAGES));
        Self {
            vmo: TempClonable::new(vmo),
            handle,
            inner: Inner::new(verified_file),
            pages_supplied,
            dirty_bytes: AtomicU64::new(0),
            in_stream_size_update: AtomicUsize::new(0),
        }
    }

    /// Returns the approximate number of dirty bytes for this handle without locking `inner`.
    /// Used by dirty-ceiling checks and dirtiest-file sorting.
    pub fn dirty_bytes(&self) -> u64 {
        self.dirty_bytes.load(Ordering::Relaxed)
    }

    /// Returns whether a `vmo.set_stream_size()` call is in progress while holding
    /// `truncate_guard`. Used by `FxFile::mark_dirty` to bypass dirty-ceiling gating on re-entrant
    /// callbacks and avoid deadlocking with background writeback.
    pub fn is_in_stream_size_update(&self) -> bool {
        self.in_stream_size_update.load(Ordering::Acquire) > 0
    }

    fn sub_dirty_bytes(&self, cleaned_bytes: u64) {
        let _ = self.dirty_bytes.try_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
            Some(cur.saturating_sub(cleaned_bytes))
        });
    }

    /// Records page fault and page refault metrics for a pager read covering `read_range`
    /// triggered by a kernel fault on `fault_range`.
    pub(super) fn record_page_fault_metric(
        &self,
        read_range: &Range<u64>,
        fault_range: &Range<u64>,
    ) {
        let page_size = page_size();
        let total_pages = (read_range.end - read_range.start) / page_size;
        if total_pages > 0 {
            self.owner().page_fault_counter().increment_faults(total_pages, Ordering::Relaxed);
        }

        // Clamp tracked pages to the VMO's current stream size as well as `MAX_TRACKED_PAGES`.
        // When a file is shrunk without an immediate flush, `uncached_size()` stays at the old
        // on-disk size so readahead may read across truncated tail blocks, whereas Zircon's VMO
        // holds an untracked zero interval past the shrunk stream size and ignores `supply_pages`
        // there.
        let stream_size_pages = page_size.align_up_to_blocks(self.get_size());
        let max_tracked_page = std::cmp::min(stream_size_pages, MAX_TRACKED_PAGES);
        let chunk_first_page = read_range.start / page_size;
        if chunk_first_page >= max_tracked_page {
            return;
        }
        let chunk_end_page = std::cmp::min(read_range.end / page_size, max_tracked_page);
        let fault_first_page =
            (fault_range.start / page_size).clamp(chunk_first_page, chunk_end_page);
        let fault_end_page = (fault_range.end / page_size).clamp(fault_first_page, chunk_end_page);

        // Count pages previously supplied within the faulted range separately from the rest of the
        // readahead chunk. If the faulted range contains pages that were previously supplied
        // (indicating an eviction and refault), count all resupplied pages in the chunk. If the
        // fault range itself was never supplied (for example, an initial fault whose readahead
        // spans pages previously supplied by an expanding write), treat this as an initial fault
        // and do not count readahead as refaults.
        //
        // Note: Because concurrent `page_in_chunk` tasks within the same readahead chunk are not
        // deduplicated, two threads simultaneously faulting disjoint pages in an unsupplied chunk
        // can race such that the first completion's readahead marks the second's `fault_range`
        // supplied before the second runs, overcounting refaults for that chunk in exchange for
        // keeping tracking lock-free.
        let fault_resupplied =
            self.pages_supplied.test_and_set_range(fault_first_page, fault_end_page);
        let rest_resupplied =
            self.pages_supplied.test_and_set_range(chunk_first_page, fault_first_page)
                + self.pages_supplied.test_and_set_range(fault_end_page, chunk_end_page);

        let supplied_pages =
            if fault_resupplied > 0 { fault_resupplied + rest_resupplied } else { 0 };

        if supplied_pages > 0 {
            self.owner().page_fault_counter().increment_refaults(supplied_pages, Ordering::Relaxed);
        }
    }

    /// Converts a byte range into the clamped page-index range within `MAX_TRACKED_PAGES`.
    fn tracked_page_range(range: Range<u64>) -> Option<Range<u64>> {
        if range.is_empty() {
            return None;
        }
        let page_size = page_size();
        let first_page = range.start / page_size;
        if first_page >= MAX_TRACKED_PAGES {
            return None;
        }
        let end_page = std::cmp::min(page_size.align_up_to_blocks(range.end), MAX_TRACKED_PAGES);
        Some(first_page..end_page)
    }

    fn mark_pages_supplied(&self, range: Range<u64>) {
        if let Some(pages) = Self::tracked_page_range(range) {
            let _ = self.pages_supplied.test_and_set_range(pages.start, pages.end);
        }
    }

    fn clear_pages_supplied(&self, range: Range<u64>) {
        if let Some(pages) = Self::tracked_page_range(range) {
            self.pages_supplied.clear_range(pages.start, pages.end);
        }
    }

    pub fn owner(&self) -> &Arc<O> {
        self.handle.owner()
    }

    pub fn store(&self) -> &ObjectStore {
        self.handle.store()
    }

    pub fn vmo(&self) -> &zx::Vmo {
        &self.vmo
    }

    pub fn pager(&self) -> &Pager {
        self.owner().pager()
    }

    pub async fn enable_verity<T, Fut>(
        &self,
        options: fio::VerificationOptions,
        prepare: impl FnOnce(Option<FsverityDriverInfo>) -> Fut,
        on_commit: impl FnOnce(&T) + Send,
    ) -> Result<T, Error>
    where
        T: Send,
        Fut: Future<Output = Result<T, Error>>,
    {
        // Fast-path pre-check before acquiring `truncate_guard`.
        {
            let inner = self.inner.lock();
            if inner.read_only {
                if self.handle.is_verified_file() {
                    bail!(FxfsError::AlreadyExists);
                } else {
                    bail!(FxfsError::Unavailable);
                }
            }
            if self.vmo.info()?.num_children > 0 {
                bail!(FxfsError::Unavailable);
            }
            if self.get_size() > 0 && self.store().filesystem().driver_pager().is_none() {
                bail!(FxfsError::NotSupported);
            }
        }
        // Acquire `truncate_guard` before setting `inner.read_only = true` so a concurrent
        // `flush(FlushType::Sync)` cannot observe `read_only == true` and return `Ok(())` while
        // dirty pages are still unflushed. Declare `flush_guard` *after* `truncate_guard` so on
        // flush error or cancellation `read_only` is reset before `truncate_guard` is released.
        let guard = {
            let store = self.handle.store();
            let fs = store.filesystem();
            let truncate_guard =
                fs.truncate_guard(store.store_object_id(), self.handle.object_id()).await;
            {
                let mut inner = self.inner.lock();
                if inner.read_only {
                    if self.handle.is_verified_file() {
                        bail!(FxfsError::AlreadyExists);
                    } else {
                        bail!(FxfsError::Unavailable);
                    }
                }
                if self.vmo.info()?.num_children > 0 {
                    bail!(FxfsError::Unavailable);
                }
                if self.get_size() > 0 && self.store().filesystem().driver_pager().is_none() {
                    bail!(FxfsError::NotSupported);
                }
                inner.read_only = true;
            }
            let flush_guard = scopeguard::guard((), |()| {
                if !self.handle.is_verified_file() {
                    self.inner.lock().read_only = false;
                }
            });
            self.flush_locked_inner(&truncate_guard, FlushType::Sync, true)
                .await
                .inspect_err(|error| error!(error:?; "Failed to flush"))?;
            flush_guard
        };

        if self.vmo.info()?.num_children > 0 {
            bail!(FxfsError::Unavailable);
        }
        let prepared =
            self.handle.enable_verity_with_driver_info(options, prepare, on_commit).await?;
        scopeguard::ScopeGuard::into_inner(guard);
        // Drain any pre-commit `ZX_PAGER_VMO_READ` tasks (including read-ahead chunks) after
        // `on_commit` has transitioned the node to `Replaced` (so no new pager requests can start
        // on the replaced VMO) and before `enable_verity` detaches the VMO or returns.
        Pager::page_in_barrier().await;
        Ok(prepared)
    }

    pub fn is_read_only(&self) -> bool {
        self.inner.lock().read_only
    }

    pub fn get_size(&self) -> u64 {
        self.vmo.get_stream_size().unwrap()
    }

    // If there are keys to fetch, a future is returned that will prefetch them into the cache.
    // The caller must ensure that the object exists until this future is complete.
    pub fn pre_fetch_keys(&self) -> Option<impl Future<Output = ()> + use<O>> {
        self.handle.pre_fetch_keys()
    }

    async fn new_transaction<'a>(
        &self,
        reservation: Option<&'a Reservation>,
    ) -> Result<Transaction<'a>, Error> {
        self.store()
            .new_transaction(
                lock_keys![LockKey::object(
                    self.handle.store().store_object_id(),
                    self.handle.object_id()
                )],
                Options {
                    skip_journal_checks: false,
                    reservation: reservation
                        .map_or(ReservationOptions::Borrowed, ReservationOptions::Hold),
                    ..Default::default()
                },
            )
            .await
    }

    fn allocator(&self) -> Arc<Allocator> {
        self.store().filesystem().ensure_local().allocator()
    }

    pub fn uncached_handle(&self) -> &DataObjectHandle<O> {
        &self.handle
    }

    pub fn uncached_size(&self) -> u64 {
        self.handle.get_size()
    }

    pub fn store_handle(&self) -> &StoreObjectHandle<O> {
        &*self.handle
    }

    pub async fn read_uncached(&self, range: std::ops::Range<u64>) -> Result<Buffer<'_>, Error> {
        // Load fs-verity metadata before allocating the transfer buffer so concurrent page-ins
        // cannot hold buffers while `load_fsverity_state` blocks allocating a Merkle buffer.
        self.handle.ensure_fsverity_loaded().await?;
        let mut buffer = self.handle.allocate_buffer((range.end - range.start) as usize).await;
        let read = self.handle.read_aligned(range.start, buffer.as_mut()).await?;
        buffer.subslice_mut(read..).fill(0);

        #[cfg(test)]
        CALLBACK_AFTER_READ_UNCACHED.call();

        Ok(buffer)
    }

    /// Reduce memory footprint of this file if there are outstanding dirty pages.
    pub async fn minimize_memory(&self) -> Result<(), Error> {
        // This is a best-effort call. It is allowed to race with things, and if all the outstanding
        // cached data is metadata we won't save memory anyways, so don't bother. Only looking for
        // dirty pages, or if there are overwrite pages we'll have to take the slow path since those
        // dirty pages don't record any information internally.
        if self.handle.overwrite_ranges_is_empty() {
            let inner = self.inner.lock();
            if !inner.flushing && inner.reservation(page_size()) == 0 {
                return Ok(());
            }
        }
        self.flush(FlushType::MemoryPressure).await
    }

    /// Attempts to mark the page range as dirty. On success, returns the number of current dirty
    /// bytes.
    pub fn mark_dirty<T: PagerBacked>(
        &self,
        page_range: MarkDirtyRange<T>,
    ) -> Result<u64, zx::Status> {
        // Dropping `OpenedNode` acquires `FxFile::state` (and when the last open count drops, calls
        // `needs_flush()` which locks `self.inner`), so `_opened_node` must be dropped after
        // `self.inner` is unlocked.
        let (result, _opened_node) = {
            let mut inner = self.inner.lock();
            if inner.read_only {
                // Enable-verity has already been called on this file.
                drop(inner);
                page_range.report_failure(zx::Status::BAD_STATE);
                return Err(zx::Status::BAD_STATE);
            }
            let page_size = page_size();
            let mut new_dirty_pages = DirtyPages::default();
            self.handle.with_overwrite_ranges(|ranges| {
                if let Some(ranges) = ranges {
                    for subrange in ranges.overlap(page_range.range()) {
                        // Check the overwrite ranges we have recorded for this file. We only add to
                        // the reservation if the range is not one of our overwrite ranges, since
                        // overwrite ranges are already allocated.
                        match subrange {
                            RangeType::Cow(range) => {
                                new_dirty_pages.reserved += page_count(range, page_size);
                            }
                            RangeType::Overwrite(range) => {
                                new_dirty_pages.unreserved += page_count(range, page_size);
                            }
                        }
                    }
                }
            });
            let mut new_inner = Inner {
                spare: if new_dirty_pages.reserved == 0 { inner.spare } else { SPARE_SIZE },
                ..*inner
            };
            new_inner.dirty_pages += new_dirty_pages;
            let previous_reservation = inner.reservation(page_size);
            let new_reservation = new_inner.reservation(page_size);
            let reservation_delta = new_reservation - previous_reservation;
            // The reserved amount will never decrease but might be the same.
            let new_reservation = if reservation_delta > 0 {
                match self
                    .allocator()
                    .reserve(Some(self.store().store_object_id()), reservation_delta)
                {
                    Some(reservation) => Some(reservation),
                    None => {
                        drop(inner);
                        page_range.report_failure(zx::Status::NO_SPACE);
                        return Err(zx::Status::NO_SPACE);
                    }
                }
            } else {
                None
            };
            let byte_count = page_range.len();
            let (res, opened_node) = page_range.dirty_pages();
            if let Err(status) = res {
                (Err(status), opened_node)
            } else {
                // Commit all the changes.
                *inner = new_inner;
                if let Some(reservation) = new_reservation {
                    // `PagedObjectHandle` doesn't hold onto a `Reservation` object for tracking
                    // reservations. The amount of space reserved by a `PagedObjectHandle` should
                    // always be derivable from `Inner`.
                    reservation.forget();
                }
                self.dirty_bytes.fetch_add(byte_count, Ordering::Relaxed);
                (Ok(inner.dirty_pages.total() * page_size), opened_node)
            }
        };
        result
    }

    /// Queries the VMO to see if it was modified since the last time this function was called.
    fn was_file_modified_since_last_call(&self) -> Result<bool, zx::Status> {
        let stats =
            self.pager().query_vmo_stats(self.vmo(), PagerVmoStatsOptions::RESET_VMO_STATS)?;
        Ok(stats.was_vmo_modified())
    }

    /// Queries and resets whether the VMO was modified since the last call.
    ///
    /// Only valid for owners that do not manage timestamps internally (`!O::MANAGE_TIMESTAMPS`),
    /// because `flush_locked` otherwise consumes the kernel modified flag during flushes.
    pub fn take_modified(&self) -> Result<bool, zx::Status> {
        const { assert!(!O::MANAGE_TIMESTAMPS) };
        self.was_file_modified_since_last_call()
    }

    /// Calls `query_dirty_ranges` to collect the ranges of the VMO that need to be flushed.
    fn collect_modified_ranges(&self) -> Result<Vec<VmoDirtyRange>, Error> {
        let mut modified_ranges: Vec<VmoDirtyRange> = Vec::new();
        let vmo = self.vmo();
        let pager = self.pager();

        // Whilst it's tempting to only collect ranges within 0..content_size, we need to collect
        // all the ranges so we can count up how many pages we're not going to flush, and then
        // make sure we return them so that we keep sufficient space reserved.
        let vmo_size = vmo.get_size()?;

        // `query_dirty_ranges` includes both dirty ranges and zero ranges. If there are no zero
        // pages and all of the dirty pages are consecutive then we'll receive only one range back
        // for all of the dirty pages. On the other end, there could be alternating zero and dirty
        // pages resulting in two times the number dirty pages in ranges. Also, since flushing
        // doesn't block mark_dirty, the number of ranges may change as they are being queried. 16
        // ranges was chosen as the initial buffer size to avoid wastefully using memory while also
        // being sufficient for common file usage patterns.
        let mut remaining = 16;
        let mut offset = 0;
        let mut total_received = 0;
        loop {
            modified_ranges.resize(total_received + remaining, VmoDirtyRange::default());
            let actual;
            (actual, remaining) = pager
                .query_dirty_ranges(vmo, offset..vmo_size, &mut modified_ranges[total_received..])
                .context("query_dirty_ranges failed")?;
            total_received += actual;
            // If fewer ranges were received than asked for then drop the extra allocated ranges.
            modified_ranges.resize(total_received, VmoDirtyRange::default());
            if actual == 0 {
                break;
            }
            let last = modified_ranges.last().unwrap();
            offset = last.range().end;
            if remaining == 0 {
                break;
            }
        }
        Ok(modified_ranges)
    }

    /// Queries for the ranges that need to be flushed and splits the ranges into batches that will
    /// each fit into a single transaction.
    fn collect_flush_batches(
        &self,
        content_size: u64,
        flush_type: FlushType,
        page_size: PageSize,
    ) -> Result<BatchCollectionResult, Error> {
        let page_aligned_content_size = page_size.align_up(content_size).unwrap();
        let modified_ranges =
            self.collect_modified_ranges().context("collect_modified_ranges failed")?;

        debug!(modified_ranges:?, page_aligned_content_size:?; "flush: modified ranges from kernel");

        let mut flush_batches = FlushBatches::new(flush_type);
        let mut last_end = 0;
        for modified_range in modified_ranges {
            // Skip ranges entirely past the stream size.  It might be tempting to consider
            // flushing the range anyway and making up some value for stream size, but that's not
            // safe because the pages will be zeroed before they are written to and it would be
            // wrong to write zeroed data.
            let (range, past_content_size_page_range) =
                modified_range.range().split(page_aligned_content_size);

            if let Some(past_content_size_page_range) = past_content_size_page_range {
                // For now, any data past the end of the content size won't be pre-allocated, so we
                // don't need to consider it when calculating the reservation size. This might
                // change if we support fallocate with the KEEP_SIZE mode which allows for
                // allocations past the end of a file. We also won't be in the middle of an
                // allocation that may have been split into multiple transactions because allocate
                // takes the flush lock.
                if !modified_range.is_zero_range() {
                    // If the range is not zero then space should have been reserved for it that
                    // should continue to be reserved after this flush.
                    flush_batches.skip_range(past_content_size_page_range, page_size);
                }
            }

            if let Some(range) = range {
                // Ranges must be returned in order.
                assert!(range.start >= last_end);
                last_end = range.end;
                self.uncached_handle().with_overwrite_ranges(|ranges| {
                    if let Some(ranges) = ranges {
                        for range_chunk in ranges.overlap(range) {
                            let (range, mode) = match range_chunk {
                                RangeType::Cow(range) => (
                                    range,
                                    if modified_range.is_zero_range() {
                                        BatchMode::Zero
                                    } else {
                                        BatchMode::Cow
                                    },
                                ),
                                RangeType::Overwrite(range) => (
                                    range,
                                    if modified_range.is_zero_range() {
                                        BatchMode::Zero
                                    } else {
                                        BatchMode::Overwrite
                                    },
                                ),
                            };
                            flush_batches.add_range(range, mode, page_size);
                        }
                    }
                });
            }
        }

        Ok(flush_batches.consume(page_size))
    }

    async fn add_metadata_to_transaction<'a>(
        &'a self,
        transaction: &mut Transaction<'a>,
        content_size: Option<u64>,
        crtime: Option<Timestamp>,
        mtime: Option<Timestamp>,
        ctime: Option<Timestamp>,
    ) -> Result<(), Error> {
        if let Some(content_size) = content_size {
            self.handle.txn_update_size(transaction, content_size).await?;
        }
        if crtime.is_some() || mtime.is_some() || ctime.is_some() {
            let attributes = fio::MutableNodeAttributes {
                creation_time: crtime.map(|t| t.as_nanos()),
                modification_time: mtime.map(|t| t.as_nanos()),
                ..Default::default()
            };
            self.handle
                .update_attributes(transaction, Some(&attributes), ctime)
                .await
                .context("update_attributes failed")?;
        }
        Ok(())
    }

    /// Flushes only the metadata of the file by borrowing metadata space.
    async fn flush_metadata(
        &self,
        content_size: u64,
        previous_content_size: u64,
        crtime: Option<Timestamp>,
        mtime: Option<Timestamp>,
    ) -> Result<(), Error> {
        if content_size == previous_content_size && crtime.is_none() && mtime.is_none() {
            return Ok(());
        }
        let mut transaction = self.new_transaction(None).await?;
        self.add_metadata_to_transaction(
            &mut transaction,
            if content_size == previous_content_size { None } else { Some(content_size) },
            crtime,
            mtime.clone(),
            mtime,
        )
        .await?;
        transaction.commit().await.context("Failed to commit transaction")?;
        Ok(())
    }

    fn finish_writeback_batch(&self, batch: &FlushBatch) {
        if batch.mode == BatchMode::Zero {
            // `BatchMode::Zero` commits dirty VMO zero intervals as zeroed ranges on disk;
            // `writeback_end` removes the zero interval without leaving resident pages in
            // the VMO, so a subsequent read will fault from storage for the first time.
            // Clearing after `page_in_barrier` ensures any in-flight prefix readahead
            // that spanned this dirty zero interval cannot re-mark it as supplied before
            // `writeback_end` exposes the unpopulated pages.
            for range in &batch.ranges {
                self.clear_pages_supplied(range.clone());
            }
        }
        batch.writeback_end(self.vmo(), self.pager());
    }

    async fn flush_data(
        &self,
        flush_state: &mut FlushState,
        content_size: u64,
        previous_content_size: u64,
        crtime: Option<Timestamp>,
        mtime: Option<Timestamp>,
        mut flush_batches: Vec<FlushBatch>,
        page_size: PageSize,
    ) -> Result<(), Error> {
        // We capture the result here because the follow up cannot be done with the scopeguard or
        // any other normal cleanup method because they are all synchronous, while this requires
        // async in order to await the `page_in_barrier()`.
        let res = self
            .flush_data_impl(
                flush_state,
                content_size,
                previous_content_size,
                crtime,
                mtime,
                &mut flush_batches,
                page_size,
            )
            .await;
        // We need to ensure that all page-ins complete before we finish marking the pages as
        // clean. Otherwise the kernel could evict it and allow a page-in to resupply it with
        // stale data. This ensures that any eviction and re-supply comes from a page-in that
        // started after the data was updated and will find up-to-date data.
        if flush_batches.len() > 0 {
            Pager::page_in_barrier().await;
            for batch in &flush_batches {
                self.finish_writeback_batch(batch);
            }
        }
        res
    }

    /// `flush_batches` will attempt to be flushed, and batches that could not be flushed or that
    /// already completed `writeback_end()` incrementally will be removed from the set. The ones
    /// remaining will need to have `writeback_end()` called on them.
    async fn flush_data_impl(
        &self,
        flush_state: &mut FlushState,
        mut content_size: u64,
        mut previous_content_size: u64,
        crtime: Option<Timestamp>,
        mtime: Option<Timestamp>,
        flush_batches: &mut Vec<FlushBatch>,
        page_size: PageSize,
    ) -> Result<(), Error> {
        let initial_previous_content_size = previous_content_size;
        let trigger = flush_type_to_trigger(flush_state.flush_type());
        // Leave only committed batches that still need `writeback_end()` on return or error, and
        // record aggregate stats for all committed dirty runs.
        let mut guard = scopeguard::guard(
            (0usize, 0usize, content_size, flush_batches),
            |(writeback_ended, num_batches_complete, committed_content_size, batches)| {
                record_committed_flush_stats(
                    self.store(),
                    self.block_size(),
                    initial_previous_content_size,
                    committed_content_size,
                    trigger,
                    &batches[..num_batches_complete],
                );
                batches.truncate(num_batches_complete);
                batches.drain(..writeback_ended);
            },
        );
        let (writeback_ended, num_batches_complete, committed_content_size, batches_to_flush) =
            &mut *guard;

        for (i, batch) in batches_to_flush.iter().enumerate() {
            let first_batch = i == 0;

            let mut transaction = if batch.mode == BatchMode::Cow {
                self.new_transaction(Some(flush_state.reservation())).await?
            } else {
                self.new_transaction(None).await?
            };
            batch.writeback_begin(self.vmo(), self.pager());

            let size = if batch.end() > content_size {
                // Now that we've called writeback_begin, get the stream size again.  If the
                // stream size has increased (it can't decrease via supported APIs because we hold
                // a lock on truncation), it's possible that it grew before we called
                // writeback_begin in which case, the kernel won't mark the tail page dirty again
                // so we must increase the stream size, but no further than the end of the tail
                // page.  Calling `zx_vmo_set_stream_size` on a VMO returned by
                // `get_backing_memory` is unsupported (see https://fxbug.dev/366099051), but it is
                // possible for a user to shrink the stream size via that syscall.  Ignore any
                // reduction in stream size.
                content_size = std::cmp::max(
                    self.vmo().get_stream_size().context("get_stream_size failed")?,
                    content_size,
                );
                Some(std::cmp::min(content_size, batch.end()))
            } else if batch.end() > previous_content_size {
                Some(batch.end())
            } else {
                None
            }
            .filter(|s| {
                let changed = *s != previous_content_size;
                previous_content_size = *s;
                changed
            });

            self.add_metadata_to_transaction(
                &mut transaction,
                size,
                if first_batch { crtime } else { None },
                if first_batch { mtime.clone() } else { None },
                if first_batch { mtime } else { None },
            )
            .await?;

            batch
                .add_to_transaction(&mut transaction, &self.vmo, &self.handle, content_size)
                .await
                .context("batch add_to_transaction failed")?;
            transaction.commit().await.context("Failed to commit transaction")?;
            *committed_content_size = content_size;
            if batch.mode != BatchMode::Zero {
                for range in &batch.ranges {
                    let end = std::cmp::min(range.end, content_size);
                    self.mark_pages_supplied(range.start..end);
                }
            }
            flush_state.did_flush_pages(batch.dirty_pages(page_size));

            if first_batch {
                self.inner.lock().end_flush();
            }

            *num_batches_complete += 1;

            if *num_batches_complete - *writeback_ended >= WRITEBACK_END_BATCH_INTERVAL {
                Pager::page_in_barrier().await;
                let mut reported_pages = 0u64;
                for done_batch in &batches_to_flush[*writeback_ended..*num_batches_complete] {
                    self.finish_writeback_batch(done_batch);
                    reported_pages += done_batch.dirty_pages(page_size).total();
                }
                *writeback_ended = *num_batches_complete;
                if reported_pages > 0 {
                    let cleaned_bytes = reported_pages * page_size;
                    self.sub_dirty_bytes(cleaned_bytes);
                    self.owner().report_pager_clean(cleaned_bytes);
                    flush_state.did_report_clean(reported_pages);
                }
            }
        }

        Ok(())
    }

    // If `last_chance` is true, pages that are dirty beyond the end of the file are unreserved.
    // This is only safe to do if the file is never going to be flushed again because we will have
    // surrendered the reservation.  We do this so that `needs_flush` returns false upon successful
    // completion, so that we don't log error messages saying dirty data was dropped.
    async fn flush_locked<'a>(
        &self,
        truncate_guard: &TruncateGuard<'a>,
        flush_type: FlushType,
    ) -> Result<(), Error> {
        self.flush_locked_inner(truncate_guard, flush_type, false).await
    }

    async fn flush_locked_inner<'a>(
        &self,
        truncate_guard: &TruncateGuard<'a>,
        flush_type: FlushType,
        allow_read_only: bool,
    ) -> Result<(), Error> {
        {
            let mut inner = self.inner.lock();
            if !allow_read_only && inner.read_only {
                return Ok(());
            }

            // Before setting `flushing` to true, double check that a flush is actually required
            // (whilst a lock is held).  We do this because `needs_flush` checks `flushing` and will
            // return `true` whilst we are flushing.
            if !inner.needs_flush() {
                return Ok(());
            }
            assert!(!std::mem::replace(&mut inner.flushing, true));
        }

        defer! { self.inner.lock().flushing = false; }

        self.flush_pending_shrink(truncate_guard).await?;

        let page_size = page_size();
        // NB: Once the dirty pages are taken, we MUST NOT return without either cleaning them or
        // putting them back, so a scopeguard is added immediately below to ensure that they are
        // managed properly regardless of any future early returns or future cancellation.
        let (mtime, crtime, (dirty_pages, reservation)) = {
            let mut inner = self.inner.lock();
            let (mtime, crtime) = if O::MANAGE_TIMESTAMPS {
                (
                    inner.dirty_mtime.begin_flush(self.was_file_modified_since_last_call()?),
                    inner.dirty_crtime.begin_flush(false),
                )
            } else {
                (None, None)
            };
            (mtime, crtime, inner.take(self.allocator(), self.store().store_object_id(), page_size))
        };
        let flush_state = FlushState::new(reservation, dirty_pages, flush_type);
        let mut flush_state_wrapper = scopeguard::guard(flush_state, |flush_state| {
            // Can't use a normal drop on FlushState here without letting it hold a reference to the
            // FxVolume in order to report the cleaned pages. If we do that then we lose the ability
            // to isolate the FlushState logic from all the workings of an `FxVolume` and
            // `VolumesDirectory` during testing.
            let cleaned_pages = flush_state.finish(&self.inner, page_size);
            if cleaned_pages > 0 {
                let cleaned_bytes = cleaned_pages * page_size;
                self.sub_dirty_bytes(cleaned_bytes);
                self.owner().report_pager_clean(cleaned_bytes);
            }
        });

        #[cfg(test)]
        CALLBACK_BEFORE_RANGE_COLLECTION.call();

        let previous_content_size = self.handle.get_size();
        // Calling `zx_vmo_set_stream_size` on a VMO returned by `get_backing_memory` is
        // unsupported (see https://fxbug.dev/366099051). Clamp `content_size` to at least
        // `previous_content_size` so we never shrink the on-disk size without properly
        // shrinking/trimming extents via `truncate`.
        let content_size = std::cmp::max(
            self.vmo().get_stream_size().context("get_stream_size failed")?,
            previous_content_size,
        );

        #[cfg(test)]
        CALLBACK_AFTER_SIZE_CAPTURE.call();

        let BatchCollectionResult {
            batches: flush_batches,
            pages_to_flush: dirty_pages_to_flush,
            pages_not_to_flush: dirty_pages_not_to_flush,
        } = self.collect_flush_batches(content_size, flush_type, page_size)?;

        #[cfg(test)]
        CALLBACK_AFTER_RANGE_COLLECTION.call();

        if let Err(_) = flush_state_wrapper
            .set_flush_batch_count(dirty_pages_to_flush, dirty_pages_not_to_flush)
        {
            flush_state_wrapper.take_extra_dirty_pages(&mut *self.inner.lock(), page_size);
        }

        if flush_batches.is_empty() {
            // If there's no data to flush in a background flush, quit early doing nothing.
            if flush_type == FlushType::Background {
                return Ok(());
            }
            self.flush_metadata(content_size, previous_content_size, crtime, mtime).await?;
            let mut inner = self.inner.lock();
            inner.end_flush();
            inner.dirty_size = false;
            Ok(())
        } else {
            self.flush_data(
                &mut *flush_state_wrapper,
                content_size,
                previous_content_size,
                crtime,
                mtime,
                flush_batches,
                page_size,
            )
            .await?;
            let current_size = self.handle.get_size();
            if current_size < content_size {
                if flush_type != FlushType::Background {
                    self.flush_metadata(content_size, current_size, None, None).await?;
                    self.inner.lock().dirty_size = false;
                }
            } else {
                self.inner.lock().dirty_size = false;
            }
            Ok(())
        }
    }

    async fn flush_impl(&self, flush_type: FlushType) -> Result<(), Error> {
        if !self.needs_flush() {
            return Ok(());
        }

        let store = self.handle.store();
        let fs = store.filesystem();
        // If the VMO is shrunk between getting the VMO's size and calling query_dirty_ranges or
        // reading the cached data then the flush could fail. The truncate guard lock is held to
        // prevent the file from shrinking while it's being flushed.
        let truncate_guard =
            fs.truncate_guard(store.store_object_id(), self.handle.object_id()).await;
        self.flush_locked(&truncate_guard, flush_type).await
    }

    pub async fn flush(&self, flush_type: FlushType) -> Result<(), Error> {
        match self.flush_impl(flush_type).await {
            Ok(()) => Ok(()),
            Err(error) => {
                error!(error:?; "Failed to flush");
                Err(error)
            }
        }
    }

    /// Returns true if the file still needs to be trimmed.
    async fn shrink_file(&self, new_size: u64) -> Result<bool, Error> {
        let mut transaction = self.new_transaction(None).await?;

        let needs_trim = self.handle.shrink(&mut transaction, new_size).await?.0;

        if O::MANAGE_TIMESTAMPS {
            let (mtime, crtime) = {
                let mut inner = self.inner.lock();
                (
                    inner.dirty_mtime.begin_flush(self.was_file_modified_since_last_call()?),
                    inner.dirty_crtime.begin_flush(false),
                )
            };

            let attributes = fio::MutableNodeAttributes {
                creation_time: crtime.map(|t| t.as_nanos()),
                modification_time: mtime.map(|t| t.as_nanos()),
                ..Default::default()
            };
            // Shrinking the file should also update `change_time` (it'd be the same value as the
            // modification time).
            self.handle
                .update_attributes(&mut transaction, Some(&attributes), mtime)
                .await
                .context("update_attributes failed")?;
        }
        transaction.commit().await.context("Failed to commit transaction")?;
        if O::MANAGE_TIMESTAMPS {
            self.inner.lock().end_flush();
        }

        Ok(needs_trim)
    }

    async fn flush_pending_shrink(&self, truncate_guard: &TruncateGuard<'_>) -> Result<(), Error> {
        let pending_shrink = self.inner.lock().pending_shrink;
        if let PendingShrink::ShrinkTo(size) = pending_shrink {
            let needs_trim = self.shrink_file(size).await.context("Failed to shrink file")?;
            self.inner.lock().pending_shrink =
                if needs_trim { PendingShrink::NeedsTrim } else { PendingShrink::None };
        }

        let pending_shrink = self.inner.lock().pending_shrink;
        if let PendingShrink::NeedsTrim = pending_shrink {
            self.store()
                .trim(self.object_id(), truncate_guard)
                .await
                .context("Failed to trim file")?;
            self.inner.lock().pending_shrink = PendingShrink::None;
        }

        Ok(())
    }

    /// Reconciles tracked dirty pages and allocator reservations against the VMO's remaining dirty
    /// ranges after a shrink so space reserved for discarded pages is returned immediately.
    fn reclaim_truncated_dirty_pages(&self) -> Result<(), Error> {
        let page_size = page_size();
        let (marked_dirty, reservation) = {
            let mut inner = self.inner.lock();
            if inner.dirty_pages.total() == 0 {
                return Ok(());
            }
            assert!(!std::mem::replace(&mut inner.flushing, true));
            inner.take(self.allocator(), self.store().store_object_id(), page_size)
        };

        // Reset `flushing` only after `guard` restores taken dirty pages on error/drop
        // (scopeguards run in LIFO order) so concurrent `needs_flush()` checks never observe false
        // while surviving dirty pages are temporarily taken out of `inner`.
        defer! { self.inner.lock().flushing = false; }

        // Restore everything we took if `collect_modified_ranges` fails so we never leak
        // reservations or undercount dirty pages.
        let guard = scopeguard::guard((marked_dirty, reservation), |(pages, reservation)| {
            if pages.total() > 0 {
                self.inner.lock().put_back(pages, &reservation, page_size);
            }
        });

        #[cfg(test)]
        CALLBACK_RECLAIM_BEFORE_RANGE_COLLECTION.call();

        let modified_ranges =
            self.collect_modified_ranges().context("collect_modified_ranges failed")?;
        let mut actual_dirty = DirtyPages::default();
        if modified_ranges.iter().any(|r| !r.is_zero_range()) {
            self.uncached_handle().with_overwrite_ranges(|ranges| {
                for modified_range in modified_ranges {
                    if modified_range.is_zero_range() {
                        continue;
                    }
                    if let Some(ranges) = ranges {
                        for range_chunk in ranges.overlap(modified_range.range()) {
                            match range_chunk {
                                RangeType::Cow(range) => {
                                    actual_dirty.reserved += page_count(range, page_size);
                                }
                                RangeType::Overwrite(range) => {
                                    actual_dirty.unreserved += page_count(range, page_size);
                                }
                            }
                        }
                    } else {
                        actual_dirty.reserved += page_count(modified_range.range(), page_size);
                    }
                }
            });
        }

        #[cfg(test)]
        CALLBACK_RECLAIM_AFTER_RANGE_COLLECTION.call();

        let (marked_dirty, reservation) = scopeguard::ScopeGuard::into_inner(guard);
        let (keep, cleaned_pages) = reconcile_dirty_pages(marked_dirty, actual_dirty);
        if keep.total() > 0 {
            self.inner.lock().put_back(keep, &reservation, page_size);
        }
        drop(reservation);
        if cleaned_pages > 0 {
            let cleaned_bytes = cleaned_pages * page_size;
            self.sub_dirty_bytes(cleaned_bytes);
            self.owner().report_pager_clean(cleaned_bytes);
        }
        Ok(())
    }

    pub async fn truncate(&self, new_size: u64) -> Result<(), Error> {
        ensure!(new_size <= MAX_FILE_SIZE, FxfsError::InvalidArgs);
        let store = self.handle.store();
        let fs = store.filesystem();
        let truncate_guard =
            fs.truncate_guard(store.store_object_id(), self.handle.object_id()).await;
        if self.inner.lock().read_only {
            bail!(anyhow!(FxfsError::AccessDenied).context("Cannot truncate verity file"));
        }

        // mark_dirty uses the in-memory tracking of overwrite ranges to decide if it needs to
        // reserve pages or not, so we make sure we update that tracking first thing so we start
        // reserving pages past this size.
        //
        // NB: set_stream_size is pretty unlikely to fail in this scenario (our handle is good, it
        // has the correct rights, we are shrinking so we won't hit any limits), but if it does,
        // this breaks the fallocate contract - all the ranges past this size (rounded up to block
        // size) will be treated as CoW ranges and will start reserving new space. Unfortunately
        // doing it the other way around is worse - there is a potential for mark_dirty calls to
        // come in between set_stream_size and locking inner, and if those pages are in the
        // previously allocated range they won't have reservations for them.
        self.handle.truncate_overwrite_ranges(new_size)?;

        let previous_stream_size = self.vmo.get_stream_size()?;
        let vmo = self.vmo.temp_clone();
        // This unblock is to break an executor ordering deadlock situation. Vmo::set_stream_size()
        // may trigger a blocking call back into Fxfs on the same executor via the kernel. If all
        // executor threads are busy, the reentrant call will queue up behind the blocking
        // set_stream_size() call and never complete.
        {
            self.in_stream_size_update.fetch_add(1, Ordering::Release);
            defer! {
                self.in_stream_size_update.fetch_sub(1, Ordering::Release);
            }
            unblock(move || vmo.set_stream_size(new_size)).await?;
        }

        if new_size < previous_stream_size {
            // Drain any in-flight page-ins that may have observed `previous_stream_size` prior to
            // `set_stream_size(new_size)` so they cannot mark truncated tail pages in
            // `pages_supplied` after `clear_range` runs below.
            Pager::page_in_barrier().await;
        }

        let first_removed_page = page_size().align_up_to_blocks(new_size);
        self.pages_supplied.clear_range(first_removed_page, MAX_TRACKED_PAGES);

        // Reconcile unconditionally: a concurrent stream write between `get_stream_size()` and
        // `set_stream_size()` can grow and dirty pages beyond `new_size` even when
        // `new_size >= previous_stream_size`. Fast-paths when `dirty_pages.total() == 0`.
        if let Err(error) = self.reclaim_truncated_dirty_pages() {
            warn!(error:?; "Failed to reclaim dirty page reservations during truncate");
        }

        let previous_content_size = self.handle.get_size();
        let pending_shrink = {
            let mut inner = self.inner.lock();
            if new_size < previous_content_size {
                inner.pending_shrink = match inner.pending_shrink {
                    PendingShrink::None => PendingShrink::ShrinkTo(new_size),
                    PendingShrink::ShrinkTo(size) => {
                        if new_size > size {
                            inner.dirty_size = true;
                        }
                        PendingShrink::ShrinkTo(std::cmp::min(size, new_size))
                    }
                    PendingShrink::NeedsTrim => PendingShrink::ShrinkTo(new_size),
                }
            } else if new_size > previous_content_size
                || inner.pending_shrink != PendingShrink::None
            {
                inner.dirty_size = true;
            }

            if O::MANAGE_TIMESTAMPS {
                // Not all paths through the resize method above cause the modification time in the
                // kernel to be set (e.g. if only the stream size is changed), so force an mtime
                // update here.
                let _ = self.was_file_modified_since_last_call()?;
                inner.dirty_mtime = DirtyTimestamp::Some(Timestamp::now());
            }
            inner.pending_shrink
        };

        if pending_shrink != PendingShrink::None {
            if let Err(error) = self.flush_pending_shrink(&truncate_guard).await {
                warn!(error:?; "Failed to shrink file during truncate; will retry on flush");
            }
        }

        Ok(())
    }

    pub async fn update_attributes(
        &self,
        attributes: &fio::MutableNodeAttributes,
    ) -> Result<(), Error> {
        const { assert!(O::MANAGE_TIMESTAMPS) };
        let empty_attributes = fio::MutableNodeAttributes { ..Default::default() };
        if *attributes == empty_attributes {
            return Ok(());
        }

        // A race condition can occur if another flush occurs between now and the end of the
        // transaction. This lock is to prevent another flush from occurring during that time.
        let fs;
        // The _flush_guard persists until the end of the function
        let _flush_guard;
        let set_creation_time = attributes.creation_time.is_some();
        let set_modification_time = attributes.modification_time.is_some();
        let (attributes_with_pending_mtime, ctime) = {
            let store = self.handle.store();
            fs = store.filesystem();
            let keys =
                lock_keys![LockKey::truncate(store.store_object_id(), self.handle.object_id())];
            _flush_guard = fs.lock_manager().write_lock(keys).await;
            let mut inner = self.inner.lock();
            let mut attributes = attributes.clone();
            // There is an assumption that when we expose ctime and mtime, that ctime is the same
            // as dirty_mtime (when it is some value). When we call `update_attributes(..)`,
            // a situation could arise where ctime is ahead of dirty_mtime and that assumption is no
            // longer true. An example of this is when we call `update_attributes(..)` without
            // setting mtime. In this case, we can no longer assume ctime is equal to dirty_mtime.
            // A way around this is to update attributes with dirty_mtime whenever mtime is not
            // passed in explicitly which will reset dirty_mtime upon successful completion.
            let dirty_mtime = inner
                .dirty_mtime
                .begin_flush(self.was_file_modified_since_last_call()?)
                .map(|t| t.as_nanos());
            if !set_modification_time {
                attributes.modification_time = dirty_mtime;
            }
            (attributes, Some(Timestamp::now()))
        };

        let mut options = self.handle.default_transaction_options();
        if ObjectStore::can_borrow_for_update_attributes(&attributes_with_pending_mtime) {
            options.reservation = ReservationOptions::Borrowed;
        }
        let mut transaction = self.handle.new_transaction_with_options(options).await?;
        self.handle
            .update_attributes(&mut transaction, Some(&attributes_with_pending_mtime), ctime)
            .await
            .context("update_attributes failed")?;
        transaction.commit().await.context("Failed to commit transaction")?;
        // Any changes to the creation_time before this transaction are superseded by the values
        // set in this update.
        {
            let mut inner = self.inner.lock();
            if set_creation_time {
                inner.dirty_crtime = DirtyTimestamp::None;
            }
            // Discard changes to dirty_mtime if no further update was made since begin_flush(..).
            inner.dirty_mtime.end_flush();
        }

        Ok(())
    }

    pub async fn get_properties(&self) -> Result<ObjectProperties, Error> {
        const { assert!(O::MANAGE_TIMESTAMPS) };
        // We must extract information from `inner` *before* we try and retrieve the properties from
        // the handle to avoid a window where we might see old properties.  When we flush, we update
        // the handle and *then* remove the properties from `inner`.
        let (dirty_page_count, data_size, crtime, mtime) = {
            let mut inner = self.inner.lock();

            // If there are no dirty pages, the client can't have modified anything.
            if inner.dirty_pages.total() > 0 && self.was_file_modified_since_last_call()? {
                inner.dirty_mtime = DirtyTimestamp::Some(Timestamp::now());
            }
            (
                inner.dirty_pages.reserved,
                self.vmo.get_stream_size()?,
                inner.dirty_crtime.timestamp(),
                inner.dirty_mtime.timestamp(),
            )
        };
        let mut props = self.handle.get_properties().await?;
        props.allocated_size += dirty_page_count * page_size();
        props.data_attribute_size = data_size;
        if let Some(t) = crtime {
            props.creation_time = t;
        }
        if let Some(t) = mtime {
            props.modification_time = t;
            props.change_time = t;
        }
        Ok(props)
    }

    /// Returns true if the handle needs flushing.
    pub fn needs_flush(&self) -> bool {
        self.inner.lock().needs_flush()
    }

    /// Allocates disk space for `range`, returning `Ok(true)` if the VMO stream size was extended
    /// or `Ok(false)` otherwise.
    pub async fn allocate(&self, range: Range<u64>) -> Result<bool, Error> {
        ensure!(range.start < range.end, FxfsError::InvalidArgs);
        // Allocate can grow the file to `range.end`, so it must respect the same limit as truncate.
        // MAX_FILE_SIZE is page aligned, so the block-aligned allocation end stays within it too.
        ensure!(range.end <= MAX_FILE_SIZE, FxfsError::TooBig);

        // We want to make sure that flushing, truncate, and allocate are all mutually exclusive,
        // so they all grab the same truncate lock.
        let store = self.store();
        let fs = store.filesystem();
        let truncate_guard = fs.truncate_guard(store.store_object_id(), self.object_id()).await;
        if self.inner.lock().read_only {
            bail!(anyhow!(FxfsError::AccessDenied).context("Cannot allocate on verity file"));
        }

        // There are potentially pending shrink operations. We don't particularly care about the
        // performance of allocate, just correctness, so we flush while holding the truncate lock
        // the whole time to make sure the ordering of those operations is correct. Clearing most
        // of the pending write reservations that might overlap with allocated range is a nice side
        // effect, but it's not really required.
        self.flush_locked(&truncate_guard, FlushType::Sync)
            .await
            .inspect_err(|error| error!(error:?; "Failed to flush in allocate"))?;

        // Reserve all the space the allocation needs before growing the stream size, so that if
        // there isn't enough space, neither the file size nor its visible contents change.
        let prepared = self.handle.prepare_allocate(range.clone()).await?;

        // Allocate extends the file if the range is beyond the current file size, so update the
        // stream size in that case as well. Unwrap safe as this can't fail if the vmo is in a valid
        // state.
        let extended = self.vmo.get_stream_size().unwrap() < range.end;
        if extended {
            let vmo = self.vmo.temp_clone();
            // Similar to truncate above, this unblock is to break an executor ordering deadlock
            // situation. Vmo::set_stream_size() may trigger a blocking call back into Fxfs on the
            // same executor via the kernel. If all executor threads are busy, the reentrant call
            // will queue up behind the blocking set_stream_size() call and never complete.
            // It's worth noting that some of the pages marked dirty as part of this call will be
            // COW when the request comes in, but will be in overwrite mode after the `commit()`
            // call below.
            self.in_stream_size_update.fetch_add(1, Ordering::Release);
            defer! {
                self.in_stream_size_update.fetch_sub(1, Ordering::Release);
            }
            // TODO(https://fxbug.dev/584882970): Use an atomic grow-only stream-size operation
            // once Zircon provides one; a concurrent `zx::Stream` write between `get_stream_size`
            // and `set_stream_size` can still be truncated back to `range.end`.
            unblock(move || vmo.set_stream_size(range.end)).await?;
        }

        // If `commit()` fails (e.g. a fatal journal/I/O error, or `NoSpace` if a concurrent writer
        // bypassing the paged handle increased the work needed), the VMO stream size can be left
        // ahead of disk. We don't roll it back because concurrent stream writes don't take
        // `truncate_guard`, so shrinking back could clobber a racing write.
        prepared.commit().await.map(|()| extended)
    }

    /// Gives up the tracked dirty bytes back to the volume and the reservation to the allocator.
    /// This is done if the file is about to be closed and also deleted, no point in flushing.
    pub fn forget_dirty_pages(&self) {
        let page_size = page_size();
        let forgotten_bytes = {
            let mut inner = self.inner.lock();
            let bytes = inner
                .forget_dirty_pages(self.allocator(), self.store().store_object_id(), page_size)
                .total()
                * page_size;
            self.dirty_bytes.store(0, Ordering::Relaxed);
            bytes
        };
        self.owner().report_pager_clean(forgotten_bytes);
    }
}

impl<O: PagerOwner> Drop for PagedObjectHandle<O> {
    fn drop(&mut self) {
        let page_size = page_size();
        let mut inner = self.inner.lock();
        // If we're dropping the vmo, all the dirty pages should be flushed, or they should be
        // knowingly discarded using `forget_dirty_pages()`.
        // TODO(https://fxbug.dev/452935329): Turn this into a real assert once we gain some
        // confidence, then delete the cleanup below.
        debug_assert!(inner.dirty_pages.total() == 0, "Dropping VMO with dirty bytes");
        // Return what's left.
        let forgotten_bytes = inner
            .forget_dirty_pages(self.allocator(), self.store().store_object_id(), page_size)
            .total()
            * page_size;
        self.dirty_bytes.store(0, Ordering::Relaxed);
        self.owner().report_pager_clean(forgotten_bytes);
    }
}

impl<O: PagerOwner> ObjectHandle for PagedObjectHandle<O> {
    fn set_trace(&self, v: bool) {
        self.handle.set_trace(v);
    }
    fn object_id(&self) -> u64 {
        self.handle.object_id()
    }
    fn allocate_buffer(&self, size: usize) -> BufferFuture<'_> {
        self.handle.allocate_buffer(size)
    }
    fn block_size(&self) -> BlockSize {
        self.handle.block_size()
    }
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum BatchMode {
    /// Cow pages. Needs to reserve pages to back each page being written.
    Cow,
    /// These do not require space reservations and also does not hold any memory while the page is
    /// dirty. Zero ranges do not generate MarkDirty notifications from the kernel.
    Zero,
    /// Overwrite pages don't need a page reservation as the pages are already allocated.
    Overwrite,
}

#[derive(Debug)]
struct BatchCollectionResult {
    batches: Vec<FlushBatch>,
    pages_to_flush: DirtyPages,
    pages_not_to_flush: DirtyPages,
}

/// Manages the batching of pages to flush per transaction, making sure that each batch stays below
/// FLUSH_BATCH_SIZE, the number of bytes that should be flushed in a single transaction. This
/// prevents transactions from growing larger than can be handled at once.
///
/// This also splits the batches between ranges which should be written using CoW semantics and
/// ranges which should be written using Overwrite semantics, because the transaction options are
/// different.
#[derive(Default, Debug)]
struct FlushBatches {
    batches: Vec<FlushBatch>,
    working_cow_batch: Option<FlushBatch>,
    working_overwrite_batch: Option<FlushBatch>,

    /// The number of dirty pages that will be cleaned as a result of `batches`. This does not
    /// include zero ranges as they are not really dirty pages.
    dirty_pages: DirtyPages,

    /// The number of pages that were marked dirty but are not included in `batches` because they
    /// don't need to be flushed. These are pages that were beyond the VMO's stream size, or are
    /// being left as this is a background flush.
    skipped_dirty_page_count: DirtyPages,

    /// Any zero ranges get put into their own batch. Zero ranges don't actually add any metadata
    /// at the moment (and will error if they do) so we don't need to split them up.
    zero_batch: Option<FlushBatch>,

    /// The type of flush this is for. For background flushes we try to only do full batches and
    /// defer partial batches for later.
    flush_type: FlushType,
}

impl FlushBatches {
    fn new(flush_type: FlushType) -> Self {
        Self { flush_type, ..Default::default() }
    }

    fn add_range(&mut self, range: Range<u64>, mode: BatchMode, page_size: PageSize) {
        let working_batch_ref = match mode {
            BatchMode::Zero => &mut self.zero_batch,
            BatchMode::Cow => &mut self.working_cow_batch,
            BatchMode::Overwrite => &mut self.working_overwrite_batch,
        };
        let mut working_batch = working_batch_ref.get_or_insert_with(|| FlushBatch::new(mode));
        match mode {
            BatchMode::Cow => self.dirty_pages.reserved += page_count(range.clone(), page_size),
            BatchMode::Overwrite => {
                self.dirty_pages.unreserved += page_count(range.clone(), page_size)
            }
            BatchMode::Zero => {
                // Zero batches do not require any disk writes.
                working_batch.add_range(range);
                return;
            }
        }
        let mut remaining = working_batch.add_range(range);
        while let Some(range) = remaining {
            self.batches.push(working_batch_ref.take().unwrap());
            working_batch = working_batch_ref.get_or_insert_with(|| FlushBatch::new(mode));
            remaining = working_batch.add_range(range);
        }
    }

    /// Skip ranges that are outside the content size.
    fn skip_range(&mut self, range: Range<u64>, page_size: PageSize) {
        // Ranges outside the content size cannot be pre-allocated, and so must have a reservation.
        self.skipped_dirty_page_count.reserved += page_count(range, page_size);
    }

    fn consume(mut self, page_size: PageSize) -> BatchCollectionResult {
        if let Some(batch) = self.working_cow_batch {
            if self.flush_type == FlushType::Background && batch.dirty_byte_count < FLUSH_BATCH_SIZE
            {
                let dirty_pages = page_size.align_up_to_blocks(batch.dirty_byte_count);
                self.skipped_dirty_page_count.reserved += dirty_pages;
                self.dirty_pages.reserved -= dirty_pages;
            } else {
                self.batches.push(batch);
            }
        }
        if let Some(batch) = self.working_overwrite_batch {
            if self.flush_type == FlushType::Background && batch.dirty_byte_count < FLUSH_BATCH_SIZE
            {
                let dirty_pages = page_size.align_up_to_blocks(batch.dirty_byte_count);
                self.skipped_dirty_page_count.unreserved += dirty_pages;
                self.dirty_pages.unreserved -= dirty_pages;
            } else {
                self.batches.push(batch);
            }
        }
        if let Some(batch) = self.zero_batch {
            self.batches.push(batch)
        }
        BatchCollectionResult {
            batches: self.batches,
            pages_to_flush: self.dirty_pages,
            pages_not_to_flush: self.skipped_dirty_page_count,
        }
    }
}

#[derive(Debug, PartialEq)]
struct FlushBatch {
    /// The ranges to be flushed in this batch.
    ranges: Vec<Range<u64>>,

    /// The number of bytes spanned by `ranges`, excluding zero ranges if this is a CoW batch.
    dirty_byte_count: u64,

    /// The mode of this batch.
    mode: BatchMode,
}

impl FlushBatch {
    fn new(mode: BatchMode) -> Self {
        Self { ranges: Vec::new(), dirty_byte_count: 0, mode }
    }

    /// Adds `range` to this batch. If `range` doesn't entirely fit into this batch then the
    /// remaining part of the range is returned.
    fn add_range(&mut self, range: Range<u64>) -> Option<Range<u64>> {
        debug_assert!(range.start >= self.ranges.last().map_or(0, |r| r.end));
        if self.mode == BatchMode::Zero {
            self.ranges.push(range);
            return None;
        }

        let split_point = range.start + (FLUSH_BATCH_SIZE - self.dirty_byte_count);
        let (range, remaining) = range.split(split_point);

        if let Some(range) = range {
            self.dirty_byte_count += range.end - range.start;
            self.ranges.push(range);
        }

        remaining
    }

    /// The number of dirty pages that this batch covers, separated by reserved and unreserved based
    ///  on the batch mode.
    fn dirty_pages(&self, page_size: PageSize) -> DirtyPages {
        match self.mode {
            BatchMode::Cow => DirtyPages {
                reserved: page_size.align_up_to_blocks(self.dirty_byte_count),
                unreserved: 0,
            },
            BatchMode::Overwrite => DirtyPages {
                reserved: 0,
                unreserved: page_size.align_up_to_blocks(self.dirty_byte_count),
            },
            BatchMode::Zero => DirtyPages::default(),
        }
    }

    fn writeback_begin(&self, vmo: &zx::Vmo, pager: &Pager) {
        let options = if self.mode == BatchMode::Zero {
            zx::PagerWritebackBeginOptions::DIRTY_RANGE_IS_ZERO
        } else {
            zx::PagerWritebackBeginOptions::empty()
        };
        for range in &self.ranges {
            pager.writeback_begin(vmo, range.clone(), options);
        }
    }

    fn writeback_end(&self, vmo: &zx::Vmo, pager: &Pager) {
        for range in &self.ranges {
            pager.writeback_end(vmo, range.clone());
        }
    }

    async fn add_to_transaction<'a>(
        &self,
        transaction: &mut Transaction<'a>,
        vmo: &zx::Vmo,
        handle: &'a DataObjectHandle<impl LocalHandleOwner>,
        content_size: u64,
    ) -> Result<(), Error> {
        if self.mode == BatchMode::Zero {
            for range in &self.ranges {
                // TODO(https://fxbug.dev/349447236): This doesn't seem to ever do anything, so
                // this experimental assert is going to sit around for a bit to see if there is a
                // case we aren't aware of.
                assert!(handle.check_unwritten_zero(range.clone()).await?);
            }
            return Ok(());
        }

        if self.dirty_byte_count > 0 {
            let mut buffer =
                handle.allocate_buffer(self.dirty_byte_count.try_into().unwrap()).await;
            let mut slice = buffer.as_mut();

            let mut dirty_ranges = Vec::new();
            for range in &self.ranges {
                let range = range.clone();
                let len =
                    (std::cmp::min(range.end, content_size) - range.start).try_into().unwrap();
                let (mut head, tail) = slice.split_at_mut(len);

                // SAFETY: The device-backed buffer is valid for writes up to `len` bytes.
                // Using read_raw performs a direct VMO-to-pointer copy without creating
                // standard Rust &mut [u8] references, avoiding any compiler aliasing UB.
                unsafe {
                    vmo.read_raw(head.as_mut_ptr(), len, range.start)?;
                }

                slice = tail;

                // Zero out the tail.
                if range.end > content_size {
                    let (mut head, tail) = slice.split_at_mut((range.end - content_size) as usize);
                    head.fill(0);
                    slice = tail;
                }
                dirty_ranges.push(range);
            }
            match self.mode {
                BatchMode::Overwrite => handle
                    .multi_overwrite(transaction, AttributeId::DATA, &dirty_ranges, buffer.as_mut())
                    .await
                    .context("multi_overwrite failed")?,
                BatchMode::Cow => handle
                    .multi_write(transaction, AttributeId::DATA, &dirty_ranges, buffer.as_mut())
                    .await
                    .context("multi_write failed")?,
                BatchMode::Zero => unreachable!("Handled above"),
            }
        }

        Ok(())
    }

    fn end(&self) -> u64 {
        self.ranges.last().map(|r| r.end).unwrap_or(0)
    }
}

fn flush_type_to_trigger(flush_type: FlushType) -> PagedFlushTrigger {
    match flush_type {
        FlushType::Sync => PagedFlushTrigger::Sync,
        FlushType::Periodic => PagedFlushTrigger::Periodic,
        FlushType::MemoryPressure | FlushType::Background => PagedFlushTrigger::Pressure,
        FlushType::LastChance => PagedFlushTrigger::LastChance,
    }
}

/// Visits each maximal contiguous dirty run of `mode` across `committed_batches`, coalescing
/// ranges split across [`FLUSH_BATCH_SIZE`] boundaries (including interleaved cross-mode batches).
fn for_each_contiguous_run(
    committed_batches: &[FlushBatch],
    mode: BatchMode,
    mut f: impl FnMut(Range<u64>),
) {
    let mut pending: Option<Range<u64>> = None;
    for batch in committed_batches.iter().filter(|b| b.mode == mode && b.dirty_byte_count > 0) {
        for range in &batch.ranges {
            if let Some(run) = &mut pending
                && run.end == range.start
            {
                run.end = range.end;
                continue;
            }
            if let Some(prev) = pending.replace(range.clone()) {
                f(prev);
            }
        }
    }
    if let Some(run) = pending {
        f(run);
    }
}

/// Records aggregate write-pattern and flush-trigger stats for all committed [`FlushBatch`]es.
fn record_committed_flush_stats(
    store: &ObjectStore,
    block_size: BlockSize,
    initial_previous_content_size: u64,
    final_content_size: u64,
    trigger: PagedFlushTrigger,
    committed_batches: &[FlushBatch],
) {
    if committed_batches.is_empty() {
        return;
    }
    let stats = store.paged_write_stats();
    let bs = block_size.get();
    let prev = initial_previous_content_size;
    let aligned_up_prev = block_size.align_up(prev).unwrap_or(u64::MAX);
    let aligned_down_prev = block_size.align_down(prev);

    for_each_contiguous_run(committed_batches, BatchMode::Cow, |run| {
        let len = run.end.saturating_sub(run.start);
        if len == 0 {
            return;
        }
        let kind = if final_content_size <= bs && prev <= bs {
            if prev == 0 {
                PagedWriteKind::SmallFileCreate
            } else {
                PagedWriteKind::SmallFileOverwrite
            }
        } else if prev == 0 {
            PagedWriteKind::Initial
        } else if run.start >= aligned_up_prev {
            PagedWriteKind::EofAppend
        } else if final_content_size > prev
            && run.start == aligned_down_prev
            && run.end >= aligned_up_prev
        {
            PagedWriteKind::TailAppend
        } else {
            PagedWriteKind::Overwrite
        };
        stats.record_cow_run(kind, len, block_size, trigger);
    });

    for_each_contiguous_run(committed_batches, BatchMode::Overwrite, |_| {
        stats.record_overwrite_mode_run();
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fuchsia::background::BackgroundFlushTarget;
    use crate::fuchsia::directory::FxDirectory;
    use crate::fuchsia::file::FxFile;
    use crate::fuchsia::node::FxNode;
    use crate::fuchsia::testing::{
        TestFixture, TestFixtureOptions, close_dir_checked, close_file_checked, open_file_checked,
    };
    use crate::fuchsia::volume::{FxVolumeAndRoot, MemoryPressureConfig};
    use anyhow::bail;
    use assert_matches::assert_matches;
    use fidl::endpoints::{Proxy as _, create_proxy};
    use fidl_fuchsia_io as fio;
    use fuchsia_async as fasync;
    use fuchsia_fs::file;
    use fuchsia_inspect::Inspector;
    use fuchsia_inspect::reader::{Property, read as read_inspect};
    use futures::channel::oneshot;
    use futures::join;
    use fxfs::filesystem::{FxFilesystemBuilder, OpenFxFilesystem};
    use fxfs::fsck::fsck_volume;
    use fxfs::object_store::volume::root_volume;
    use fxfs::object_store::{AttributeKey, NewChildStoreOptions, ObjectKey, ObjectValue};
    use refaults_vmo::PageFaultCounter;
    use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
    use std::sync::{Weak, mpsc};
    use std::time::Duration;
    use storage_device::DeviceHolder;
    use storage_device::fake_device::FakeDevice;
    use test_util::{assert_geq, assert_lt};

    const BLOCK_SIZE: u32 = 512;
    const BLOCK_COUNT: u64 = 16384;
    const FILE_NAME: &str = "file";
    const ONE_DAY: u64 = Duration::from_secs(60 * 60 * 24).as_nanos() as u64;

    async fn get_attributes_checked(
        file: &fio::FileProxy,
        query: fio::NodeAttributesQuery,
    ) -> fio::NodeAttributes2 {
        let (mutable_attributes, immutable_attributes) = file
            .get_attributes(query)
            .await
            .expect("FIDL call failed")
            .map_err(zx::ok)
            .expect("get_attributes failed");
        fio::NodeAttributes2 { mutable_attributes, immutable_attributes }
    }

    async fn update_attributes_checked(
        file: &fio::FileProxy,
        attributes: &fio::MutableNodeAttributes,
    ) {
        file.update_attributes(&attributes)
            .await
            .expect("FIDL call failed")
            .map_err(zx::ok)
            .expect("update_attributes failed");
    }

    async fn open_filesystem() -> (OpenFxFilesystem, FxVolumeAndRoot) {
        open_filesystem_with_hooks(Default::default()).await
    }

    async fn open_filesystem_with_hooks(
        hooks: Arc<fxfs::hooks::HooksHandle>,
    ) -> (OpenFxFilesystem, FxVolumeAndRoot) {
        let device = DeviceHolder::new(FakeDevice::new(BLOCK_COUNT, BLOCK_SIZE));
        let fs = FxFilesystemBuilder::new().hooks(hooks).format(device).await.unwrap();
        let root_volume = root_volume(fs.clone()).await.unwrap();
        let store = root_volume.new_volume("vol", NewChildStoreOptions::default()).await.unwrap();
        let store_object_id = store.store_object_id();
        let volume = FxVolumeAndRoot::new::<FxDirectory>(
            Weak::new(),
            store,
            store_object_id,
            "vol".to_owned(),
            Arc::new(PageFaultCounter::new().unwrap()),
            MemoryPressureConfig::default(),
        )
        .await
        .unwrap();
        (fs, volume)
    }

    fn open_volume(volume: &FxVolumeAndRoot) -> fio::DirectoryProxy {
        let (root, server_end) = create_proxy::<fio::DirectoryMarker>();
        volume.root().clone().serve(fio::PERM_READABLE | fio::PERM_WRITABLE, server_end);
        root
    }

    #[fuchsia::test]
    async fn test_large_flush_requiring_multiple_transactions() {
        let transaction_count = AtomicU64::new(0);
        let (mut hooks, fs_hooks) = fxfs::hooks::Hooks::new();
        hooks.set_pre_commit(|_| {
            transaction_count.fetch_add(1, Ordering::Relaxed);
            Ok::<(), anyhow::Error>(())
        });
        let (fs, volume) = open_filesystem_with_hooks(fs_hooks).await;
        let root = open_volume(&volume);

        let file = open_file_checked(
            &root,
            FILE_NAME,
            fio::Flags::FLAG_MAYBE_CREATE
                | fio::PERM_READABLE
                | fio::PERM_WRITABLE
                | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;
        let stream = file.describe().await.unwrap().stream.unwrap();
        let file_id =
            file.get_attributes(fio::NodeAttributesQuery::ID).await.unwrap().unwrap().1.id.unwrap();
        // Block background flushes by holding the truncate lock.
        let truncate_guard =
            fs.truncate_guard(volume.volume().store().store_object_id(), file_id).await;

        let page_size = page_size();
        // Touch enough pages that 3 transaction will be required.
        unblock(move || {
            let write_count: u64 = (FLUSH_BATCH_SIZE / page_size) * 2 + 10;
            for i in 0..write_count {
                stream
                    .write_at(zx::StreamWriteOptions::empty(), i * page_size, &[0, 1, 2, 3, 4])
                    .expect("write should succeed");
            }
        })
        .await;

        transaction_count.store(0, Ordering::Relaxed);
        // Let go of the truncation guard. This will let the background flush complete, and this
        // sync.
        std::mem::drop(truncate_guard);
        file.sync().await.unwrap().unwrap();
        assert_eq!(transaction_count.load(Ordering::Relaxed), 3);

        close_file_checked(file).await;
        close_dir_checked(root).await;
        volume.volume().terminate().await;
        fs.close().await.expect("close filesystem failed");
    }

    #[fuchsia::test]
    async fn test_multi_transaction_flush_with_failing_middle_transaction() {
        let fail_transaction_after = AtomicI64::new(i64::MAX);
        let (mut hooks, fs_hooks) = fxfs::hooks::Hooks::new();
        hooks.set_pre_commit(|_| {
            if fail_transaction_after.fetch_sub(1, Ordering::Relaxed) < 1 {
                bail!("Intentionally fail transaction")
            } else {
                Ok(())
            }
        });
        let (fs, volume) = open_filesystem_with_hooks(fs_hooks).await;
        let root = open_volume(&volume);

        let file = open_file_checked(
            &root,
            FILE_NAME,
            fio::Flags::FLAG_MAYBE_CREATE
                | fio::PERM_READABLE
                | fio::PERM_WRITABLE
                | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;

        let stream = file.describe().await.unwrap().stream.unwrap();
        let file_id =
            file.get_attributes(fio::NodeAttributesQuery::ID).await.unwrap().unwrap().1.id.unwrap();
        // Block background flushes by holding the truncate lock.
        let truncate_guard =
            fs.truncate_guard(volume.volume().store().store_object_id(), file_id).await;
        let page_size = page_size();
        // Touch enough pages that 3 transaction will be required.
        unblock(move || {
            let write_count: u64 = (FLUSH_BATCH_SIZE / page_size) * 2 + 10;
            for i in 0..write_count {
                stream
                    .write_at(zx::StreamWriteOptions::empty(), i * page_size, &i.to_le_bytes())
                    .expect("write should succeed");
            }
        })
        .await;

        // Succeed the multi_write call from the first transaction and fail the multi_write call
        // from the second transaction. The metadata from all of the transactions doesn't get
        // written to disk until the journal is synced which happens in FxFile::sync after all of
        // the multi_writes.
        fail_transaction_after.store(1, Ordering::Relaxed);
        // Let go of the truncation guard. This will let the background flush complete, and this
        // sync.
        std::mem::drop(truncate_guard);
        file.sync().await.unwrap().expect_err("sync should fail");
        fail_transaction_after.store(i64::MAX, Ordering::Relaxed);

        // This sync will panic if the allocator reservations intended for the second or third
        // transactions weren't retained or the pages in the first transaction weren't properly
        // cleaned.
        file.sync().await.unwrap().expect("sync should succeed");

        close_file_checked(file).await;
        close_dir_checked(root).await;
        volume.volume().terminate().await;
        fs.close().await.expect("close filesystem failed");
    }

    #[fuchsia::test]
    async fn test_writeback_begin_and_end_are_called_correctly() {
        let fixture = TestFixture::new_unencrypted().await;
        let root = fixture.root();

        let file = open_file_checked(
            &root,
            FILE_NAME,
            fio::Flags::FLAG_MAYBE_CREATE
                | fio::PERM_READABLE
                | fio::PERM_WRITABLE
                | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;
        let info = file.describe().await.expect("describe failed");
        let stream = Arc::new(info.stream.unwrap());

        let page_size = page_size();
        let write_count: u64 = (FLUSH_BATCH_SIZE / page_size) * 2 + 10;

        {
            let stream = stream.clone();
            unblock(move || {
                // Dirty lots of pages so multiple transactions are required.
                for i in 0..(write_count * 2) {
                    stream
                        .write_at(zx::StreamWriteOptions::empty(), i * page_size, &[0, 1, 2, 3, 4])
                        .unwrap();
                }
            })
            .await;
        }
        // Sync the file to mark all of pages as clean.
        file.sync().await.unwrap().unwrap();
        // Set the file size to 0 to mark all of the cleaned pages as zero pages.
        file.resize(0).await.unwrap().unwrap();

        {
            let stream = stream.clone();
            unblock(move || {
                // Write to every other page to force alternating zero and dirty pages.
                for i in 0..write_count {
                    stream
                        .write_at(
                            zx::StreamWriteOptions::empty(),
                            i * page_size * 2,
                            &[0, 1, 2, 3, 4],
                        )
                        .unwrap();
                }
            })
            .await;
        }
        // Sync to mark everything as clean again.
        file.sync().await.unwrap().unwrap();

        // Touch a single page so another flush is required.
        unblock(move || {
            stream.write_at(zx::StreamWriteOptions::empty(), 0, &[0, 1, 2, 3, 4]).unwrap()
        })
        .await;

        // If writeback_begin and writeback_end weren't called in the correct order in the previous
        // sync then not all of the pages will have been marked clean. If not all of the pages were
        // cleaned then this sync will panic because there won't be enough reserved space to clean
        // the pages that weren't properly cleaned in the previous sync.
        file.sync().await.unwrap().unwrap();

        close_file_checked(file).await;
        fixture.close().await;
    }

    #[fuchsia::test]
    async fn test_writing_overrides_set_mtime() {
        let fixture = TestFixture::new_unencrypted().await;
        let root = fixture.root();

        let file = open_file_checked(
            &root,
            FILE_NAME,
            fio::Flags::FLAG_MAYBE_CREATE
                | fio::PERM_READABLE
                | fio::PERM_WRITABLE
                | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;

        let node_attrs =
            get_attributes_checked(&file, fio::NodeAttributesQuery::MODIFICATION_TIME).await;
        let initial_time = node_attrs.mutable_attributes.modification_time.unwrap();

        // Advance the mtime by a large amount that should be reachable by the test.
        update_attributes_checked(
            &file,
            &fio::MutableNodeAttributes {
                modification_time: Some(initial_time + ONE_DAY),
                ..Default::default()
            },
        )
        .await;

        let node_attrs =
            get_attributes_checked(&file, fio::NodeAttributesQuery::MODIFICATION_TIME).await;

        let updated_time = node_attrs.mutable_attributes.modification_time.unwrap();
        assert!(updated_time > initial_time);

        file::write(&file, &[1, 2, 3, 4]).await.expect("write failed");

        // Writing to the file after advancing the mtime will bring the mtime back to the current
        // time.
        let node_attrs =
            get_attributes_checked(&file, fio::NodeAttributesQuery::MODIFICATION_TIME).await;
        let current_mtime = node_attrs.mutable_attributes.modification_time.unwrap();

        assert!(current_mtime < updated_time);

        file.sync().await.unwrap().unwrap();
        let node_attrs =
            get_attributes_checked(&file, fio::NodeAttributesQuery::MODIFICATION_TIME).await;
        let synced_mtime = node_attrs.mutable_attributes.modification_time.unwrap();

        assert_eq!(synced_mtime, current_mtime);

        close_file_checked(file).await;
        fixture.close().await;
    }

    #[fuchsia::test]
    async fn test_flushing_after_get_attr_does_not_change_mtime() {
        let fixture = TestFixture::new_unencrypted().await;
        let root = fixture.root();

        let file = open_file_checked(
            &root,
            FILE_NAME,
            fio::Flags::FLAG_MAYBE_CREATE
                | fio::PERM_READABLE
                | fio::PERM_WRITABLE
                | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;

        file.write(&[1, 2, 3, 4])
            .await
            .expect("FIDL call failed")
            .map_err(zx::Status::err_from_raw)
            .expect("write failed");

        let node_attrs =
            get_attributes_checked(&file, fio::NodeAttributesQuery::MODIFICATION_TIME).await;
        let first_mtime = node_attrs.mutable_attributes.modification_time.unwrap();

        // The contents of the file haven't changed since get_attr was called so the flushed mtime
        // should be the same as the mtime returned from the get_attr call.
        file.sync().await.unwrap().unwrap();
        let node_attrs =
            get_attributes_checked(&file, fio::NodeAttributesQuery::MODIFICATION_TIME).await;
        let flushed_mtime = node_attrs.mutable_attributes.modification_time.unwrap();
        assert_eq!(flushed_mtime, first_mtime);

        close_file_checked(file).await;
        fixture.close().await;
    }

    #[fuchsia::test]
    async fn test_timestamps_are_preserved_across_flush_failures() {
        let fail_transaction = AtomicBool::new(false);
        let (mut hooks, fs_hooks) = fxfs::hooks::Hooks::new();
        hooks.set_pre_commit(|_| {
            if fail_transaction.load(Ordering::Relaxed) {
                Err(zx::Status::IO).context("Intentionally fail transaction")
            } else {
                Ok(())
            }
        });
        let (fs, volume) = open_filesystem_with_hooks(fs_hooks).await;
        let root = open_volume(&volume);

        let file = open_file_checked(
            &root,
            FILE_NAME,
            fio::Flags::FLAG_MAYBE_CREATE
                | fio::PERM_READABLE
                | fio::PERM_WRITABLE
                | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;
        file::write(&file, [1, 2, 3, 4]).await.unwrap();

        let node_attrs =
            get_attributes_checked(&file, fio::NodeAttributesQuery::CREATION_TIME).await;
        let creation_time = node_attrs.mutable_attributes.creation_time.unwrap();
        let future = creation_time + ONE_DAY;
        update_attributes_checked(
            &file,
            &fio::MutableNodeAttributes {
                creation_time: Some(future),
                modification_time: Some(future),
                ..Default::default()
            },
        )
        .await;

        fail_transaction.store(true, Ordering::Relaxed);
        file.sync().await.unwrap().expect_err("sync should fail");
        fail_transaction.store(false, Ordering::Relaxed);

        let node_attrs = get_attributes_checked(
            &file,
            fio::NodeAttributesQuery::CREATION_TIME | fio::NodeAttributesQuery::MODIFICATION_TIME,
        )
        .await;
        assert_eq!(node_attrs.mutable_attributes.creation_time.unwrap(), future);
        assert_eq!(node_attrs.mutable_attributes.modification_time.unwrap(), future);

        close_file_checked(file).await;
        close_dir_checked(root).await;
        volume.volume().terminate().await;
        fs.close().await.expect("close filesystem failed");
    }

    #[fuchsia::test]
    async fn test_max_file_size() {
        let fixture = TestFixture::new_unencrypted().await;
        let root = fixture.root();

        let file = open_file_checked(
            &root,
            FILE_NAME,
            fio::Flags::FLAG_MAYBE_CREATE
                | fio::PERM_READABLE
                | fio::PERM_WRITABLE
                | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;
        let info = file.describe().await.unwrap();
        let stream: zx::Stream = info.stream.unwrap();

        unblock(move || {
            stream
                .write_at(zx::StreamWriteOptions::empty(), MAX_FILE_SIZE - 1, &[1])
                .expect("write should succeed");
            stream
                .write_at(zx::StreamWriteOptions::empty(), MAX_FILE_SIZE, &[1])
                .expect_err("write should fail");
        })
        .await;

        let node_attrs =
            get_attributes_checked(&file, fio::NodeAttributesQuery::CONTENT_SIZE).await;
        assert_eq!(node_attrs.immutable_attributes.content_size.unwrap(), MAX_FILE_SIZE);

        file.resize(MAX_FILE_SIZE).await.unwrap().expect("resize should succeed");
        file.resize(MAX_FILE_SIZE + 1).await.unwrap().expect_err("resize should fail");
        let status = file
            .allocate(MAX_FILE_SIZE, 1, fio::AllocateMode::empty())
            .await
            .unwrap()
            .map_err(zx::Status::err_from_raw)
            .expect_err("allocate past MAX_FILE_SIZE should fail");
        assert_eq!(status, zx::Status::FILE_BIG);
        let node_attrs =
            get_attributes_checked(&file, fio::NodeAttributesQuery::CONTENT_SIZE).await;
        assert_eq!(node_attrs.immutable_attributes.content_size.unwrap(), MAX_FILE_SIZE);

        close_file_checked(file).await;
        fixture.close().await;
    }

    #[test]
    fn test_reservation_needed() {
        let page_size = page_size();
        assert_eq!(FLUSH_BATCH_SIZE / page_size, 128);

        assert_eq!(reservation_needed(0, page_size), 0);

        assert_eq!(
            reservation_needed(1, page_size),
            TRANSACTION_METADATA_MAX_AMOUNT + 1 * page_size
        );
        assert_eq!(
            reservation_needed(10, page_size),
            TRANSACTION_METADATA_MAX_AMOUNT + 10 * page_size
        );
        assert_eq!(
            reservation_needed(128, page_size),
            TRANSACTION_METADATA_MAX_AMOUNT + 128 * page_size
        );

        assert_eq!(
            reservation_needed(129, page_size),
            2 * TRANSACTION_METADATA_MAX_AMOUNT + 129 * page_size
        );
        assert_eq!(
            reservation_needed(256, page_size),
            2 * TRANSACTION_METADATA_MAX_AMOUNT + 256 * page_size
        );

        assert_eq!(
            reservation_needed(1500, page_size),
            12 * TRANSACTION_METADATA_MAX_AMOUNT + 1500 * page_size
        );
    }

    #[test]
    fn test_flush_batch_dirty_pages() {
        let page_size = page_size();
        {
            let mut flush_batch = FlushBatch::new(BatchMode::Cow);
            assert_eq!(flush_batch.dirty_pages(page_size).reserved, 0);
            assert_eq!(flush_batch.dirty_pages(page_size).unreserved, 0);

            flush_batch.add_range(4096..8192);
            assert_eq!(flush_batch.dirty_pages(page_size).reserved, 1);

            // Adding a partial page rounds up to the next page. Only the page containing the
            // content size should be a partial page so handling multiple partial pages isn't
            // necessary.
            flush_batch.add_range(8192..8704);
            assert_eq!(flush_batch.dirty_pages(page_size).reserved, 2);
            assert_eq!(flush_batch.dirty_pages(page_size).unreserved, 0);
        }

        {
            let mut flush_batch = FlushBatch::new(BatchMode::Overwrite);
            assert_eq!(flush_batch.dirty_pages(page_size).reserved, 0);
            assert_eq!(flush_batch.dirty_pages(page_size).unreserved, 0);

            flush_batch.add_range(4096..8192);
            assert_eq!(flush_batch.dirty_pages(page_size).reserved, 0);
            assert_eq!(flush_batch.dirty_pages(page_size).unreserved, 1);
        }

        let mut flush_batch = FlushBatch::new(BatchMode::Zero);
        assert_eq!(flush_batch.dirty_pages(page_size).reserved, 0);
        assert_eq!(flush_batch.dirty_pages(page_size).unreserved, 0);

        flush_batch.add_range(4096..8192);
        assert_eq!(flush_batch.dirty_pages(page_size).reserved, 0);
        assert_eq!(flush_batch.dirty_pages(page_size).unreserved, 0);
    }

    #[test]
    fn test_flush_batch_add_range_splits_range() {
        let mut flush_batch = FlushBatch::new(BatchMode::Cow);

        let remaining = flush_batch.add_range(0..(FLUSH_BATCH_SIZE + 4096));
        let remaining = remaining.expect("The batch should have run out of space");
        assert_eq!(remaining, FLUSH_BATCH_SIZE..(FLUSH_BATCH_SIZE + 4096));

        let range = (FLUSH_BATCH_SIZE + 4096)..(FLUSH_BATCH_SIZE + 8192);
        assert_eq!(flush_batch.add_range(range.clone()), Some(range));
    }

    #[test]
    fn test_flush_batches_add_range_huge_range() {
        let page_size = page_size();
        let mut batches = FlushBatches::default();
        batches.add_range(0..(FLUSH_BATCH_SIZE * 2 + 8192), BatchMode::Cow, page_size);
        let BatchCollectionResult {
            batches,
            pages_to_flush: dirty_page_count,
            pages_not_to_flush: skipped_dirty_page_count,
        } = batches.consume(page_size);
        assert_eq!(dirty_page_count.reserved, 258);
        assert_eq!(skipped_dirty_page_count.total(), 0);
        assert_eq!(
            batches,
            vec![
                FlushBatch {
                    ranges: vec![0..FLUSH_BATCH_SIZE],
                    dirty_byte_count: FLUSH_BATCH_SIZE,
                    mode: BatchMode::Cow,
                },
                FlushBatch {
                    ranges: vec![FLUSH_BATCH_SIZE..(FLUSH_BATCH_SIZE * 2)],
                    dirty_byte_count: FLUSH_BATCH_SIZE,
                    mode: BatchMode::Cow,
                },
                FlushBatch {
                    ranges: vec![(FLUSH_BATCH_SIZE * 2)..(FLUSH_BATCH_SIZE * 2 + 8192)],
                    dirty_byte_count: 8192,
                    mode: BatchMode::Cow,
                }
            ]
        );
    }

    #[test]
    fn test_flush_cow_batches_background() {
        let page_size = page_size();
        let mut batches = FlushBatches::new(FlushType::Background);
        batches.add_range(0..(FLUSH_BATCH_SIZE * 2 + page_size * 2), BatchMode::Cow, page_size);
        let BatchCollectionResult {
            batches,
            pages_to_flush: dirty_page_count,
            pages_not_to_flush: skipped_dirty_page_count,
        } = batches.consume(page_size);
        assert_eq!(dirty_page_count.reserved, FLUSH_BATCH_SIZE * 2 / page_size);
        assert_eq!(skipped_dirty_page_count.reserved, 2);
        assert_eq!(
            batches,
            vec![
                FlushBatch {
                    ranges: vec![0..FLUSH_BATCH_SIZE],
                    dirty_byte_count: FLUSH_BATCH_SIZE,
                    mode: BatchMode::Cow,
                },
                FlushBatch {
                    ranges: vec![FLUSH_BATCH_SIZE..(FLUSH_BATCH_SIZE * 2)],
                    dirty_byte_count: FLUSH_BATCH_SIZE,
                    mode: BatchMode::Cow,
                },
            ]
        );
    }

    #[test]
    fn test_flush_overwrite_batches_background() {
        let page_size = page_size();
        let mut batches = FlushBatches::new(FlushType::Background);
        batches.add_range(0..(FLUSH_BATCH_SIZE + page_size), BatchMode::Overwrite, page_size);
        let BatchCollectionResult {
            batches,
            pages_to_flush: dirty_page_count,
            pages_not_to_flush: skipped_dirty_page_count,
        } = batches.consume(page_size);
        assert_eq!(dirty_page_count.unreserved, FLUSH_BATCH_SIZE / page_size);
        // We don't count overwrite pages here, they don't need reservations.
        assert_eq!(skipped_dirty_page_count.unreserved, 1);
        assert_eq!(
            batches,
            vec![FlushBatch {
                ranges: vec![0..FLUSH_BATCH_SIZE],
                dirty_byte_count: FLUSH_BATCH_SIZE,
                mode: BatchMode::Overwrite,
            }]
        );
    }

    #[test]
    fn test_flush_one_full_batch_background() {
        let page_size = page_size();
        let mut batches = FlushBatches::new(FlushType::Background);
        batches.add_range(0..FLUSH_BATCH_SIZE, BatchMode::Cow, page_size);
        let BatchCollectionResult {
            batches,
            pages_to_flush: dirty_page_count,
            pages_not_to_flush: skipped_dirty_page_count,
        } = batches.consume(page_size);
        assert_eq!(dirty_page_count.reserved, FLUSH_BATCH_SIZE / page_size);
        assert_eq!(skipped_dirty_page_count.reserved, 0);
        assert_eq!(
            batches,
            vec![FlushBatch {
                ranges: vec![0..FLUSH_BATCH_SIZE],
                dirty_byte_count: FLUSH_BATCH_SIZE,
                mode: BatchMode::Cow,
            },]
        );
    }

    #[test]
    fn test_flush_batches_background_drops_last_pages() {
        let page_size = page_size();
        let mut batches = FlushBatches::new(FlushType::Background);
        // Despite having better chunking, it will drop the last pages not the smaller ranges.
        // This matters since part of the goal is not to get in the way of linear writers.
        batches.add_range(0..(FLUSH_BATCH_SIZE - page_size * 2), BatchMode::Cow, page_size);
        batches.add_range(FLUSH_BATCH_SIZE..(FLUSH_BATCH_SIZE * 2), BatchMode::Cow, page_size);
        let BatchCollectionResult {
            batches,
            pages_to_flush: dirty_page_count,
            pages_not_to_flush: skipped_dirty_page_count,
        } = batches.consume(page_size);
        assert_eq!(dirty_page_count.reserved, FLUSH_BATCH_SIZE / page_size);
        assert_eq!(skipped_dirty_page_count.reserved, (FLUSH_BATCH_SIZE / page_size) - 2);
        assert_eq!(
            batches,
            vec![FlushBatch {
                ranges: vec![
                    0..(FLUSH_BATCH_SIZE - page_size * 2),
                    FLUSH_BATCH_SIZE..(FLUSH_BATCH_SIZE + page_size * 2)
                ],
                dirty_byte_count: FLUSH_BATCH_SIZE,
                mode: BatchMode::Cow,
            },]
        );
    }

    #[test]
    fn test_flush_batches_add_range_multiple_ranges() {
        let page_size = page_size();
        let mut batches = FlushBatches::default();
        batches.add_range(0..page_size.get(), BatchMode::Cow, page_size);
        batches.add_range(page_size.get()..(page_size * 3), BatchMode::Zero, page_size);
        batches.add_range((page_size * 7)..(page_size * 150), BatchMode::Cow, page_size);
        batches.add_range((page_size * 200)..(page_size * 500), BatchMode::Zero, page_size);
        batches.add_range((page_size * 500)..(page_size * 650), BatchMode::Overwrite, page_size);

        let BatchCollectionResult {
            batches,
            pages_to_flush: dirty_page_count,
            pages_not_to_flush: skipped_dirty_page_count,
        } = batches.consume(page_size);
        assert_eq!(dirty_page_count.reserved, 144);
        assert_eq!(dirty_page_count.unreserved, 150);
        assert_eq!(skipped_dirty_page_count.total(), 0);
        assert_eq!(
            batches,
            vec![
                FlushBatch {
                    ranges: vec![0..page_size.get(), (page_size * 7)..(page_size * 134)],
                    dirty_byte_count: FLUSH_BATCH_SIZE,
                    mode: BatchMode::Cow,
                },
                FlushBatch {
                    ranges: vec![(page_size * 500)..(page_size * 628)],
                    dirty_byte_count: FLUSH_BATCH_SIZE,
                    mode: BatchMode::Overwrite,
                },
                FlushBatch {
                    ranges: vec![(page_size * 134)..(page_size * 150),],
                    dirty_byte_count: 16 * page_size,
                    mode: BatchMode::Cow,
                },
                FlushBatch {
                    ranges: vec![(page_size * 628)..(page_size * 650),],
                    dirty_byte_count: 22 * page_size,
                    mode: BatchMode::Overwrite,
                },
                FlushBatch {
                    ranges: vec![
                        page_size.get()..(page_size * 3),
                        (page_size * 200)..(page_size * 500)
                    ],
                    dirty_byte_count: 0,
                    mode: BatchMode::Zero,
                },
            ]
        );
    }

    #[test]
    fn test_flush_batches_skip_range() {
        let page_size = page_size();
        let mut batches = FlushBatches::default();
        batches.skip_range(0..8192, page_size);
        let BatchCollectionResult {
            batches,
            pages_to_flush: dirty_page_count,
            pages_not_to_flush: skipped_dirty_page_count,
        } = batches.consume(page_size);
        assert_eq!(dirty_page_count.reserved, 0);
        assert_eq!(batches, Vec::new());
        assert_eq!(skipped_dirty_page_count.reserved, 2);
    }

    #[fuchsia::test]
    async fn test_retry_shrink_transaction() {
        let fail_transaction = AtomicBool::new(false);
        let (mut hooks, fs_hooks) = fxfs::hooks::Hooks::new();
        hooks.set_pre_commit(|_| {
            if fail_transaction.load(Ordering::Relaxed) {
                bail!("Intentionally fail transaction")
            } else {
                Ok(())
            }
        });
        let (fs, volume) = open_filesystem_with_hooks(fs_hooks).await;
        let root = open_volume(&volume);

        let file = open_file_checked(
            &root,
            FILE_NAME,
            fio::Flags::FLAG_MAYBE_CREATE
                | fio::PERM_READABLE
                | fio::PERM_WRITABLE
                | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;
        let initial_file_size = (page_size() * 10) as usize;
        file::write(&file, vec![5u8; initial_file_size]).await.unwrap();
        file.sync().await.unwrap().map_err(zx::ok).unwrap();

        let initial_attrs =
            get_attributes_checked(&file, fio::NodeAttributesQuery::STORAGE_SIZE).await;
        let initial_storage_size = initial_attrs.immutable_attributes.storage_size.unwrap();

        assert_geq!(initial_storage_size, initial_file_size as u64);

        fail_transaction.store(true, Ordering::Relaxed);
        file.resize(0).await.unwrap().map_err(zx::ok).unwrap();
        file.sync().await.unwrap().expect_err("flush should have failed");
        fail_transaction.store(false, Ordering::Relaxed);

        // Verify that the file wasn't resized and non of the blocks were freed.
        let node_attrs =
            get_attributes_checked(&file, fio::NodeAttributesQuery::STORAGE_SIZE).await;
        assert_eq!(node_attrs.immutable_attributes.storage_size.unwrap(), initial_storage_size,);

        file.sync().await.unwrap().map_err(zx::ok).unwrap();
        let node_attrs =
            get_attributes_checked(&file, fio::NodeAttributesQuery::STORAGE_SIZE).await;
        // The shrink transaction was retried and the blocks were freed.
        assert_eq!(node_attrs.immutable_attributes.storage_size.unwrap(), 0);

        close_file_checked(file).await;
        close_dir_checked(root).await;
        volume.volume().terminate().await;
        fs.close().await.expect("close filesystem failed");
    }

    #[fuchsia::test]
    async fn test_retry_trim_transaction() {
        let fail_transaction_after = AtomicI64::new(i64::MAX);
        let (mut hooks, fs_hooks) = fxfs::hooks::Hooks::new();
        hooks.set_pre_commit(|_| {
            if fail_transaction_after.fetch_sub(1, Ordering::Relaxed) < 1 {
                bail!("Intentionally fail transaction")
            } else {
                Ok(())
            }
        });
        let (fs, volume) = open_filesystem_with_hooks(fs_hooks).await;
        let root = open_volume(&volume);

        let file = open_file_checked(
            &root,
            FILE_NAME,
            fio::Flags::FLAG_MAYBE_CREATE
                | fio::PERM_READABLE
                | fio::PERM_WRITABLE
                | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;
        // Write to every other page to generate lots of small extents that will require multiple
        // transactions to be freed.
        let page_size = page_size();
        let write_count: u64 = 256;
        for i in 0..write_count {
            file.write_at(&[5u8; 1], page_size * 2 * i)
                .await
                .unwrap()
                .map_err(zx::ok)
                .unwrap_or_else(|e| panic!("Write {} failed {:?}", i, e));
        }
        file.sync().await.unwrap().map_err(zx::ok).unwrap();
        let initial_attrs =
            get_attributes_checked(&file, fio::NodeAttributesQuery::STORAGE_SIZE).await;
        let initial_storage_size = initial_attrs.immutable_attributes.storage_size.unwrap();

        assert_geq!(initial_storage_size, write_count * page_size);

        // Allow the shrink transaction during resize, fail the trim transaction.
        fail_transaction_after.store(1, Ordering::Relaxed);
        file.resize(0).await.unwrap().map_err(zx::ok).unwrap();
        file.sync().await.unwrap().expect_err("flush should have failed");
        fail_transaction_after.store(i64::MAX, Ordering::Relaxed);

        // Some of the extents will be freed by the shrink transactions but not all of them.
        let attrs = get_attributes_checked(&file, fio::NodeAttributesQuery::STORAGE_SIZE).await;
        assert_ne!(attrs.immutable_attributes.storage_size.unwrap(), 0);
        assert_lt!(attrs.immutable_attributes.storage_size.unwrap(), initial_storage_size);

        file.sync().await.unwrap().map_err(zx::ok).unwrap();
        let attrs = get_attributes_checked(&file, fio::NodeAttributesQuery::STORAGE_SIZE).await;
        // The trim transaction was retried and the extents were freed.
        assert_eq!(attrs.immutable_attributes.storage_size.unwrap(), 0);

        close_file_checked(file).await;
        close_dir_checked(root).await;
        volume.volume().terminate().await;
        fs.close().await.expect("close filesystem failed");
    }

    #[fuchsia::test]
    async fn test_retry_trim_transaction_overwrite_extents() {
        let fail_transaction_after = AtomicI64::new(i64::MAX);
        let (mut hooks, fs_hooks) = fxfs::hooks::Hooks::new();
        hooks.set_pre_commit(|_| {
            if fail_transaction_after.fetch_sub(1, Ordering::Relaxed) < 1 {
                bail!("Intentionally fail transaction")
            } else {
                Ok(())
            }
        });
        let (fs, volume) = open_filesystem_with_hooks(fs_hooks).await;
        let root = open_volume(&volume);

        let file = open_file_checked(
            &root,
            FILE_NAME,
            fio::Flags::FLAG_MAYBE_CREATE
                | fio::PERM_READABLE
                | fio::PERM_WRITABLE
                | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;

        let store = volume.volume().store();
        let has_overwrite_extents_flag = |object_id: u64| async move {
            let item = store
                .tree()
                .find(&ObjectKey::attribute(object_id, AttributeId::DATA, AttributeKey::Attribute))
                .await
                .expect("find attribute")
                .expect("attribute missing");
            match item.value {
                ObjectValue::Attribute { has_overwrite_extents, .. } => has_overwrite_extents,
                other => panic!("expected ObjectValue::Attribute, got {other:?}"),
            }
        };

        // Pre-allocate every other page to generate lots of small overwrite extents that will
        // require multiple transactions to be freed.
        let page_size = page_size();
        let write_count: u64 = 256;
        for i in 0..write_count {
            file.allocate(page_size * 2 * i, page_size.get(), fio::AllocateMode::empty())
                .await
                .unwrap()
                .map_err(zx::ok)
                .unwrap_or_else(|e| panic!("Allocate {} failed {:?}", i, e));
        }
        file.sync().await.unwrap().map_err(zx::ok).unwrap();
        let initial_attrs = get_attributes_checked(
            &file,
            fio::NodeAttributesQuery::ID | fio::NodeAttributesQuery::STORAGE_SIZE,
        )
        .await;
        let file_id = initial_attrs.immutable_attributes.id.unwrap();
        let initial_storage_size = initial_attrs.immutable_attributes.storage_size.unwrap();
        assert_geq!(initial_storage_size, write_count * page_size);
        assert!(has_overwrite_extents_flag(file_id).await);

        // Allow the shrink transaction during resize, fail the trim transaction.
        fail_transaction_after.store(1, Ordering::Relaxed);
        file.resize(0).await.unwrap().map_err(zx::ok).unwrap();
        file.sync().await.unwrap().expect_err("flush should have failed");
        fail_transaction_after.store(i64::MAX, Ordering::Relaxed);

        // Some overwrite extents remain untrimmed, so `has_overwrite_extents` must stay true and
        // fsck must pass.
        let attrs = get_attributes_checked(&file, fio::NodeAttributesQuery::STORAGE_SIZE).await;
        assert_ne!(attrs.immutable_attributes.storage_size.unwrap(), 0);
        assert_lt!(attrs.immutable_attributes.storage_size.unwrap(), initial_storage_size);
        assert!(has_overwrite_extents_flag(file_id).await);
        fsck_volume(&fs, store.store_object_id(), None).await.expect("fsck before retry");

        // Retry completes trimming and clears `has_overwrite_extents`.
        file.sync().await.unwrap().map_err(zx::ok).unwrap();
        let attrs = get_attributes_checked(&file, fio::NodeAttributesQuery::STORAGE_SIZE).await;
        assert_eq!(attrs.immutable_attributes.storage_size.unwrap(), 0);
        assert!(!has_overwrite_extents_flag(file_id).await);
        fsck_volume(&fs, store.store_object_id(), None).await.expect("fsck after retry");

        close_file_checked(file).await;
        close_dir_checked(root).await;
        volume.volume().terminate().await;
        fs.close().await.expect("close filesystem failed");
    }

    // Growing the file isn't tracked by `truncate` and if it's to a page boundary then the
    // kernel won't mark a page as dirty.
    #[fuchsia::test]
    async fn test_needs_flush_after_growing_file_to_page_boundary() {
        let fixture = TestFixture::new_unencrypted().await;
        let root = fixture.root();

        let file = open_file_checked(
            &root,
            FILE_NAME,
            fio::Flags::FLAG_MAYBE_CREATE
                | fio::PERM_READABLE
                | fio::PERM_WRITABLE
                | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;
        let page_size = page_size();
        file.resize(page_size.get()).await.unwrap().map_err(zx::ok).unwrap();
        close_file_checked(file).await;

        let file = open_file_checked(
            &root,
            FILE_NAME,
            fio::PERM_READABLE | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;
        let attrs = get_attributes_checked(&file, fio::NodeAttributesQuery::CONTENT_SIZE).await;
        assert_eq!(attrs.immutable_attributes.content_size.unwrap(), page_size);

        close_file_checked(file).await;
        fixture.close().await;
    }

    #[fuchsia::test]
    async fn test_get_update_attrs_and_attributes_parity() {
        let fixture = TestFixture::new_unencrypted().await;
        let root = fixture.root();

        let file = open_file_checked(
            &root,
            FILE_NAME,
            fio::Flags::FLAG_MAYBE_CREATE
                | fio::PERM_READABLE
                | fio::PERM_WRITABLE
                | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;

        let now = Timestamp::now().as_nanos();
        update_attributes_checked(
            &file,
            &fio::MutableNodeAttributes {
                creation_time: Some(now),
                modification_time: Some(now - ONE_DAY),
                mode: Some(111),
                gid: Some(222),
                ..Default::default()
            },
        )
        .await;
        let updated_attributes = get_attributes_checked(
            &file,
            fio::NodeAttributesQuery::CREATION_TIME
                | fio::NodeAttributesQuery::MODIFICATION_TIME
                | fio::NodeAttributesQuery::MODE
                | fio::NodeAttributesQuery::GID,
        )
        .await;
        let mut expected_attributes = fio::NodeAttributes2 {
            mutable_attributes: fio::MutableNodeAttributes { ..Default::default() },
            immutable_attributes: fio::ImmutableNodeAttributes { ..Default::default() },
        };
        expected_attributes.mutable_attributes.creation_time = Some(now);
        // modification_time should reflect the latest change
        expected_attributes.mutable_attributes.modification_time = Some(now - ONE_DAY);
        expected_attributes.mutable_attributes.mode = Some(111);
        expected_attributes.mutable_attributes.gid = Some(222);
        assert_eq!(updated_attributes, expected_attributes);

        // Check that updating some of the attributes will not overwrite those that are not updated
        update_attributes_checked(
            &file,
            &fio::MutableNodeAttributes { uid: Some(333), gid: Some(444), ..Default::default() },
        )
        .await;
        let current_attributes = get_attributes_checked(
            &file,
            fio::NodeAttributesQuery::CREATION_TIME
                | fio::NodeAttributesQuery::MODIFICATION_TIME
                | fio::NodeAttributesQuery::MODE
                | fio::NodeAttributesQuery::UID
                | fio::NodeAttributesQuery::GID,
        )
        .await;
        expected_attributes.mutable_attributes.uid = Some(333);
        expected_attributes.mutable_attributes.gid = Some(444);
        assert_eq!(current_attributes, expected_attributes);

        // The contents of the file hasn't changed, so the flushed attributes should remain the same
        file.sync().await.unwrap().unwrap();
        let synced_attributes = get_attributes_checked(
            &file,
            fio::NodeAttributesQuery::CREATION_TIME
                | fio::NodeAttributesQuery::MODIFICATION_TIME
                | fio::NodeAttributesQuery::MODE
                | fio::NodeAttributesQuery::UID
                | fio::NodeAttributesQuery::GID,
        )
        .await;
        assert_eq!(synced_attributes, expected_attributes);

        close_file_checked(file).await;
        fixture.close().await;
    }

    // `update_attributes` flushes the attributes. We should check for race conditions where another
    // flush could occur at the same time.
    #[fuchsia::test(threads = 10)]
    async fn test_update_attributes_with_race() {
        let fixture = TestFixture::new_unencrypted().await;
        for i in 1..100 {
            let file_name = format!("file {}", i);
            let file1 = open_file_checked(
                fixture.root(),
                &file_name,
                fio::Flags::FLAG_MAYBE_CREATE
                    | fio::PERM_READABLE
                    | fio::PERM_WRITABLE
                    | fio::Flags::PROTOCOL_FILE,
                &Default::default(),
            )
            .await;
            let file2 = open_file_checked(
                fixture.root(),
                &file_name,
                fio::PERM_READABLE | fio::PERM_WRITABLE | fio::Flags::PROTOCOL_FILE,
                &Default::default(),
            )
            .await;
            join!(
                fasync::Task::spawn(async move {
                    file1
                        .write("foo".as_bytes())
                        .await
                        .expect("FIDL call failed")
                        .map_err(zx::Status::err_from_raw)
                        .expect("write failed");
                    let write_modification_time =
                        get_attributes_checked(&file1, fio::NodeAttributesQuery::MODIFICATION_TIME)
                            .await
                            .mutable_attributes
                            .modification_time
                            .expect("get_attributes failed");

                    let now = Timestamp::now().as_nanos();
                    update_attributes_checked(
                        &file1,
                        &fio::MutableNodeAttributes {
                            modification_time: Some(now),
                            mode: Some(111),
                            gid: Some(222),
                            ..Default::default()
                        },
                    )
                    .await;
                    fasync::Timer::new(Duration::from_millis(10)).await;
                    let updated_attributes = get_attributes_checked(
                        &file1,
                        fio::NodeAttributesQuery::MODIFICATION_TIME
                            | fio::NodeAttributesQuery::MODE
                            | fio::NodeAttributesQuery::GID,
                    )
                    .await;

                    assert_ne!(
                        updated_attributes.mutable_attributes.modification_time.unwrap(),
                        write_modification_time
                    );
                    assert_eq!(updated_attributes.mutable_attributes.modification_time, Some(now));
                    assert_eq!(updated_attributes.mutable_attributes.mode, Some(111));
                    assert_eq!(updated_attributes.mutable_attributes.gid, Some(222));
                }),
                fasync::Task::spawn(async move {
                    for _ in 1..50 {
                        // Flush data
                        file2.sync().await.unwrap().unwrap();
                    }
                })
            );
        }
        fixture.close().await;
    }

    #[fuchsia::test]
    async fn test_write_timestamps() {
        let fixture = TestFixture::new_unencrypted().await;
        let root = fixture.root();

        let file = open_file_checked(
            &root,
            FILE_NAME,
            fio::Flags::FLAG_MAYBE_CREATE
                | fio::PERM_READABLE
                | fio::PERM_WRITABLE
                | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;

        file::write(&file, &[1, 2, 3, 4]).await.expect("write failed");
        // Remove `PENDING_ACCESS_TIME_UPDATE` from the query as no file access has been made.
        let write_attributes = get_attributes_checked(
            &file,
            fio::NodeAttributesQuery::all() - fio::NodeAttributesQuery::PENDING_ACCESS_TIME_UPDATE,
        )
        .await;
        assert_eq!(
            write_attributes.mutable_attributes.modification_time,
            write_attributes.immutable_attributes.change_time
        );
        // Access time should not have been updated for a write
        assert!(
            write_attributes.mutable_attributes.access_time
                < write_attributes.mutable_attributes.modification_time
        );

        // Do something else that should not change mtime or ctime
        file.seek(fio::SeekOrigin::Start, 0)
            .await
            .expect("FIDL call failed")
            .map_err(zx::ok)
            .expect("seek failed");
        file::read(&file).await.expect("read failed");
        let read_attributes = get_attributes_checked(&file, fio::NodeAttributesQuery::all()).await;
        assert!(
            read_attributes.mutable_attributes.access_time
                > write_attributes.mutable_attributes.access_time
        );
        assert_eq!(
            write_attributes.mutable_attributes.modification_time,
            read_attributes.mutable_attributes.modification_time,
        );
        assert_eq!(
            write_attributes.immutable_attributes.change_time,
            read_attributes.immutable_attributes.change_time,
        );

        // Syncing the file should have no affect on the timestamps
        file.sync().await.unwrap().unwrap();
        let sync_attributes = get_attributes_checked(
            &file,
            fio::NodeAttributesQuery::all() - fio::NodeAttributesQuery::PENDING_ACCESS_TIME_UPDATE,
        )
        .await;
        assert_eq!(
            read_attributes.mutable_attributes.modification_time,
            sync_attributes.mutable_attributes.modification_time,
        );
        assert_eq!(
            read_attributes.immutable_attributes.change_time,
            sync_attributes.immutable_attributes.change_time,
        );
        assert_eq!(
            read_attributes.mutable_attributes.access_time,
            sync_attributes.mutable_attributes.access_time,
        );

        close_file_checked(file).await;
        fixture.close().await;
    }

    #[fuchsia::test]
    async fn test_shrink_and_flush_updates_ctime() {
        let fixture = TestFixture::new_unencrypted().await;
        let root = fixture.root();

        let file = open_file_checked(
            &root,
            FILE_NAME,
            fio::Flags::FLAG_MAYBE_CREATE
                | fio::PERM_READABLE
                | fio::PERM_WRITABLE
                | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;

        let initial_file_size = (page_size() * 10) as usize;
        file::write(&file, vec![5u8; initial_file_size]).await.unwrap();
        file.sync().await.unwrap().map_err(zx::ok).unwrap();

        let (starting_mtime, starting_ctime) = {
            let attributes = get_attributes_checked(&file, fio::NodeAttributesQuery::all()).await;
            (
                attributes.mutable_attributes.modification_time,
                attributes.immutable_attributes.change_time,
            )
        };

        // Shrink the file size.
        file.resize(0).await.expect("FIDL call failed").expect("resize failed");
        // Check that the change in timestamps are preserved with flush.
        file.sync().await.unwrap().unwrap();

        let (synced_mtime, synced_ctime) = {
            let attributes = get_attributes_checked(&file, fio::NodeAttributesQuery::all()).await;
            (
                attributes.mutable_attributes.modification_time,
                attributes.immutable_attributes.change_time,
            )
        };

        assert!(starting_ctime < synced_ctime);
        assert!(starting_mtime < synced_mtime);
        assert_eq!(synced_ctime, synced_mtime);

        close_file_checked(file).await;
        fixture.close().await;
    }

    // Verifies that if a duplicate page-in races with sync, the second page-in cannot populate the
    // vmo with old data. While normally a duplicate page-in is dropped by the kernel, if the kernel
    // reclaims the page after flush it can accept the stale data served from the duplicate supply.
    // This test ensures that we do not mark the pages clean until all in-flight page-ins are gone
    // so that the page cannot be reclaimed.
    #[fuchsia::test]
    async fn test_duplicate_page_in_race_with_sync() {
        let page_size = page_size();
        // Populate 2 pages with 0x01 to be version 1 of the file.
        let fixture = TestFixture::new_unencrypted().await;
        {
            let (proxy, _object, stream) = open_file_proxy_object_and_stream(&fixture).await;

            fasync::unblock(move || {
                let buf = vec![1u8; (page_size * 2) as usize];
                stream
                    .write_at(zx::StreamWriteOptions::empty(), 0, buf.as_slice())
                    .expect("Init file contents");
            })
            .await;
            proxy.sync().await.unwrap().expect("Sync");
        }

        // Remount to clear the cached vmo, running Fxfs on its own executor so synchronously
        // blocking an Fxfs worker in `CALLBACK_AFTER_READ_UNCACHED` cannot stall the test
        // executor.
        let device = fixture.close().await;
        let (init_tx, init_rx) = oneshot::channel();
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        let fxfs_thread = std::thread::spawn(move || {
            fasync::SendExecutorBuilder::new().num_threads(4).build().run(async move {
                let fixture = TestFixture::open(
                    device,
                    TestFixtureOptions { encrypted: false, format: false, ..Default::default() },
                )
                .await;
                let (proxy, object, stream) = open_file_proxy_object_and_stream(&fixture).await;
                let client_end = proxy.into_client_end().unwrap();
                init_tx.send((client_end, object, stream)).ok().unwrap();
                let _ = shutdown_rx.await;
                fixture.close().await;
            });
        });

        {
            let (client_end, object, stream) = init_rx.await.unwrap();
            let proxy = client_end.into_proxy();

            // ASCII approximation of a UML sequence diagram. Time flows down. The arrow destination
            // does not proceed until the action described by the arrow is triggered from the arrow
            // source.
            //
            // stream_write             test                 stream_read                 sync
            //   |                        |                        |                       |
            //   |   spawn stream_write  | |                       |                       |
            //  | | <|-------------------| |                       |                       |
            //  | |                      | |                       |                       |
            //  | |                      | |                       |                       |
            //  | |    first_read_tx     | |                       |                       |
            //  | |--------------------|>| |                       |                       |
            //  | |                      | |  spawn stream_read    |                       |
            //  | |                      | | -------------------|>| |                      |
            //  | |                      | |                      | |                      |
            //  | |                      | |                      | |                      |
            //  | |                      | |    second_read tx    | |                      |
            //  | |<|---------------------------------------------| |                      |
            //  | |                      | |                      | |                      |
            //  | |                      | |                      | |                      |
            //  | |                      | |                      | |                      |
            //  | |  await stream_write  | |                      | |                      |
            //    ---------------------|>| |                      | |                      |
            //   |                       | |                      | |      spawn sync      |
            //   |                       | | -------------------------------------------|>| |
            //   |                       | |                      | |                     | |
            //   |                       | |                      | |                     | |
            //   |                       | |     Data flushed     | |     to disk         | |
            //   |                       | |<|--------------------------------------------| |
            //   |                       | |                      | |                     | |
            //   |                       | |                      | |                     | |
            //   |        Sleep for sync to block on epoch        | |                     | |
            //   |                       | |                      | |                     | |
            //   |                       | |                      | |                     | |
            //   |                 Bytes still dirty              | |                     | |
            //   |                       | |                      | |                     | |
            //   |                       | |                      | |                     | |
            //   |                       | |  syncing_blocked_tx  | |                     | |
            //   |                       | |--------------------|>| |                     | |
            //   |                       | |                      | |    epoch dropped    | |
            //   |                       | |                      | |-------------------|>| |
            //   |                       | |   await stream_read  | |                     | |
            //   |                       | |<|--------------------| |                     | |
            //   |                       | |                       |                      | |
            //   |                       | |     await sync        |                      | |
            //   |                       | |<|--------------------------------------------| |
            //   |                       | |                       |                       |
            //   |                        |                        |                       |

            // The actions_* channel is used to pipe a sender and receiver to each read that we want
            // to block. Those function as oneshot signals to send out that they've reached the
            // critical point and wait to before moving on from it. They need to be sync in places
            // so we can't use the fasync oneshot.
            let (actions_tx, actions_rx) =
                mpsc::channel::<(mpsc::Sender<()>, mpsc::Receiver<()>)>();
            let actions_rx = Mutex::new(actions_rx);
            let guard = CALLBACK_AFTER_READ_UNCACHED.set(move || {
                let (tx, rx) = actions_rx.lock().recv().unwrap();
                tx.send(()).expect("Sending one-shot");
                rx.recv().expect("Awaiting one-shot");
            });
            // These should all be one-shots but they need to be sync, and sync
            // one-shots are still in nightly.
            let (first_read_tx, first_read_rx) = mpsc::channel::<()>();
            let (second_read_tx, second_read_rx) = mpsc::channel::<()>();
            let (syncing_blocked_tx, syncing_blocked_rx) = mpsc::channel::<()>();
            actions_tx.send((first_read_tx, second_read_rx)).expect("Sending actions");
            actions_tx.send((second_read_tx, syncing_blocked_rx)).expect("Sending actions");

            // Now write version 2 directly to stream. This will trigger a read first, but we don't
            // want the read to complete until after the next parallel read is part-way done.
            let stream_clone = stream.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
            let write_thread = fasync::unblock(move || {
                stream_clone
                    .write_at(zx::StreamWriteOptions::empty(), page_size.get(), &[2u8; 10])
                    .expect("stream_write");
            });

            // Wait for it to get blocked.
            fasync::unblock(move || first_read_rx.recv().unwrap()).await;

            // Trigger a read request at a different unpopulated page in parallel. This will spawn
            // an async page_in request on the executor holding an EpochGuard and unblock the first
            // stream request.
            let stream_clone = stream.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
            let read_thread = fasync::unblock(move || {
                stream_clone.read_to_vec(zx::StreamReadOptions::empty(), 8).expect("stream_read");
            });

            write_thread.await;

            // Start sync, and see that it is blocked at a point where the data is updated but the
            // pages aren't marked clean yet. It is critical that the page in barrier is there.
            let (syncing_done_tx, syncing_done_rx) = mpsc::channel::<()>();
            let sync_task = fasync::Task::spawn(async move {
                proxy.sync().await.unwrap().expect("Sync");
                syncing_done_tx.send(()).unwrap();
            });
            // Drop the guard so that these reads don't get blocked.
            std::mem::drop(guard);
            while object
                .handle()
                .read_uncached(page_size.get()..(page_size * 2))
                .await
                .unwrap()
                .to_vec()[0]
                == 1u8
            {
                fasync::Timer::new(std::time::Duration::from_millis(50)).await;
            }
            // Wait at least this long after data is confirmed written out and check that it still
            // hasn't finished so that we know it is well and truly blocked.
            fasync::Timer::new(std::time::Duration::from_millis(50)).await;
            assert_matches!(syncing_done_rx.try_recv(), Err(mpsc::TryRecvError::Empty));
            assert!(
                object
                    .handle()
                    .collect_modified_ranges()
                    .expect("Collecting ranges")
                    .iter()
                    .any(|r| r.range().contains(&page_size.get()))
            );

            // Release the second read and everything finishes.
            syncing_blocked_tx.send(()).unwrap();
            read_thread.await;
            sync_task.await;

            assert_eq!(
                stream
                    .read_at_to_vec(zx::StreamReadOptions::empty(), page_size.get(), 10)
                    .expect("Reading"),
                vec![2u8; 10]
            );
        }
        shutdown_tx.send(()).unwrap();
        fasync::unblock(move || fxfs_thread.join().unwrap()).await;
    }

    #[fuchsia::test]
    async fn test_file_vmo_write_beyond_content_size_doesnt_break_flush() {
        let fixture = TestFixture::new_unencrypted().await;
        let root = fixture.root();

        let file = open_file_checked(
            &root,
            FILE_NAME,
            fio::Flags::FLAG_MAYBE_CREATE
                | fio::PERM_READABLE
                | fio::PERM_WRITABLE
                | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;

        // Write out three pages initially.
        let page_size = page_size();
        let file_size = page_size * 3;
        fuchsia_fs::file::write(&file, &vec![1u8; file_size as usize]).await.unwrap();
        file.sync().await.unwrap().map_err(zx::Status::err_from_raw).unwrap();

        // Get the backing memory for the file. Confirm the length of the vmo and the reported
        // stream size.
        let vmo = file
            .get_backing_memory(fio::VmoFlags::READ | fio::VmoFlags::WRITE)
            .await
            .unwrap()
            .map_err(zx::Status::err_from_raw)
            .unwrap();
        assert_eq!(vmo.get_stream_size().unwrap(), file_size);

        // Resize the file down to one page. Confirm the stream size is updated, but the vmo size
        // stays the same.
        file.resize(page_size.get()).await.unwrap().map_err(zx::Status::err_from_raw).unwrap();
        file.sync().await.unwrap().map_err(zx::Status::err_from_raw).unwrap();
        assert_eq!(vmo.get_stream_size().unwrap(), page_size);

        // Write some data to the vmo, beyond the current stream size. This does _not_ update the
        // stream size, but it does make pages dirty beyond the end of the file.
        unblock(move || {
            vmo.write(&[1, 2, 3, 4], page_size * 2).unwrap();
            // Writing this data to the vmo shouldn't update the stream size.
            assert_eq!(vmo.get_stream_size().unwrap(), page_size);
        })
        .await;

        fixture.close().await;
    }

    async fn open_file_proxy_object_and_stream(
        fixture: &TestFixture,
    ) -> (fio::FileProxy, Arc<FxFile>, zx::Stream) {
        let proxy = open_file_checked(
            fixture.root(),
            FILE_NAME,
            fio::Flags::FLAG_MAYBE_CREATE
                | fio::PERM_READABLE
                | fio::PERM_WRITABLE
                | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;

        let id = proxy
            .get_attributes(fio::NodeAttributesQuery::ID)
            .await
            .unwrap()
            .expect("Get attr")
            .1
            .id
            .expect("Missing id");
        let object = fixture
            .volume()
            .volume()
            .cache()
            .get(id)
            .expect("Node should be live")
            .into_any()
            .downcast::<FxFile>()
            .unwrap();

        let stream = proxy.describe().await.unwrap().stream.unwrap();
        (proxy, object, stream)
    }

    #[fuchsia::test(threads = 3)]
    async fn test_race_mark_dirty_before_collection() {
        let fixture = TestFixture::new_unencrypted().await;
        {
            let (proxy, object, stream) = open_file_proxy_object_and_stream(&fixture).await;

            stream.write_at(zx::StreamWriteOptions::empty(), 0, &[1u8]).expect("First dirty page");
            let _guard = CALLBACK_BEFORE_RANGE_COLLECTION.set(move || {
                stream
                    .write_at(zx::StreamWriteOptions::empty(), page_size().get(), &[2u8])
                    .expect("Second dirty page");
            });

            proxy.sync().await.unwrap().expect("Syncing");
            assert_eq!(object.handle().inner.lock().dirty_pages.total(), 0);
        }

        fixture.close().await;
    }

    #[fuchsia::test(threads = 3)]
    async fn test_race_eof_flush_corruption() {
        let fixture = TestFixture::new_unencrypted().await;
        let concurrent_write_start;

        {
            let (proxy, _, stream) = open_file_proxy_object_and_stream(&fixture).await;

            let initial_pages = 125;
            let initial_size = initial_pages * page_size();
            let buf = vec![0xaa; initial_size as usize];
            stream.write_at(zx::StreamWriteOptions::empty(), 0, &buf).expect("Initial write");
            proxy.sync().await.unwrap().expect("Initial sync");

            // Write 0-10KB (Overwrite)
            let overwrite_size = 10 * 1024;
            let overwrite_buf = vec![0xbb; overwrite_size];
            stream
                .write_at(zx::StreamWriteOptions::empty(), 0, &overwrite_buf)
                .expect("Overwrite write");

            // Write 512000 to 613376 (extends file, Cow)
            let extension_end = 599 * 1024;
            let extension_size = extension_end - initial_size;
            let extension_buf = vec![0xcc; extension_size as usize];
            stream
                .write_at(zx::StreamWriteOptions::empty(), initial_size, &extension_buf)
                .expect("Extension write");

            concurrent_write_start = extension_end;
            let concurrent_write_end = 700 * 1024;
            let concurrent_write_size = concurrent_write_end - concurrent_write_start;
            let concurrent_write_buf = vec![0xdd; concurrent_write_size as usize];

            let stream_clone =
                stream.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("Duplicating stream");
            let _guard = CALLBACK_AFTER_SIZE_CAPTURE.set(move || {
                stream_clone
                    .write_at(
                        zx::StreamWriteOptions::empty(),
                        concurrent_write_start,
                        &concurrent_write_buf,
                    )
                    .expect("Concurrent write");
            });

            proxy.sync().await.unwrap().expect("Syncing");
        }

        let device = fixture.close().await;

        // Remount
        let fixture = TestFixture::open(
            device,
            TestFixtureOptions { encrypted: false, format: false, ..Default::default() },
        )
        .await;

        {
            let (_proxy, _, stream) = open_file_proxy_object_and_stream(&fixture).await;
            let read_buf = stream
                .read_at_to_vec(zx::StreamReadOptions::empty(), concurrent_write_start, 100)
                .expect("Reading back");
            assert_eq!(read_buf[0], 0xdd);
        }

        fixture.close().await;
    }

    #[fuchsia::test(threads = 3)]
    async fn test_race_mark_dirty_before_after_collection() {
        let page_size = page_size();
        let fixture = TestFixture::new_unencrypted().await;
        {
            let (proxy, object, stream) = open_file_proxy_object_and_stream(&fixture).await;
            let stream2 =
                stream.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("Duplicating stream");

            stream.write_at(zx::StreamWriteOptions::empty(), 0, &[1u8]).expect("First dirty page");
            stream
                .write_at(zx::StreamWriteOptions::empty(), page_size.get(), &[1u8])
                .expect("First dirty page");

            assert_eq!(object.handle().inner.lock().dirty_pages.total(), 2);
            {
                let object_clone = object.clone();
                let _guard = CALLBACK_BEFORE_RANGE_COLLECTION.set(move || {
                    assert_eq!(object_clone.handle().inner.lock().dirty_pages.total(), 0);
                    // This page will be found in the page collection.
                    stream
                        .write_at(zx::StreamWriteOptions::empty(), page_size * 2, &[2u8])
                        .expect("Second dirty page");
                    assert_eq!(object_clone.handle().inner.lock().dirty_pages.total(), 1);
                });

                let object_clone = object.clone();
                let _guard2 = CALLBACK_AFTER_RANGE_COLLECTION.set(move || {
                    assert_eq!(object_clone.handle().inner.lock().dirty_pages.total(), 1);
                    // This page will be missed.
                    stream2
                        .write_at(zx::StreamWriteOptions::empty(), page_size * 3, &[3u8])
                        .expect("Second dirty page");
                    assert_eq!(object_clone.handle().inner.lock().dirty_pages.total(), 2);
                });

                proxy.sync().await.unwrap().expect("Syncing");
            }
            // The missed page will remain and needs to be flushed.
            assert_eq!(object.handle().inner.lock().dirty_pages.total(), 1);

            proxy.sync().await.unwrap().expect("Syncing");
            assert_eq!(object.handle().inner.lock().dirty_pages.total(), 0);
        }

        fixture.close().await;
    }

    #[fuchsia::test(threads = 3)]
    async fn test_race_mark_dirty_unreserved_before_collection() {
        let page_size = page_size();
        let fixture = TestFixture::new_unencrypted().await;
        {
            let (proxy, object, stream) = open_file_proxy_object_and_stream(&fixture).await;

            // Pre-allocate 4 pages to make them unreserved.
            proxy
                .allocate(0, page_size * 4, fio::AllocateMode::empty())
                .await
                .unwrap()
                .expect("Allocate failed");

            // Now write to the first two pages to make them dirty and unreserved.
            stream.write_at(zx::StreamWriteOptions::empty(), 0, &[2u8]).unwrap();
            stream.write_at(zx::StreamWriteOptions::empty(), page_size.get(), &[2u8]).unwrap();

            assert_eq!(object.handle().inner.lock().dirty_pages.unreserved, 2);

            let _guard = CALLBACK_BEFORE_RANGE_COLLECTION.set(move || {
                // Write to the next two pages during the race. They should also be unreserved.
                stream.write_at(zx::StreamWriteOptions::empty(), page_size * 2, &[2u8]).unwrap();
                stream.write_at(zx::StreamWriteOptions::empty(), page_size * 3, &[2u8]).unwrap();
            });

            proxy.sync().await.unwrap().expect("Syncing");
            assert_eq!(object.handle().inner.lock().dirty_pages.total(), 0);
        }
        fixture.close().await;
    }

    #[fuchsia::test(threads = 3)]
    async fn test_race_mark_dirty_unreserved_before_after_collection() {
        let page_size = page_size();
        let fixture = TestFixture::new_unencrypted().await;
        {
            let (proxy, object, stream) = open_file_proxy_object_and_stream(&fixture).await;
            let stream2 =
                stream.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("Duplicating stream");

            // Pre-allocate 4 pages to make them unreserved.
            proxy
                .allocate(0, page_size * 4, fio::AllocateMode::empty())
                .await
                .unwrap()
                .expect("Allocate failed");

            // Now write to the first two pages to make them dirty and unreserved.
            stream.write_at(zx::StreamWriteOptions::empty(), 0, &[2u8]).unwrap();
            stream.write_at(zx::StreamWriteOptions::empty(), page_size.get(), &[2u8]).unwrap();

            assert_eq!(object.handle().inner.lock().dirty_pages.unreserved, 2);

            {
                let _guard = CALLBACK_BEFORE_RANGE_COLLECTION.set(move || {
                    // This page will be found in the page collection.
                    stream
                        .write_at(zx::StreamWriteOptions::empty(), page_size * 2, &[2u8])
                        .unwrap();
                });

                let _guard2 = CALLBACK_AFTER_RANGE_COLLECTION.set(move || {
                    // This page will be missed.
                    stream2
                        .write_at(zx::StreamWriteOptions::empty(), page_size * 3, &[2u8])
                        .unwrap();
                });

                proxy.sync().await.unwrap().expect("Syncing");
            }
            // The missed page will remain and needs to be flushed.
            assert_eq!(object.handle().inner.lock().dirty_pages.total(), 1);

            proxy.sync().await.unwrap().expect("Syncing");
            assert_eq!(object.handle().inner.lock().dirty_pages.total(), 0);
        }
        fixture.close().await;
    }

    #[fuchsia::test(threads = 3)]
    async fn test_shift_overwrite_to_cow() {
        let page_size = page_size();
        let fixture = TestFixture::new_unencrypted().await;
        {
            let (proxy, object, stream) = open_file_proxy_object_and_stream(&fixture).await;

            // Pre-allocate 2 pages to make them unreserved.
            proxy
                .allocate(0, page_size * 2, fio::AllocateMode::empty())
                .await
                .unwrap()
                .expect("Allocate failed");

            // Now write to make them dirty (unreserved).
            stream.write_at(zx::StreamWriteOptions::empty(), 0, &[1u8]).unwrap();
            stream.write_at(zx::StreamWriteOptions::empty(), page_size.get(), &[1u8]).unwrap();

            // Shrink the VMO and schedule a pending shrink directly without calling
            // `PagedObjectHandle::truncate()` (which reconciles dirty pages synchronously),
            // preserving the stale unreserved count for the flush-time overwrite-to-CoW race
            // exercised below.
            object.vmo().set_stream_size(0).unwrap();
            object.handle().uncached_handle().truncate_overwrite_ranges(0).unwrap();
            object.handle().inner.lock().pending_shrink = PendingShrink::ShrinkTo(0);

            assert_eq!(object.handle().inner.lock().dirty_pages.unreserved, 2);
            assert_eq!(object.handle().inner.lock().dirty_pages.reserved, 0);

            {
                let object_clone = object.clone();
                let _guard = CALLBACK_BEFORE_RANGE_COLLECTION.set(move || {
                    assert_eq!(object_clone.handle().inner.lock().dirty_pages.total(), 0);
                    // Write the 2 pages back COW.
                    stream.write_at(zx::StreamWriteOptions::empty(), 0, &[2u8]).unwrap();
                    stream
                        .write_at(zx::StreamWriteOptions::empty(), page_size.get(), &[2u8])
                        .unwrap();
                    assert_eq!(object_clone.handle().inner.lock().dirty_pages.reserved, 2);
                });

                proxy.sync().await.unwrap().expect("Syncing");
            }
            // The flush clears the reserved pages, but can't know if the unreserved pages can be
            // cleaned up since they could have just as well been dirtied while the range was being
            // collected, so they get put back.
            assert_eq!(object.handle().inner.lock().dirty_pages.unreserved, 2);
            assert_eq!(object.handle().inner.lock().dirty_pages.reserved, 0);

            // Another flush with no race will clean it up, even though no pages get flushed.
            proxy.sync().await.unwrap().expect("Syncing");
            assert_eq!(object.handle().inner.lock().dirty_pages.total(), 0);
        }
        fixture.close().await;
    }

    // If the file had several dirty pages and then was truncated to before those dirty pages
    // then we'll still have space reserved that is no longer needed and should be released as
    // part of this flush.
    //
    // If `reservation` and `dirty_pages` were pulled out of `inner` after calling
    // `query_dirty_ranges` then we wouldn't be able to tell the difference between pages there
    // dirtied between those 2 operations and dirty pages that were made irrelevant by the
    // truncate.
    #[fuchsia::test(threads = 3)]
    async fn test_truncate_shorter_race() {
        let page_size = page_size();
        let fixture = TestFixture::new_unencrypted().await;
        {
            let (proxy, object, stream) = open_file_proxy_object_and_stream(&fixture).await;

            // Write 3 pages to make them dirty.
            stream.write_at(zx::StreamWriteOptions::empty(), 0, &[1u8]).unwrap();
            stream.write_at(zx::StreamWriteOptions::empty(), page_size.get(), &[2u8]).unwrap();
            stream.write_at(zx::StreamWriteOptions::empty(), page_size * 2, &[3u8]).unwrap();

            // Shrink the VMO directly without calling `truncate` so the 2 discarded pages remain
            // tracked in `inner.dirty_pages` until `flush` reconciles them.
            object.vmo().set_stream_size(page_size.get()).expect("set_stream_size failed");

            assert_eq!(object.handle().inner.lock().dirty_pages.total(), 3);

            {
                let object_clone = object.clone();
                let _guard = CALLBACK_BEFORE_RANGE_COLLECTION.set(move || {
                    assert_eq!(object_clone.handle().inner.lock().dirty_pages.total(), 0);
                    // Write 4 pages in the race. This makes the number of pages that get flushed
                    // equal what gets flushed, but with leftover pages still dirty.
                    stream
                        .write_at(zx::StreamWriteOptions::empty(), page_size.get(), &[2u8])
                        .unwrap();
                    stream
                        .write_at(zx::StreamWriteOptions::empty(), page_size * 2, &[3u8])
                        .unwrap();
                    stream
                        .write_at(zx::StreamWriteOptions::empty(), page_size * 3, &[4u8])
                        .unwrap();
                    assert_eq!(object_clone.handle().inner.lock().dirty_pages.total(), 3);
                });

                proxy.sync().await.unwrap().expect("Syncing");
            }

            // The 2 lost pages should be left over.
            assert_eq!(object.handle().inner.lock().dirty_pages.total(), 2);

            // Another sync should clean them up.
            proxy.sync().await.unwrap().expect("Syncing");
            assert_eq!(object.handle().inner.lock().dirty_pages.total(), 0);
        }
        fixture.close().await;
    }

    #[fuchsia::test(threads = 3)]
    async fn test_write_past_end_not_flushed() {
        let page_size = page_size();
        let fixture = TestFixture::new_unencrypted().await;
        {
            let (proxy, object, stream) = open_file_proxy_object_and_stream(&fixture).await;

            // Write 3 pages to make them dirty.
            stream.write_at(zx::StreamWriteOptions::empty(), 0, &[1u8]).unwrap();
            stream.write_at(zx::StreamWriteOptions::empty(), page_size.get(), &[1u8]).unwrap();
            stream.write_at(zx::StreamWriteOptions::empty(), page_size * 2, &[1u8]).unwrap();

            proxy.sync().await.unwrap().expect("Syncing");
            assert_eq!(object.handle().inner.lock().dirty_pages.total(), 0);

            // Get a public writeable copy of the vmo.
            let vmo = proxy
                .get_backing_memory(fio::VmoFlags::READ | fio::VmoFlags::WRITE)
                .await
                .unwrap()
                .expect("Get backing memory");

            // Truncate to 2 pages. Page 2 is now past end.
            proxy.resize(page_size * 2).await.unwrap().expect("Truncating");

            // Now dirty all three from the vmo.
            vmo.write(&[2u8], 0).expect("Writing vmo page 0");
            vmo.write(&[2u8], page_size.get()).expect("Writing vmo page 1");
            vmo.write(&[2u8], page_size * 2).expect("Writing vmo page 2");

            {
                let object_clone = object.clone();
                let _guard = CALLBACK_BEFORE_RANGE_COLLECTION.set(move || {
                    // All the dirty pages were taken.
                    assert_eq!(object_clone.handle().inner.lock().dirty_pages.total(), 0);
                });

                // Sync. This should flush pages 0 and 1, but NOT page 2.
                proxy.sync().await.unwrap().expect("Syncing");
            }

            // Page 2 should be left over. It must have been put back.
            assert_eq!(object.handle().inner.lock().dirty_pages.total(), 1);

            // Now we need a "last chance" flush to clean it up.
            object.handle().flush(FlushType::LastChance).await.unwrap();
            assert_eq!(object.handle().inner.lock().dirty_pages.total(), 0);
        }
        fixture.close().await;
    }

    #[fuchsia::test(threads = 3)]
    async fn test_partial_flush_failure() {
        let fail = Arc::new(AtomicU64::new(u64::MAX));
        let fail_clone = fail.clone();
        let (mut hooks, fs_hooks) = fxfs::hooks::Hooks::new();
        hooks.set_pre_commit(move |_| {
            if fail_clone.fetch_sub(1, Ordering::Relaxed) == 0 {
                Err(FxfsError::Unavailable.into())
            } else {
                Ok(())
            }
        });
        let page_size = page_size();
        let fixture = TestFixture::open(
            DeviceHolder::new(FakeDevice::new(16384, 512)),
            TestFixtureOptions { encrypted: false, hooks: Some(fs_hooks), ..Default::default() },
        )
        .await;
        {
            let (proxy, object, stream) = open_file_proxy_object_and_stream(&fixture).await;

            // Start with 4 pages. 2 reserved, 2 unreserved. Dirty all of them.
            proxy.resize(page_size * 4).await.unwrap().expect("Truncating");
            proxy
                .allocate(page_size * 2, page_size * 4, fio::AllocateMode::empty())
                .await
                .unwrap()
                .expect("Allocate failed");
            for i in 0..4 {
                stream
                    .write_at(zx::StreamWriteOptions::empty(), i * page_size, &[1u8])
                    .expect("Dirtying pages");
            }

            // Reserved and unreserved are flushed as 2 batches. Make the second batch fail.
            assert_eq!(object.handle().inner.lock().dirty_pages.unreserved, 2);
            assert_eq!(object.handle().inner.lock().dirty_pages.reserved, 2);
            {
                // One of the batches will succeed, the other will fail.
                let _guard = CALLBACK_BEFORE_RANGE_COLLECTION.set(move || {
                    fail.store(1, Ordering::Relaxed);
                });
                proxy.sync().await.unwrap().expect_err("Partial flush success");
            }
            // Last two pages get cleaned up with another flush.
            assert_eq!(object.handle().inner.lock().dirty_pages.total(), 2);
            proxy.sync().await.unwrap().expect("Syncing");
            assert_eq!(object.handle().inner.lock().dirty_pages.total(), 0);
        }

        fixture.close().await;
    }

    // Same as above, but does a last chance flush that gives up with possible data loss.
    #[fuchsia::test(threads = 3)]
    async fn test_partial_flush_failure_last_chance() {
        let fail = Arc::new(AtomicU64::new(u64::MAX));
        let fail_clone = fail.clone();
        let (mut hooks, fs_hooks) = fxfs::hooks::Hooks::new();
        hooks.set_pre_commit(move |_| {
            if fail_clone.fetch_sub(1, Ordering::Relaxed) == 0 {
                Err(FxfsError::Unavailable.into())
            } else {
                Ok(())
            }
        });
        let page_size = page_size();
        let fixture = TestFixture::open(
            DeviceHolder::new(FakeDevice::new(16384, 512)),
            TestFixtureOptions { encrypted: false, hooks: Some(fs_hooks), ..Default::default() },
        )
        .await;
        {
            let (proxy, object, stream) = open_file_proxy_object_and_stream(&fixture).await;

            // Start with 4 pages. 2 reserved, 2 unreserved. Dirty all of them.
            proxy.resize(page_size * 4).await.unwrap().expect("Truncating");
            proxy
                .allocate(page_size * 2, page_size * 4, fio::AllocateMode::empty())
                .await
                .unwrap()
                .expect("Allocate failed");
            for i in 0..4 {
                stream
                    .write_at(zx::StreamWriteOptions::empty(), i * page_size, &[1u8])
                    .expect("Dirtying pages");
            }

            // Reserved and unreserved are flushed as 2 batches. Make the second batch fail.
            assert_eq!(object.handle().inner.lock().dirty_pages.unreserved, 2);
            assert_eq!(object.handle().inner.lock().dirty_pages.reserved, 2);
            {
                // One of the batches will succeed, the other will fail.
                let _guard = CALLBACK_BEFORE_RANGE_COLLECTION.set(move || {
                    fail.store(1, Ordering::Relaxed);
                });
                object
                    .handle()
                    .flush(FlushType::LastChance)
                    .await
                    .expect_err("Partial flush success");
            }
            assert_eq!(object.handle().inner.lock().dirty_pages.total(), 0);
        }

        fixture.close().await;
    }

    #[fuchsia::test(threads = 3)]
    async fn test_race_mark_dirty_with_truncation() {
        let fixture = TestFixture::new_unencrypted().await;
        {
            let (proxy, object, stream) = open_file_proxy_object_and_stream(&fixture).await;

            // First write the file and sync it.
            stream.write_at(zx::StreamWriteOptions::empty(), 0, &[1u8]).unwrap();
            proxy.sync().await.unwrap().expect("Syncing");

            // Now truncate the file back to zero, and dirty the page while it syncs it.
            proxy.resize(0).await.unwrap().expect("Truncating");
            {
                let stream2 =
                    stream.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("Duplicating stream");
                let _guard = CALLBACK_BEFORE_RANGE_COLLECTION.set(move || {
                    stream2.write_at(zx::StreamWriteOptions::empty(), 0, &[2u8]).unwrap();
                });
                proxy.sync().await.unwrap().expect("Syncing");
            }

            // One sync without races to restore reliable state.
            proxy.sync().await.unwrap().expect("Syncing");
            assert_eq!(object.handle().inner.lock().dirty_pages.total(), 0);

            // Do it again, but put the race in after the ranges are collected.
            stream.write_at(zx::StreamWriteOptions::empty(), 0, &[3u8]).unwrap();
            proxy.sync().await.unwrap().expect("Syncing");
            proxy.resize(0).await.unwrap().expect("Truncating");
            {
                let _guard = CALLBACK_AFTER_RANGE_COLLECTION.set(move || {
                    stream.write_at(zx::StreamWriteOptions::empty(), 0, &[4u8]).unwrap();
                });
                proxy.sync().await.unwrap().expect("Syncing");
            }

            // One sync without races to restore reliable state.
            proxy.sync().await.unwrap().expect("Syncing");
            assert_eq!(object.handle().inner.lock().dirty_pages.total(), 0);
        }

        fixture.close().await;
    }

    #[fuchsia::test(threads = 3)]
    async fn test_race_mark_dirty_with_background_flush_cow() {
        race_mark_dirty_with_background_flush(false).await;
    }

    #[fuchsia::test(threads = 3)]
    async fn test_race_mark_dirty_with_background_flush_overwrite() {
        race_mark_dirty_with_background_flush(true).await;
    }

    async fn race_mark_dirty_with_background_flush(allocate_range: bool) {
        let page_size = page_size();
        let fixture = TestFixture::open(
            DeviceHolder::new(FakeDevice::new(65536, 512)),
            TestFixtureOptions::default(),
        )
        .await;
        {
            let (proxy, object, stream) = open_file_proxy_object_and_stream(&fixture).await;
            let background_pages_threshold = BACKGROUND_FLUSH_THRESHOLD / page_size;

            if allocate_range {
                proxy
                    .allocate(
                        0,
                        BACKGROUND_FLUSH_THRESHOLD + page_size * 2,
                        fio::AllocateMode::empty(),
                    )
                    .await
                    .unwrap()
                    .expect("Allocate");
                proxy.sync().await.unwrap().expect("Sync after allocate");
            }

            for i in 0..background_pages_threshold {
                stream
                    .write_at(zx::StreamWriteOptions::empty(), i * page_size, &[1u8])
                    .expect("Dirty page");
            }

            // No background flush yet.
            assert_eq!(
                object.handle().inner.lock().dirty_pages.total(),
                background_pages_threshold
            );

            let flush_counter = Arc::new(AtomicU64::new(0));
            let flush_counter_clone = flush_counter.clone();
            let stream_dup = stream.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
            let _guard = CALLBACK_BEFORE_RANGE_COLLECTION.set(move || {
                // Dirty one more page.
                if flush_counter_clone.fetch_add(1, Ordering::Relaxed) == 0 {
                    stream_dup
                        .write_at(
                            zx::StreamWriteOptions::empty(),
                            BACKGROUND_FLUSH_THRESHOLD + page_size,
                            &[1u8],
                        )
                        .expect("Dirty one page race");
                }
            });
            // This should trigger the background flush.
            stream
                .write_at(zx::StreamWriteOptions::empty(), BACKGROUND_FLUSH_THRESHOLD, &[1u8])
                .expect("Dirty page");

            let mut timeout = Duration::from_secs(10);
            while flush_counter.load(Ordering::Relaxed) == 0 {
                let increment = Duration::from_millis(5);
                fasync::Timer::new(increment).await;
                assert!(timeout > increment, "Timed out awaiting background flush");
                timeout -= increment;
            }
            // After the flush has started, take a truncate lock on the file, to see that the flush
            // has finished.
            let _ = fixture
                .fs()
                .truncate_guard(
                    fixture.volume().volume().store().store_object_id(),
                    object.object_id(),
                )
                .await;

            // The two pages should be left dirty.
            assert_eq!(object.handle().inner.lock().dirty_pages.total(), 2);

            // See that they can be cleaned up normally.
            proxy.sync().await.unwrap().expect("Syncing");
            assert_eq!(object.handle().inner.lock().dirty_pages.total(), 0);
        }

        fixture.close().await;
    }

    #[fuchsia::test(threads = 3)]
    async fn test_background_flush_with_allocated_shift_to_cow() {
        let page_size = page_size();
        let fixture = TestFixture::new_unencrypted().await;
        {
            let (proxy, object, stream) = open_file_proxy_object_and_stream(&fixture).await;
            let batch_pages = FLUSH_BATCH_SIZE / page_size;

            // Allocate 2 pages, dirty them, then truncate away the second one.
            proxy
                .allocate(0, page_size * 2, fio::AllocateMode::empty())
                .await
                .unwrap()
                .expect("Allocate");
            proxy.sync().await.unwrap().expect("Sync after allocate");
            for i in 0..2 {
                stream
                    .write_at(zx::StreamWriteOptions::empty(), i * page_size, &[1u8])
                    .expect("Dirty page");
            }
            // Shrink the VMO and schedule a pending shrink directly without calling
            // `PagedObjectHandle::truncate()` (which reconciles dirty pages synchronously),
            // preserving the stale unreserved count for the background-flush shift/reconciliation
            // path exercised below.
            object.vmo().set_stream_size(page_size.get()).unwrap();
            object.handle().uncached_handle().truncate_overwrite_ranges(page_size.get()).unwrap();
            object.handle().inner.lock().pending_shrink = PendingShrink::ShrinkTo(page_size.get());
            assert_eq!(object.handle().inner.lock().dirty_pages.unreserved, 2);

            // Write one full batch of COW starting from the second page.
            for i in 1..(batch_pages + 1) {
                stream
                    .write_at(zx::StreamWriteOptions::empty(), i * page_size, &[1u8])
                    .expect("Dirty page");
            }

            // Trigger a background flush.
            object.handle().flush(FlushType::Background).await.expect("Flushing");
            // The one allocated page should have been ignored. Not an entire batch.
            assert_eq!(object.handle().inner.lock().dirty_pages.unreserved, 1);

            // Dirty one more page to make the file need a flush then do a full flush. Everything
            // should be cleared.
            stream
                .write_at(zx::StreamWriteOptions::empty(), (batch_pages + 1) * page_size, &[1u8])
                .expect("Dirty page");
            proxy.sync().await.unwrap().expect("Syncing");
            assert_eq!(object.handle().inner.lock().dirty_pages.total(), 0);
        }
        fixture.close().await;
    }

    #[fuchsia::test(threads = 3)]
    async fn test_background_flush_with_cow_shift_to_allocated() {
        let page_size = page_size();
        let fixture = TestFixture::new_unencrypted().await;
        {
            let (proxy, object, stream) = open_file_proxy_object_and_stream(&fixture).await;
            let batch_pages = FLUSH_BATCH_SIZE / page_size;

            // Allocate 1 page.
            proxy
                .allocate(0, page_size.get(), fio::AllocateMode::empty())
                .await
                .unwrap()
                .expect("Allocate");

            {
                // Allocate a batch where it gets dirtied as COW between the sync that allocate does
                // and the actual allocation. Dirty one page as cow afterwards as well.
                let stream2 = stream.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
                let _guard = CALLBACK_AFTER_RANGE_COLLECTION.set(move || {
                    for i in 0..(batch_pages + 2) {
                        stream2
                            .write_at(zx::StreamWriteOptions::empty(), i * page_size, &[1u8])
                            .expect("Dirty page");
                    }
                });

                proxy
                    .allocate(page_size.get(), batch_pages * page_size, fio::AllocateMode::empty())
                    .await
                    .unwrap()
                    .expect("Allocate");
            }
            // Trigger a background flush with a race to force taking dirty pages again.
            {
                let stream2 = stream.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
                let _guard = CALLBACK_BEFORE_RANGE_COLLECTION.set(move || {
                    stream2
                        .write_at(
                            zx::StreamWriteOptions::empty(),
                            (batch_pages + 2) * page_size,
                            &[1u8],
                        )
                        .expect("Dirty page");
                });

                object.handle().flush(FlushType::Background).await.expect("Flushing");
            }

            // Dirty one more page to make the file need a flush then do a full flush. Everything
            // should be cleared.
            stream
                .write_at(zx::StreamWriteOptions::empty(), (batch_pages + 3) * page_size, &[1u8])
                .expect("Dirty page");
            proxy.sync().await.unwrap().expect("Syncing");
            assert_eq!(object.handle().inner.lock().dirty_pages.total(), 0);
        }
        fixture.close().await;
    }

    // This triggers putting back more unreserved pages than were ever marked dirty. This would have
    // cause an underflow if the clean pages calculation is not handled properly.
    #[fuchsia::test(threads = 3)]
    async fn test_background_flush_with_cow_shift_to_allocated_underflow() {
        let page_size = page_size();
        let fixture = TestFixture::new_unencrypted().await;
        {
            let (proxy, object, stream) = open_file_proxy_object_and_stream(&fixture).await;
            let batch_pages = FLUSH_BATCH_SIZE / page_size;

            {
                // Allocate a batch where it gets dirtied as COW between the sync that allocate does
                // and the actual allocation. Dirty one page as cow afterwards as well.
                let stream2 = stream.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
                let _guard = CALLBACK_AFTER_RANGE_COLLECTION.set(move || {
                    for i in 0..(batch_pages + 2) {
                        stream2
                            .write_at(zx::StreamWriteOptions::empty(), i * page_size, &[1u8])
                            .expect("Dirty page");
                    }
                });

                proxy
                    .allocate(0, (batch_pages + 2) * page_size, fio::AllocateMode::empty())
                    .await
                    .unwrap()
                    .expect("Allocate");
            }
            // Trigger a background flush with a race to force taking dirty pages again.
            {
                let stream2 = stream.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
                let _guard = CALLBACK_BEFORE_RANGE_COLLECTION.set(move || {
                    stream2
                        .write_at(
                            zx::StreamWriteOptions::empty(),
                            (batch_pages + 2) * page_size,
                            &[1u8],
                        )
                        .expect("Dirty page");
                });

                object.handle().flush(FlushType::Background).await.expect("Flushing");
            }

            // Dirty one more page to make the file need a flush then do a full flush. Everything
            // should be cleared.
            stream
                .write_at(zx::StreamWriteOptions::empty(), (batch_pages + 3) * page_size, &[1u8])
                .expect("Dirty page");
            proxy.sync().await.unwrap().expect("Syncing");
            assert_eq!(object.handle().inner.lock().dirty_pages.total(), 0);
        }
        fixture.close().await;
    }

    // Ensure that when background flush returns early it puts back the correct number of dirty
    // pages.
    #[fuchsia::test(threads = 3)]
    async fn test_background_flush_underflow_race() {
        let fixture = TestFixture::new_unencrypted().await;
        {
            let (proxy, object, stream) = open_file_proxy_object_and_stream(&fixture).await;

            // Mark 1 page dirty via normal write. This will get needs_flush() returning true.
            stream.write_at(zx::StreamWriteOptions::empty(), 0, &[1u8]).expect("Dirty page");

            {
                let _guard = CALLBACK_BEFORE_RANGE_COLLECTION.set(move || {
                    // This should get an extra page in the range collection. So now
                    // dirty_pages_not_to_flush will be 2 while marked_dirty_pages is 1.
                    stream
                        .write_at(zx::StreamWriteOptions::empty(), page_size().get(), &[1u8])
                        .expect("Dirty page in a race");
                });

                object.handle().flush(FlushType::Background).await.expect("Flush failed");
            }
            proxy.sync().await.unwrap().expect("Syncing");
            assert_eq!(object.handle().inner.lock().dirty_pages.total(), 0);
        }
        fixture.close().await;
    }

    #[fuchsia::test]
    async fn test_file_shrink_with_dirty_pages() {
        let fixture = TestFixture::new_unencrypted().await;
        {
            let root = fixture.root();
            let file = open_file_checked(
                &root,
                FILE_NAME,
                fio::Flags::FLAG_MAYBE_CREATE
                    | fio::PERM_READABLE
                    | fio::PERM_WRITABLE
                    | fio::Flags::PROTOCOL_FILE,
                &Default::default(),
            )
            .await;
            let file_obj = {
                let id = file
                    .get_attributes(fio::NodeAttributesQuery::ID)
                    .await
                    .unwrap()
                    .expect("Get attr")
                    .1
                    .id
                    .expect("Missing id");
                fixture
                    .volume()
                    .volume()
                    .cache()
                    .get(id)
                    .expect("Node should be live")
                    .into_any()
                    .downcast::<FxFile>()
                    .unwrap()
            };

            let page_size = page_size();
            assert_eq!(file_obj.handle().inner.lock().dirty_pages.total(), 0);
            file.resize(page_size * 2).await.unwrap().expect("Grow file");
            file.sync().await.unwrap().map_err(zx::Status::err_from_raw).unwrap();
            file.write_at(&[1, 2, 3, 4], page_size.get()).await.unwrap().expect("Writing");
            assert_eq!(file_obj.handle().inner.lock().dirty_pages.total(), 1);
            file.resize(page_size.get()).await.unwrap().expect("Shrink file");
            file.sync().await.unwrap().map_err(zx::Status::err_from_raw).unwrap();
            assert_eq!(file_obj.handle().inner.lock().dirty_pages.total(), 0);
            file.write_at(&[1, 2, 3, 4], page_size.get()).await.unwrap().expect("Writing");
            assert_eq!(file_obj.handle().inner.lock().dirty_pages.total(), 1);
        }

        fixture.close().await;
    }

    #[fuchsia::test]
    async fn test_file_shrink_with_allocated_dirty_pages() {
        let fixture = TestFixture::new_unencrypted().await;
        {
            let root = fixture.root();
            let file = open_file_checked(
                &root,
                FILE_NAME,
                fio::Flags::FLAG_MAYBE_CREATE
                    | fio::PERM_READABLE
                    | fio::PERM_WRITABLE
                    | fio::Flags::PROTOCOL_FILE,
                &Default::default(),
            )
            .await;
            let file_obj = {
                let id = file
                    .get_attributes(fio::NodeAttributesQuery::ID)
                    .await
                    .unwrap()
                    .expect("Get attr")
                    .1
                    .id
                    .expect("Missing id");
                fixture
                    .volume()
                    .volume()
                    .cache()
                    .get(id)
                    .expect("Node should be live")
                    .into_any()
                    .downcast::<FxFile>()
                    .unwrap()
            };

            assert_eq!(file_obj.handle().inner.lock().dirty_pages.total(), 0);
            let page_size = page_size();
            file.allocate(0, page_size * 2, fio::AllocateMode::empty())
                .await
                .unwrap()
                .expect("Allocate file");
            file.sync().await.unwrap().map_err(zx::Status::err_from_raw).unwrap();
            file.write_at(&[1, 2, 3, 4], page_size.get()).await.unwrap().expect("Writing");
            assert_eq!(file_obj.handle().inner.lock().dirty_pages.total(), 1);
            file.resize(page_size.get()).await.unwrap().expect("Shrink file");
            file.sync().await.unwrap().map_err(zx::Status::err_from_raw).unwrap();
            assert_eq!(file_obj.handle().inner.lock().dirty_pages.total(), 0);
            file.write_at(&[1, 2, 3, 4], page_size.get()).await.unwrap().expect("Writing");
            assert_eq!(file_obj.handle().inner.lock().dirty_pages.total(), 1);
        }

        fixture.close().await;
    }

    #[fuchsia::test]
    async fn test_file_allocate() {
        let fixture = TestFixture::new_unencrypted().await;
        let root = fixture.root();
        let file = open_file_checked(
            &root,
            FILE_NAME,
            fio::Flags::FLAG_MAYBE_CREATE
                | fio::PERM_READABLE
                | fio::PERM_WRITABLE
                | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;

        file::write(&file, &vec![1, 2, 3, 4]).await.unwrap();
        file.sync().await.unwrap().map_err(zx::Status::err_from_raw).unwrap();
        file.allocate(0, page_size().get(), fio::AllocateMode::empty())
            .await
            .unwrap()
            .map_err(zx::Status::err_from_raw)
            .unwrap();
        let data = file.read_at(4, 0).await.unwrap().map_err(zx::Status::err_from_raw).unwrap();
        assert_eq!(data, vec![1, 2, 3, 4]);

        fixture.close().await;
    }

    #[fuchsia::test]
    async fn test_file_allocate_empty() {
        let fixture = TestFixture::new_unencrypted().await;
        let root = fixture.root();
        let file = open_file_checked(
            &root,
            FILE_NAME,
            fio::Flags::FLAG_MAYBE_CREATE
                | fio::PERM_READABLE
                | fio::PERM_WRITABLE
                | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;

        assert_eq!(
            file.get_attributes(fio::NodeAttributesQuery::CONTENT_SIZE)
                .await
                .unwrap()
                .unwrap()
                .1
                .content_size
                .unwrap(),
            0,
        );

        let page_size = page_size();
        file.allocate(0, page_size.get(), fio::AllocateMode::empty())
            .await
            .unwrap()
            .map_err(zx::Status::err_from_raw)
            .unwrap();
        let data = file
            .read_at(page_size.get(), 0)
            .await
            .unwrap()
            .map_err(zx::Status::err_from_raw)
            .unwrap();
        assert_eq!(data, vec![0; page_size.get() as usize]);

        assert_eq!(
            file.get_attributes(fio::NodeAttributesQuery::CONTENT_SIZE)
                .await
                .unwrap()
                .unwrap()
                .1
                .content_size
                .unwrap(),
            page_size,
        );

        fixture.close().await;
    }

    #[fuchsia::test]
    async fn test_file_allocate_write() {
        let fixture = TestFixture::new_unencrypted().await;
        let root = fixture.root();
        let file = open_file_checked(
            &root,
            FILE_NAME,
            fio::Flags::FLAG_MAYBE_CREATE
                | fio::PERM_READABLE
                | fio::PERM_WRITABLE
                | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;

        file.allocate(0, page_size().get(), fio::AllocateMode::empty())
            .await
            .unwrap()
            .map_err(zx::Status::err_from_raw)
            .unwrap();
        file::write(&file, &vec![1, 2, 3, 4]).await.unwrap();
        file.sync().await.unwrap().map_err(zx::Status::err_from_raw).unwrap();
        let data = file.read_at(4, 0).await.unwrap().map_err(zx::Status::err_from_raw).unwrap();
        assert_eq!(data, vec![1, 2, 3, 4]);

        fixture.close().await;
    }

    #[fuchsia::test]
    async fn test_file_allocate_write_mixed() {
        let fixture = TestFixture::new_unencrypted().await;
        let root = fixture.root();
        let file = open_file_checked(
            &root,
            FILE_NAME,
            fio::Flags::FLAG_MAYBE_CREATE
                | fio::PERM_READABLE
                | fio::PERM_WRITABLE
                | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;

        let page_size = page_size();
        file.allocate(page_size.get(), page_size.get(), fio::AllocateMode::empty())
            .await
            .unwrap()
            .map_err(zx::Status::err_from_raw)
            .unwrap();
        let write_data = (0..20).cycle().take((page_size * 2) as usize).collect::<Vec<_>>();
        assert_eq!(
            file.write_at(&write_data, 2048)
                .await
                .unwrap()
                .map_err(zx::Status::err_from_raw)
                .unwrap(),
            page_size * 2
        );
        file.sync().await.unwrap().map_err(zx::Status::err_from_raw).unwrap();
        let data = file
            .read_at(page_size * 2, 2048)
            .await
            .unwrap()
            .map_err(zx::Status::err_from_raw)
            .unwrap();
        assert_eq!(data, write_data);

        fixture.close().await;
    }

    #[fuchsia::test]
    async fn test_file_allocate_write_disk_full() {
        let fixture = TestFixture::new_unencrypted().await;
        let root = fixture.root();
        let file = open_file_checked(
            &root,
            FILE_NAME,
            fio::Flags::FLAG_MAYBE_CREATE
                | fio::PERM_READABLE
                | fio::PERM_WRITABLE
                | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;

        let page_size = page_size();
        file.allocate(0, page_size.get(), fio::AllocateMode::empty())
            .await
            .unwrap()
            .map_err(zx::Status::err_from_raw)
            .unwrap();
        let write_data = (0..20).cycle().take(page_size.get() as usize).collect::<Vec<_>>();
        // Fill up the disk with data.
        loop {
            match file.write(&write_data).await.unwrap().map_err(zx::Status::err_from_raw) {
                Ok(len) => assert_eq!(len, page_size),
                Err(status) => {
                    assert_eq!(status, zx::Status::NO_SPACE);
                    break;
                }
            }
            file.sync().await.unwrap().map_err(zx::Status::err_from_raw).unwrap();
        }

        // Wait for any in-flight background journal compaction to finish and prevent new
        // compactions from running asynchronously.
        fixture.fs().journal().pause_compactions().await;

        // Force a compaction while paused so that any uncompacted journal extents from the
        // fill loop are reclaimed immediately and journal bytes reset near 0.
        fixture.fs().journal().force_compact().await.unwrap();

        // Top off the disk fill to consume any space reclaimed by compaction.
        loop {
            match file.write(&write_data).await.unwrap().map_err(zx::Status::err_from_raw) {
                Ok(len) => assert_eq!(len, page_size),
                Err(status) => {
                    assert_eq!(status, zx::Status::NO_SPACE);
                    break;
                }
            }
            file.sync().await.unwrap().map_err(zx::Status::err_from_raw).unwrap();
        }

        // Writing outside the allocated range fails (because not overwrite mode and compactions
        // are paused, so no background compaction can free space).
        assert_eq!(
            file.write_at(&write_data, page_size.get())
                .await
                .unwrap()
                .map_err(zx::Status::err_from_raw),
            Err(zx::Status::NO_SPACE)
        );

        // Resume compactions so the journal can compact during the overwrite loop if needed.
        fixture.fs().journal().resume_compactions();

        for _ in 0..100 {
            // Writing inside the allocated range succeeds indefinitely (because overwrite mode).
            assert_eq!(
                file.write_at(&write_data, 0)
                    .await
                    .unwrap()
                    .map_err(zx::Status::err_from_raw)
                    .unwrap(),
                page_size
            );
            file.sync().await.unwrap().map_err(zx::Status::err_from_raw).unwrap();
        }

        // Note that it is possible now that writing outside the range may work again because
        // the overwrite transactions committed above as part of the fallocate range above will
        // consume journal space and this space may lead to a compaction that frees the prefix of
        // the journal, creating up to around 128kb of available space.

        fixture.close().await;
    }

    #[fuchsia::test]
    async fn test_file_allocate_write_disk_full_multi_file() {
        let page_size = page_size();
        let write_data = (0..20).cycle().take(page_size.get() as usize).collect::<Vec<_>>();

        let device = {
            let fixture = TestFixture::new_unencrypted().await;
            let root = fixture.root();

            {
                let file = open_file_checked(
                    &root,
                    FILE_NAME,
                    fio::Flags::FLAG_MAYBE_CREATE
                        | fio::PERM_READABLE
                        | fio::PERM_WRITABLE
                        | fio::Flags::PROTOCOL_FILE,
                    &Default::default(),
                )
                .await;
                file.allocate(0, page_size * 4, fio::AllocateMode::empty())
                    .await
                    .unwrap()
                    .map_err(zx::Status::err_from_raw)
                    .unwrap();
                file.close().await.unwrap().map_err(zx::Status::err_from_raw).unwrap();
            }

            fixture.close().await
        };

        let fixture = TestFixture::open(
            device,
            TestFixtureOptions { encrypted: false, format: false, ..Default::default() },
        )
        .await;
        let root = fixture.root();

        let filler_file = open_file_checked(
            &root,
            "filler",
            fio::Flags::FLAG_MAYBE_CREATE
                | fio::PERM_READABLE
                | fio::PERM_WRITABLE
                | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;
        loop {
            match filler_file.write(&write_data).await.unwrap().map_err(zx::Status::err_from_raw) {
                Ok(len) => assert_eq!(len, page_size),
                Err(status) => {
                    assert_eq!(status, zx::Status::NO_SPACE);
                    break;
                }
            }
        }

        let file = open_file_checked(
            &root,
            FILE_NAME,
            fio::PERM_READABLE | fio::PERM_WRITABLE | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;

        // Writing outside the allocated range fails.
        assert_eq!(
            file.write_at(&write_data, page_size * 4)
                .await
                .unwrap()
                .map_err(zx::Status::err_from_raw),
            Err(zx::Status::NO_SPACE)
        );

        for _ in 0..100 {
            // Writing inside the allocated range succeeds indefinitely.
            assert_eq!(
                file.write_at(&write_data, 0)
                    .await
                    .unwrap()
                    .map_err(zx::Status::err_from_raw)
                    .unwrap(),
                page_size
            );
            assert_eq!(
                file.write_at(&write_data, page_size.get())
                    .await
                    .unwrap()
                    .map_err(zx::Status::err_from_raw)
                    .unwrap(),
                page_size
            );
            assert_eq!(
                file.write_at(&write_data, page_size * 2)
                    .await
                    .unwrap()
                    .map_err(zx::Status::err_from_raw)
                    .unwrap(),
                page_size
            );
            assert_eq!(
                file.write_at(&write_data, page_size * 3)
                    .await
                    .unwrap()
                    .map_err(zx::Status::err_from_raw)
                    .unwrap(),
                page_size
            );
            file.sync().await.unwrap().map_err(zx::Status::err_from_raw).unwrap();
        }

        fixture.close().await;
    }

    #[fuchsia::test]
    async fn test_file_allocate_write_restart() {
        let fixture = TestFixture::new().await;
        let root = fixture.root();
        let file = open_file_checked(
            &root,
            FILE_NAME,
            fio::Flags::FLAG_MAYBE_CREATE
                | fio::PERM_READABLE
                | fio::PERM_WRITABLE
                | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;

        let page_size = page_size();
        file.allocate(0, page_size * 4, fio::AllocateMode::empty())
            .await
            .unwrap()
            .map_err(zx::Status::err_from_raw)
            .unwrap();
        let write_data = (0..20).cycle().take(page_size.get() as usize).collect::<Vec<_>>();
        let write_data_alternate =
            (0..15).cycle().take(page_size.get() as usize).collect::<Vec<_>>();
        assert_eq!(
            file.write_at(&write_data, page_size.get())
                .await
                .unwrap()
                .map_err(zx::Status::err_from_raw)
                .unwrap(),
            page_size
        );
        assert_eq!(
            file.write_at(&write_data, page_size * 2)
                .await
                .unwrap()
                .map_err(zx::Status::err_from_raw)
                .unwrap(),
            page_size
        );
        file.sync().await.unwrap().map_err(zx::Status::err_from_raw).unwrap();
        // Sync will make a transaction with whatever we have written. Make sure that there are
        // multiple transactions hitting the same blocks, to try and trip up the replay.
        assert_eq!(
            file.write_at(&write_data_alternate, 0)
                .await
                .unwrap()
                .map_err(zx::Status::err_from_raw)
                .unwrap(),
            page_size
        );
        assert_eq!(
            file.write_at(&write_data_alternate, page_size.get())
                .await
                .unwrap()
                .map_err(zx::Status::err_from_raw)
                .unwrap(),
            page_size
        );
        file.sync().await.unwrap().map_err(zx::Status::err_from_raw).unwrap();

        assert_eq!(
            file.read_at(page_size.get(), 0)
                .await
                .unwrap()
                .map_err(zx::Status::err_from_raw)
                .unwrap(),
            write_data_alternate,
        );
        assert_eq!(
            file.read_at(page_size.get(), page_size.get())
                .await
                .unwrap()
                .map_err(zx::Status::err_from_raw)
                .unwrap(),
            write_data_alternate,
        );
        assert_eq!(
            file.read_at(page_size.get(), page_size * 2)
                .await
                .unwrap()
                .map_err(zx::Status::err_from_raw)
                .unwrap(),
            write_data,
        );
        assert_eq!(
            file.read_at(page_size.get(), page_size * 3)
                .await
                .unwrap()
                .map_err(zx::Status::err_from_raw)
                .unwrap(),
            vec![0; page_size.get() as usize],
        );

        let device = fixture.close().await;

        let fixture = TestFixture::new_with_device(device).await;
        let root = fixture.root();
        let file = open_file_checked(
            &root,
            FILE_NAME,
            fio::PERM_READABLE | fio::PERM_WRITABLE | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;

        assert_eq!(
            file.read_at(page_size.get(), 0)
                .await
                .unwrap()
                .map_err(zx::Status::err_from_raw)
                .unwrap(),
            write_data_alternate,
        );
        assert_eq!(
            file.read_at(page_size.get(), page_size.get())
                .await
                .unwrap()
                .map_err(zx::Status::err_from_raw)
                .unwrap(),
            write_data_alternate,
        );
        assert_eq!(
            file.read_at(page_size.get(), page_size * 2)
                .await
                .unwrap()
                .map_err(zx::Status::err_from_raw)
                .unwrap(),
            write_data,
        );
        assert_eq!(
            file.read_at(page_size.get(), page_size * 3)
                .await
                .unwrap()
                .map_err(zx::Status::err_from_raw)
                .unwrap(),
            vec![0; page_size.get() as usize],
        );

        fixture.close().await;
    }

    #[fuchsia::test]
    async fn test_truncate_allocated_file() {
        let fixture = TestFixture::new().await;
        let root = fixture.root();
        let file = open_file_checked(
            &root,
            FILE_NAME,
            fio::Flags::FLAG_MAYBE_CREATE
                | fio::PERM_READABLE
                | fio::PERM_WRITABLE
                | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;
        let file_obj = {
            let id = file
                .get_attributes(fio::NodeAttributesQuery::ID)
                .await
                .unwrap()
                .expect("Get attr")
                .1
                .id
                .expect("Missing id");
            fixture
                .volume()
                .volume()
                .cache()
                .get(id)
                .expect("Node should be live")
                .into_any()
                .downcast::<FxFile>()
                .unwrap()
        };
        assert_eq!(file_obj.handle().inner.lock().dirty_pages.total(), 0);

        let page_size = page_size();
        file.allocate(0, page_size * 2, fio::AllocateMode::empty())
            .await
            .unwrap()
            .map_err(zx::Status::err_from_raw)
            .unwrap();
        let write_data = (0..20).cycle().take(page_size.get() as usize).collect::<Vec<_>>();
        assert_eq!(
            file.write_at(&write_data, page_size.get())
                .await
                .unwrap()
                .map_err(zx::Status::err_from_raw)
                .unwrap(),
            page_size
        );
        file.sync().await.unwrap().map_err(zx::Status::err_from_raw).unwrap();

        file.resize(page_size.get()).await.unwrap().map_err(zx::Status::err_from_raw).unwrap();
        file.sync().await.unwrap().map_err(zx::Status::err_from_raw).unwrap();
        assert_eq!(file_obj.handle().inner.lock().dirty_pages.total(), 0);

        assert_eq!(
            file.write_at(&write_data, page_size.get())
                .await
                .unwrap()
                .map_err(zx::Status::err_from_raw)
                .unwrap(),
            page_size
        );
        // Should be a COW dirty range now.
        assert_eq!(file_obj.handle().inner.lock().dirty_pages.reserved, 1);
        file.sync().await.unwrap().map_err(zx::Status::err_from_raw).unwrap();
        assert_eq!(
            file.read_at(page_size.get(), page_size.get())
                .await
                .unwrap()
                .map_err(zx::Status::err_from_raw)
                .unwrap(),
            write_data,
        );
        std::mem::drop(file_obj);

        fixture.close().await;
    }

    #[fuchsia::test]
    async fn test_allocate_unaligned() {
        let fixture = TestFixture::new().await;
        let root = fixture.root();
        let file = open_file_checked(
            &root,
            FILE_NAME,
            fio::Flags::FLAG_MAYBE_CREATE
                | fio::PERM_READABLE
                | fio::PERM_WRITABLE
                | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;

        file.allocate(20, 100, fio::AllocateMode::empty())
            .await
            .unwrap()
            .map_err(zx::Status::err_from_raw)
            .unwrap();

        let (_, attrs) = file
            .get_attributes(fio::NodeAttributesQuery::CONTENT_SIZE)
            .await
            .unwrap()
            .map_err(zx::Status::err_from_raw)
            .unwrap();
        assert_eq!(attrs.content_size, Some(120));

        let page_size = page_size();
        let write_data = (0..20).cycle().take(page_size.get() as usize).collect::<Vec<_>>();
        assert_eq!(
            file.write_at(&write_data, 0).await.unwrap().map_err(zx::Status::err_from_raw).unwrap(),
            page_size
        );
        file.sync().await.unwrap().map_err(zx::Status::err_from_raw).unwrap();

        let (_, attrs) = file
            .get_attributes(fio::NodeAttributesQuery::CONTENT_SIZE)
            .await
            .unwrap()
            .map_err(zx::Status::err_from_raw)
            .unwrap();
        assert_eq!(attrs.content_size, Some(page_size.get()));

        fixture.close().await;
    }

    #[fuchsia::test]
    async fn test_allocate_unaligned_prewritten_data() {
        // Test to confirm that 1. unaligned allocate works on existing extents, and 2. if the size
        // is updated, any data between the old and new size is properly zeroed.
        let fixture = TestFixture::new().await;
        let root = fixture.root();
        let file = open_file_checked(
            &root,
            FILE_NAME,
            fio::Flags::FLAG_MAYBE_CREATE
                | fio::PERM_READABLE
                | fio::PERM_WRITABLE
                | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;

        let write_data = (0..20).cycle().take(100).collect::<Vec<_>>();
        assert_eq!(
            file.write_at(&write_data, 0).await.unwrap().map_err(zx::Status::err_from_raw).unwrap(),
            100,
        );
        assert_eq!(
            file.write_at(&write_data, 100)
                .await
                .unwrap()
                .map_err(zx::Status::err_from_raw)
                .unwrap(),
            100,
        );
        file.sync().await.unwrap().map_err(zx::Status::err_from_raw).unwrap();
        file.resize(100).await.unwrap().map_err(zx::Status::err_from_raw).unwrap();
        file.sync().await.unwrap().map_err(zx::Status::err_from_raw).unwrap();
        let (_, attrs) = file
            .get_attributes(fio::NodeAttributesQuery::CONTENT_SIZE)
            .await
            .unwrap()
            .map_err(zx::Status::err_from_raw)
            .unwrap();
        assert_eq!(attrs.content_size, Some(100));

        file.allocate(0, 150, fio::AllocateMode::empty())
            .await
            .unwrap()
            .map_err(zx::Status::err_from_raw)
            .unwrap();
        let (_, attrs) = file
            .get_attributes(fio::NodeAttributesQuery::CONTENT_SIZE)
            .await
            .unwrap()
            .map_err(zx::Status::err_from_raw)
            .unwrap();
        assert_eq!(attrs.content_size, Some(150));

        assert_eq!(
            file.read_at(100, 0).await.unwrap().map_err(zx::Status::err_from_raw).unwrap(),
            write_data,
        );
        assert_eq!(
            file.read_at(50, 100).await.unwrap().map_err(zx::Status::err_from_raw).unwrap(),
            vec![0; 50],
        );

        fixture.close().await;
    }

    #[fuchsia::test]
    async fn test_truncate_allocated_file_unaligned() {
        let fixture = TestFixture::new().await;
        let root = fixture.root();
        let file = open_file_checked(
            &root,
            FILE_NAME,
            fio::Flags::FLAG_MAYBE_CREATE
                | fio::PERM_READABLE
                | fio::PERM_WRITABLE
                | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;

        let page_size = page_size();
        file.allocate(0, page_size * 2, fio::AllocateMode::empty())
            .await
            .unwrap()
            .map_err(zx::Status::err_from_raw)
            .unwrap();
        let write_data = (0..20).cycle().take(page_size.get() as usize).collect::<Vec<_>>();
        assert_eq!(
            file.write_at(&write_data, page_size.get())
                .await
                .unwrap()
                .map_err(zx::Status::err_from_raw)
                .unwrap(),
            page_size
        );
        file.sync().await.unwrap().map_err(zx::Status::err_from_raw).unwrap();

        file.resize(page_size + 100).await.unwrap().map_err(zx::Status::err_from_raw).unwrap();
        file.sync().await.unwrap().map_err(zx::Status::err_from_raw).unwrap();

        assert_eq!(
            file.write_at(&write_data, page_size.get())
                .await
                .unwrap()
                .map_err(zx::Status::err_from_raw)
                .unwrap(),
            page_size
        );
        file.sync().await.unwrap().map_err(zx::Status::err_from_raw).unwrap();
        assert_eq!(
            file.read_at(page_size.get(), page_size.get())
                .await
                .unwrap()
                .map_err(zx::Status::err_from_raw)
                .unwrap(),
            write_data,
        );

        fixture.close().await;
    }

    #[fuchsia::test]
    async fn test_complete_truncate_allocated_file() {
        let fixture = TestFixture::new().await;
        let root = fixture.root();
        let file = open_file_checked(
            &root,
            FILE_NAME,
            fio::Flags::FLAG_MAYBE_CREATE
                | fio::PERM_READABLE
                | fio::PERM_WRITABLE
                | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;

        let page_size = page_size();
        file.allocate(0, page_size * 2, fio::AllocateMode::empty())
            .await
            .unwrap()
            .map_err(zx::Status::err_from_raw)
            .unwrap();
        let write_data = (0..20).cycle().take(page_size.get() as usize).collect::<Vec<_>>();
        assert_eq!(
            file.write_at(&write_data, page_size.get())
                .await
                .unwrap()
                .map_err(zx::Status::err_from_raw)
                .unwrap(),
            page_size
        );
        file.sync().await.unwrap().map_err(zx::Status::err_from_raw).unwrap();

        file.resize(0).await.unwrap().map_err(zx::Status::err_from_raw).unwrap();
        file.sync().await.unwrap().map_err(zx::Status::err_from_raw).unwrap();

        assert_eq!(
            file.write_at(&write_data, page_size.get())
                .await
                .unwrap()
                .map_err(zx::Status::err_from_raw)
                .unwrap(),
            page_size
        );
        file.sync().await.unwrap().map_err(zx::Status::err_from_raw).unwrap();
        assert_eq!(
            file.read_at(page_size.get(), page_size.get())
                .await
                .unwrap()
                .map_err(zx::Status::err_from_raw)
                .unwrap(),
            write_data,
        );

        fixture.close().await;
    }

    #[fuchsia::test]
    async fn test_allocate_truncate_allocate() {
        let fixture = TestFixture::new().await;
        let root = fixture.root();
        let file = open_file_checked(
            &root,
            FILE_NAME,
            fio::Flags::FLAG_MAYBE_CREATE
                | fio::PERM_READABLE
                | fio::PERM_WRITABLE
                | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;

        let contents = vec![1; 15000];
        fuchsia_fs::file::write(&file, &contents).await.unwrap();
        file.allocate(0, 6000, fio::AllocateMode::empty())
            .await
            .unwrap()
            .map_err(zx::Status::err_from_raw)
            .unwrap();
        file.resize(2000).await.unwrap().map_err(zx::Status::err_from_raw).unwrap();
        file.sync().await.unwrap().map_err(zx::Status::err_from_raw).unwrap();
        file.allocate(14000, 4000, fio::AllocateMode::empty())
            .await
            .unwrap()
            .map_err(zx::Status::err_from_raw)
            .unwrap();
        file.sync().await.unwrap().map_err(zx::Status::err_from_raw).unwrap();

        fixture.close().await;
    }

    #[fuchsia::test]
    async fn test_allocate_existing_data_no_sync() {
        let fixture = TestFixture::new().await;
        let root = fixture.root();
        let file = open_file_checked(
            &root,
            FILE_NAME,
            fio::Flags::FLAG_MAYBE_CREATE
                | fio::PERM_READABLE
                | fio::PERM_WRITABLE
                | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;

        let contents = vec![1; 10000];
        fuchsia_fs::file::write(&file, &contents).await.unwrap();
        {
            assert_eq!(
                file.seek(fio::SeekOrigin::Start, 0)
                    .await
                    .unwrap()
                    .map_err(zx::Status::err_from_raw)
                    .unwrap(),
                0
            );
            let data = fuchsia_fs::file::read(&file).await.unwrap();
            assert_eq!(contents.len(), data.len());
            assert_eq!(&contents, &data);
        }
        file.allocate(1000, 5000, fio::AllocateMode::empty())
            .await
            .unwrap()
            .map_err(zx::Status::err_from_raw)
            .unwrap();
        {
            assert_eq!(
                file.seek(fio::SeekOrigin::Start, 0)
                    .await
                    .unwrap()
                    .map_err(zx::Status::err_from_raw)
                    .unwrap(),
                0
            );
            let data = fuchsia_fs::file::read(&file).await.unwrap();
            assert_eq!(contents.len(), data.len());
            assert_eq!(&contents, &data);
        }

        fixture.close().await;
    }

    #[fuchsia::test]
    async fn test_write_to_previously_allocated_range_between_flushes() {
        let fixture = TestFixture::new().await;
        let root = fixture.root();
        let file = open_file_checked(
            &root,
            FILE_NAME,
            fio::Flags::FLAG_MAYBE_CREATE
                | fio::PERM_READABLE
                | fio::PERM_WRITABLE
                | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;

        let contents = vec![1; 42007];
        fuchsia_fs::file::write(&file, &contents).await.unwrap();
        file.sync().await.unwrap().map_err(zx::Status::err_from_raw).unwrap();
        file.allocate(4125, 29053, fio::AllocateMode::empty())
            .await
            .unwrap()
            .map_err(zx::Status::err_from_raw)
            .unwrap();
        file.resize(22932).await.unwrap().map_err(zx::Status::err_from_raw).unwrap();
        let contents = vec![1; 7963];
        file.write_at(&contents, 22066).await.unwrap().map_err(zx::Status::err_from_raw).unwrap();
        let contents = vec![1; 2697];
        file.write_at(&contents, 61919).await.unwrap().map_err(zx::Status::err_from_raw).unwrap();
        file.sync().await.unwrap().map_err(zx::Status::err_from_raw).unwrap();

        fixture.close().await;
    }

    #[fuchsia::test]
    async fn test_truncate_then_allocate_between_syncs() {
        let fixture = TestFixture::new().await;
        let root = fixture.root();
        let file = open_file_checked(
            &root,
            FILE_NAME,
            fio::Flags::FLAG_MAYBE_CREATE
                | fio::PERM_READABLE
                | fio::PERM_WRITABLE
                | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;

        let contents = vec![1; 4096];
        fuchsia_fs::file::write(&file, &contents).await.unwrap();
        file.sync().await.unwrap().map_err(zx::Status::err_from_raw).unwrap();
        file.resize(0).await.unwrap().map_err(zx::Status::err_from_raw).unwrap();
        file.allocate(0, 4096, fio::AllocateMode::empty())
            .await
            .unwrap()
            .map_err(zx::Status::err_from_raw)
            .unwrap();
        file.sync().await.unwrap().map_err(zx::Status::err_from_raw).unwrap();

        fixture.close().await;
    }

    // This test has to use two threads because we want to test two concurrent flushes.
    #[fuchsia::test(threads = 2)]
    async fn test_concurrent_flushes() {
        let fixture = TestFixture::new_unencrypted().await;

        {
            let root = fixture.root();
            let file = open_file_checked(
                &root,
                FILE_NAME,
                fio::Flags::FLAG_MAYBE_CREATE
                    | fio::PERM_READABLE
                    | fio::PERM_WRITABLE
                    | fio::Flags::PROTOCOL_FILE,
                &Default::default(),
            )
            .await;

            // Write to the file and flush it so that we can truncate it.
            let contents = vec![1; 4096];
            fuchsia_fs::file::write(&file, &contents).await.unwrap();

            // Flush the write so that the truncate below sets up a pending shrink.
            file.sync().await.unwrap().unwrap();

            let barrier = Arc::new(std::sync::Barrier::new(2));

            let (file_proxy, server_end) = fidl::endpoints::create_sync_proxy::<fio::FileMarker>();
            file.clone(server_end.into_channel().into()).expect("clone failed");
            let barrier_clone = barrier.clone();
            let sync_finished = Arc::new(AtomicBool::new(false));
            let sync_finished_clone = sync_finished.clone();
            let sync_thread = std::thread::spawn(move || {
                // Wait until the first flush starts.
                barrier_clone.wait();

                // Issue another sync.  This should end up blocked behind the first flush.
                file_proxy.sync(zx::MonotonicInstant::INFINITE).unwrap().unwrap();

                sync_finished_clone.store(true, Ordering::Relaxed);
            });

            let once = AtomicBool::new(false);
            let _guard = CALLBACK_BEFORE_RANGE_COLLECTION.set(move || {
                if !once.swap(true, Ordering::Relaxed) {
                    // Synchronise with the barrier in the sync thread.
                    barrier.wait();

                    // Wait a short while to allow the `sync` call to run.
                    std::thread::sleep(std::time::Duration::from_millis(100));

                    // The second sync should wait for the first flush.
                    assert!(!sync_finished.load(Ordering::Relaxed));
                }
            });

            // Truncate it.  This sets up the flush so that when it runs, it will do the truncation
            // first which will update the mtime.  This will mean that the second flush will call
            // needs_flush, and except for a flush proceeding, it will look like no flush is
            // required.
            file.resize(100).await.unwrap().unwrap();

            // Write something that makes the file dirty.
            let contents = vec![1; 4096];
            fuchsia_fs::file::write(&file, &contents).await.unwrap();

            // Trigger the first flush which should end up in the callback above.
            file.sync().await.unwrap().unwrap();

            fasync::unblock(move || sync_thread.join().expect("sync thread failed")).await;
        }

        fixture.close().await;
    }

    #[fuchsia::test]
    async fn test_flush_state_successful_flow() {
        let (fs, volume) = open_filesystem().await;
        let store_object_id = volume.volume().store().store_object_id();
        let allocator = fs.allocator();
        let page_size = page_size();
        let needed = reservation_needed(10, page_size);
        let reservation = allocator.clone().reserve(Some(store_object_id), needed).unwrap();

        let marked_dirty_pages = DirtyPages { reserved: 10, unreserved: 5 };

        let mut flush_state = FlushState::new(reservation, marked_dirty_pages, FlushType::Sync);

        let dirty_pages_to_flush = DirtyPages { reserved: 5, unreserved: 2 };
        let dirty_pages_not_to_flush = DirtyPages { reserved: 5, unreserved: 3 };

        let result =
            flush_state.set_flush_batch_count(dirty_pages_to_flush, dirty_pages_not_to_flush);
        assert!(result.is_ok());

        flush_state.did_flush_pages(dirty_pages_to_flush);

        let inner = Inner::new(false);

        let pages_cleaned = flush_state.finish(&inner, page_size);

        assert_eq!(pages_cleaned, 7);

        {
            let mut inner_locked = inner.lock();
            assert_eq!(inner_locked.dirty_pages.reserved, 5);
            assert_eq!(inner_locked.dirty_pages.unreserved, 3);

            inner_locked.forget_dirty_pages(allocator, store_object_id, page_size);
        }

        fs.close().await.expect("close filesystem failed");
    }

    #[fuchsia::test]
    async fn test_flush_state_did_report_clean_multi_batch() {
        let (fs, volume) = open_filesystem().await;
        let store_object_id = volume.volume().store().store_object_id();
        let allocator = fs.allocator();
        let page_size = page_size();
        let needed = reservation_needed(10, page_size);
        let reservation = allocator.clone().reserve(Some(store_object_id), needed).unwrap();

        let marked_dirty_pages = DirtyPages { reserved: 10, unreserved: 4 };
        let mut flush_state = FlushState::new(reservation, marked_dirty_pages, FlushType::Sync);

        let dirty_pages_to_flush = DirtyPages { reserved: 8, unreserved: 2 };
        let dirty_pages_not_to_flush = DirtyPages { reserved: 2, unreserved: 2 };
        assert!(
            flush_state
                .set_flush_batch_count(dirty_pages_to_flush, dirty_pages_not_to_flush)
                .is_ok()
        );

        // First batch flushed and reported clean incrementally.
        flush_state.did_flush_pages(DirtyPages { reserved: 4, unreserved: 1 });
        flush_state.did_report_clean(5);
        // Second batch flushed, not yet reported clean; remaining pages left unflushed.
        flush_state.did_flush_pages(DirtyPages { reserved: 2, unreserved: 1 });

        let inner = Inner::new(false);
        let remaining_cleaned = flush_state.finish(&inner, page_size);
        // Total flushed = 8 (5 + 3), already reported = 5 -> finish() reports only the delta (3).
        assert_eq!(remaining_cleaned, 3);

        {
            let mut inner_locked = inner.lock();
            // Unflushed (2 reserved, 0 unreserved) + not_to_flush (2 reserved, 2 unreserved).
            assert_eq!(inner_locked.dirty_pages.reserved, 4);
            assert_eq!(inner_locked.dirty_pages.unreserved, 2);

            inner_locked.forget_dirty_pages(allocator, store_object_id, page_size);
        }

        fs.close().await.expect("close filesystem failed");
    }

    #[fuchsia::test]
    async fn test_flush_state_finish_early_puts_back_dirty_pages() {
        let (fs, volume) = open_filesystem().await;
        let store_object_id = volume.volume().store().store_object_id();
        let allocator = fs.allocator();
        let page_size = page_size();
        let needed = reservation_needed(10, page_size);
        let reservation = allocator.clone().reserve(Some(store_object_id), needed).unwrap();

        let marked_dirty_pages = DirtyPages { reserved: 10, unreserved: 5 };

        let flush_state = FlushState::new(reservation, marked_dirty_pages, FlushType::Sync);

        let inner = Inner::new(false);

        let pages_cleaned = flush_state.finish(&inner, page_size);

        assert_eq!(pages_cleaned, 0);

        {
            let mut inner_locked = inner.lock();
            assert_eq!(inner_locked.dirty_pages.reserved, 10);
            assert_eq!(inner_locked.dirty_pages.unreserved, 5);

            // Clean up reservation to avoid leak panic in allocator.
            inner_locked.forget_dirty_pages(allocator, store_object_id, page_size);
        }

        fs.close().await.expect("close filesystem failed");
    }

    #[fuchsia::test]
    async fn test_flush_state_finish_early_after_set_flush_batch_count_fails() {
        let (fs, volume) = open_filesystem().await;
        let store_object_id = volume.volume().store().store_object_id();
        let allocator = fs.allocator();
        let page_size = page_size();
        let needed = reservation_needed(10, page_size);
        let reservation = allocator.clone().reserve(Some(store_object_id), needed).unwrap();

        let marked_dirty_pages = DirtyPages { reserved: 10, unreserved: 5 };

        let mut flush_state = FlushState::new(reservation, marked_dirty_pages, FlushType::Sync);

        let dirty_pages_to_flush = DirtyPages { reserved: 15, unreserved: 0 };
        let dirty_pages_not_to_flush = DirtyPages::default();

        let result =
            flush_state.set_flush_batch_count(dirty_pages_to_flush, dirty_pages_not_to_flush);
        assert!(result.is_err());

        let inner = Inner::new(false);

        let pages_cleaned = flush_state.finish(&inner, page_size);

        assert_eq!(pages_cleaned, 0);

        {
            let mut inner_locked = inner.lock();
            assert_eq!(inner_locked.dirty_pages.reserved, 10);
            assert_eq!(inner_locked.dirty_pages.unreserved, 5);

            inner_locked.forget_dirty_pages(allocator, store_object_id, page_size);
        }

        fs.close().await.expect("close filesystem failed");
    }

    #[fuchsia::test]
    #[should_panic(expected = "ReadyToFlush")]
    async fn test_flush_state_panic_if_take_extra_dirty_pages_not_called() {
        let (fs, volume) = open_filesystem().await;
        let store_object_id = volume.volume().store().store_object_id();
        let allocator = fs.allocator();
        let reservation = allocator.reserve_with(Some(store_object_id), |_| 0);

        let mut flush_state = FlushState::new(reservation, DirtyPages::default(), FlushType::Sync);

        let dirty_pages_to_flush = DirtyPages { reserved: 5, unreserved: 0 };
        let dirty_pages_not_to_flush = DirtyPages::default();

        let _ = flush_state.set_flush_batch_count(dirty_pages_to_flush, dirty_pages_not_to_flush);

        flush_state.did_flush_pages(DirtyPages::default());
    }

    #[fuchsia::test]
    #[should_panic(expected = "ReadyToFlush")]
    async fn test_flush_state_skipping_steps_panics() {
        let (fs, volume) = open_filesystem().await;
        let store_object_id = volume.volume().store().store_object_id();
        let allocator = fs.allocator();
        let reservation = allocator.reserve_with(Some(store_object_id), |_| 0);

        let mut flush_state = FlushState::new(reservation, DirtyPages::default(), FlushType::Sync);

        flush_state.did_flush_pages(DirtyPages::default());
    }

    #[fuchsia::test]
    async fn test_drop_last_opened_node_in_mark_dirty() {
        let (fs, volume) = open_filesystem().await;
        let root = open_volume(&volume);
        {
            let file = open_file_checked(
                &root,
                FILE_NAME,
                fio::Flags::FLAG_MAYBE_CREATE
                    | fio::PERM_READABLE
                    | fio::PERM_WRITABLE
                    | fio::Flags::PROTOCOL_FILE,
                &Default::default(),
            )
            .await;
            let page_size = page_size();
            file.resize(page_size.get()).await.unwrap().expect("Resizing");
            let file_id = file
                .get_attributes(fio::NodeAttributesQuery::ID)
                .await
                .unwrap()
                .unwrap()
                .1
                .id
                .unwrap();

            // Retrieve the internal FxFile object from the volume's node cache.
            let node = volume.volume().cache().get(file_id).expect("Node not in cache");
            let fx_file = node.into_any().downcast::<FxFile>().expect("Not FxFile");

            // Hold open the last copy here.
            let opened_node = fx_file.clone().into_opened_node().expect("into_opened_node failed");
            close_file_checked(file).await;

            // Create a dirty range to synchronously call MarkDirty on the file with the last opened
            // reference.
            let range = MarkDirtyRange::new(0..page_size.get(), opened_node);
            fx_file.mark_dirty(range);
        }

        close_dir_checked(root).await;
        volume.volume().terminate().await;
        fs.close().await.expect("close filesystem failed");
    }

    #[fuchsia::test(threads = 3)]
    async fn test_set_stream_size_shrink_during_flush() {
        let fixture = TestFixture::new_unencrypted().await;
        {
            let (proxy, _object, stream) = open_file_proxy_object_and_stream(&fixture).await;

            stream.write_at(zx::StreamWriteOptions::empty(), 0, &[1u8; 100]).unwrap();

            let vmo = proxy
                .get_backing_memory(fio::VmoFlags::READ | fio::VmoFlags::WRITE)
                .await
                .unwrap()
                .expect("Get backing memory");

            {
                let vmo_clone =
                    vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("Duplicating VMO");
                let _guard = CALLBACK_AFTER_SIZE_CAPTURE.set(move || {
                    vmo_clone.set_stream_size(50).expect("set_stream_size failed");
                });

                proxy.sync().await.unwrap().expect("Syncing");
            }

            // Extend to 2 pages and flush to disk so `previous_content_size` spans 2 pages.
            stream
                .write_at(zx::StreamWriteOptions::empty(), page_size().get(), &[2u8; 100])
                .unwrap();
            proxy.sync().await.unwrap().expect("Syncing");

            // Shrink via `set_stream_size` below `previous_content_size` before flushing.
            vmo.set_stream_size(25).expect("set_stream_size failed");
            proxy.sync().await.unwrap().expect("Syncing");
        }
        fixture.close().await;
    }

    #[fuchsia::test(threads = 3)]
    async fn test_allocate_bounds_and_verity() {
        let fixture = TestFixture::new().await;
        {
            let (proxy, fx_file, stream) = open_file_proxy_object_and_stream(&fixture).await;
            let handle = fx_file.handle();
            assert!(!handle.is_read_only());
            for (range, expected) in [
                (4096..4096, FxfsError::InvalidArgs),
                (Range { start: 8192, end: 4096 }, FxfsError::InvalidArgs),
                (0..MAX_FILE_SIZE + 1, FxfsError::TooBig),
            ] {
                assert!(expected.matches(&handle.allocate(range).await.unwrap_err()));
            }

            stream.write_at(zx::StreamWriteOptions::empty(), 0, &[0xcd; 4096]).unwrap();
            handle.flush(FlushType::Sync).await.expect("flush failed");

            let verity_opts = fio::VerificationOptions {
                hash_algorithm: Some(fio::HashAlgorithm::Sha256),
                salt: Some(vec![0u8; 8]),
                ..Default::default()
            };
            handle
                .enable_verity(verity_opts, |_| async { Ok(()) }, |_| {})
                .await
                .expect("enable_verity failed");
            assert!(handle.is_read_only());
            assert!(FxfsError::AccessDenied.matches(&handle.allocate(0..8192).await.unwrap_err()));
            assert_eq!(handle.get_size(), 4096);

            close_file_checked(proxy).await;
        }
        fixture.close().await;
    }

    async fn query_used_bytes(root: &fio::DirectoryProxy) -> u64 {
        let (status, info) = root.query_filesystem().await.expect("query_filesystem failed");
        zx::Status::ok(status).expect("query_filesystem status failed");
        info.expect("filesystem info missing").used_bytes
    }

    #[fuchsia::test]
    async fn test_truncate_reclaims_space_immediately() {
        let fixture = TestFixture::new().await;
        let root = fixture.root();
        let page_size = page_size();
        let (file, object, _stream) = open_file_proxy_object_and_stream(&fixture).await;

        let total_size: u64 = 256 * 1024;
        let kept_size: u64 = 64 * 1024;

        // 1. Preallocated extents: truncating to 0 frees space without waiting for sync or close.
        file.allocate(0, total_size, fio::AllocateMode::empty())
            .await
            .unwrap()
            .map_err(zx::Status::err_from_raw)
            .unwrap();
        let after_alloc_used = query_used_bytes(root).await;
        let attrs = get_attributes_checked(&file, fio::NodeAttributesQuery::STORAGE_SIZE).await;
        assert_eq!(attrs.immutable_attributes.storage_size.unwrap(), total_size);

        file.resize(0).await.unwrap().map_err(zx::Status::err_from_raw).unwrap();
        let attrs = get_attributes_checked(&file, fio::NodeAttributesQuery::STORAGE_SIZE).await;
        assert_eq!(attrs.immutable_attributes.storage_size.unwrap(), 0);
        assert!(
            after_alloc_used - query_used_bytes(root).await >= total_size,
            "expected resize(0) to immediately reclaim preallocated space"
        );

        // 2. Synced data extents: partial shrink and truncate-to-0 both reclaim space immediately.
        let data = vec![0xab; total_size as usize];
        file::write(&file, &data).await.unwrap();
        file.sync().await.unwrap().map_err(zx::Status::err_from_raw).unwrap();
        let after_sync_used = query_used_bytes(root).await;

        file.resize(kept_size).await.unwrap().map_err(zx::Status::err_from_raw).unwrap();
        let attrs = get_attributes_checked(&file, fio::NodeAttributesQuery::STORAGE_SIZE).await;
        assert_eq!(attrs.immutable_attributes.storage_size.unwrap(), kept_size);
        assert!(
            after_sync_used - query_used_bytes(root).await >= total_size - kept_size,
            "expected partial shrink to immediately reclaim truncated extents"
        );

        file.resize(0).await.unwrap().map_err(zx::Status::err_from_raw).unwrap();
        let attrs = get_attributes_checked(&file, fio::NodeAttributesQuery::STORAGE_SIZE).await;
        assert_eq!(attrs.immutable_attributes.storage_size.unwrap(), 0);
        assert!(
            after_sync_used - query_used_bytes(root).await >= total_size,
            "expected resize(0) to immediately reclaim synced extents"
        );

        // 3. Unflushed dirty writes: shrinking reclaims discarded dirty-page reservations and
        // updates `dirty_bytes()` immediately.
        file.seek(fio::SeekOrigin::Start, 0)
            .await
            .unwrap()
            .map_err(zx::Status::err_from_raw)
            .unwrap();
        file::write(&file, &data).await.unwrap();
        let after_dirty_used = query_used_bytes(root).await;
        assert_eq!(object.handle().inner.lock().dirty_pages.reserved, total_size / page_size);
        assert_eq!(object.handle().dirty_bytes(), total_size);
        let attrs = get_attributes_checked(&file, fio::NodeAttributesQuery::STORAGE_SIZE).await;
        assert_eq!(attrs.immutable_attributes.storage_size.unwrap(), total_size);

        file.resize(kept_size).await.unwrap().map_err(zx::Status::err_from_raw).unwrap();
        assert_eq!(object.handle().dirty_bytes(), kept_size);
        let attrs = get_attributes_checked(&file, fio::NodeAttributesQuery::STORAGE_SIZE).await;
        assert_eq!(attrs.immutable_attributes.storage_size.unwrap(), kept_size);
        assert!(
            after_dirty_used - query_used_bytes(root).await >= total_size - kept_size,
            "expected partial shrink to immediately reclaim discarded dirty-page reservations"
        );

        file.resize(0).await.unwrap().map_err(zx::Status::err_from_raw).unwrap();
        assert_eq!(object.handle().dirty_bytes(), 0);
        let attrs = get_attributes_checked(&file, fio::NodeAttributesQuery::STORAGE_SIZE).await;
        assert_eq!(attrs.immutable_attributes.storage_size.unwrap(), 0);
        assert!(
            after_dirty_used - query_used_bytes(root).await >= total_size,
            "expected resize(0) to immediately reclaim all dirty-page reservations"
        );

        // 4. Unflushed dirty writes on preallocated (overwrite) extents: shrinking reconciles
        // `dirty_pages.unreserved`, `dirty_bytes()`, `STORAGE_SIZE`, and `used_bytes`.
        file.allocate(0, total_size, fio::AllocateMode::empty())
            .await
            .unwrap()
            .map_err(zx::Status::err_from_raw)
            .unwrap();
        file.seek(fio::SeekOrigin::Start, 0)
            .await
            .unwrap()
            .map_err(zx::Status::err_from_raw)
            .unwrap();
        file::write(&file, &data).await.unwrap();
        let after_overwrite_dirty_used = query_used_bytes(root).await;
        assert_eq!(object.handle().inner.lock().dirty_pages.unreserved, total_size / page_size);
        assert_eq!(object.handle().dirty_bytes(), total_size);
        let attrs = get_attributes_checked(&file, fio::NodeAttributesQuery::STORAGE_SIZE).await;
        assert_eq!(attrs.immutable_attributes.storage_size.unwrap(), total_size);

        file.resize(kept_size).await.unwrap().map_err(zx::Status::err_from_raw).unwrap();
        assert_eq!(object.handle().inner.lock().dirty_pages.unreserved, kept_size / page_size);
        assert_eq!(object.handle().dirty_bytes(), kept_size);
        let attrs = get_attributes_checked(&file, fio::NodeAttributesQuery::STORAGE_SIZE).await;
        assert_eq!(attrs.immutable_attributes.storage_size.unwrap(), kept_size);
        assert!(
            after_overwrite_dirty_used - query_used_bytes(root).await >= total_size - kept_size,
            "expected partial shrink to immediately reclaim preallocated dirty overwrite extents"
        );

        file.resize(0).await.unwrap().map_err(zx::Status::err_from_raw).unwrap();
        assert_eq!(object.handle().inner.lock().dirty_pages.unreserved, 0);
        assert_eq!(object.handle().dirty_bytes(), 0);
        let attrs = get_attributes_checked(&file, fio::NodeAttributesQuery::STORAGE_SIZE).await;
        assert_eq!(attrs.immutable_attributes.storage_size.unwrap(), 0);
        assert!(
            after_overwrite_dirty_used - query_used_bytes(root).await >= total_size,
            "expected resize(0) to immediately reclaim all preallocated dirty overwrite extents"
        );

        // 5. Synchronous multi-transaction trim inside resize(0): many non-contiguous extents
        // require multiple trim transactions and must all be freed without another sync.
        let extent_count: u64 = 256;
        for i in 0..extent_count {
            file.allocate(page_size * 2 * i, page_size.get(), fio::AllocateMode::empty())
                .await
                .unwrap()
                .map_err(zx::Status::err_from_raw)
                .unwrap();
        }
        file.sync().await.unwrap().map_err(zx::Status::err_from_raw).unwrap();
        let after_fragmented_used = query_used_bytes(root).await;
        let attrs = get_attributes_checked(&file, fio::NodeAttributesQuery::STORAGE_SIZE).await;
        assert_geq!(attrs.immutable_attributes.storage_size.unwrap(), extent_count * page_size);

        file.resize(0).await.unwrap().map_err(zx::Status::err_from_raw).unwrap();
        let attrs = get_attributes_checked(&file, fio::NodeAttributesQuery::STORAGE_SIZE).await;
        assert_eq!(attrs.immutable_attributes.storage_size.unwrap(), 0);
        assert!(
            after_fragmented_used - query_used_bytes(root).await >= extent_count * page_size,
            "expected resize(0) to run multi-transaction trim synchronously"
        );

        drop(object);
        drop(_stream);
        close_file_checked(file).await;
        fixture.close().await;
    }

    #[fuchsia::test(threads = 3)]
    async fn test_truncate_after_cow_to_overwrite_allocate() {
        let page_size = page_size();
        let fixture = TestFixture::new_unencrypted().await;
        {
            let (proxy, object, stream) = open_file_proxy_object_and_stream(&fixture).await;

            // Dirty page 2 so `allocate`'s pre-flush runs `collect_flush_batches`, then write
            // page 0 concurrently after range collection while page 0 is still a hole. `allocate`
            // then turns `[0..2*page_size]` into `overwrite_ranges` while page 0 remains dirty in
            // the VMO and tracked as `dirty_pages.reserved == 1`.
            let prefix = vec![0xaa; 100];
            stream.write_at(zx::StreamWriteOptions::empty(), page_size * 2, &[0xbb]).unwrap();
            {
                let prefix_clone = prefix.clone();
                let _guard = CALLBACK_AFTER_RANGE_COLLECTION.set(move || {
                    stream.write_at(zx::StreamWriteOptions::empty(), 0, &prefix_clone).unwrap();
                });
                proxy
                    .allocate(0, page_size * 2, fio::AllocateMode::empty())
                    .await
                    .unwrap()
                    .map_err(zx::Status::err_from_raw)
                    .unwrap();
            }
            assert_eq!(object.handle().inner.lock().dirty_pages.reserved, 1);
            assert_eq!(object.handle().inner.lock().dirty_pages.unreserved, 0);

            // Shrinking to 1 page runs dirty-page reconciliation while page 0 is still dirty in the
            // VMO but now classified as an overwrite page. Reconciliation must keep page 0 tracked
            // as unreserved while releasing its CoW reservation so the next sync flushes cleanly.
            proxy.resize(page_size.get()).await.unwrap().map_err(zx::Status::err_from_raw).unwrap();
            assert_eq!(object.handle().inner.lock().dirty_pages.reserved, 0);
            assert_eq!(object.handle().inner.lock().dirty_pages.unreserved, 1);

            proxy.sync().await.unwrap().map_err(zx::Status::err_from_raw).unwrap();
            assert_eq!(object.handle().inner.lock().dirty_pages.total(), 0);

            proxy
                .seek(fio::SeekOrigin::Start, 0)
                .await
                .unwrap()
                .map_err(zx::Status::err_from_raw)
                .unwrap();
            let contents = file::read(&proxy).await.unwrap();
            let mut expected = prefix;
            expected.resize(page_size.get() as usize, 0);
            assert_eq!(contents, expected);
        }
        fixture.close().await;
    }

    #[fuchsia::test]
    async fn test_reconcile_dirty_pages_math_and_put_back() {
        // Exhaustive grid over surviving CoW (`c_1`), surviving Overwrite (`o_1`),
        // CoW-shifted-to-Overwrite (`s`), truncated CoW/Overwrite (`t_c`, `t_o`), and concurrent
        // writes (`delta_c`, `delta_o`) with partial or full observation (`seen_c`, `seen_o`).
        for c_1 in 0..=2u64 {
            for o_1 in 0..=2u64 {
                for s in 0..=2u64 {
                    for t_c in 0..=2u64 {
                        for t_o in 0..=2u64 {
                            let marked =
                                DirtyPages { reserved: c_1 + s + t_c, unreserved: o_1 + t_o };
                            for delta_c in 0..=2u64 {
                                for delta_o in 0..=2u64 {
                                    for seen_c in 0..=delta_c {
                                        for seen_o in 0..=delta_o {
                                            let actual = DirtyPages {
                                                reserved: c_1 + seen_c,
                                                unreserved: o_1 + s + seen_o,
                                            };
                                            let (keep, cleaned) =
                                                reconcile_dirty_pages(marked, actual);
                                            assert_eq!(keep.total() + cleaned, marked.total());

                                            let after_reserved = delta_c + keep.reserved;
                                            let after_total = delta_c + delta_o + keep.total();
                                            assert_geq!(after_reserved, c_1 + delta_c);
                                            assert_geq!(
                                                after_total,
                                                c_1 + o_1 + s + delta_c + delta_o
                                            );

                                            if delta_c == 0 && delta_o == 0 {
                                                assert_eq!(keep.reserved, c_1);
                                                assert_eq!(keep.unreserved, o_1 + s);
                                                assert_eq!(cleaned, t_c + t_o);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        // Verify exact allocator reservation conservation through `Inner::put_back` when
        // `delta_c + keep.reserved` crosses a `FLUSH_BATCH_SIZE` boundary, for both
        // `old_spare == 0` and `old_spare == SPARE_SIZE`.
        let (fs, volume) = open_filesystem().await;
        let store_object_id = volume.volume().store().store_object_id();
        let allocator = fs.allocator();
        let page_size = page_size();
        let batch_pages = FLUSH_BATCH_SIZE / page_size;
        let allocator_reserved = || {
            allocator.get_owner_bytes_used(store_object_id)
                - allocator.get_owner_allocated_bytes().get(&store_object_id).copied().unwrap_or(0)
        };

        for old_spare in [0, SPARE_SIZE] {
            for keep_reserved in [0, 1, batch_pages - 1, batch_pages, batch_pages + 1] {
                for headroom in [0, 2] {
                    let marked_reserved = keep_reserved + headroom;
                    for delta_c in [0, 1, 2, batch_pages - 1, batch_pages, batch_pages + 1] {
                        let delta_spares: &[u64] =
                            if delta_c > 0 { &[0, SPARE_SIZE] } else { &[0] };
                        for &delta_spare in delta_spares {
                            let inner = Inner::new(false);
                            {
                                let mut guard = inner.lock();
                                let initial =
                                    reservation_needed(marked_reserved, page_size) + old_spare;
                                if initial > 0 {
                                    let r = allocator
                                        .clone()
                                        .reserve(Some(store_object_id), initial)
                                        .unwrap();
                                    r.forget();
                                }
                                guard.dirty_pages =
                                    DirtyPages { reserved: marked_reserved, unreserved: 1 };
                                guard.spare = old_spare;
                            }

                            let (marked, reservation) =
                                inner.lock().take(allocator.clone(), store_object_id, page_size);
                            assert_eq!(allocator_reserved(), reservation.amount());

                            // Simulate `delta_c` concurrent CoW writes arriving after `take()`.
                            if delta_c > 0 {
                                let mut guard = inner.lock();
                                let delta_res =
                                    reservation_needed(delta_c, page_size) + delta_spare;
                                let r = allocator
                                    .clone()
                                    .reserve(Some(store_object_id), delta_res)
                                    .unwrap();
                                r.forget();
                                guard.dirty_pages.reserved = delta_c;
                                guard.spare = delta_spare;
                            }

                            let actual = DirtyPages { reserved: keep_reserved, unreserved: 1 };
                            let (keep, _cleaned) = reconcile_dirty_pages(marked, actual);
                            {
                                let mut guard = inner.lock();
                                guard.put_back(keep, &reservation, page_size);
                            }
                            drop(reservation);

                            {
                                let mut guard = inner.lock();
                                assert_eq!(guard.dirty_pages.reserved, delta_c + keep_reserved);
                                assert_eq!(allocator_reserved(), guard.reservation(page_size));
                                guard.forget_dirty_pages(
                                    allocator.clone(),
                                    store_object_id,
                                    page_size,
                                );
                            }
                            assert_eq!(allocator_reserved(), 0);
                        }
                    }
                }
            }
        }

        fs.close().await.expect("close filesystem failed");
    }

    #[fuchsia::test(threads = 3)]
    async fn test_reclaim_concurrent_cow_writes_before_range_collection() {
        let page_size = page_size();
        let batch_pages = FLUSH_BATCH_SIZE / page_size;
        let fixture = TestFixture::new().await;
        {
            let (proxy, object, stream) = open_file_proxy_object_and_stream(&fixture).await;

            // Dirty `batch_pages + 2` pages so shrinking to `batch_pages` keeps `batch_pages`
            // pages while concurrent writes add enough CoW pages to cross `FLUSH_BATCH_SIZE`
            // during `put_back`.
            for i in 0..(batch_pages + 2) {
                stream
                    .write_at(zx::StreamWriteOptions::empty(), i * page_size, &[0x11])
                    .expect("write_at failed");
            }

            {
                let stream2 = stream.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
                let _guard = CALLBACK_RECLAIM_BEFORE_RANGE_COLLECTION.set(move || {
                    for i in batch_pages..(batch_pages + 4) {
                        stream2
                            .write_at(zx::StreamWriteOptions::empty(), i * page_size, &[0x22])
                            .expect("concurrent write_at failed");
                    }
                });
                proxy
                    .resize(batch_pages * page_size)
                    .await
                    .unwrap()
                    .map_err(zx::Status::err_from_raw)
                    .unwrap();
            }

            let tracked_bytes = object.handle().inner.lock().dirty_pages.total() * page_size;
            assert_eq!(object.handle().dirty_bytes(), tracked_bytes);
            assert_eq!(fixture.volume().volume().pager_dirty_bytes(), tracked_bytes);
            assert_geq!(tracked_bytes, (batch_pages + 4) * page_size);

            proxy.sync().await.unwrap().map_err(zx::Status::err_from_raw).unwrap();
            assert_eq!(object.handle().inner.lock().dirty_pages.total(), 0);
            assert_eq!(object.handle().dirty_bytes(), 0);
            assert_eq!(fixture.volume().volume().pager_dirty_bytes(), 0);

            let buf = proxy
                .read_at(1, (batch_pages + 3) * page_size)
                .await
                .unwrap()
                .map_err(zx::Status::err_from_raw)
                .unwrap();
            assert_eq!(buf, vec![0x22]);
        }
        fixture.close().await;
    }

    #[fuchsia::test(threads = 3)]
    async fn test_reclaim_concurrent_writes_after_range_collection() {
        let page_size = page_size();
        let fixture = TestFixture::new().await;
        {
            let (proxy, object, stream) = open_file_proxy_object_and_stream(&fixture).await;

            for i in 0..4u64 {
                stream
                    .write_at(zx::StreamWriteOptions::empty(), i * page_size, &[0x33])
                    .expect("write_at failed");
            }

            {
                let stream2 = stream.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
                let _guard = CALLBACK_RECLAIM_AFTER_RANGE_COLLECTION.set(move || {
                    for i in 1..4u64 {
                        stream2
                            .write_at(zx::StreamWriteOptions::empty(), i * page_size, &[0x44])
                            .expect("concurrent write_at failed");
                    }
                });
                proxy
                    .resize(page_size.get())
                    .await
                    .unwrap()
                    .map_err(zx::Status::err_from_raw)
                    .unwrap();
            }

            // Surviving page 0 plus the 3 concurrent writes must all remain tracked.
            let tracked_pages = object.handle().inner.lock().dirty_pages.total();
            assert_eq!(tracked_pages, 4);
            assert_eq!(object.handle().dirty_bytes(), tracked_pages * page_size);
            assert_eq!(fixture.volume().volume().pager_dirty_bytes(), tracked_pages * page_size);

            proxy.sync().await.unwrap().map_err(zx::Status::err_from_raw).unwrap();
            assert_eq!(object.handle().inner.lock().dirty_pages.total(), 0);
            assert_eq!(object.handle().dirty_bytes(), 0);
            assert_eq!(fixture.volume().volume().pager_dirty_bytes(), 0);

            for i in 1..4u64 {
                let buf = proxy
                    .read_at(1, i * page_size)
                    .await
                    .unwrap()
                    .map_err(zx::Status::err_from_raw)
                    .unwrap();
                assert_eq!(buf, vec![0x44]);
            }
        }
        fixture.close().await;
    }

    #[fuchsia::test(threads = 3)]
    async fn test_reclaim_cow_to_overwrite_shift_with_background_and_sync_flush() {
        let page_size = page_size();
        let batch_pages = FLUSH_BATCH_SIZE / page_size;
        let fixture = TestFixture::new_unencrypted().await;
        {
            let (proxy, object, stream) = open_file_proxy_object_and_stream(&fixture).await;

            // Dirty page 2, then concurrently write page 0 during `allocate(0, 2*page_size)` so
            // page 0 is tracked as `reserved` while its range becomes `overwrite_ranges`.
            stream
                .write_at(zx::StreamWriteOptions::empty(), page_size * 2, &[0xbb])
                .expect("write_at failed");
            {
                let stream2 = stream.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
                let _guard = CALLBACK_AFTER_RANGE_COLLECTION.set(move || {
                    stream2
                        .write_at(zx::StreamWriteOptions::empty(), 0, &[0xaa])
                        .expect("concurrent write_at failed");
                });
                proxy
                    .allocate(0, page_size * 2, fio::AllocateMode::empty())
                    .await
                    .unwrap()
                    .map_err(zx::Status::err_from_raw)
                    .unwrap();
            }

            // Truncate to 1 page while concurrently writing a full CoW batch past page 0, then
            // exercise `FlushType::Background` followed by `FlushType::Sync`.
            {
                let stream2 = stream.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
                let _guard = CALLBACK_RECLAIM_BEFORE_RANGE_COLLECTION.set(move || {
                    for i in 1..(batch_pages + 2) {
                        stream2
                            .write_at(zx::StreamWriteOptions::empty(), i * page_size, &[0xcc])
                            .expect("concurrent write_at failed");
                    }
                });
                proxy
                    .resize(page_size.get())
                    .await
                    .unwrap()
                    .map_err(zx::Status::err_from_raw)
                    .unwrap();
            }

            object.handle().flush(FlushType::Background).await.expect("background flush failed");
            proxy.sync().await.unwrap().map_err(zx::Status::err_from_raw).unwrap();

            assert_eq!(object.handle().inner.lock().dirty_pages.total(), 0);
            assert_eq!(object.handle().dirty_bytes(), 0);
            assert_eq!(fixture.volume().volume().pager_dirty_bytes(), 0);

            let buf = proxy.read_at(1, 0).await.unwrap().map_err(zx::Status::err_from_raw).unwrap();
            assert_eq!(buf, vec![0xaa]);
            let buf = proxy
                .read_at(1, (batch_pages + 1) * page_size)
                .await
                .unwrap()
                .map_err(zx::Status::err_from_raw)
                .unwrap();
            assert_eq!(buf, vec![0xcc]);
        }
        fixture.close().await;
    }

    #[fuchsia::test(threads = 3)]
    async fn test_reclaim_non_page_aligned_shrink() {
        let page_size = page_size();
        let fixture = TestFixture::new().await;
        {
            let (proxy, object, stream) = open_file_proxy_object_and_stream(&fixture).await;

            // 1. Dirty pages: non-page-aligned shrinks retain the partial tail page as dirty and
            // reclaim discarded full pages immediately.
            let data = vec![0x5a; (page_size * 3) as usize];
            stream.write_at(zx::StreamWriteOptions::empty(), 0, &data).expect("write_at failed");
            // Locking `inner` synchronizes with the pager thread finishing `mark_dirty()` after
            // `zx_pager_op_range(DIRTY)` unblocks `stream.write_at()`.
            assert_eq!(object.handle().inner.lock().dirty_pages.total(), 3);
            assert_eq!(object.handle().dirty_bytes(), page_size * 3);

            proxy
                .resize(page_size.get() + 100)
                .await
                .unwrap()
                .map_err(zx::Status::err_from_raw)
                .unwrap();
            assert_eq!(object.handle().inner.lock().dirty_pages.total(), 2);
            assert_eq!(object.handle().dirty_bytes(), page_size * 2);
            assert_eq!(fixture.volume().volume().pager_dirty_bytes(), page_size * 2);

            proxy.resize(100).await.unwrap().map_err(zx::Status::err_from_raw).unwrap();
            assert_eq!(object.handle().inner.lock().dirty_pages.total(), 1);
            assert_eq!(object.handle().dirty_bytes(), page_size.get());
            assert_eq!(fixture.volume().volume().pager_dirty_bytes(), page_size.get());

            proxy.sync().await.unwrap().map_err(zx::Status::err_from_raw).unwrap();
            assert_eq!(object.handle().dirty_bytes(), 0);
            assert_eq!(fixture.volume().volume().pager_dirty_bytes(), 0);

            // 2. Clean resident pages: `set_stream_size` zeroes the partial tail and triggers a
            // re-entrant `mark_dirty` on that tail page while discarding the pages beyond it.
            stream.write_at(zx::StreamWriteOptions::empty(), 0, &data).expect("write_at failed");
            proxy.sync().await.unwrap().map_err(zx::Status::err_from_raw).unwrap();
            assert_eq!(object.handle().dirty_bytes(), 0);

            // Touch pages via read to ensure they are resident and clean before shrinking.
            for i in 0..3u64 {
                let probe = proxy
                    .read_at(1, i * page_size)
                    .await
                    .unwrap()
                    .map_err(zx::Status::err_from_raw)
                    .unwrap();
                assert_eq!(probe, vec![0x5a]);
            }

            proxy
                .resize(page_size.get() + 100)
                .await
                .unwrap()
                .map_err(zx::Status::err_from_raw)
                .unwrap();
            assert_eq!(object.handle().inner.lock().dirty_pages.total(), 1);
            assert_eq!(object.handle().dirty_bytes(), page_size.get());
            assert_eq!(fixture.volume().volume().pager_dirty_bytes(), page_size.get());

            proxy.resize(100).await.unwrap().map_err(zx::Status::err_from_raw).unwrap();
            assert_eq!(object.handle().inner.lock().dirty_pages.total(), 1);
            assert_eq!(object.handle().dirty_bytes(), page_size.get());
            assert_eq!(fixture.volume().volume().pager_dirty_bytes(), page_size.get());

            proxy.sync().await.unwrap().map_err(zx::Status::err_from_raw).unwrap();
            assert_eq!(object.handle().inner.lock().dirty_pages.total(), 0);
            assert_eq!(object.handle().dirty_bytes(), 0);
            assert_eq!(fixture.volume().volume().pager_dirty_bytes(), 0);

            let read_back =
                proxy.read_at(200, 0).await.unwrap().map_err(zx::Status::err_from_raw).unwrap();
            assert_eq!(read_back.len(), 100);
            assert!(read_back.iter().all(|&b| b == 0x5a));
        }
        fixture.close().await;
    }

    #[fuchsia::test(threads = 4)]
    async fn test_reclaim_concurrent_stress() {
        let page_size = page_size();
        let fixture = TestFixture::new_unencrypted().await;
        {
            let (proxy, object, stream) = open_file_proxy_object_and_stream(&fixture).await;
            let done = Arc::new(AtomicBool::new(false));

            // Writer thread interleaving `write_at` across pages.
            let done_writer = done.clone();
            let stream_writer = stream.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
            let writer = std::thread::spawn(move || {
                let mut state: u64 = 0x1234_5678_9abc_def0;
                let buf = [0x77u8; 256];
                while !done_writer.load(Ordering::Relaxed) {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    let page = state % 24;
                    let off_in_page = (state >> 16) % (page_size.get() - buf.len() as u64);
                    let _ = stream_writer.write_at(
                        zx::StreamWriteOptions::empty(),
                        page * page_size + off_in_page,
                        &buf,
                    );
                }
            });

            // Async task interleaving `allocate`, `resize` (0 / partial / grow), background
            // flushes, and `sync`.
            let mut state: u64 = 0xfedc_ba98_7654_3210;
            for _ in 0..80 {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                match state % 6 {
                    0 => {
                        let start = ((state >> 8) % 12) * page_size;
                        let len = (((state >> 16) % 6) + 1) * page_size;
                        proxy
                            .allocate(start, len, fio::AllocateMode::empty())
                            .await
                            .unwrap()
                            .map_err(zx::Status::err_from_raw)
                            .unwrap();
                    }
                    1 => {
                        proxy.resize(0).await.unwrap().map_err(zx::Status::err_from_raw).unwrap();
                    }
                    2 | 3 => {
                        let new_size = (state >> 8) % (page_size * 16);
                        proxy
                            .resize(new_size)
                            .await
                            .unwrap()
                            .map_err(zx::Status::err_from_raw)
                            .unwrap();
                    }
                    4 => {
                        object
                            .handle()
                            .flush(FlushType::Background)
                            .await
                            .expect("background flush failed");
                    }
                    _ => {
                        proxy.sync().await.unwrap().map_err(zx::Status::err_from_raw).unwrap();
                    }
                }
            }

            done.store(true, Ordering::Relaxed);
            fasync::unblock(move || writer.join().expect("writer thread panicked")).await;

            // Two syncs: if a CoW-to-overwrite shift coincided with an over-counted page, the
            // first sync takes `has_extra_reserved` and the second reconciles any residual count.
            proxy.sync().await.unwrap().map_err(zx::Status::err_from_raw).unwrap();
            proxy.sync().await.unwrap().map_err(zx::Status::err_from_raw).unwrap();
            assert_eq!(object.handle().inner.lock().dirty_pages.total(), 0);
            assert_eq!(object.handle().dirty_bytes(), 0);
            assert_eq!(fixture.volume().volume().pager_dirty_bytes(), 0);

            let store_object_id = fixture.volume().volume().store().store_object_id();
            let allocator = fixture.fs().allocator();
            assert_eq!(
                allocator.get_owner_bytes_used(store_object_id),
                allocator.get_owner_allocated_bytes().get(&store_object_id).copied().unwrap_or(0)
            );
            fsck_volume(&fixture.fs(), store_object_id, None).await.expect("fsck failed");
        }
        fixture.close().await;
    }

    async fn remount_unencrypted(fixture: TestFixture) -> TestFixture {
        let device = fixture.close().await;
        TestFixture::open(
            device,
            TestFixtureOptions { encrypted: false, format: false, ..Default::default() },
        )
        .await
    }

    async fn content_size_on_disk(root: &fio::DirectoryProxy) -> u64 {
        let file = open_file_checked(
            root,
            FILE_NAME,
            fio::PERM_READABLE | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;
        let attrs = get_attributes_checked(&file, fio::NodeAttributesQuery::CONTENT_SIZE).await;
        close_file_checked(file).await;
        attrs.immutable_attributes.content_size.unwrap()
    }

    #[fuchsia::test]
    async fn test_file_allocate_enospc_does_not_extend_size() {
        let initial_size = 100;
        let fixture = TestFixture::new_unencrypted().await;
        let (file, _, _) = open_file_proxy_object_and_stream(&fixture).await;
        file::write(&file, &vec![0xaa; initial_size as usize]).await.unwrap();
        file.sync().await.unwrap().map_err(zx::Status::err_from_raw).unwrap();

        let err = file
            .allocate(0, 128 * 1024 * 1024, fio::AllocateMode::empty())
            .await
            .unwrap()
            .map_err(zx::Status::err_from_raw)
            .expect_err("allocate beyond disk capacity should fail");
        assert_eq!(err, zx::Status::NO_SPACE);
        assert_eq!(
            get_attributes_checked(&file, fio::NodeAttributesQuery::CONTENT_SIZE)
                .await
                .immutable_attributes
                .content_size
                .unwrap(),
            initial_size
        );

        // A later in-bounds write and sync must not persist an inflated size.
        file.write_at(&[0xbb], 0).await.unwrap().map_err(zx::Status::err_from_raw).unwrap();
        file.sync().await.unwrap().map_err(zx::Status::err_from_raw).unwrap();
        close_file_checked(file).await;

        let fixture = remount_unencrypted(fixture).await;
        assert_eq!(content_size_on_disk(fixture.root()).await, initial_size);
        fixture.close().await;
    }

    #[fuchsia::test(threads = 3)]
    async fn test_file_allocate_multi_batch_metadata_enospc_does_not_extend_size() {
        let page_bytes = page_size().get();
        let fixture = TestFixture::open(
            DeviceHolder::new(FakeDevice::new(4096, page_bytes as u32)),
            TestFixtureOptions { encrypted: false, ..Default::default() },
        )
        .await;
        let (target, _, stream) = open_file_proxy_object_and_stream(&fixture).await;

        // Write 260 non-contiguous pages so allocating `0..520` pages requires 260 switches plus
        // 260 1-page allocations (4 transaction batches total).
        let holes = 260u64;
        for i in 0..holes {
            stream.write_at(zx::StreamWriteOptions::empty(), i * 2 * page_bytes, &[0x55]).unwrap();
        }
        drop(stream);
        target.sync().await.unwrap().map_err(zx::Status::err_from_raw).unwrap();

        let used_before = query_used_bytes(fixture.root()).await;
        let initial_attrs = get_attributes_checked(
            &target,
            fio::NodeAttributesQuery::CONTENT_SIZE | fio::NodeAttributesQuery::STORAGE_SIZE,
        )
        .await;
        let initial_size = initial_attrs.immutable_attributes.content_size.unwrap();
        let initial_storage = initial_attrs.immutable_attributes.storage_size.unwrap();

        // Leave space for all 260 allocated pages plus only 2 metadata batches (< 4 required) so
        // `prepare_allocate()` carves all 260 preallocations and then fails on metadata without
        // committing any partial batch, leaking space, or growing the file size.
        let hold = fixture.fs().allocator().reserve_with(None, |limit| {
            limit.checked_sub(holes * page_bytes + 2 * TRANSACTION_METADATA_MAX_AMOUNT).unwrap()
        });
        let err = target
            .allocate(0, 2 * holes * page_bytes, fio::AllocateMode::empty())
            .await
            .unwrap()
            .map_err(zx::Status::err_from_raw)
            .expect_err("multi-batch allocate without metadata space should fail");
        assert_eq!(err, zx::Status::NO_SPACE);
        drop(hold);
        assert!(query_used_bytes(fixture.root()).await <= used_before);

        let after_fail = get_attributes_checked(
            &target,
            fio::NodeAttributesQuery::CONTENT_SIZE | fio::NodeAttributesQuery::STORAGE_SIZE,
        )
        .await;
        assert_eq!(after_fail.immutable_attributes.content_size.unwrap(), initial_size);
        assert_eq!(after_fail.immutable_attributes.storage_size.unwrap(), initial_storage);
        close_file_checked(target).await;

        let fixture = remount_unencrypted(fixture).await;
        assert_eq!(content_size_on_disk(fixture.root()).await, initial_size);
        fixture.close().await;
    }

    #[fuchsia::test]
    async fn test_file_allocate_unaligned_cow_tail_nearly_full_disk() {
        let page_bytes = page_size().get();
        let initial_size = 100u64;
        let exact_needed = TRANSACTION_METADATA_MAX_AMOUNT
            + page_bytes
            + reservation_needed(1, page_size())
            + SPARE_SIZE;

        let fixture = TestFixture::new_unencrypted().await;
        let (target, _, _) = open_file_proxy_object_and_stream(&fixture).await;
        file::write(&target, &vec![0xaa; initial_size as usize]).await.unwrap();
        target.sync().await.unwrap().map_err(zx::Status::err_from_raw).unwrap();

        let initial_storage =
            get_attributes_checked(&target, fio::NodeAttributesQuery::STORAGE_SIZE)
                .await
                .immutable_attributes
                .storage_size
                .unwrap();

        // One byte short of the allocation plus dirtying the unaligned CoW tail page:
        // `prepare_allocate` succeeds, `set_stream_size()` fails with `NO_SPACE`, and dropping
        // `PreparedAllocation` leaves both size and storage unchanged.
        let hold = fixture
            .fs()
            .allocator()
            .reserve_with(None, |limit| limit.checked_sub(exact_needed - 1).unwrap());
        let err = target
            .allocate(page_bytes, page_bytes, fio::AllocateMode::empty())
            .await
            .unwrap()
            .map_err(zx::Status::err_from_raw)
            .expect_err("allocate without space for CoW tail reservation should fail");
        assert_eq!(err, zx::Status::NO_SPACE);
        drop(hold);

        let attrs = get_attributes_checked(
            &target,
            fio::NodeAttributesQuery::CONTENT_SIZE | fio::NodeAttributesQuery::STORAGE_SIZE,
        )
        .await;
        assert_eq!(attrs.immutable_attributes.content_size.unwrap(), initial_size);
        assert_eq!(attrs.immutable_attributes.storage_size.unwrap(), initial_storage);

        // Exact bytes required (zero spare bytes left during `commit()`): succeeds and preserves
        // data across remount.
        let hold = fixture
            .fs()
            .allocator()
            .reserve_with(None, |limit| limit.checked_sub(exact_needed).unwrap());
        target
            .allocate(page_bytes, page_bytes, fio::AllocateMode::empty())
            .await
            .unwrap()
            .map_err(zx::Status::err_from_raw)
            .expect("allocate with space for CoW tail reservation should succeed");
        drop(hold);

        let mut expected = vec![0u8; (2 * page_bytes) as usize];
        expected[..initial_size as usize].fill(0xaa);
        close_file_checked(target).await;

        let fixture = remount_unencrypted(fixture).await;
        let reopened = open_file_checked(
            fixture.root(),
            FILE_NAME,
            fio::PERM_READABLE | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;
        assert_eq!(file::read(&reopened).await.unwrap(), expected);
        close_file_checked(reopened).await;
        fixture.close().await;
    }

    #[fuchsia::test]
    async fn test_paged_write_stats_classification() {
        let fixture = TestFixture::open(
            DeviceHolder::new(FakeDevice::new(4096, 4096)),
            TestFixtureOptions { format: true, encrypted: false, ..Default::default() },
        )
        .await;
        let store = fixture.volume().volume().store().clone();
        let ps = page_size().get() as usize;

        async fn read_stat(store: &ObjectStore, name: &str) -> u64 {
            let inspector = Inspector::default();
            store.paged_write_stats().record_inspect(inspector.root());
            let hierarchy = read_inspect(&inspector).await.expect("read_inspect");
            match hierarchy.get_property(name) {
                Some(Property::Uint(_, v)) => *v,
                other => panic!("unexpected {name}: {other:?}"),
            }
        }

        async fn open_named(fixture: &TestFixture, name: &str) -> (fio::FileProxy, Arc<FxFile>) {
            let proxy = open_file_checked(
                fixture.root(),
                name,
                fio::Flags::FLAG_MAYBE_CREATE
                    | fio::PERM_READABLE
                    | fio::PERM_WRITABLE
                    | fio::Flags::PROTOCOL_FILE,
                &Default::default(),
            )
            .await;
            let dir = fixture.volume().root_dir();
            let oid = dir.directory().lookup(name).await.expect("lookup").expect("exists").0;
            let node = fixture
                .volume()
                .volume()
                .get_or_load_node(oid, fxfs::object_store::ObjectDescriptor::File, None)
                .await
                .expect("get_or_load_node")
                .into_any()
                .downcast::<FxFile>()
                .expect("FxFile");
            (proxy, node)
        }

        // 1. Small <= 4 KiB file create & overwrite (excluded from multi-block counters).
        let (small_proxy, small_file) = open_named(&fixture, "small").await;
        file::write(&small_proxy, &vec![0x11; 2048]).await.unwrap();
        small_file.handle().flush(FlushType::Sync).await.unwrap();
        assert_eq!(read_stat(&store, "small_file_creates").await, 1);
        assert_eq!(read_stat(&store, "small_file_overwrites").await, 0);

        // Overwriting the same <= 4 KiB file increments `small_file_overwrites`, not multi-block.
        small_proxy.seek(fio::SeekOrigin::Start, 0).await.unwrap().unwrap();
        file::write(&small_proxy, &vec![0x22; 3072]).await.unwrap();
        small_file.handle().flush(FlushType::Periodic).await.unwrap();
        assert_eq!(read_stat(&store, "small_file_overwrites").await, 1);
        assert_eq!(read_stat(&store, "overwrite_4k").await, 0);
        assert_eq!(read_stat(&store, "periodic_small_overwrites").await, 0);

        // 2. Multi-block initial write spanning > FLUSH_BATCH_SIZE (512 KiB + 4 KiB): coalesced
        //    across batches into a single `initial_large` run (no spurious 4 KiB tail count).
        let (large_proxy, large_file) = open_named(&fixture, "large").await;
        let large_bytes = FLUSH_BATCH_SIZE as usize + ps;
        file::write(&large_proxy, &vec![0x33; large_bytes]).await.unwrap();
        large_file.handle().flush(FlushType::Sync).await.unwrap();
        assert_eq!(read_stat(&store, "initial_large").await, 1);
        assert_eq!(read_stat(&store, "initial_4k").await, 0);
        assert_eq!(read_stat(&store, "initial_small").await, 0);

        // 3. Multi-block file: EOF append (Sync), partial tail-block append (Periodic),
        //    and scattered 4 KiB CoW overwrites (MemoryPressure).
        let (multi_proxy, multi_file) = open_named(&fixture, "multi").await;
        file::write(&multi_proxy, &vec![0x44; 2 * ps]).await.unwrap();
        multi_file.handle().flush(FlushType::Sync).await.unwrap();
        assert_eq!(read_stat(&store, "initial_small").await, 1);

        // Pure EOF append of 1000 bytes past block-aligned 8 KiB -> `eof_append_4k` + `sync`.
        file::write(&multi_proxy, &vec![0x55; 1000]).await.unwrap();
        multi_file.handle().flush(FlushType::Sync).await.unwrap();
        assert_eq!(read_stat(&store, "eof_append_4k").await, 1);
        assert_eq!(read_stat(&store, "sync_small_appends").await, 1);

        // Partial tail-block append of 500 bytes inside page 2 (8192..12288), flushed through
        // `FxVolume::flush_periodic` -> `tail_append_4k` + `periodic_small_appends`.
        file::write(&multi_proxy, &vec![0x66; 500]).await.unwrap();
        BackgroundFlushTarget::flush_periodic(fixture.volume().volume().as_ref()).await;
        assert_eq!(read_stat(&store, "tail_append_4k").await, 1);
        assert_eq!(read_stat(&store, "periodic_small_appends").await, 1);

        // Overwrite page 0 (0..4096) without growing file -> `overwrite_4k` + `pressure`.
        multi_proxy.seek(fio::SeekOrigin::Start, 0).await.unwrap().unwrap();
        file::write(&multi_proxy, &vec![0x77; 100]).await.unwrap();
        multi_file.handle().minimize_memory().await.unwrap();
        assert_eq!(read_stat(&store, "overwrite_4k").await, 1);
        assert_eq!(read_stat(&store, "pressure_small_overwrites").await, 1);

        // 4. Interleaved CoW and Overwrite batches spanning > FLUSH_BATCH_SIZE each:
        //    [0..516 KiB) is CoW and [516 KiB..1032 KiB) is preallocated Overwrite. `FlushBatches`
        //    emits `[Cow(0..512K), Overwrite(516K..1028K), Cow(512K..516K), Overwrite(1028K..1032K)]`;
        //    both runs must coalesce across the interleaved batches into 1 `overwrite_large`
        //    (since `allocate` already set file size to 1032 KiB) and 1 `overwrite_mode_runs`,
        //    with zero spurious 4 KiB counts.
        let (mixed_proxy, mixed_file) = open_named(&fixture, "mixed").await;
        let run_len = FLUSH_BATCH_SIZE + ps as u64;
        mixed_proxy
            .allocate(run_len, run_len, fio::AllocateMode::empty())
            .await
            .unwrap()
            .map_err(zx::Status::err_from_raw)
            .unwrap();
        file::write(&mixed_proxy, &vec![0x88; (2 * run_len) as usize]).await.unwrap();
        mixed_file.handle().flush(FlushType::Sync).await.unwrap();
        assert_eq!(read_stat(&store, "overwrite_large").await, 1);
        assert_eq!(read_stat(&store, "overwrite_4k").await, 1);
        assert_eq!(read_stat(&store, "sync_small_overwrites").await, 0);
        assert_eq!(read_stat(&store, "overwrite_mode_runs").await, 1);

        for proxy in [small_proxy, large_proxy, multi_proxy, mixed_proxy] {
            close_file_checked(proxy).await;
        }
        drop((small_file, large_file, multi_file, mixed_file, store));
        fixture.close().await;
    }
}
