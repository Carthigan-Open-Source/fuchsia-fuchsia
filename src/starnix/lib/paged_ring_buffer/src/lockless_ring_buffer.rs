// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! This is a lockless ring buffer modeled after https://docs.kernel.org/trace/ring-buffer-design.html
//!
//! See `design.md` for the design.
use fuchsia_rcu::RcuDroppable;
use fuchsia_runtime::vmar_root_self;
use fuchsia_trace;
use shared_buffer::SharedBuffer;
use starnix_logging::{log_error, log_info, log_warn};
use starnix_sync::{LockDepMutex, PerfRingBufferStateLock};
use starnix_types::PAGE_SIZE;
use starnix_uapi::errors::Errno;
use starnix_uapi::{errno, error, from_status_like_fdio};
use std::mem::MaybeUninit;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::tail_val::{AtomicTailVal, TailVal};

/// Callback passed to `OutputBuffer::write_each()`. Matches starnix_core's `OutputBufferCallback`.
pub type OutputBufferCallback<'a> = dyn FnMut(&mut [MaybeUninit<u8>]) -> Result<usize, Errno> + 'a;

/// The subset of starnix_core's `OutputBuffer` that `LocklessRingBuffer::read()` uses.
pub trait OutputBuffer {
    /// Returns the number of bytes that can still be written.
    fn available(&self) -> usize;
    /// Calls `callback` with each writable segment, and returns the number of bytes written.
    fn write_each(&mut self, callback: &mut OutputBufferCallback<'_>) -> Result<usize, Errno>;
}

struct Node {
    // page_data is the memory view for this page.
    page_data: SharedBuffer,
    // next and prev are pointers to the next and previous nodes.
    // creating a linked list of pages.
    next: AtomicUsize,
    prev: AtomicUsize,
    // Offset of the next free byte in `page_data`, with `WRITE_OFFSET_SEALED_BIT` set once the page
    // is sealed. Writers claim space with a CAS in `try_reserve_on_page()`, `finalize_and_leave()`
    // seals the page, and resetting the page for reuse stores `PAGE_HEADER_SIZE`, which also
    // unseals it.
    //
    // Memory ordering: every access is Relaxed. A claim and the seal are both read-modify-writes,
    // and each read-modify-write reads the last value before it in this field's modification
    // order, whatever the memory ordering. A plain load has no such guarantee and can return an
    // older value.
    //
    // Synchronizes with: nothing.
    //
    // Data ordering: no other data is published through this field. Records and `data_size`
    // reach the reader through `active_writers` (see `ActiveWriter::finalize_and_leave()`). The
    // plain load in `try_reserve_on_page()` can return an older claim from the same use of the
    // page. The claim CAS then fails and returns the current value. The load must not return a
    // value from before the page's last reset, which the steps below rule out.
    //
    // A writer on a recycled page must see the page's reset. If its load in
    // `try_reserve_on_page()` returned the offset from the page's last use, the writer could
    // treat the page as full and finalize it:
    //
    //   1. Thread T, in `swap_reader_page()` or `try_overwrite_head_page()`, resets
    //      `write_offset` to `PAGE_HEADER_SIZE`.
    //   2. Thread T: `active_writers.store(PAGE_ACTIVE_BIT, Release)`.
    //   3. Writer W, in `reserve()`: its Acquire increment of `active_writers` reads the value
    //      stored in step 2, or a later value in the release sequence that step 2 heads.
    //   4. Writer W, in `try_reserve_on_page()`: `write_offset.load(Relaxed)`.
    //
    // Step 3 reads from the release sequence of step 2, so step 2 synchronizes with step 3. Then
    // step 1 happens before step 4, so by coherence step 4 returns the reset value or a later
    // one. Therefore Relaxed is enough for the resets and the load.
    //
    // Step 3 cannot read a value from before step 2. That would mean W joined the page's
    // previous use and step 2 then overwrote W's count, which the invariant at the join in
    // `reserve()` rules out.
    // `enable()` uses `ref_count` in place of `active_writers`: it resets every page before its
    // Release store of `ref_count`, and `reserve()` increments `ref_count` with Acquire, so a
    // writer that enters after `enable()` synchronizes with that store.
    write_offset: AtomicUsize,
    // Number of active writers currently reserving or writing to this page.
    active_writers: AtomicUsize,
}

// SAFETY: Dropping a `Node` drops only atomics and `page_data`. Dropping a `SharedBuffer` issues a
// release fence, which only orders this thread's earlier writes before its later atomic stores, so
// running it from an RCU callback could in general weaken synchronization. Nothing relies on this
// fence here: the pages live in a VMO private to this process, every cross-thread publication of
// page contents goes through explicit atomics (see `active_writers` and `write_offset`), and the
// nodes are only dropped with their `LocklessRingBuffer`, once nothing can access the pages.
unsafe impl RcuDroppable for Node {}

const FLAG_MASK: usize = 0b11 << 62;
// Normal link between pages in the circular list.
const FLAG_NORMAL: usize = 0b00 << 62;
// Marks the link pointing to the head page (the oldest page with data).
const FLAG_HEADER: usize = 0b01 << 62;
// Set on a head link while its holder, the reader or an overwriting writer, moves the head.
const FLAG_UPDATE: usize = 0b10 << 62;

// The highest bit (bit 63) of `active_writers` is used as a flag indicating if the page is active.
// When the page is finalized, this bit is cleared to 0.
const PAGE_ACTIVE_BIT: usize = 1 << 63;
// The second highest bit (bit 62) of `active_writers` is used to coordinate/claim finalization.
const PAGE_FINALIZED_BIT: usize = 1 << 62;
const FLAGS_MASK: usize = PAGE_ACTIVE_BIT | PAGE_FINALIZED_BIT;
const ACTIVE_WRITERS_MASK: usize = !FLAGS_MASK;

// Bit 63 of `write_offset` marks the page as sealed: it accepts no new reservations.
// `ActiveWriter::finalize_and_leave()` sets this bit in the same read-modify-write that reads the
// page's final offset, and `try_reserve_on_page()` rejects a sealed page. Offsets never exceed
// `PAGE_SIZE`, so they never reach this bit.
//
// Ftrace closes the same window differently. The writer that does not fit overshoots `write`
// with `local_add_return()`, and `rb_reset_tail()` pads the rest of the page and leaves `write`
// at the end of the page, so that no later writer can slip in. Claims here are a bounded CAS that
// never overshoots, so the page needs an explicit marker. `Node::unsealed()` plays the role of
// ftrace's `RB_WRITE_MASK`.
const WRITE_OFFSET_SEALED_BIT: usize = 1 << 63;

/// Encodes a `TIME_STAMP` record that sets the absolute time of the record after it to
/// `ts_nanos`. The low 27 bits go in the header's time delta field and the rest in the next u32.
/// This is the layout Linux 4.17+ writes and Perfetto's `CpuReader::ParsePagePayload` reads.
fn encode_time_stamp(ts_nanos: u64) -> [u8; LocklessRingBuffer::TIME_STAMP_RECORD_SIZE] {
    // Saturate, so that a timestamp too large for 59 bits can't wrap to a smaller one.
    let ts_nanos = ts_nanos.min(LocklessRingBuffer::MAX_TIME_STAMP_NANOS);
    let low = (ts_nanos & LocklessRingBuffer::MAX_TIME_DELTA_NANOS) as u32;
    let high = (ts_nanos >> LocklessRingBuffer::TIME_DELTA_BITS) as u32;
    let header = (low << LocklessRingBuffer::TYPE_OR_LENGTH_BITS)
        | LocklessRingBuffer::RINGBUF_TYPE_TIME_STAMP;
    let mut bytes = [0u8; LocklessRingBuffer::TIME_STAMP_RECORD_SIZE];
    bytes[0..4].copy_from_slice(&header.to_le_bytes());
    bytes[4..8].copy_from_slice(&high.to_le_bytes());
    bytes
}

// When yielding under high contention, if we busy-spin we risk priority inversion and CPU starvation
// of preempted writers. Sleeping for 50 microseconds gives the OS scheduler sufficient window (accounting
// for 2-5us context switch overhead and 15-30us thread execution time) to reschedule and execute the
// preempted writer so it can release its reservation.
const SPIN_SLEEP_DURATION: std::time::Duration = std::time::Duration::from_micros(50);

// When progressive sleep is triggered (exceeding 1000 yields), we back off with a 10 milliseconds sleep.
// This is a robust scheduling window to guarantee that Zircon schedules the preempted writer thread
// to complete its commit/release logic.
const PROGRESSIVE_SLEEP_DURATION: std::time::Duration = std::time::Duration::from_millis(10);

impl Node {
    /// Returns the byte offset in a raw `write_offset` value, without `WRITE_OFFSET_SEALED_BIT`.
    fn unsealed(raw_write_offset: usize) -> usize {
        raw_write_offset & !WRITE_OFFSET_SEALED_BIT
    }

    fn get_index(val: usize) -> usize {
        val & !FLAG_MASK
    }
    fn get_flags(val: usize) -> usize {
        val & FLAG_MASK
    }
    fn make_val(index: usize, flags: usize) -> usize {
        index | flags
    }

    /// Joins the page if it is open for joins. Otherwise returns the `PageClosed` that
    /// `advance_to_next_page()` requires.
    fn try_join(&self) -> Result<ActiveWriter<'_>, PageClosed> {
        // Relaxed: nothing is read through this value. If the page is closed and this writer
        // then moves the tail, its Release CAS of `tail_page` orders this read before any later
        // take or drop.
        let mut old_writers = self.active_writers.load(Ordering::Relaxed);
        loop {
            // A writer may join a page with `PAGE_FINALIZED_BIT` set while `PAGE_ACTIVE_BIT` is
            // still set, a page whose close is claimed but not yet published. The seal in
            // `finalize_and_leave()` then either includes the writer's claim in `data_size` or
            // rejects it, and the join holds off the take or drop until the writer leaves.
            if old_writers & PAGE_ACTIVE_BIT == 0 {
                return Err(PageClosed(()));
            }
            // Acquire on success: synchronizes-with the Release store of `PAGE_ACTIVE_BIT` in
            // `swap_reader_page()` or `try_overwrite_head_page()` that reset the page, so this
            // writer sees the resets of `write_offset` and `data_size`, as `Node::write_offset`
            // describes.
            // No Release: nothing is published yet, and Release would not order the `tail_page`
            // load in `reserve()`. Relaxed on failure: as for the load above.
            match self.active_writers.compare_exchange_weak(
                old_writers,
                old_writers + 1,
                Ordering::Acquire,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Ok(ActiveWriter(self)),
                Err(actual) => old_writers = actual,
            }
        }
    }
}

/// A writer's join on a page, from `Node::try_join()`. Dropping it leaves the page, so every
/// join is left exactly once. A `Reservation` holds it until the record is committed.
struct ActiveWriter<'a>(&'a Node);

impl ActiveWriter<'_> {
    /// Seals `write_offset`, writes the data size to the page header, and leaves the page.
    ///
    /// The join keeps the page from being dropped or reset while this writes `page_data`. The
    /// caller's `ref_count` reference keeps `disable()` from freeing the memory.
    fn finalize_and_leave(self) -> PageClosed {
        let node = self.0;
        // Claim the right to close this page. A thread that loses the claim returns with no side
        // effects. A reset clears `PAGE_FINALIZED_BIT`, but this writer's join holds off resets.
        //
        // Relaxed: only the atomicity of the read-modify-write is needed.
        // - No Acquire: this writer's Acquire join already synchronizes with the store that reset
        //   the page (or with `enable()` through `ref_count`), so the `data_size` write below
        //   follows the reset's clear. No edge from other writers is needed either: the seal is
        //   a read-modify-write, so it reads every earlier claim (see `Node::write_offset`).
        // - No Release: no thread reads data through this value.
        let old_val = node.active_writers.fetch_or(PAGE_FINALIZED_BIT, Ordering::Relaxed);
        if old_val & PAGE_FINALIZED_BIT != 0 {
            return PageClosed(());
        }

        // Seal `write_offset` and read the final offset in the same read-modify-write. Every
        // claim in `try_reserve_on_page()` that comes before this RMW in `write_offset`'s
        // modification order is included in the offset, and every claim after it reads the
        // sealed bit and fails. Relaxed: see `Node::write_offset`.
        let write_offset =
            Node::unsealed(node.write_offset.fetch_or(WRITE_OFFSET_SEALED_BIT, Ordering::Relaxed));

        debug_assert!(
            (LocklessRingBuffer::PAGE_HEADER_SIZE..=(*PAGE_SIZE) as usize).contains(&write_offset)
        );
        let data_size = write_offset - LocklessRingBuffer::PAGE_HEADER_SIZE;
        node.page_data
            .write_at(LocklessRingBuffer::DATA_SIZE_OFFSET, &(data_size as u64).to_le_bytes());

        // Clear `PAGE_ACTIVE_BIT` to publish the completed page.
        // - Release: orders the `data_size` write above before this store. The reader's Acquire
        //   load of `active_writers` in `swap_reader_page()` waits until `PAGE_ACTIVE_BIT` is clear
        //   and the writer count is 0. Every later change to `active_writers` is a read-modify-write
        //   (a writer's `fetch_sub` when its `ActiveWriter` drops), so the value the reader sees
        //   belongs to the release sequence headed by this `fetch_and`. The reader therefore
        //   synchronizes with this `fetch_and`, and sees `data_size`. This writer's Release
        //   `fetch_sub`, when `self` drops below, also publishes it.
        //   Likewise, each writer's Release `fetch_sub` heads a release sequence that the reader's
        //   load reads from, so the reader also sees every record.
        node.active_writers.fetch_and(!PAGE_ACTIVE_BIT, Ordering::Release);
        PageClosed(())
    }
}

impl Drop for ActiveWriter<'_> {
    fn drop(&mut self) {
        // Release: orders this writer's record writes before the decrement.
        // - The reader's Acquire load in `swap_reader_page()` reads this decrement or a later
        //   value in its release sequence, so it sees the records.
        // - A page is reset only after an Acquire load, by the reader or by an overwriting
        //   writer, shows the page closed with no writers. `enable()` resets only after
        //   `ref_count` drains. So no record write lands on the page's next use.
        self.0.active_writers.fetch_sub(1, Ordering::Release);
    }
}

/// Proof token showing that the caller found a page closed to new claims because
/// `Node::try_join()` refused the page or `ActiveWriter::finalize_and_leave()` closed the page.
/// `advance_to_next_page()` and `move_tail_to_free_page()` require a `PageClosed` value, so the
/// tail moves off a page only after a writer or the reader has closed that page.
#[derive(Debug)]
struct PageClosed(());

/// Test-only hooks that run code at chosen points inside the ring buffer, so a test can force
/// an interleaving that another thread would otherwise have to hit by chance.
#[cfg(test)]
mod test_hooks {
    use super::LocklessRingBuffer;
    use std::cell::RefCell;

    /// Points in `reserve()`, `try_reserve_on_page()`, `try_overwrite_head_page()`,
    /// `try_close_and_advance_tail()`, and `swap_reader_page()` where a test can run code, to
    /// force an interleaving that another thread would otherwise have to hit by chance.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum TestHook {
        /// In `try_reserve_on_page()`, after the claim is sized and before its CAS.
        BeforeClaim,
        /// In `try_reserve_on_page()`, after the claim CAS succeeds and before the record is
        /// stamped.
        AfterClaim,
        /// In `reserve()` and `try_close_and_advance_tail()`, after `try_join()` succeeds and
        /// before the `tail_page` re-check.
        AfterJoin,
        /// In `try_close_and_advance_tail()`, after the last `tail_page` check and before the
        /// `tail_node.next` load.
        BeforeCloseNextLoad,
        /// In `try_overwrite_head_page()`, before the lock CAS on `tail_node.next`.
        BeforeOverwriteLock,
        /// In `try_overwrite_head_page()`, after the unlock of `tail_node.next` and before the
        /// `FLAG_HEADER` store that publishes the new head link.
        BeforeOverwritePublish,
        /// In `swap_reader_page()`, after `head_page` is loaded and before `tail_page` is loaded.
        AfterHeadLoad,
        /// In `swap_reader_page()`, after the checks before the lock and before taking it.
        BeforeSwapLock,
        /// In `swap_reader_page()`, after the reader page is linked in and before `head_page` is
        /// stored.
        BeforeHeadPageStore,
    }

    thread_local! {
        /// The hook armed by `set_test_hook()`. It is thread-local, so tests that run in parallel
        /// don't see each other's hooks.
        static TEST_HOOK: RefCell<Option<(TestHook, Box<dyn FnOnce(&LocklessRingBuffer)>)>> =
            const { RefCell::new(None) };
    }

    /// Disarms the test hook when dropped, so a hook that a test armed but never reached does not
    /// fire in a later test that runs on the same thread.
    #[must_use = "the hook is disarmed when the guard is dropped"]
    pub(super) struct TestHookGuard;

    impl Drop for TestHookGuard {
        fn drop(&mut self) {
            TEST_HOOK.with(|h| *h.borrow_mut() = None);
        }
    }

    /// Arms `hook` to run once, on this thread, the next time it reaches `point`, until the returned
    /// guard is dropped.
    pub(super) fn set_test_hook(
        point: TestHook,
        hook: impl FnOnce(&LocklessRingBuffer) + 'static,
    ) -> TestHookGuard {
        TEST_HOOK.with(|h| {
            assert!(h.replace(Some((point, Box::new(hook)))).is_none(), "test hook already armed");
        });
        TestHookGuard
    }

    /// Returns whether a hook is armed on this thread. Tests check that it is not after the code
    /// under test runs, which shows that the hook fired.
    pub(super) fn test_hook_is_armed() -> bool {
        TEST_HOOK.with(|h| h.borrow().is_some())
    }

    /// Runs and disarms the hook armed for `point`, if any. The hook is disarmed before it runs, so
    /// it can call back into `buffer`.
    pub(super) fn run_test_hook(point: TestHook, buffer: &LocklessRingBuffer) {
        let hook = TEST_HOOK.with(|h| {
            let mut h = h.borrow_mut();
            if h.as_ref().is_some_and(|(p, _)| *p == point) { h.take() } else { None }
        });
        if let Some((_, hook)) = hook {
            hook(buffer);
        }
    }
}

// We are only 64 bit today, but make it easy to find this assumption if we go to a smaller arch.
static_assertions::const_assert!(std::mem::size_of::<usize>() == 8);

// Bit 63: Set when the ring is enabled for writes (`enable()` sets, `disable()` clears).
const RING_ENABLED_BIT: usize = 1 << 63;
// Bit 62: Set when the backing VMO is sized to capacity and initialized for `read()`.
// Remains set after `disable()` when unread records exist so `read()` can drain them,
// and is cleared when `disable()` or a post-drain `read()` shrinks an empty disabled ring.
const RING_READABLE_BIT: usize = 1 << 62;
// Bit 61: Set while the single active `read()` call (serialized by `reader_active`) is
// accessing the ring and backing VMO. Kept separate from `ACTIVE_RESERVATIONS_MASK` so
// concurrent `read()` calls never delay `disable()`'s active-writer drain.
const RING_READER_REF_BIT: usize = 1 << 61;
// Bits 0..61: Count of in-flight writer `Reservation`s (`reserve()` through `commit()`/drop).
const ACTIVE_RESERVATIONS_MASK: usize = (1 << 61) - 1;

/// Owns the root VMAR mapping backing a [`LocklessRingBuffer`] and unmaps it on drop.
struct VmarMapping(SharedBuffer);

// SAFETY: `VmarMapping::drop` only unmaps the buffer from the process root VMAR via a
// non-blocking syscall with no thread-local affinity. Dropping the inner `SharedBuffer` then
// issues a release fence. Nothing relies on that fence (see the `RcuDroppable` impl for `Node`),
// and it runs after the memory is unmapped, so it cannot order any access to the buffer.
unsafe impl RcuDroppable for VmarMapping {}

impl std::ops::Deref for VmarMapping {
    type Target = SharedBuffer;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Drop for VmarMapping {
    fn drop(&mut self) {
        let (ptr, len) = self.0.as_ptr_len();
        // SAFETY: The mapping was created in `LocklessRingBuffer::new` and is valid for this
        // lifetime. We are freeing it now because the object is being destroyed. The nodes'
        // `SharedBuffer`s that point into the mapping have already been dropped, since
        // `LocklessRingBuffer` declares `nodes` before `mapping`.
        unsafe {
            let _ = vmar_root_self().unmap(ptr as usize, len);
        }
    }
}

#[derive(RcuDroppable)]
pub struct LocklessRingBuffer {
    vmo: zx::Vmo,
    // linked list of pages that represent the ring, backed by the mapping (and the vmo).
    // Declared before `mapping` so that the nodes' `SharedBuffer`s, which point into the mapping,
    // are dropped before it is unmapped.
    nodes: Vec<Node>,
    mapping: VmarMapping,
    // The page where to read the data from the ring.
    head_page: AtomicUsize,
    // The page where writes add to the ring, tagged with a generation. See `TailVal`.
    tail_page: AtomicTailVal,

    // A page used by the reader of the ring.
    reader_page: AtomicUsize,

    // Bit 63 (`RING_ENABLED_BIT`): set when open for new writer reservations.
    // Bit 62 (`RING_READABLE_BIT`): set when backing VMO is sized to capacity for `read()`.
    // Bit 61 (`RING_READER_REF_BIT`): set while the single active `read()` accesses the VMO.
    // Bits 0..61 (`ACTIVE_RESERVATIONS_MASK`): count of active writer reservations.
    ref_count: AtomicUsize,
    // True indicates drop old pages to write new data when the ring is full. If false, writes fail until
    // the data is read, effectively dropping new data and keeping the old data.
    overwrite: bool,
    // Number of dropped pages when overwrite is true.
    dropped_pages: std::sync::atomic::AtomicU64,
    // Used to calculate the delta from the last event. Since this is written to by multiple threads,
    // we keep an atomic value for this.
    prev_timestamp: std::sync::atomic::AtomicU64,
    // The async trace event ID for write events.
    write_event_async_id: fuchsia_trace::Id,
    // Tracks whether a reader is currently active, used to validate that concurrent reads
    // on a single ring buffer are not supported and do not happen. This can be removed if we
    // are convinced it is not necessary.
    reader_active: std::sync::atomic::AtomicBool,
    // Mutex to serialize `enable()`, `disable()`, and shrinking an empty disabled VMO in `read()`.
    // Writers never acquire this lock, and `read()` only acquires it after observing a disabled,
    // writer-free, empty ring (`ref_count == RING_READABLE_BIT && is_empty_without_writers()`), so
    // `read()` never blocks behind active writers during `disable()` or locks on non-final pages.
    // It holds the start time of the current session.
    state_mutex: LockDepMutex<zx::BootInstant, PerfRingBufferStateLock>,
}
impl LocklessRingBuffer {
    // This is an Ftrace page header consisting of a u64 timestamp at offset 0 and a u64 data size at offset 8.
    pub const PAGE_HEADER_SIZE: usize = 16;

    /// Offset in the page header of the u64 data size (the ftrace `commit` field): the number
    /// of record bytes after the header.
    pub const DATA_SIZE_OFFSET: usize = 8;

    // An ftrace record header is a u32: the low `TYPE_OR_LENGTH_BITS` hold `type_or_length`, and
    // the high `TIME_DELTA_BITS` hold the time delta from the previous record, in nanoseconds.

    /// The number of low bits of an ftrace record header that hold `type_or_length`.
    pub const TYPE_OR_LENGTH_BITS: u32 = 5;
    /// The number of high bits of an ftrace record header that hold the time delta. A `TIME_STAMP`
    /// record puts the low `TIME_DELTA_BITS` of its time there.
    pub const TIME_DELTA_BITS: u32 = 27;
    /// The largest time delta, in nanoseconds, that a record header holds.
    pub const MAX_TIME_DELTA_NANOS: u64 = (1 << Self::TIME_DELTA_BITS) - 1;
    /// The `type_or_length` of a `TIME_STAMP` record (`RINGBUF_TYPE_TIME_STAMP` in Linux
    /// include/linux/ring_buffer.h).
    pub const RINGBUF_TYPE_TIME_STAMP: u32 = 31;
    /// The size of a `TIME_STAMP` record: the header and a u32 with the high bits of the time.
    pub const TIME_STAMP_RECORD_SIZE: usize = 8;
    // The largest time a `TIME_STAMP` record holds: 27 bits in the header and 32 in the next u32.
    const MAX_TIME_STAMP_NANOS: u64 = (1 << (Self::TIME_DELTA_BITS + u32::BITS)) - 1;

    /// Creates a new LocklessRingBuffer.
    /// size_bytes: Size of the ring buffer. Must be at least PAGE_SIZE * 3 and will be rounded up to a multiple of PAGE_SIZE.
    /// overwrite: If true, old pages will be dropped when the ring is full. If false, writes will fail until the data is read.
    /// write_event_async_id: The async trace event ID for write events.
    pub fn new(
        size_bytes: usize,
        overwrite: bool,
        write_event_async_id: fuchsia_trace::Id,
    ) -> Result<Self, Errno> {
        let requested_pages = size_bytes.div_ceil((*PAGE_SIZE) as usize);
        // 3 pages are needed, 1 for the read page, 1 for head, and one to swap.
        let pages = std::cmp::max(3, requested_pages);
        let total_nodes = pages;
        // Every node index must fit in the index field of `tail_page`.
        if total_nodes > TailVal::MAX_NODES {
            return error!(ENOMEM);
        }
        let capacity = total_nodes * (*PAGE_SIZE) as usize;

        // Create VMO
        let vmo = starnix_logging::with_zx_name(
            zx::Vmo::create_with_opts(zx::VmoOptions::RESIZABLE, capacity as u64)
                .map_err(|_| errno!(ENOMEM))?,
            b"starnix:tracefs",
        );
        // Map VMO
        let addr = vmar_root_self()
            .map(0, &vmo, 0, capacity, zx::VmarFlags::PERM_READ | zx::VmarFlags::PERM_WRITE)
            .map_err(|e| from_status_like_fdio!(e))?;
        // SAFETY: The address returned by `vmar.map` is valid for `capacity` bytes.
        let mapping = VmarMapping(unsafe { SharedBuffer::new(addr as *mut u8, capacity) });

        // Create nodes
        let mut nodes = Vec::with_capacity(total_nodes);
        let base_ptr = addr as *mut u8;
        for i in 0..total_nodes {
            // SAFETY: `base_ptr` points to a valid mapping of size `capacity`.
            // `i * PAGE_SIZE` is within the bounds of this mapping since `i < total_nodes`.
            // The memory range `[page_ptr, page_ptr + PAGE_SIZE)` is valid and mapped.
            let page_ptr = unsafe { base_ptr.add(i * (*PAGE_SIZE) as usize) };

            nodes.push(Node {
                // SAFETY: `page_ptr` is in bounds of the mapped region and valid for `PAGE_SIZE` bytes.
                page_data: unsafe { SharedBuffer::new(page_ptr, (*PAGE_SIZE) as usize) },
                next: AtomicUsize::new(0),
                prev: AtomicUsize::new(0),
                write_offset: AtomicUsize::new(LocklessRingBuffer::PAGE_HEADER_SIZE),
                // Initialize active_writers to PAGE_ACTIVE_BIT, with no writers, since the page is
                // active.
                active_writers: AtomicUsize::new(PAGE_ACTIVE_BIT),
            });
        }
        // Link first `pages - 1` nodes in a circle. The last page is reserved for the reader initialization.
        let circle_size = pages - 1;
        for i in 0..circle_size {
            let next_idx = (i + 1) % circle_size;
            let prev_idx = (i + circle_size - 1) % circle_size;
            nodes[i].next.store(Node::make_val(next_idx, FLAG_NORMAL), Ordering::Relaxed);
            nodes[i].prev.store(Node::make_val(prev_idx, FLAG_NORMAL), Ordering::Relaxed);
        }
        // Initialize the reader page, mark head page (node 0).
        nodes[circle_size - 1].next.store(Node::make_val(0, FLAG_HEADER), Ordering::Relaxed);
        // Initialize reader page pointers to point to the head page and its predecessor
        nodes[pages - 1].next.store(Node::make_val(0, FLAG_NORMAL), Ordering::Relaxed);
        nodes[pages - 1]
            .prev
            .store(Node::make_val(circle_size - 1, FLAG_NORMAL), Ordering::Relaxed);
        // Initialize reader page size to 0
        nodes[pages - 1]
            .page_data
            .write_at(LocklessRingBuffer::DATA_SIZE_OFFSET, &0u64.to_le_bytes());
        let now = zx::BootInstant::get();
        let buffer = Self {
            vmo,
            mapping,
            nodes,
            head_page: AtomicUsize::new(0),
            tail_page: AtomicTailVal::new(TailVal::INITIAL),
            reader_page: AtomicUsize::new(pages - 1),

            ref_count: AtomicUsize::new(RING_ENABLED_BIT | RING_READABLE_BIT),
            overwrite,
            dropped_pages: std::sync::atomic::AtomicU64::new(0),
            prev_timestamp: std::sync::atomic::AtomicU64::new(now.into_nanos() as u64),
            write_event_async_id,
            reader_active: std::sync::atomic::AtomicBool::new(false),
            state_mutex: LockDepMutex::new(now),
        };
        Ok(buffer)
    }
    #[cfg(test)]
    fn dropped_pages(&self) -> u64 {
        self.dropped_pages.load(Ordering::Relaxed)
    }
}
// Debugging support for detecting live locks. Consider removing once
// the ring has baked for some time.
#[derive(Default, Debug)]
struct YieldTracker {
    /// Number of times we yielded because the next page was being updated by the reader.
    update_flag: u64,
    /// Number of times we yielded because the page to overwrite still had active writers.
    node_match: u64,
    /// Number of times we yielded because we failed to lock the head page for overwrite.
    head_lock: u64,
}
impl YieldTracker {
    fn total(&self) -> u64 {
        self.update_flag + self.node_match + self.head_lock
    }

    /// Yields or sleeps progressively based on the total retry count.
    fn yield_or_sleep(&self) {
        let total = self.total();
        if total > 1000 {
            std::thread::sleep(PROGRESSIVE_SLEEP_DURATION);
        } else if total > 100 {
            std::thread::sleep(SPIN_SLEEP_DURATION);
        } else {
            std::thread::yield_now();
        }
    }
}

/// Represents a reserved region of the ring buffer that is allocated, but not committed yet.
pub struct Reservation<'a> {
    pub offset: usize,
    pub node_idx: usize,
    pub size: usize,
    /// See `header_time_delta()`.
    header_time_delta: u32,
    buffer: &'a LocklessRingBuffer,
    /// The join on page `node_idx`. Taken, which leaves the page, on release.
    writer: Option<ActiveWriter<'a>>,
    committed: bool,
}

impl<'a> Reservation<'a> {
    /// Returns the value, in nanoseconds, for the time delta field of the record header written
    /// into this reservation. It is at most `MAX_TIME_DELTA_NANOS`. It is 0 when a `TIME_STAMP`
    /// record written before the reservation carries the record's absolute time, and for the
    /// first record on a page, whose time the page header carries.
    pub fn header_time_delta(&self) -> u32 {
        self.header_time_delta
    }

    pub fn write_at(&self, rel_offset: usize, data: &[u8]) {
        assert!(rel_offset + data.len() <= self.size, "Write exceeds reservation size");
        self.buffer.mapping.write_at(self.offset + rel_offset, data);
    }

    fn release(&mut self) {
        if self.committed {
            return;
        }

        // Leave the page before the `ref_count` decrement lets `disable()` free the memory.
        drop(self.writer.take());

        self.buffer.ref_count.fetch_sub(1, Ordering::Release);
        self.committed = true;
    }
}

impl<'a> Drop for Reservation<'a> {
    fn drop(&mut self) {
        if !self.committed {
            starnix_logging::log_warn!("LocklessRingBuffer: Reservation dropped without commit");
        }
        self.release();
    }
}

impl<'a> std::fmt::Debug for Reservation<'a> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Reservation")
            .field("offset", &self.offset)
            .field("node_idx", &self.node_idx)
            .field("size", &self.size)
            .field("header_time_delta", &self.header_time_delta)
            .field("committed", &self.committed)
            .finish()
    }
}
#[derive(Debug, PartialEq, Eq)]
enum AdvanceResult {
    /// The tail page has been successfully advanced or transitioned.
    Advanced,
    /// Failed to advance due to transient contention. The caller should yield and retry.
    Yielded,
    /// A hard error occurred (e.g. buffer is full and overwrite is disabled).
    Error(Errno),
}

/// A reservation made by `try_reserve_on_page()`.
struct PageReservation {
    /// Offset in the page of the caller's record, after its `TIME_STAMP` record if it has one.
    offset: usize,
    /// The record's time.
    now: zx::BootInstant,
    /// The delta from the previous record, or 0 for the first record on a page.
    delta: zx::Duration<zx::BootTimeline>,
    /// See `Reservation::header_time_delta()`.
    header_time_delta: u32,
}

impl LocklessRingBuffer {
    /// Attempts to reserve space on the current tail page, stamping the record with the time from
    /// `current_boot_time`.
    ///
    /// Returns `Err(())` if the page is full or sealed.
    fn try_reserve_on_page(
        &self,
        tail_node: &Node,
        size: usize,
        current_boot_time: &impl Fn() -> zx::BootInstant,
    ) -> Result<PageReservation, ()> {
        // Atomically reserve space on the page using a bounded CAS loop.
        // By verifying that `WRITE_OFFSET_SEALED_BIT` is not set and that
        // `current_offset + total_size <= PAGE_SIZE` before executing the CAS, we guarantee that
        // failed reservations never advance `write_offset` and that no reservation can succeed
        // after `ActiveWriter::finalize_and_leave()` seals the page. A CAS that loses to the seal
        // returns the sealed value, so the next iteration fails without retrying.
        //
        // A record more than `MAX_TIME_DELTA_NANOS` after the previous one can't store its delta
        // in its header, so a `TIME_STAMP` record goes in front of it, and the claim includes it.
        // Each attempt reads the clock and `prev_timestamp` again, so a writer that lost the CAS
        // after a preemption decides with a current time, not one older than `prev_timestamp`.
        // Relaxed: see `Node::write_offset`.
        let mut current_offset = tail_node.write_offset.load(Ordering::Relaxed);
        let (now_nanos, time_stamp_size) = loop {
            if (current_offset & WRITE_OFFSET_SEALED_BIT) != 0 {
                return Err(());
            }
            let now_nanos = current_boot_time().into_nanos() as u64;
            // Relaxed: only the value is used, to size the claim. See the `debug_assert!` below.
            let prev_estimate = self.prev_timestamp.load(Ordering::Relaxed);
            // The first record on a page takes its time from the page header and never needs a
            // `TIME_STAMP` record, so any `size` that `reserve()` accepts fits on an empty page.
            let time_stamp_size = if current_offset != LocklessRingBuffer::PAGE_HEADER_SIZE
                && now_nanos.saturating_sub(prev_estimate)
                    > LocklessRingBuffer::MAX_TIME_DELTA_NANOS
            {
                LocklessRingBuffer::TIME_STAMP_RECORD_SIZE
            } else {
                0
            };
            let total_size = size + time_stamp_size;
            if current_offset + total_size > (*PAGE_SIZE) as usize {
                return Err(());
            }
            #[cfg(test)]
            test_hooks::run_test_hook(test_hooks::TestHook::BeforeClaim, self);
            match tail_node.write_offset.compare_exchange_weak(
                current_offset,
                current_offset + total_size,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break (now_nanos, time_stamp_size),
                Err(actual) => current_offset = actual,
            }
        };

        #[cfg(test)]
        test_hooks::run_test_hook(test_hooks::TestHook::AfterClaim, self);

        let actual_prev = self.prev_timestamp.fetch_max(now_nanos, Ordering::AcqRel);
        let final_now_nanos = std::cmp::max(now_nanos, actual_prev);
        let now = zx::BootInstant::from_nanos(final_now_nanos as i64);

        // TODO(https://fxbug.dev/566957812): The claim and the `fetch_max` are separate steps, so
        // a writer preempted between them stamps after writers that claimed later. Its time is
        // then their later time, not its own clock read, and `delta_nanos` is measured from the
        // time that the `fetch_max` returns, not from the record before this one on the page. So,
        // by up to how long the writer was preempted, a record without a `TIME_STAMP` record can
        // decode early, a record with one or the first record on a page can decode late, and
        // records can decode out of order along the page.
        // First write on this page. Set timestamp.
        let delta_nanos = if current_offset == LocklessRingBuffer::PAGE_HEADER_SIZE {
            tail_node.page_data.write_at(0, &final_now_nanos.to_le_bytes());
            0
        } else {
            final_now_nanos.saturating_sub(actual_prev)
        };

        let header_time_delta = if time_stamp_size > 0 {
            // The `TIME_STAMP` record carries `final_now_nanos` as the record's absolute time, so
            // the record decodes to that time whatever order concurrent writers finish in. That
            // time can be late, as the TODO above describes. Write the record even if another
            // writer has raised `prev_timestamp` so that the delta would fit: the claimed bytes
            // must hold a valid record.
            tail_node.page_data.write_at(current_offset, &encode_time_stamp(final_now_nanos));
            0
        } else {
            // The `fetch_max` reads a value no older than `prev_estimate` (read-read coherence),
            // and `prev_timestamp` only grows while this thread holds `ref_count`: only `enable()`
            // lowers it, and only when `ref_count` is 0. So `delta_nanos` is at most
            // `now_nanos - prev_estimate`, which needed no `TIME_STAMP` record.
            debug_assert!(
                delta_nanos <= LocklessRingBuffer::MAX_TIME_DELTA_NANOS,
                "delta {delta_nanos} too large"
            );
            delta_nanos.min(LocklessRingBuffer::MAX_TIME_DELTA_NANOS) as u32
        };

        let delta = zx::Duration::from_nanos(delta_nanos as i64);

        Ok(PageReservation {
            offset: current_offset + time_stamp_size,
            now,
            delta,
            header_time_delta,
        })
    }

    /// Drops the head page `nodes[next_idx]`, resets it, and makes `tail_node.next` a normal link,
    /// so the page becomes the free page after the tail. The caller's next pass moves the tail
    /// onto it. The caller loaded `tail_node.next` as `(next_idx, FLAG_HEADER)` after it saw
    /// `tail_page` equal to `tail_val`, which may be stale by now. Returns `Advanced` once the page
    /// is dropped or if `tail_val` is stale, and `Yielded` if the head link is held or the page is
    /// still open or has writers.
    fn try_overwrite_head_page(
        &self,
        tail_node: &Node,
        tail_val: TailVal,
        next_idx: usize,
        yield_tracker: &mut YieldTracker,
    ) -> AdvanceResult {
        let expected_next = Node::make_val(next_idx, FLAG_HEADER);
        let locked_next = Node::make_val(next_idx, FLAG_UPDATE);
        #[cfg(test)]
        test_hooks::run_test_hook(test_hooks::TestHook::BeforeOverwriteLock, self);
        // The overwriter takes the head by setting `FLAG_UPDATE` on `tail_node.next`, the head
        // link, and so becomes the owner in design.md "Moving the head". While the link is
        // `FLAG_UPDATE`, `swap_reader_page()` and writers advancing off `tail_node` yield.
        // Acquire on success: synchronizes-with the Release store of this `FLAG_HEADER` link. The
        // `tail_page` check and the reset below rely on it. No Release: the unlock stores below
        // publish this thread's writes. Relaxed on failure: nothing is read. Strong CAS: a
        // spurious failure would cost a yield.
        if tail_node
            .next
            .compare_exchange(expected_next, locked_next, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            // The overwriter failed to lock the head link. The caller retries after the yield.
            // TODO(https://fxbug.dev/582813155): Drop the record, as design.md
            // "Moving the head" requires.
            yield_tracker.head_lock += 1;
            yield_tracker.yield_or_sleep();
            return AdvanceResult::Yielded;
        }

        // The tail check rejects an overwriter that locked a later use of the link. The lock CAS
        // compares only the link value, which has no generation and recurs each time the ring
        // wraps, while every tail move changes the generation in `tail_page`. While
        // `tail_node.next` is `FLAG_UPDATE`, no thread moves the tail off `tail_node`, so the
        // result holds until the unlock below.
        // Relaxed: coherence is enough. If `tail_val` is from an earlier use of the link:
        //   1. The thread that stored this `FLAG_HEADER` link loaded a newer `tail_page` value
        //      before its Release store.
        //   2. The lock CAS reads that store, so the store synchronizes-with the lock CAS.
        //   3. So the load in step 1 happens-before this load, which returns that value or a
        //      later one.
        // Therefore the check fails.
        if self.tail_page.load(Ordering::Relaxed) != tail_val {
            // Release: passes what this thread acquired through the lock CAS on to the next thread
            // that locks the link.
            tail_node.next.store(expected_next, Ordering::Release);
            return AdvanceResult::Advanced;
        }
        // The overwriter drops the head page only if it is closed with no writers, as design.md
        // "Moving the head" requires. The Relaxed check in `advance_to_next_page()` is only an
        // early exit.
        // Acquire: synchronizes-with each writer's Release `fetch_sub` and the closing writer's
        // Release `fetch_and` in `finalize_and_leave()`, so their page writes happen-before the
        // reset below.
        let head_node = &self.nodes[next_idx];
        if (head_node.active_writers.load(Ordering::Acquire)
            & (PAGE_ACTIVE_BIT | ACTIVE_WRITERS_MASK))
            != 0
        {
            // TODO(https://fxbug.dev/582813155): Drop the record, as design.md requires, instead
            // of yielding and retrying.
            // Release: as for the restore above.
            tail_node.next.store(expected_next, Ordering::Release);
            yield_tracker.node_match += 1;
            yield_tracker.yield_or_sleep();
            return AdvanceResult::Yielded;
        }

        let head_next_val = head_node.next.load(Ordering::Acquire);
        let head_next_idx = Node::get_index(head_next_val);
        // The head link points at `head_node`, and this thread holds it, so `head_node.next` is
        // `FLAG_NORMAL`. No thread CASes a `FLAG_NORMAL` link, so the plain `FLAG_UPDATE` store
        // below takes the lock on `head_node.next`.
        debug_assert_eq!(Node::get_flags(head_next_val), FLAG_NORMAL);

        // The overwriter resets `head_node` before the unlock below links it in, so the page is
        // reset before the tail can reach it.
        head_node.page_data.write_at(LocklessRingBuffer::DATA_SIZE_OFFSET, &0u64.to_le_bytes());
        // Relaxed: see `Node::write_offset`.
        head_node.write_offset.store(LocklessRingBuffer::PAGE_HEADER_SIZE, Ordering::Relaxed);
        // Release: publishes the resets of `write_offset` and `data_size` to a writer whose join
        // increment in `reserve()` reads this store.
        head_node.active_writers.store(PAGE_ACTIVE_BIT, Ordering::Release);

        // The overwriter holds `head_node.next` as `FLAG_UPDATE` until the publish below. After
        // the unlock of `tail_node.next`, writers can move the tail onto `head_node`. A writer
        // advancing off `head_node` then sees `FLAG_UPDATE` and yields. With `FLAG_NORMAL`, it
        // would move the tail onto `nodes[head_next_idx]`, the head page, which holds unread data.
        // Relaxed: the Release stores below publish this store. A thread that reaches `head_node`
        // through one of them sees `FLAG_UPDATE`, not the old `FLAG_NORMAL` link.
        head_node.next.store(Node::make_val(head_next_idx, FLAG_UPDATE), Ordering::Relaxed);

        // Release: a reader whose Acquire `head_page` load in `swap_reader_page()` reads this store
        // synchronizes-with this thread, so the reader's `tail_page` load returns `tail_val` or a
        // later value. This thread saw the tail on `nodes[head_next_idx]` or past it, as the
        // comment at that `tail_page` load requires.
        self.head_page.store(head_next_idx, Ordering::Release);

        // The overwriter links `head_node` in as a free page and leaves the tail on `tail_node`.
        // The writer's next pass moves the tail onto `head_node` in `advance_to_next_page()`, as
        // design.md "Moving the head" describes.
        // Release: a writer whose Acquire load of `tail_node.next` reads this store sees the reset
        // of `head_node` and the stores above. A reader whose failed lock CAS reads this store sees
        // the `head_page` store above.
        tail_node.next.store(Node::make_val(next_idx, FLAG_NORMAL), Ordering::Release);
        #[cfg(test)]
        test_hooks::run_test_hook(test_hooks::TestHook::BeforeOverwritePublish, self);

        // The overwriter publishes the new head link. Release: a thread whose lock CAS reads this
        // store synchronizes-with this thread, so it sees the `head_page` store above, and its
        // tail check under the lock returns `tail_val` or a later value. A thread that last saw
        // the tail on `head_node` during an earlier use of `head_node` holds an older generation,
        // so its check fails.
        head_node.next.store(Node::make_val(head_next_idx, FLAG_HEADER), Ordering::Release);

        self.dropped_pages.fetch_add(1, Ordering::Relaxed);
        fuchsia_trace::async_instant!(
            self.write_event_async_id,
            "starnix:trace_meta",
            "page dropped"
        );
        AdvanceResult::Advanced
    }

    /// Moves the tail to the next page, first dropping the head page if the ring is full and
    /// overwrite is enabled. Returns at once if `tail_val` is stale.
    ///
    /// The caller found `tail_node` closed: `try_join()` saw `PAGE_ACTIVE_BIT` clear, or its
    /// claim failed and it called `finalize_and_leave()`. The closing writer may still be
    /// writing. Its join keeps the page from being taken or reset, so this function does not
    /// wait for it, as design.md "Never waiting on another thread" requires.
    fn advance_to_next_page(
        &self,
        tail_node: &Node,
        tail_val: TailVal,
        _closed: PageClosed,
        yield_tracker: &mut YieldTracker,
    ) -> AdvanceResult {
        // Short-circuit if another thread has already advanced the tail page past tail_val.
        if self.tail_page.load(Ordering::Acquire) != tail_val {
            return AdvanceResult::Advanced;
        }

        // TODO(https://fxbug.dev/575881233): The caller is not joined to `tail_node`. While it is
        // preempted here, the reader can take `tail_node` and put it back just before the head,
        // so the `next` load below sees `FLAG_HEADER`. Without overwrite, this fails with
        // `ENOSPC` while pages are free. With overwrite, `try_overwrite_head_page()` re-checks
        // `tail_page` under the lock and drops nothing.

        let next_val = tail_node.next.load(Ordering::Acquire);
        let next_idx = Node::get_index(next_val);
        let next_flags = Node::get_flags(next_val);
        if next_flags == FLAG_UPDATE {
            // The reader or an overwriter holds this link. This writer yields and retries.
            // TODO(https://fxbug.dev/582813155): Drop the record, as design.md
            // "Moving the head" requires.
            yield_tracker.update_flag += 1;
            yield_tracker.yield_or_sleep();
            return AdvanceResult::Yielded;
        } else if next_flags == FLAG_HEADER {
            if self.overwrite {
                // Early exit only: the check under the lock in `try_overwrite_head_page()` decides.
                // Relaxed: nothing is read through this load.
                if (self.nodes[next_idx].active_writers.load(Ordering::Relaxed)
                    & (PAGE_ACTIVE_BIT | ACTIVE_WRITERS_MASK))
                    != 0
                {
                    yield_tracker.node_match += 1;
                    yield_tracker.yield_or_sleep();
                    return AdvanceResult::Yielded;
                }

                return self.try_overwrite_head_page(tail_node, tail_val, next_idx, yield_tracker);
            } else {
                // Buffer is full and overwrite is false.
                starnix_logging::log_error!("LocklessRingBuffer is full");
                return AdvanceResult::Error(errno!(ENOSPC));
            }
        }

        self.move_tail_to_free_page(tail_val, next_idx, _closed);
        AdvanceResult::Advanced
    }

    /// Moves `tail_page` from `tail_val` to `next_idx`, the free page that the `FLAG_NORMAL` link
    /// of the tail page names. Does nothing if `tail_val` is stale.
    fn move_tail_to_free_page(&self, tail_val: TailVal, next_idx: usize, _closed: PageClosed) {
        // The CAS succeeds only while `tail_page` equals `tail_val`. Then the `FLAG_NORMAL` link
        // the caller loaded names a free page, which `swap_reader_page()` or
        // `try_overwrite_head_page()` reset before linking it in, or `new()` or `enable()` reset.
        // If the CAS fails, another thread moved the tail, and this thread has nothing to undo.
        // - Release: a writer whose `tail_page.load(Acquire)` in `reserve()` reads the new value
        //   synchronizes-with this CAS. The thread that reset `nodes[next_idx]` did so before its
        //   Release store of the `FLAG_NORMAL` link, and the caller's Acquire load of
        //   `tail_node.next` read that link, so such a writer also sees the reset. `new()` and
        //   `enable()` publish their resets through `ref_count` instead.
        // - No Acquire: this function reads nothing after the CAS, and every caller loads
        //   `tail_page` again with Acquire before it uses the new tail.
        // Strong CAS: a spurious failure would cost the caller another pass.
        let _ = self.tail_page.compare_exchange(
            tail_val,
            tail_val.next(next_idx),
            Ordering::Release,
            Ordering::Relaxed,
        );
    }

    /// Reserves `size` bytes for a record.
    ///
    /// Returns the reservation, the record's time, and the delta from the previous record (0 for
    /// the first record on a page). The delta can exceed what a record header holds; write
    /// `Reservation::header_time_delta()` into the header instead.
    pub fn reserve(
        &self,
        size: usize,
    ) -> Result<(Reservation<'_>, zx::BootInstant, zx::Duration<zx::BootTimeline>), Errno> {
        self.reserve_with_clock(size, zx::BootInstant::get)
    }

    /// Like `reserve()`, but reads the current time from `current_boot_time`, so that tests can
    /// control timestamps.
    pub fn reserve_with_clock(
        &self,
        size: usize,
        current_boot_time: impl Fn() -> zx::BootInstant,
    ) -> Result<(Reservation<'_>, zx::BootInstant, zx::Duration<zx::BootTimeline>), Errno> {
        // Check that the reservation is non-zero and fits within a page.
        if size == 0 || size > (*PAGE_SIZE) as usize - LocklessRingBuffer::PAGE_HEADER_SIZE {
            return error!(EINVAL);
        }
        // Increment ref_count if enabled.
        let mut val = self.ref_count.load(Ordering::Acquire);
        loop {
            if val & RING_ENABLED_BIT == 0 {
                return error!(ENOMEM);
            }
            debug_assert!((val & ACTIVE_RESERVATIONS_MASK) < ACTIVE_RESERVATIONS_MASK);
            // Acquire on success:
            // - Acquire: Synchronizes with the Release store in `enable()`. This guarantees that if the writer
            //   observes that the ring is enabled, it will also observe all prior state initialization and memory
            //   setups made by `enable()` before starting any writes.
            match self.ref_count.compare_exchange_weak(
                val,
                val + 1,
                Ordering::Acquire,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(actual) => val = actual,
            }
        }

        // Create a scope guard to decrement ref_count on error, panic, or early exit.
        let ref_count_guard = scopeguard::guard(&self.ref_count, |ref_count| {
            ref_count.fetch_sub(1, Ordering::Release);
        });

        // Lock the reservation.
        let mut yield_tracker = YieldTracker::default();
        let result = loop {
            if !self.is_enabled() {
                log_info!("LocklessRingBuffer: canceling reserve because ring is disabled.");
                break error!(ENOMEM);
            }
            let tail_val = self.tail_page.load(Ordering::Acquire);
            let tail_idx = tail_val.index() as usize;
            let tail_node = &self.nodes[tail_idx];

            // Join `tail_node`, re-check `tail_page`, and leave and retry if the tail moved, as
            // design.md "Stale threads (ABA)" describes. Every tail move changes `tail_page`'s
            // generation, so a re-check that sees `tail_val` means W joined the use of the page
            // that `tail_val` names, not a later use. A use runs from one reset of the page to
            // the next.
            //
            // Invariant: while W is joined, no thread takes, drops, or resets W's use of the
            // page.
            //
            // 1. In the modification order of `active_writers`, W's join follows the reset that
            //    opened the use and precedes the `fetch_and` in `finalize_and_leave()` that clears
            //    `PAGE_ACTIVE_BIT`. The join read `PAGE_ACTIVE_BIT` set. Only a reset sets it,
            //    and only that `fetch_and` clears it.
            // 2. Every `active_writers` value from W's join to W's `fetch_sub` counts W. Only a
            //    reset overwrites the count. Every other update is a read-modify-write.
            // 3. The reader takes a page, and an overwriter drops it, only if an Acquire load of
            //    `active_writers` shows the page closed with no writers. Each of these deciding
            //    loads returns a value from this use:
            //    a. Reader, page last reset by `swap_reader_page()`: each read releases
            //       `reader_active` on exit and the next read acquires it, so the reset happens
            //       before the next read.
            //    b. Page last reset by `enable()`: `enable()` stores `ref_count` with Release
            //       after the reset, and every reader and writer acquires it on entry.
            //    c. Otherwise, the tail has left the page since the reset. The thread that moved
            //       the tail read `active_writers` in a `finalize_and_leave()` claim on this use,
            //       or after one, before its Release CAS of `tail_page`. The deciding thread
            //       acquires that CAS, directly or through a later link store, so by coherence it
            //       reads that value or a later one. An overwriter drops the head only while its
            //       own tail is on the page before it, so the tail has wrapped since the reset.
            // 4. A page is reset only after a take or a drop, or by `enable()` with no writers.
            //
            // Proof: by 4, the first event after W's join that ends the use is a take or a drop.
            // By 3, its deciding load reads a value from this use with `PAGE_ACTIVE_BIT` clear.
            // By 1, that value follows W's join, and by 2, it counts W. So the take or drop does
            // not happen.
            let closed = match tail_node.try_join() {
                Err(closed) => closed,
                Ok(writer) => {
                    #[cfg(test)]
                    test_hooks::run_test_hook(test_hooks::TestHook::AfterJoin, self);

                    // Relaxed: coherence only. Read-read coherence with `tail_val` above rules out
                    // an older value; if the join read from a reset made after the tail moved past
                    // `tail_val`, the Acquire join synchronizes with the resetter, which saw the
                    // newer `tail_page` before resetting.
                    if self.tail_page.load(Ordering::Relaxed) != tail_val {
                        continue;
                    }

                    if let Ok(page) = self.try_reserve_on_page(tail_node, size, &current_boot_time)
                    {
                        break Ok((
                            Reservation {
                                offset: tail_idx * (*PAGE_SIZE) as usize + page.offset,
                                node_idx: tail_idx,
                                size,
                                header_time_delta: page.header_time_delta,
                                buffer: self,
                                writer: Some(writer),
                                committed: false,
                            },
                            page.now,
                            page.delta,
                        ));
                    }
                    // The record does not fit. Close the page before leaving it, so that it cannot
                    // be dropped and reset while `finalize_and_leave()` writes it.
                    writer.finalize_and_leave()
                }
            };
            // The page is closed. Move the tail to the next page. If `tail_val` is stale,
            // `advance_to_next_page()` returns at once and the loop reloads `tail_page`.
            match self.advance_to_next_page(tail_node, tail_val, closed, &mut yield_tracker) {
                AdvanceResult::Advanced | AdvanceResult::Yielded => {}
                AdvanceResult::Error(e) => {
                    break Err(e);
                }
            }
            // Debug logging for high yield counts.
            if yield_tracker.total() % 100_000_000 == 0 && yield_tracker.total() > 0 {
                log_warn!(
                    "LocklessRingBuffer: spinning in reservation loop.  details = {yield_tracker:?}",
                );
            }
        };
        // Cleanup and return
        let total_yields = yield_tracker.total();
        if total_yields > 500_000 {
            starnix_logging::log_info!(
                "Reservation completed with yields: total={}, details={:?}",
                total_yields,
                yield_tracker
            );
        }
        match result {
            Ok((res, now, delta)) => {
                // Success: Disarm the scope guard so ref_count is NOT decremented.
                scopeguard::ScopeGuard::into_inner(ref_count_guard);
                Ok((res, now, delta))
            }
            Err(e) => {
                // Error: The scope guard will automatically decrement ref_count when dropped.
                Err(e)
            }
        }
    }
    pub fn commit(&self, mut reservation: Reservation<'_>) {
        reservation.release();
    }

    /// Closes an idle, non-empty tail page when `head_page` equals `tail_val`'s index and moves
    /// `tail_page` to the next page. Returns `true` if `head_page` or `tail_page` moved so the
    /// caller should retry.
    fn try_close_and_advance_tail(&self, tail_val: TailVal) -> bool {
        let tail_idx = tail_val.index() as usize;
        let tail_node = &self.nodes[tail_idx];

        // Acquire: ensures that if `head_now` equals `tail_idx` and a later `tail_page` load here
        // returns `tail_val`, then `head_page` held `tail_idx` while `tail_page` held `tail_val`.
        //   1. An overwriter that moved `head_page` off `tail_idx` before `tail_page` reached
        //      `tail_val` stored `head_page` before releasing the link that let `tail_page` reach
        //      `tail_val`. `swap_reader_page()`'s Acquire `tail_page` load synchronizes-with the
        //      `tail_page` CAS, so that `head_page` store happens-before the load below and
        //      `head_now` returns that store or a later one by coherence.
        //   2. An overwriter that moved `head_page` back to `tail_idx` either closed `tail_node`
        //      while `tail_page` held `tail_val` in a 2-node circle, or saw `tail_page` past
        //      `tail_val` before its Release store of `head_page`. In the second case the Acquire
        //      load below synchronizes-with that store, so later `tail_page` loads here return a
        //      value past `tail_val` by coherence.
        let head_now = Node::get_index(self.head_page.load(Ordering::Acquire));
        if head_now != tail_idx {
            return true;
        }

        // Relaxed loads: `swap_reader_page()` skips `head_node` while a writer is active, and
        // every `commit()` completed before `read()` entered is visible to both loads below:
        //   1. Writer W claims space in `write_offset`, writes its record, and calls `commit()`,
        //      which decrements `active_writers` when its `ActiveWriter` drops and then
        //      decrements `ref_count` with Release ordering.
        //   2. `read()` sets `RING_READER_REF_BIT` in `ref_count` with Acquire ordering,
        //      synchronizing-with step 1 through the release sequence of `ref_count` read-modify-writes since `enable()`, so
        //      step 1's claim and `active_writers` decrement happen-before both loads and are
        //      visible by coherence.
        // So a writer that finished before `read()` entered never makes this read report Nothing
        // ready. A load that returns state from a later use of `tail_node` only makes this read
        // report Nothing ready. The reader has changed nothing, and the next read retries.
        if Node::unsealed(tail_node.write_offset.load(Ordering::Relaxed))
            == LocklessRingBuffer::PAGE_HEADER_SIZE
            || (tail_node.active_writers.load(Ordering::Relaxed) & ACTIVE_WRITERS_MASK) != 0
        {
            return self.tail_page.load(Ordering::Relaxed) != tail_val;
        }

        let closed = match tail_node.try_join() {
            Err(closed) => closed,
            Ok(writer) => {
                #[cfg(test)]
                test_hooks::run_test_hook(test_hooks::TestHook::AfterJoin, self);

                // Relaxed: `swap_reader_page()`'s Acquire `tail_page` load rules out older values
                // by read-read coherence, and `writer`'s Acquire join synchronizes-with any later
                // reset of `tail_node`, which loaded a newer `tail_page` first.
                if self.tail_page.load(Ordering::Relaxed) != tail_val {
                    return true;
                }
                // Relaxed: `writer`'s Acquire join synchronizes-with the Release store of
                // `PAGE_ACTIVE_BIT` that reset `tail_node`, ordering the `write_offset` reset
                // before this load.
                if Node::unsealed(tail_node.write_offset.load(Ordering::Relaxed))
                    == LocklessRingBuffer::PAGE_HEADER_SIZE
                {
                    return false;
                }
                writer.finalize_and_leave()
            }
        };

        // Relaxed: short-circuits when another thread already moved `tail_page` past `tail_val`.
        if self.tail_page.load(Ordering::Relaxed) != tail_val {
            return true;
        }

        #[cfg(test)]
        test_hooks::run_test_hook(test_hooks::TestHook::BeforeCloseNextLoad, self);

        // Acquire: synchronizes-with the Release store of the `FLAG_NORMAL` link in
        // `swap_reader_page()` or `try_overwrite_head_page()`, which reset the successor before
        // storing the link, as `move_tail_to_free_page()` requires. Closing the tail resets no
        // page. With any other flag, this thread does not move the tail:
        //   - `FLAG_HEADER`: an overwriter dropped `tail_node` as the head, which it does only
        //     while its tail is on the page before `tail_node`, so `tail_page` moved past
        //     `tail_val`.
        //   - `FLAG_UPDATE`: either `tail_page` moved past `tail_val`, or, in a 2-node circle, an
        //     overwriter has made `tail_node` the head and has not yet unlocked `tail_node.next`.
        //     That overwriter moves the tail itself.
        let next_val = tail_node.next.load(Ordering::Acquire);
        if Node::get_flags(next_val) == FLAG_NORMAL {
            self.move_tail_to_free_page(tail_val, Node::get_index(next_val), closed);
            return true;
        }
        // Relaxed: both flags need an active overwriter. A stale `tail_val` only makes this read
        // report Nothing ready, and the next read retries.
        self.tail_page.load(Ordering::Relaxed) != tail_val
    }

    fn swap_reader_page(&self) -> Option<usize> {
        loop {
            let head_val = self.head_page.load(Ordering::Acquire);
            let head_idx = Node::get_index(head_val);
            #[cfg(test)]
            test_hooks::run_test_hook(test_hooks::TestHook::AfterHeadLoad, self);
            // Acquire: if the `tail_page` load below returns a value whose index is not `head_idx`,
            // the load synchronizes-with the thread that moved the tail off `head_node`. Step 1a
            // of the proof at the `current_writers` load relies on the Acquire. The thread that
            // stored the `head_page` value loaded above saw the tail on `head_node` or past it.
            // So a `tail_page` value with another index comes from the CAS that moved the tail off
            // `head_node`, or from a later CAS in the release sequence of that CAS. While `read()`
            // holds `ref_count`, every update of `tail_page` is a CAS.
            let tail_val = self.tail_page.load(Ordering::Acquire);
            let tail_idx = tail_val.index() as usize;
            if head_idx == tail_idx {
                if self.try_close_and_advance_tail(tail_val) {
                    continue;
                }
                return None;
            }
            let head_node = &self.nodes[head_idx];
            // Cheap check before taking `FLAG_UPDATE`. The check under the lock below decides.
            // Relaxed: that check loads `active_writers` again with Acquire.
            let active_writers = head_node.active_writers.load(Ordering::Relaxed);
            if (active_writers & (PAGE_ACTIVE_BIT | ACTIVE_WRITERS_MASK)) != 0 {
                return None;
            }
            // Relaxed: only `new()`, `enable()`, and `swap_reader_page()` store `prev` links, and
            // only `swap_reader_page()` loads them. `reader_active` orders successive `read()`
            // calls, and `enable()` publishes its stores through `ref_count`.
            let prev_val = head_node.prev.load(Ordering::Relaxed);
            let prev_idx = Node::get_index(prev_val);
            let prev_node = &self.nodes[prev_idx];
            #[cfg(test)]
            test_hooks::run_test_hook(test_hooks::TestHook::BeforeSwapLock, self);
            // Take the head by setting `FLAG_UPDATE` on `prev_node.next`, the head link. The thread
            // that holds `FLAG_UPDATE` there is the owner in design.md "Moving the head", and only
            // the owner moves the head.
            let expected_next = Node::make_val(head_idx, FLAG_HEADER);
            let locked_next = Node::make_val(head_idx, FLAG_UPDATE);
            // Acquire on success: reads the Release store of the `FLAG_HEADER` link. Step 1b of
            // the proof at the `current_writers` load relies on the Acquire. No Release: the
            // unlock stores below publish this thread's writes.
            // Acquire on failure: if the CAS reads the Release unlock of the head link in
            // `try_overwrite_head_page()`, the overwriter's `head_page` store happens-before the
            // `head_page` load after the failed CAS. So that load returns the new head, and the
            // reader retries instead of reporting Nothing ready.
            // Strong CAS: `compare_exchange_weak` can fail while the link equals `expected_next`,
            // and `read()` would then report Nothing ready while the head is free. With the strong
            // CAS, a failure means that an overwriter holds the head link or has moved the head.
            if prev_node
                .next
                .compare_exchange(expected_next, locked_next, Ordering::Acquire, Ordering::Acquire)
                .is_ok()
            {
                // Locked. While `prev_node.next` is `FLAG_UPDATE`, no writer can drop `head_node`
                // or move the tail from `prev_node` onto it. Check again: the ring can wrap while
                // this thread is preempted and restore the same link value, so the checks before
                // the lock may describe an earlier use of `head_node`.
                //
                // Load `active_writers` before `tail_page`, so that if the tail is on `head_node`,
                // the `tail_page` load sees it:
                //   1. The Acquire `active_writers` load returns a value stored at or after the
                //      last reset of `head_node`. A thread that saw `head_node` closed since that
                //      reset happens-before the `active_writers` load, in one of two ways:
                //      a. The `head_page` load read the store that made `head_node` the head since
                //         its last reset. Then the Acquire `tail_page` load before the lock
                //         synchronizes-with the thread that moved the tail off `head_node`.
                //      b. The `head_page` load read an older store, and an overwriter has since
                //         made `head_node` the head again. Only an overwriter can move the head
                //         while the reader holds `reader_active`. In a 2-node ring the overwriter
                //         closed `head_node` itself. Otherwise the overwriter saw the tail past
                //         `head_node` with an Acquire `tail_page` load. Then the overwriter stored
                //         the `FLAG_HEADER` link with Release, and the lock CAS reads that store or
                //         a later Release store that passes it on.
                //   2. A value stored since that reset with `PAGE_ACTIVE_BIT` clear is in the
                //      release sequence of the Release `fetch_and` in `finalize_and_leave()`. So
                //      the `active_writers` load synchronizes-with the finalizing writer, which
                //      joined `head_node` after it loaded the `tail_page` value that moved the
                //      tail onto `head_node`.
                // By steps 1 and 2, the tail's move onto `head_node` happens-before the `tail_page`
                // load, so the `tail_page` load returns that value or a later one.
                // Relaxed `tail_page`: coherence is enough.
                let current_writers = head_node.active_writers.load(Ordering::Acquire);
                let current_tail_idx = self.tail_page.load(Ordering::Relaxed).index() as usize;
                if (current_writers & (PAGE_ACTIVE_BIT | ACTIVE_WRITERS_MASK)) != 0
                    || head_idx == current_tail_idx
                {
                    // Restore the head link and give up. Release: the next thread to lock the link
                    // reads this store, not the `FLAG_HEADER` store that this thread's lock CAS
                    // read, so this store passes on what this thread acquired. The proof at the
                    // `tail_node.try_join()` call in `reserve()` relies on the Release, so that no
                    // thread takes or drops a page while a writer is joined to it.
                    prev_node.next.store(expected_next, Ordering::Release);
                    return None;
                }

                let mut size_bytes = [0u8; 8];
                head_node.page_data.read_at(LocklessRingBuffer::DATA_SIZE_OFFSET, &mut size_bytes);
                let size = u64::from_le_bytes(size_bytes);
                // A closed page holds at least one record: a writer closes a page only when its
                // record doesn't fit, `reserve()` rejects records that don't fit on an empty
                // page, and the reader closes a page only after seeing a claim on it while joined.
                debug_assert_ne!(size, 0, "closed head page {head_idx} has data_size 0");

                let next_val = head_node.next.load(Ordering::Acquire);
                let next_idx = Node::get_index(next_val);
                // Relaxed: only `read()` and `enable()` access `reader_page`. Successive `read()`
                // calls are ordered by `reader_active`, and `enable()` runs with no reader and
                // publishes its store through `ref_count`.
                let reader_idx = self.reader_page.load(Ordering::Relaxed);
                let next_node = &self.nodes[next_idx];

                // Reset the old reader page before linking it into the ring.
                self.nodes[reader_idx]
                    .page_data
                    .write_at(LocklessRingBuffer::DATA_SIZE_OFFSET, &0u64.to_le_bytes());
                // Relaxed: see `Node::write_offset`.
                self.nodes[reader_idx]
                    .write_offset
                    .store(LocklessRingBuffer::PAGE_HEADER_SIZE, Ordering::Relaxed);
                // Release: publishes the resets of `write_offset` and `data_size` to a writer
                // whose join increment in `reserve()` reads this store.
                self.nodes[reader_idx].active_writers.store(PAGE_ACTIVE_BIT, Ordering::Release);
                // Relaxed: as for the `prev` load.
                self.nodes[reader_idx]
                    .prev
                    .store(Node::make_val(prev_idx, FLAG_NORMAL), Ordering::Relaxed);
                // Link `nodes[reader_idx]` in before `next_idx`. While `prev_node.next` is locked,
                // the only writer that can reach `nodes[reader_idx]` is one preempted in
                // `advance_to_next_page()` since the tail was on an earlier use of that page.
                // Release: an overwriter whose lock CAS reads this store synchronizes-with this
                // thread. The `current_tail_idx` load in the earlier `read()` that took
                // `nodes[reader_idx]` happens-before this store, because `reader_active` orders
                // successive `read()` calls. So the overwriter's `tail_page` check returns that
                // value or a later one, from after the tail left `reader_idx`, and rejects the
                // preempted writer.
                self.nodes[reader_idx]
                    .next
                    .store(Node::make_val(next_idx, FLAG_HEADER), Ordering::Release);
                // Relaxed: as for the `prev` load.
                next_node.prev.store(Node::make_val(reader_idx, FLAG_NORMAL), Ordering::Relaxed);

                #[cfg(test)]
                test_hooks::run_test_hook(test_hooks::TestHook::BeforeHeadPageStore, self);

                // Store `head_page` while `prev_node.next` still holds `FLAG_UPDATE`, because only
                // the owner moves the head. If the unlock came first, writers could move the tail
                // onto `nodes[reader_idx]`, drop `next_idx`, and move `head_page` past it before
                // this store, which would then name a dropped page. Apart from the preempted
                // writer described at the `nodes[reader_idx].next` store, which never drops
                // `next_idx`, a writer reaches `nodes[reader_idx]` only after its Acquire load of
                // `prev_node.next` reads the unlock. So a writer that drops `next_idx` stores
                // `head_page` later than this store in the modification order of `head_page`.
                self.head_page.store(next_idx, Ordering::Release);
                // Relaxed: see the `reader_page` load above.
                self.reader_page.store(head_idx, Ordering::Relaxed);

                // Unlock. Release: a writer whose Acquire load of `prev_node.next` reads this store
                // sees the `nodes[reader_idx].next` store and the `head_page` store above.
                prev_node.next.store(Node::make_val(reader_idx, FLAG_NORMAL), Ordering::Release);

                // Return the old head page index (now reader page)
                return Some(head_idx);
            }
            // The lock CAS failed. If `head_page` moved, an overwriter moved the head, so retry on
            // the new head. Each retry needs another overwriter to move the head, so the loop
            // never waits on a preempted thread. Otherwise an overwriter holds the head link, and
            // the reader reports Nothing ready, as design.md "Never waiting on another thread"
            // requires.
            // Relaxed: the Acquire failure ordering of the lock CAS orders this load.
            if self.head_page.load(Ordering::Relaxed) == head_val {
                return None;
            }
        }
    }
    pub fn read(&self, buf: &mut dyn OutputBuffer) -> Result<usize, Errno> {
        // Validate that concurrent reads on a single ring buffer do not happen.
        // By design in both ftrace/tracefs and Starnix VFS, only a single reader is active at a time.
        if self.reader_active.swap(true, Ordering::AcqRel) {
            starnix_logging::log_error!(
                "LocklessRingBuffer: concurrent reads detected! Concurrent reads are not supported by design."
            );
            return error!(EBUSY);
        }

        let _lock_guard = scopeguard::guard(&self.reader_active, |reader_active| {
            reader_active.store(false, Ordering::Release);
        });

        // Set `RING_READER_REF_BIT` if `RING_READABLE_BIT` is set to prevent `disable()` (or a
        // post-drain shrink) from shrinking the VMO while we are reading from it. Using a dedicated
        // bit (safe because `reader_active` above guarantees at most one active reader) ensures
        // `read()` never blocks `disable()`'s writer drain, and `enable()` never resets a readable
        // ring.
        let mut val = self.ref_count.load(Ordering::Acquire);
        loop {
            if val & RING_READABLE_BIT == 0 {
                return error!(EAGAIN);
            }
            debug_assert_eq!(val & RING_READER_REF_BIT, 0);
            match self.ref_count.compare_exchange_weak(
                val,
                val | RING_READER_REF_BIT,
                Ordering::Acquire,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(actual) => val = actual,
            }
        }

        let read_result = {
            let _guard = scopeguard::guard(&self.ref_count, |ref_count| {
                ref_count.fetch_and(!RING_READER_REF_BIT, Ordering::Release);
            });

            if buf.available() < (*PAGE_SIZE) as usize {
                starnix_logging::log_error!(
                    "Buffer is too small: {} bytes (needs {} bytes)",
                    buf.available(),
                    (*PAGE_SIZE) as usize
                );
                error!(EINVAL)
            } else if let Some(idx) = self.swap_reader_page() {
                // TODO(https://fxbug.dev/505532201): Consider handling buffers larger than a page.
                // this currently only works for a single page.
                let node = &self.nodes[idx];
                let mut offset = 0;
                let page_size = (*PAGE_SIZE) as usize;
                buf.write_each(&mut move |segment| {
                    let available = page_size - offset;
                    if available == 0 {
                        return Ok(0);
                    }
                    let size = std::cmp::min(segment.len(), available);
                    // SAFETY: We are writing to this segment, so it's safe to treat it as initialized after we write.
                    // We cast it to `&mut [u8]` to pass to `read_at`.
                    let segment_mut_u8 = unsafe {
                        std::slice::from_raw_parts_mut(segment.as_mut_ptr() as *mut u8, size)
                    };
                    node.page_data.read_at(offset, segment_mut_u8);
                    offset += size;
                    Ok(size)
                })
            } else {
                error!(EAGAIN)
            }
        };

        // `_guard` has released `RING_READER_REF_BIT`, while `_lock_guard` still holds `reader_active`
        // so no other reader can run concurrently. Only take `state_mutex` when the ring is
        // already disabled with no active writers (`ref_count == RING_READABLE_BIT`) and empty: this
        // prevents `read()` from blocking on `state_mutex` while `disable()` waits for an active
        // writer (Guarantee 13) and avoids locking `state_mutex` on non-final page drains of a
        // disabled ring. If an active writer is still in flight, `disable()` drains it and either
        // shrinks the ring (if empty) or leaves the committed record for a subsequent `read()` to
        // drain and shrink.
        if self.ref_count.load(Ordering::Acquire) == RING_READABLE_BIT
            && self.is_empty_without_writers()
        {
            let _state_lock = self.state_mutex.lock();
            let _ = self.try_shrink_empty_disabled_locked();
        }

        read_result
    }

    pub fn size_bytes(&self) -> usize {
        self.nodes.len() * (*PAGE_SIZE) as usize
    }

    pub fn is_enabled(&self) -> bool {
        self.ref_count.load(Ordering::Acquire) & RING_ENABLED_BIT != 0
    }
    /// Returns true if no unread bytes remain in the ring.
    ///
    /// Called from:
    /// - `try_shrink_empty_disabled_locked()`, while holding `state_mutex` after checking
    ///   `ref_count == RING_READABLE_BIT` so no writers or active reader exist at entry; a
    ///   concurrent `read()` starting afterward causes `compare_exchange(RING_READABLE_BIT, 0, ...)`
    ///   to abort the shrink.
    /// - `read()`, as an unlocked pre-check while holding `reader_active = true` (preventing
    ///   concurrent readers) after observing `ref_count == RING_READABLE_BIT`; any concurrent
    ///   `enable()` and subsequent writes are benign because `try_shrink_empty_disabled_locked()`
    ///   re-checks both conditions under `state_mutex`.
    fn is_empty_without_writers(&self) -> bool {
        // Load `head_page` before `tail_page`. With no writers, only `read()` moves either:
        // `tail_page` moves only in `try_close_and_advance_tail()` once `head_page` has already
        // caught up to `tail_page`, and `head_page` advances onto the empty successor page only
        // while `read()` holds `RING_READER_REF_BIT`.
        let head_idx = Node::get_index(self.head_page.load(Ordering::Acquire));
        let tail_idx = self.tail_page.load(Ordering::Acquire).index() as usize;
        head_idx == tail_idx
            && Node::unsealed(self.nodes[tail_idx].write_offset.load(Ordering::Acquire))
                == Self::PAGE_HEADER_SIZE
    }

    /// Clears `RING_READABLE_BIT` and resizes the backing VMO to 0 when the ring is disabled,
    /// empty, and has no active writers or reader. Caller must hold `state_mutex`.
    fn try_shrink_empty_disabled_locked(&self) -> Result<(), Errno> {
        // Checking `== RING_READABLE_BIT` before `is_empty_without_writers()` ensures no writers
        // or active reader (`RING_READER_REF_BIT`) are present at entry, avoiding reading
        // `head_page`/`tail_page`/`write_offset` while `swap_reader_page()` may be updating them
        // when the subsequent `compare_exchange(RING_READABLE_BIT, 0, ...)` is already guaranteed
        // to fail.
        if self.ref_count.load(Ordering::Acquire) == RING_READABLE_BIT
            && self.is_empty_without_writers()
            && self
                .ref_count
                .compare_exchange(RING_READABLE_BIT, 0, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
        {
            if let Err(e) = self.vmo.set_size(0) {
                starnix_logging::log_error!("LocklessRingBuffer failed to set_size(0): {:?}", e);
                return Err(from_status_like_fdio!(e));
            }
        }
        Ok(())
    }

    pub fn disable(&self) -> Result<u64, Errno> {
        let _lock = self.state_mutex.lock();
        // Clear `RING_ENABLED_BIT` to stop new reservations while keeping `RING_READABLE_BIT`
        // unchanged so unread committed events remain drainable via `read()`.
        self.ref_count.fetch_and(!RING_ENABLED_BIT, Ordering::AcqRel);
        let mut yield_count: u64 = 0;
        loop {
            let active_writers = self.ref_count.load(Ordering::Acquire) & ACTIVE_RESERVATIONS_MASK;
            if active_writers == 0 {
                break;
            }
            yield_count += 1;
            if yield_count % 1_000_000 == 0 {
                log_error!(
                    "LocklessRingBuffer: disable is waiting for {active_writers} active writers",
                );
            }
            // We use yield_now() here as a compromise:
            // - spin_wait would waste too much CPU if the writer is descheduled.
            // - sleep adds too much latency for what should be a very short wait (copying data).
            // Yielding gives other threads a chance to run while keeping latency low.
            std::thread::yield_now();
        }
        if yield_count > 500_000 {
            log_warn!("LocklessRingBuffer disable took {} yields", yield_count);
        }

        // If the ring has no unread data and no reader is mid-copy, clear `RING_READABLE_BIT` and
        // shrink the VMO to 0 so idle/empty rings hold zero backing memory. If a reader is
        // currently copying the final page (`RING_READER_REF_BIT` set), the CAS fails and `read()`
        // shrinks the VMO once it releases `RING_READER_REF_BIT`.
        self.try_shrink_empty_disabled_locked()?;
        let dropped = self.dropped_pages.load(Ordering::Relaxed);
        Ok(dropped)
    }

    /// Enables the ring buffer and returns the epoch timestamp.
    ///
    /// If the ring is already enabled, does nothing and returns the last reset timestamp.
    /// If the ring is disabled while still readable (`RING_READABLE_BIT` set, because unread pages
    /// remain or an in-flight `read()` holds `RING_READER_REF_BIT`), resumes writing in place
    /// without resetting or waiting on `read()`. If the disabled ring was already emptied and
    /// shrunk, reallocates the backing VMO, resets the ring to empty, enables it, and returns the
    /// new reset timestamp.
    pub fn enable(&self) -> Result<zx::BootInstant, Errno> {
        let mut last_reset_guard = self.state_mutex.lock();
        // Only `enable()` and `disable()` change `RING_ENABLED_BIT` once the ring is shared, and
        // both hold `state_mutex`, so the ring stays enabled until we return. The mutex, not the
        // Acquire load in `is_enabled()`, is what makes this check reliable.
        if self.is_enabled() {
            return Ok(*last_reset_guard);
        }
        // Only `try_shrink_empty_disabled_locked()` (which also holds `state_mutex`) clears
        // `RING_READABLE_BIT`. While holding `state_mutex`, `RING_READABLE_BIT` cannot be cleared
        // concurrently: either unread pages remain, an in-flight `read()` holds
        // `RING_READER_REF_BIT`, or a `read()` that just drained the last page and released
        // `RING_READER_REF_BIT` is waiting on `state_mutex` before calling
        // `try_shrink_empty_disabled_locked()` (which will then observe `RING_ENABLED_BIT` set and
        // leave the VMO allocated). Thus the VMO is guaranteed to remain allocated at full capacity.
        // Resume writing in place without resetting unread records or waiting on `read()`, matching
        // Linux `ftrace` (`tracing_on` `0 -> 1`).
        if self.ref_count.load(Ordering::Acquire) & RING_READABLE_BIT != 0 {
            self.ref_count.fetch_or(RING_ENABLED_BIT, Ordering::AcqRel);
            return Ok(*last_reset_guard);
        }
        // `disable()` already drained `ACTIVE_RESERVATIONS_MASK` to 0 under `state_mutex`, and
        // `try_shrink_empty_disabled_locked()` only cleared `RING_READABLE_BIT` via
        // `CAS(RING_READABLE_BIT -> 0)` when `RING_READER_REF_BIT == 0`. No reader or writer holds
        // a reference and none can take one until the Release store of `ref_count` below.
        debug_assert_eq!(self.ref_count.load(Ordering::Acquire), 0);

        let initial_pages = self.nodes.len() - 1;
        let capacity = self.nodes.len() * (*PAGE_SIZE) as usize;
        if let Err(e) = self.vmo.set_size(capacity as u64) {
            starnix_logging::log_error!("LocklessRingBuffer enable failed to set_size: {:?}", e);
            return Err(from_status_like_fdio!(e));
        }
        let _ = self.vmo.op_range(zx::VmoOp::ZERO, 0, *PAGE_SIZE);
        let now = zx::BootInstant::get();
        // Reset state.
        self.head_page.store(0, Ordering::Release);
        // Move the tail to node 0 in the next generation rather than back to generation 0. Every
        // thread (`reserve()` or `read()`) that updates `tail_page` holds a `ref_count` reference
        // and releases it with a Release read-modify-write, and the only plain store to
        // `ref_count` is at the end of `enable()`. `state_mutex` synchronizes with the AcqRel CAS
        // inside `try_shrink_empty_disabled_locked()` that observed 0 readers and writers, so it
        // reads from the release sequence of every decrement of the prior epoch, and the Relaxed
        // load below returns the latest `tail_page` value.
        self.tail_page.store(self.tail_page.load(Ordering::Relaxed).next(0), Ordering::Relaxed);

        self.reader_page.store(initial_pages, Ordering::Release);

        self.dropped_pages.store(0, Ordering::Release);
        self.prev_timestamp.store(now.into_nanos() as u64, Ordering::Release);
        *last_reset_guard = now;

        for i in 0..self.nodes.len() {
            // Relaxed: see `Node::write_offset`.
            self.nodes[i]
                .write_offset
                .store(LocklessRingBuffer::PAGE_HEADER_SIZE, Ordering::Relaxed);
            self.nodes[i].active_writers.store(PAGE_ACTIVE_BIT, Ordering::Release);
        }
        for i in 0..initial_pages {
            let next_idx = (i + 1) % initial_pages;
            let prev_idx = (i + initial_pages - 1) % initial_pages;
            self.nodes[i].next.store(Node::make_val(next_idx, FLAG_NORMAL), Ordering::Relaxed);
            self.nodes[i].prev.store(Node::make_val(prev_idx, FLAG_NORMAL), Ordering::Relaxed);
        }
        self.nodes[initial_pages - 1].next.store(Node::make_val(0, FLAG_HEADER), Ordering::Relaxed);

        // Initialize reader page size to 0 and first page timestamp.
        self.nodes[initial_pages]
            .page_data
            .write_at(LocklessRingBuffer::DATA_SIZE_OFFSET, &0u64.to_le_bytes());
        let nanos = now.into_nanos() as u64;
        self.nodes[0].page_data.write_at(0, &nanos.to_le_bytes());

        // Set enabled + readable bits LAST to ensure state is fully reset before accesses start.
        self.ref_count.store(RING_ENABLED_BIT | RING_READABLE_BIT, Ordering::Release);
        Ok(now)
    }
}

#[cfg(test)]
mod tests {
    use super::test_hooks::{TestHook, set_test_hook, test_hook_is_armed};
    use super::*;
    use std::cell::Cell;
    use std::rc::Rc;
    use std::sync::{Arc, Barrier};

    /// An `OutputBuffer` that collects what is written into a `Vec`, in place of starnix_core's
    /// `VecOutputBuffer`.
    struct VecOutputBuffer {
        data: Vec<u8>,
        capacity: usize,
    }
    impl VecOutputBuffer {
        fn new(capacity: usize) -> Self {
            Self { data: Vec::with_capacity(capacity), capacity }
        }
        fn data(&self) -> &[u8] {
            &self.data
        }
        fn reset(&mut self) {
            self.data.clear();
        }
    }
    impl OutputBuffer for VecOutputBuffer {
        fn available(&self) -> usize {
            self.capacity - self.data.len()
        }
        fn write_each(&mut self, callback: &mut OutputBufferCallback<'_>) -> Result<usize, Errno> {
            let mut segment = vec![MaybeUninit::new(0u8); self.available()];
            let written = callback(&mut segment)?;
            // SAFETY: `segment` was fully initialized above.
            self.data.extend(segment[..written].iter().map(|b| unsafe { b.assume_init() }));
            Ok(written)
        }
    }

    /// Calls `reserve()` with the time fixed at `now`.
    fn reserve_at(
        buffer: &LocklessRingBuffer,
        size: usize,
        now: zx::BootInstant,
    ) -> Result<(Reservation<'_>, zx::BootInstant, zx::Duration<zx::BootTimeline>), Errno> {
        buffer.reserve_with_clock(size, || now)
    }

    /// Calls `reserve()` with the time 1 ns after the ring's last timestamp. Tests that check exact
    /// offsets or page placement use it: with the real clock, a scheduling stall longer than
    /// `MAX_TIME_DELTA_NANOS` between two reservations would add a `TIME_STAMP` record.
    fn reserve_without_gap(
        buffer: &LocklessRingBuffer,
        size: usize,
    ) -> Result<(Reservation<'_>, zx::BootInstant, zx::Duration<zx::BootTimeline>), Errno> {
        // Relaxed: the value only picks the time. If it is stale, `try_reserve_on_page()` raises
        // the time to the latest value with its `fetch_max`, which still leaves no gap.
        let now = buffer.prev_timestamp.load(Ordering::Relaxed) + 1;
        reserve_at(buffer, size, zx::BootInstant::from_nanos(now as i64))
    }

    /// Calls `reserve()` on a ring without overwrite and retries transient `ENOSPC` errors:
    /// - Writers can catch up to the head page before the reader swaps a page out.
    /// - The spurious `ENOSPC` of https://fxbug.dev/575881233: a writer preempted in
    ///   `advance_to_next_page()` can see `FLAG_HEADER` after the reader takes the closed tail
    ///   page and puts it back before the head. A retry reloads `tail_page`.
    fn reserve_retrying_enospc(
        buffer: &LocklessRingBuffer,
        size: usize,
    ) -> (Reservation<'_>, zx::BootInstant, zx::Duration<zx::BootTimeline>) {
        for _ in 0..100 {
            match buffer.reserve(size) {
                Ok(r) => return r,
                Err(e) if e == starnix_uapi::errno!(ENOSPC) => {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                Err(e) => panic!("Unexpected error: {:?}", e),
            }
        }
        panic!(
            "LocklessRingBuffer: ENOSPC transient limit exceeded (100ms). Reader may have hung."
        );
    }

    /// Writes a variable-length ftrace data record (`type_or_length == 0`) into `res`.
    fn write_ftrace_record(res: &Reservation<'_>, payload: &[u8]) {
        assert_eq!(res.size, 8 + payload.len());
        res.write_at(
            0,
            &(res.header_time_delta() << LocklessRingBuffer::TYPE_OR_LENGTH_BITS).to_le_bytes(),
        );
        res.write_at(4, &((4 + payload.len()) as u32).to_le_bytes());
        res.write_at(8, payload);
    }

    /// A data record decoded from an ftrace page.
    #[derive(Debug, Clone, PartialEq)]
    struct DecodedRecord {
        timestamp: u64,
        payload: Vec<u8>,
    }

    /// Returns a time after the ring's initial timestamp, so that no injected time is raised to it.
    fn injected_start(buffer: &LocklessRingBuffer) -> u64 {
        // Relaxed: the tests that call this are single-threaded.
        buffer.prev_timestamp.load(Ordering::Relaxed) + 1_000
    }

    /// Writes an ftrace data record holding `payload` at `now_nanos`. Returns the node it landed
    /// on and the delta that `reserve()` returned.
    fn write_record_at(
        buffer: &LocklessRingBuffer,
        now_nanos: u64,
        payload: &[u8],
    ) -> (usize, u64) {
        let (res, now, delta) =
            reserve_at(buffer, 8 + payload.len(), zx::BootInstant::from_nanos(now_nanos as i64))
                .unwrap();
        assert_eq!(now.into_nanos() as u64, now_nanos);
        let delta = delta.into_nanos() as u64;
        // With one writer, the header holds the delta unless it doesn't fit.
        let expected_header =
            if delta > LocklessRingBuffer::MAX_TIME_DELTA_NANOS { 0 } else { delta };
        assert_eq!(res.header_time_delta() as u64, expected_header);
        write_ftrace_record(&res, payload);
        let node_idx = res.node_idx;
        buffer.commit(res);
        (node_idx, delta)
    }

    /// Reads and decodes every page written so far. Returns each page's records and the indices
    /// of the records that follow a `TIME_STAMP` record.
    fn read_ftrace_pages(buffer: &LocklessRingBuffer) -> Vec<(Vec<DecodedRecord>, Vec<usize>)> {
        let mut pages = vec![];
        loop {
            let mut dest = VecOutputBuffer::new((*PAGE_SIZE) as usize);
            match buffer.read(&mut dest) {
                Ok(_) => pages.push(decode_ftrace_page(dest.data())),
                Err(e) if e == errno!(EAGAIN) => break,
                Err(e) => panic!("read failed: {e:?}"),
            }
        }
        pages
    }

    /// Returns the record timestamps on `page` and how many follow a `TIME_STAMP` record.
    fn timestamps(page: &(Vec<DecodedRecord>, Vec<usize>)) -> (Vec<u64>, usize) {
        (page.0.iter().map(|r| r.timestamp).collect(), page.1.len())
    }

    /// Decodes an ftrace page the way Perfetto's `CpuReader::ParsePagePayload`
    /// (third_party/perfetto/src/traced/probes/ftrace/cpu_reader.cc) does. Returns the data records
    /// with their absolute timestamps, and the indices of the records that follow a `TIME_STAMP`
    /// record.
    fn decode_ftrace_page(page: &[u8]) -> (Vec<DecodedRecord>, Vec<usize>) {
        const TYPE_OR_LENGTH_MASK: u32 = (1 << LocklessRingBuffer::TYPE_OR_LENGTH_BITS) - 1;
        const TYPE_PADDING: u32 = 29;
        const TYPE_TIME_EXTEND: u32 = 30;
        let read_u32 =
            |offset: usize| u32::from_le_bytes(page[offset..offset + 4].try_into().unwrap());
        let mut timestamp = u64::from_le_bytes(page[0..8].try_into().unwrap());
        let end = LocklessRingBuffer::PAGE_HEADER_SIZE + read_data_size(page);
        assert!(end <= page.len(), "data size overflows the page");
        let mut ptr = LocklessRingBuffer::PAGE_HEADER_SIZE;
        let mut records = vec![];
        let mut stamped = vec![];
        let mut after_time_stamp = false;
        while ptr < end {
            assert!(ptr + 4 <= end, "short record header at {ptr}");
            let header = read_u32(ptr);
            ptr += 4;
            let type_or_length = header & TYPE_OR_LENGTH_MASK;
            let time_delta = (header >> LocklessRingBuffer::TYPE_OR_LENGTH_BITS) as u64;
            match type_or_length {
                TYPE_PADDING => {
                    assert!(ptr + 4 <= end, "short PADDING at {ptr}");
                    let length = read_u32(ptr) as usize;
                    assert!(length >= 4 && ptr + length <= end, "bad padding length {length}");
                    timestamp += time_delta;
                    ptr += length;
                }
                TYPE_TIME_EXTEND => {
                    assert!(ptr + 4 <= end, "short TIME_EXTEND at {ptr}");
                    timestamp += time_delta
                        + ((read_u32(ptr) as u64) << LocklessRingBuffer::TIME_DELTA_BITS);
                    ptr += 4;
                }
                LocklessRingBuffer::RINGBUF_TYPE_TIME_STAMP => {
                    assert!(ptr + 4 <= end, "short TIME_STAMP at {ptr}");
                    timestamp = time_delta
                        + ((read_u32(ptr) as u64) << LocklessRingBuffer::TIME_DELTA_BITS);
                    ptr += 4;
                    after_time_stamp = true;
                }
                _ => {
                    timestamp += time_delta;
                    let event_size = if type_or_length == 0 {
                        assert!(ptr + 4 <= end, "short data length at {ptr}");
                        let length = read_u32(ptr) as usize;
                        ptr += 4;
                        assert!(length >= 4, "bad data length {length} at {ptr}");
                        length - 4
                    } else {
                        4 * type_or_length as usize
                    };
                    assert!(ptr + event_size <= end, "record at {ptr} overflows the data");
                    if after_time_stamp {
                        stamped.push(records.len());
                        after_time_stamp = false;
                    }
                    records.push(DecodedRecord {
                        timestamp,
                        payload: page[ptr..ptr + event_size].to_vec(),
                    });
                    ptr += event_size;
                }
            }
        }
        assert_eq!(ptr, end, "records do not end exactly at the data size");
        (records, stamped)
    }

    #[repr(C)]
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct TestMessage {
        thread_index: u32,
        timestamp_nanos: u64,
        delta: u64,
        data: [u8; 12],
    }
    /// Returns the `data_size` field of the page header at the start of `page`.
    fn read_data_size(page: &[u8]) -> usize {
        assert!(page.len() >= LocklessRingBuffer::PAGE_HEADER_SIZE, "page shorter than header");
        let mut size_bytes = [0u8; 8];
        size_bytes.copy_from_slice(
            &page[LocklessRingBuffer::DATA_SIZE_OFFSET..LocklessRingBuffer::PAGE_HEADER_SIZE],
        );
        u64::from_le_bytes(size_bytes) as usize
    }

    impl TestMessage {
        pub const SIZE: usize = 32;
        fn to_bytes(&self) -> [u8; TestMessage::SIZE] {
            let mut bytes = [0u8; TestMessage::SIZE];
            bytes[0..4].copy_from_slice(&self.thread_index.to_le_bytes());
            bytes[4..12].copy_from_slice(&self.timestamp_nanos.to_le_bytes());
            bytes[12..20].copy_from_slice(&self.delta.to_le_bytes());
            bytes[20..32].copy_from_slice(&self.data);
            bytes
        }
        fn from_bytes(bytes: &[u8]) -> Self {
            let mut thread_index = [0u8; 4];
            thread_index.copy_from_slice(&bytes[0..4]);
            let mut timestamp_nanos = [0u8; 8];
            timestamp_nanos.copy_from_slice(&bytes[4..12]);
            let mut delta = [0u8; 8];
            delta.copy_from_slice(&bytes[12..20]);
            let mut data = [0u8; 12];
            data.copy_from_slice(&bytes[20..32]);
            Self {
                thread_index: u32::from_le_bytes(thread_index),
                timestamp_nanos: u64::from_le_bytes(timestamp_nanos),
                delta: u64::from_le_bytes(delta),
                data,
            }
        }
    }
    #[test]
    fn test_init() {
        let buffer =
            LocklessRingBuffer::new(3 * (*PAGE_SIZE) as usize, false, fuchsia_trace::Id::new())
                .unwrap();
        assert_eq!(buffer.size_bytes(), 3 * (*PAGE_SIZE) as usize);
    }
    #[test]
    fn test_reserve() {
        let buffer =
            LocklessRingBuffer::new(3 * (*PAGE_SIZE) as usize, false, fuchsia_trace::Id::new())
                .unwrap();
        let res = buffer.reserve(100).unwrap();
        assert_eq!(res.0.size, 100);
        assert_eq!(res.0.offset, LocklessRingBuffer::PAGE_HEADER_SIZE);
        assert_eq!(res.0.node_idx, 0);
    }
    #[test]
    fn test_commit() {
        let buffer =
            LocklessRingBuffer::new(3 * (*PAGE_SIZE) as usize, false, fuchsia_trace::Id::new())
                .unwrap();
        let res = buffer.reserve(100).unwrap();
        buffer.commit(res.0);
        assert_eq!(buffer.nodes[0].active_writers.load(Ordering::Relaxed), PAGE_ACTIVE_BIT);
    }
    #[test]
    fn test_swap_reader_page_empty() {
        let buffer =
            LocklessRingBuffer::new(3 * (*PAGE_SIZE) as usize, false, fuchsia_trace::Id::new())
                .unwrap();
        assert_eq!(buffer.swap_reader_page(), None);
    }
    #[test]
    fn test_swap_reader_page_success() {
        let buffer =
            LocklessRingBuffer::new(3 * (*PAGE_SIZE) as usize, false, fuchsia_trace::Id::new())
                .unwrap();
        // Fill node 0
        let res1 =
            buffer.reserve((*PAGE_SIZE) as usize - LocklessRingBuffer::PAGE_HEADER_SIZE).unwrap();
        buffer.commit(res1.0);
        // Next reserve should go to node 1
        let res2 = buffer.reserve(100).unwrap();
        assert_eq!(res2.0.node_idx, 1);
        buffer.commit(res2.0);
        // Page 0 has size > 0 and tail advanced to Page 1.
        // So swap_reader_page should succeed!
        let old_head = buffer.swap_reader_page();
        assert_eq!(old_head, Some(0));
        // And head_page should now have advanced to index 1.
        assert_eq!(buffer.head_page.load(Ordering::Relaxed), 1);
    }
    #[test]
    fn test_full_page_stays_open_until_next_writer_finalizes() {
        let buffer =
            LocklessRingBuffer::new(3 * (*PAGE_SIZE) as usize, false, fuchsia_trace::Id::new())
                .unwrap();
        let page_size = (*PAGE_SIZE) as usize;

        // Fill Node 0 exactly. Committing a fitting record does not finalize the page, so Node 0
        // remains open and unsealed until a failed claim or a `read()` call closes Node 0.
        let (res, _, _) = buffer.reserve(page_size - LocklessRingBuffer::PAGE_HEADER_SIZE).unwrap();
        buffer.commit(res);
        assert_eq!(buffer.nodes[0].active_writers.load(Ordering::Relaxed), PAGE_ACTIVE_BIT);
        assert_eq!(buffer.nodes[0].write_offset.load(Ordering::Relaxed), page_size);

        // Without an intervening read, the next reservation fails on Node 0, finalizes Node 0,
        // and lands on Node 1.
        let (res, _, _) = buffer.reserve(32).unwrap();
        assert_eq!(res.node_idx, 1);
        buffer.commit(res);
        assert_eq!(buffer.nodes[0].active_writers.load(Ordering::Relaxed), PAGE_FINALIZED_BIT);
        assert_eq!(
            buffer.nodes[0].write_offset.load(Ordering::Relaxed),
            page_size | WRITE_OFFSET_SEALED_BIT
        );
        let mut dest = VecOutputBuffer::new(page_size);
        assert_eq!(buffer.read(&mut dest).unwrap(), page_size);
        assert_eq!(read_data_size(dest.data()), page_size - LocklessRingBuffer::PAGE_HEADER_SIZE);
    }

    /// Returns a 3-page ring, without overwrite, with a 100-byte record on Node 0 and the tail
    /// on Node 1, so that Node 0 is a finalized head page. The ring is 0 -> 1 -> 0 and Node 2
    /// is the reader page, so Node 1 links to the head.
    fn new_ring_with_finalized_head_0() -> LocklessRingBuffer {
        let buffer =
            LocklessRingBuffer::new(3 * (*PAGE_SIZE) as usize, false, fuchsia_trace::Id::new())
                .unwrap();
        let (res, _, _) = buffer.reserve(100).unwrap();
        buffer.commit(res);
        let (res, _, _) =
            buffer.reserve((*PAGE_SIZE) as usize - LocklessRingBuffer::PAGE_HEADER_SIZE).unwrap();
        assert_eq!(res.node_idx, 1);
        buffer.commit(res);
        assert_eq!(buffer.nodes[1].next.load(Ordering::Relaxed), Node::make_val(0, FLAG_HEADER));
        buffer
    }

    #[test]
    fn test_swap_reader_page_skips_head_with_active_writer() {
        let buffer = new_ring_with_finalized_head_0();

        // A writer is still active on Node 0. The check before the lock must reject the page
        // before the lock CAS, so the `BeforeSwapLock` hook stays armed.
        // `test_swap_reader_page_rechecks_writers_under_lock` covers the check under the lock.
        // Relaxed: this test is single-threaded.
        buffer.nodes[0].active_writers.fetch_add(1, Ordering::Relaxed);
        let hook = set_test_hook(TestHook::BeforeSwapLock, |_| {});
        assert_eq!(buffer.swap_reader_page(), None);
        assert!(test_hook_is_armed());
        drop(hook);
        assert_eq!(buffer.nodes[1].next.load(Ordering::Relaxed), Node::make_val(0, FLAG_HEADER));

        // Relaxed: this test is single-threaded.
        buffer.nodes[0].active_writers.fetch_sub(1, Ordering::Relaxed);
        assert_eq!(buffer.swap_reader_page(), Some(0));
    }

    #[test]
    fn test_swap_reader_page_rechecks_writers_under_lock() {
        let buffer = new_ring_with_finalized_head_0();

        // A writer joins Node 0 after the check before the lock. `reserve()` joins only a page
        // with `PAGE_ACTIVE_BIT` set, so this state comes from a wrap: a writer joins Node 0 in its
        // next use, another writer finalizes it, and Node 0 becomes the head again. The check
        // under the lock must reject the page and restore `FLAG_HEADER` on the head link.
        let _hook = set_test_hook(TestHook::BeforeSwapLock, |buffer| {
            // Relaxed: this test is single-threaded.
            buffer.nodes[0].active_writers.fetch_add(1, Ordering::Relaxed);
        });
        assert_eq!(buffer.swap_reader_page(), None);
        assert!(!test_hook_is_armed());
        assert_eq!(buffer.nodes[1].next.load(Ordering::Relaxed), Node::make_val(0, FLAG_HEADER));
        assert_eq!(buffer.head_page.load(Ordering::Relaxed), 0);

        // Relaxed: this test is single-threaded.
        buffer.nodes[0].active_writers.fetch_sub(1, Ordering::Relaxed);
        assert_eq!(buffer.swap_reader_page(), Some(0));
    }

    #[test]
    fn test_swap_reader_page_rechecks_active_bit_under_lock() {
        let buffer = new_ring_with_finalized_head_0();
        // Relaxed: this test is single-threaded.
        let finalized = buffer.nodes[0].active_writers.load(Ordering::Relaxed);

        // The hook reopens Node 0 after the check before the lock. A real run never reaches this
        // state, because only the holder of the head link resets the head page. The test leaves
        // `data_size` alone, so that only the `PAGE_ACTIVE_BIT` check can reject the page. The
        // check under the lock must reject it and restore `FLAG_HEADER` on the head link.
        let _hook = set_test_hook(TestHook::BeforeSwapLock, |buffer| {
            buffer.nodes[0].active_writers.store(PAGE_ACTIVE_BIT, Ordering::Relaxed);
        });
        assert_eq!(buffer.swap_reader_page(), None);
        assert!(!test_hook_is_armed());
        assert_eq!(buffer.nodes[1].next.load(Ordering::Relaxed), Node::make_val(0, FLAG_HEADER));
        assert_eq!(buffer.head_page.load(Ordering::Relaxed), 0);

        buffer.nodes[0].active_writers.store(finalized, Ordering::Relaxed);
        assert_eq!(buffer.swap_reader_page(), Some(0));
    }

    #[test]
    fn test_swap_reader_page_rechecks_tail_under_lock() {
        let buffer = new_ring_with_finalized_head_0();
        let tail_on_node_1 = buffer.tail_page.load(Ordering::Relaxed);
        assert_eq!(tail_on_node_1.index(), 1);
        let tail_on_node_0 = tail_on_node_1.next(0);

        // After the checks before the lock, which saw the tail on Node 1, the ring wraps and the
        // tail moves onto Node 0 again, as `tail_on_node_0`, while Node 0 is the finalized head.
        // That needs a 2-node ring, as here. The hook models the wrap by storing
        // `tail_on_node_0`. The check under the lock must see the tail on Node 0, reject the
        // page, and restore `FLAG_HEADER` on the head link.
        let _hook = set_test_hook(TestHook::BeforeSwapLock, move |buffer| {
            buffer.tail_page.store(tail_on_node_0, Ordering::Relaxed);
        });
        assert_eq!(buffer.swap_reader_page(), None);
        assert!(!test_hook_is_armed());
        assert_eq!(buffer.nodes[1].next.load(Ordering::Relaxed), Node::make_val(0, FLAG_HEADER));
        assert_eq!(buffer.head_page.load(Ordering::Relaxed), 0);

        buffer.tail_page.store(tail_on_node_0.next(1), Ordering::Relaxed);
        assert_eq!(buffer.swap_reader_page(), Some(0));
    }

    #[test]
    fn test_swap_reader_page_reports_held_head_link() {
        let buffer = new_ring_with_finalized_head_0();

        // The head link is held in `FLAG_UPDATE`, as an overwriter holds it. The reader must
        // report Nothing ready rather than wait, and leave the link alone.
        let held = Node::make_val(0, FLAG_UPDATE);
        buffer.nodes[1].next.store(held, Ordering::Relaxed);
        assert_eq!(buffer.swap_reader_page(), None);
        assert_eq!(buffer.nodes[1].next.load(Ordering::Relaxed), held);

        buffer.nodes[1].next.store(Node::make_val(0, FLAG_HEADER), Ordering::Relaxed);
        assert_eq!(buffer.swap_reader_page(), Some(0));
    }

    #[test]
    fn test_swap_reader_page_retries_after_head_moves() {
        let page_size = (*PAGE_SIZE) as usize;
        let buffer =
            LocklessRingBuffer::new(4 * page_size, true, fuchsia_trace::Id::new()).unwrap();
        // The ring is 0 -> 1 -> 2 -> 0, and Node 3 is the reader page. Put records on Nodes 0
        // and 1 and move the tail to Node 2.
        let (res, _, _) = buffer.reserve(100).unwrap();
        buffer.commit(res);
        let (res, _, _) = buffer.reserve(page_size - LocklessRingBuffer::PAGE_HEADER_SIZE).unwrap();
        assert_eq!(res.node_idx, 1);
        buffer.commit(res);
        let (res, _, _) = buffer.reserve(32).unwrap();
        assert_eq!(res.node_idx, 2);
        buffer.commit(res);

        // After the checks before the lock, an overwriter drops Node 0 and makes Node 1 the
        // head. The lock CAS on Node 2's link fails, and because `head_page` moved, the reader
        // must retry and take Node 1.
        let _hook = set_test_hook(TestHook::BeforeSwapLock, |buffer| {
            buffer.nodes[0].next.store(Node::make_val(1, FLAG_HEADER), Ordering::Relaxed);
            buffer.head_page.store(1, Ordering::Relaxed);
            buffer.nodes[2].next.store(Node::make_val(0, FLAG_NORMAL), Ordering::Relaxed);
        });
        assert_eq!(buffer.swap_reader_page(), Some(1));
        assert!(!test_hook_is_armed());
        assert_eq!(buffer.head_page.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn test_swap_reader_page_holds_head_link_until_head_page_store() {
        let page_size = (*PAGE_SIZE) as usize;
        let buffer =
            LocklessRingBuffer::new(4 * page_size, true, fuchsia_trace::Id::new()).unwrap();
        // The ring is 0 -> 1 -> 2 -> 0, and Node 3 is the reader page. Put records on Nodes 0
        // and 1 and move the tail to Node 2.
        let (res, _, _) = buffer.reserve(100).unwrap();
        buffer.commit(res);
        let (res, _, _) = buffer.reserve(page_size - LocklessRingBuffer::PAGE_HEADER_SIZE).unwrap();
        assert_eq!(res.node_idx, 1);
        buffer.commit(res);
        let (res, _, _) = buffer.reserve(32).unwrap();
        assert_eq!(res.node_idx, 2);
        buffer.commit(res);

        // The swap takes Node 0. Before the swap stores `head_page`, a writer on Node 2, the
        // tail, tries to advance. Node 2's `next` must still hold `FLAG_UPDATE`, so the writer
        // yields. If the swap unlocked Node 2's `next` first, the writer would move the tail onto
        // Node 3 before `head_page` names Node 1.
        let observed = Rc::new(Cell::new(None));
        let hook_observed = observed.clone();
        let _hook = set_test_hook(TestHook::BeforeHeadPageStore, move |buffer| {
            let tail_val = buffer.tail_page.load(Ordering::Relaxed);
            hook_observed.set(Some((
                buffer.head_page.load(Ordering::Relaxed),
                buffer.nodes[2].next.load(Ordering::Relaxed),
                buffer.advance_to_next_page(
                    &buffer.nodes[2],
                    tail_val,
                    PageClosed(()),
                    &mut YieldTracker::default(),
                ),
            )));
        });
        assert_eq!(buffer.swap_reader_page(), Some(0));
        assert!(!test_hook_is_armed());
        assert_eq!(
            observed.take(),
            Some((0, Node::make_val(0, FLAG_UPDATE), AdvanceResult::Yielded))
        );
        assert_eq!(buffer.dropped_pages(), 0);
        assert_eq!(buffer.head_page.load(Ordering::Relaxed), 1);
        assert_eq!(buffer.nodes[2].next.load(Ordering::Relaxed), Node::make_val(3, FLAG_NORMAL));
    }

    #[test]
    fn test_reserve_rechecks_tail_after_join() {
        let buffer =
            LocklessRingBuffer::new(4 * (*PAGE_SIZE) as usize, false, fuchsia_trace::Id::new())
                .unwrap();
        let tail_val = buffer.tail_page.load(Ordering::Relaxed);
        assert_eq!(tail_val.index(), 0);
        // The writer joins Node 0, and before it re-checks `tail_page`, the tail moves on to
        // Node 1. Node 0 is left open and empty, like a page that `swap_reader_page()` has just
        // put back into the ring. The writer must leave Node 0 and reserve on the new tail.
        let _hook = set_test_hook(TestHook::AfterJoin, move |buffer| {
            buffer.tail_page.store(tail_val.next(1), Ordering::Relaxed);
        });

        let (res, _, _) = reserve_without_gap(&buffer, 32).unwrap();
        let reserved_node = res.node_idx;
        buffer.commit(res);

        assert!(!test_hook_is_armed());
        assert_eq!(reserved_node, 1);
        assert_eq!(buffer.nodes[0].active_writers.load(Ordering::Relaxed), PAGE_ACTIVE_BIT);
        assert_eq!(
            buffer.nodes[0].write_offset.load(Ordering::Relaxed),
            LocklessRingBuffer::PAGE_HEADER_SIZE
        );
    }

    #[test]
    fn test_active_writer_drop_releases_writer_count() {
        let buffer =
            LocklessRingBuffer::new(4 * (*PAGE_SIZE) as usize, false, fuchsia_trace::Id::new())
                .unwrap();

        let writer = buffer.nodes[0].try_join().expect("active tail page should accept a writer");
        assert_eq!(buffer.nodes[0].active_writers.load(Ordering::Relaxed), PAGE_ACTIVE_BIT + 1);

        drop(writer);
        assert_eq!(buffer.nodes[0].active_writers.load(Ordering::Relaxed), PAGE_ACTIVE_BIT);
    }

    /// Fills a 4-page overwrite ring until the tail is on node 2, whose `next` is the
    /// `FLAG_HEADER` link to the head, node 0. Returns the tail.
    fn fill_until_tail_meets_head(buffer: &LocklessRingBuffer) -> TailVal {
        let record_size = (*PAGE_SIZE) as usize - LocklessRingBuffer::PAGE_HEADER_SIZE;
        for _ in 0..3 {
            let (res, _, _) = buffer.reserve(record_size).unwrap();
            buffer.commit(res);
        }
        let tail_val = buffer.tail_page.load(Ordering::Relaxed);
        assert_eq!(tail_val.index(), 2);
        assert_eq!(buffer.nodes[2].next.load(Ordering::Relaxed), Node::make_val(0, FLAG_HEADER));
        tail_val
    }

    #[test]
    fn test_overwrite_rechecks_head_writers_under_lock() {
        let buffer =
            LocklessRingBuffer::new(4 * (*PAGE_SIZE) as usize, true, fuchsia_trace::Id::new())
                .unwrap();
        let tail_val = fill_until_tail_meets_head(&buffer);

        // The hook adds a writer to the closed head page after the overwriter's early check. No
        // writer can join a closed page, so a real run never reaches this state. The test shows
        // that the overwriter decides from its `active_writers` load under the lock, not from the
        // early check.
        let _hook = set_test_hook(TestHook::BeforeOverwriteLock, |buffer| {
            buffer.nodes[0].active_writers.fetch_add(1, Ordering::Relaxed);
        });

        let mut yield_tracker = YieldTracker::default();
        let result = buffer.advance_to_next_page(
            &buffer.nodes[2],
            tail_val,
            PageClosed(()),
            &mut yield_tracker,
        );

        assert!(!test_hook_is_armed());
        assert_eq!(result, AdvanceResult::Yielded);
        // The check under the lock rejected the page, not a failed lock CAS.
        assert_eq!(yield_tracker.node_match, 1);
        assert_eq!(yield_tracker.head_lock, 0);
        assert_eq!(buffer.dropped_pages(), 0);
        assert_eq!(buffer.head_page.load(Ordering::Relaxed), 0);
        assert_eq!(buffer.tail_page.load(Ordering::Relaxed), tail_val);
        assert_eq!(buffer.nodes[2].next.load(Ordering::Relaxed), Node::make_val(0, FLAG_HEADER));
    }

    #[test]
    fn test_overwrite_rechecks_tail_under_lock() {
        let buffer =
            LocklessRingBuffer::new(4 * (*PAGE_SIZE) as usize, true, fuchsia_trace::Id::new())
                .unwrap();
        let tail_val = fill_until_tail_meets_head(&buffer);

        // Between the overwriter's checks and its lock, the ring wraps and the tail comes back to
        // node 2 in a later generation. The stale overwriter must not drop the head page.
        let wrapped = tail_val.next(tail_val.index() as usize);
        let _hook = set_test_hook(TestHook::BeforeOverwriteLock, move |buffer| {
            buffer.tail_page.store(wrapped, Ordering::Relaxed);
        });

        let result = buffer.advance_to_next_page(
            &buffer.nodes[2],
            tail_val,
            PageClosed(()),
            &mut YieldTracker::default(),
        );

        assert!(!test_hook_is_armed());
        assert_eq!(result, AdvanceResult::Advanced);
        assert_eq!(buffer.dropped_pages(), 0);
        assert_eq!(buffer.head_page.load(Ordering::Relaxed), 0);
        assert_eq!(buffer.tail_page.load(Ordering::Relaxed), wrapped);
        assert_eq!(buffer.nodes[2].next.load(Ordering::Relaxed), Node::make_val(0, FLAG_HEADER));
    }

    #[test]
    fn test_overwrite_resets_page_and_holds_head_link() {
        let buffer =
            LocklessRingBuffer::new(4 * (*PAGE_SIZE) as usize, true, fuchsia_trace::Id::new())
                .unwrap();
        let tail_val = fill_until_tail_meets_head(&buffer);

        // Node 2 is the tail, and Node 0 is the head. While the overwriter is between its unlock
        // of Node 2's `next` and the publish of the new head link, Node 0 must already be reset,
        // the tail must still be on Node 2, and Node 0's `next` must still hold `FLAG_UPDATE`. A
        // writer that moves the tail onto Node 0 and tries to advance off it must yield, not move
        // the tail onto Node 1, the new head.
        let _hook = set_test_hook(TestHook::BeforeOverwritePublish, move |buffer| {
            let node = &buffer.nodes[0];
            assert_eq!(node.active_writers.load(Ordering::Relaxed), PAGE_ACTIVE_BIT);
            assert_eq!(
                node.write_offset.load(Ordering::Relaxed),
                LocklessRingBuffer::PAGE_HEADER_SIZE
            );
            let mut size_bytes = [0u8; 8];
            node.page_data.read_at(LocklessRingBuffer::DATA_SIZE_OFFSET, &mut size_bytes);
            assert_eq!(u64::from_le_bytes(size_bytes), 0);
            assert_eq!(
                buffer.nodes[2].next.load(Ordering::Relaxed),
                Node::make_val(0, FLAG_NORMAL)
            );
            assert_eq!(node.next.load(Ordering::Relaxed), Node::make_val(1, FLAG_UPDATE));
            assert_eq!(buffer.tail_page.load(Ordering::Relaxed), tail_val);
            // A reader that loads the new `head_page` fails its lock CAS on Node 0's `next` and
            // does not take Node 1.
            assert_eq!(buffer.swap_reader_page(), None);

            let mut yield_tracker = YieldTracker::default();
            let result = buffer.advance_to_next_page(
                &buffer.nodes[2],
                tail_val,
                PageClosed(()),
                &mut yield_tracker,
            );
            assert_eq!(result, AdvanceResult::Advanced);
            let new_tail_val = buffer.tail_page.load(Ordering::Relaxed);
            assert_eq!(new_tail_val, tail_val.next(0));
            let result =
                buffer.advance_to_next_page(node, new_tail_val, PageClosed(()), &mut yield_tracker);
            assert_eq!(result, AdvanceResult::Yielded);
            assert_eq!(yield_tracker.update_flag, 1);
        });

        let result = buffer.advance_to_next_page(
            &buffer.nodes[2],
            tail_val,
            PageClosed(()),
            &mut YieldTracker::default(),
        );

        assert!(!test_hook_is_armed());
        assert_eq!(result, AdvanceResult::Advanced);
        assert_eq!(buffer.dropped_pages(), 1);
        assert_eq!(buffer.head_page.load(Ordering::Relaxed), 1);
        assert_eq!(buffer.tail_page.load(Ordering::Relaxed), tail_val.next(0));
        assert_eq!(buffer.nodes[0].next.load(Ordering::Relaxed), Node::make_val(1, FLAG_HEADER));
    }

    #[test]
    fn test_overwrite_keeps_open_head_with_no_writers() {
        let buffer =
            LocklessRingBuffer::new(4 * (*PAGE_SIZE) as usize, true, fuchsia_trace::Id::new())
                .unwrap();
        let tail_val = fill_until_tail_meets_head(&buffer);

        // The hook reopens the closed head page after the overwriter's early check. A real run
        // never reaches this state, because every page behind the tail is closed. The overwriter
        // must keep the page, because it requires the head page closed, as the invariant at the
        // join in `reserve()` assumes.
        let _hook = set_test_hook(TestHook::BeforeOverwriteLock, |buffer| {
            buffer.nodes[0].active_writers.store(PAGE_ACTIVE_BIT, Ordering::Relaxed);
        });

        let mut yield_tracker = YieldTracker::default();
        let result = buffer.advance_to_next_page(
            &buffer.nodes[2],
            tail_val,
            PageClosed(()),
            &mut yield_tracker,
        );

        assert!(!test_hook_is_armed());
        assert_eq!(result, AdvanceResult::Yielded);
        // The check under the lock rejected the page, not a failed lock CAS.
        assert_eq!(yield_tracker.node_match, 1);
        assert_eq!(yield_tracker.head_lock, 0);
        assert_eq!(buffer.tail_page.load(Ordering::Relaxed), tail_val);
        assert_eq!(buffer.dropped_pages(), 0);
        assert_eq!(buffer.head_page.load(Ordering::Relaxed), 0);
        assert_eq!(buffer.nodes[2].next.load(Ordering::Relaxed), Node::make_val(0, FLAG_HEADER));
    }

    #[test]
    fn test_reserve_joins_page_with_close_claimed() {
        let buffer =
            LocklessRingBuffer::new(4 * (*PAGE_SIZE) as usize, false, fuchsia_trace::Id::new())
                .unwrap();
        // A closing writer has claimed the close of Node 0 (`PAGE_FINALIZED_BIT`) but has not yet
        // sealed `write_offset` or cleared `PAGE_ACTIVE_BIT`. A writer still joins Node 0 and
        // claims space there, below the offset that the closing writer's seal will read.
        buffer.nodes[0].active_writers.fetch_or(PAGE_FINALIZED_BIT, Ordering::Relaxed);

        let (res, _, _) = reserve_without_gap(&buffer, 32).unwrap();
        assert_eq!(res.node_idx, 0);
        assert_eq!(res.offset, LocklessRingBuffer::PAGE_HEADER_SIZE);
        assert_eq!(
            buffer.nodes[0].active_writers.load(Ordering::Relaxed),
            PAGE_ACTIVE_BIT | PAGE_FINALIZED_BIT | 1
        );
        assert_eq!(
            buffer.nodes[0].write_offset.load(Ordering::Relaxed),
            LocklessRingBuffer::PAGE_HEADER_SIZE + 32
        );
        assert_eq!(buffer.tail_page.load(Ordering::Relaxed), TailVal::INITIAL);
        buffer.commit(res);
        assert_eq!(
            buffer.nodes[0].active_writers.load(Ordering::Relaxed),
            PAGE_ACTIVE_BIT | PAGE_FINALIZED_BIT
        );

        // The closing writer now seals `write_offset`, but has not yet cleared `PAGE_ACTIVE_BIT`.
        // A writer still joins Node 0, but the seal rejects its claim. Its `finalize_and_leave()`
        // finds the close already claimed and leaves without writing `data_size`, and the writer
        // moves the tail and reserves on Node 1.
        buffer.nodes[0].write_offset.fetch_or(WRITE_OFFSET_SEALED_BIT, Ordering::Relaxed);
        let (res, _, _) = reserve_without_gap(&buffer, 32).unwrap();
        assert_eq!(res.node_idx, 1);
        buffer.commit(res);
        assert_eq!(
            buffer.nodes[0].active_writers.load(Ordering::Relaxed),
            PAGE_ACTIVE_BIT | PAGE_FINALIZED_BIT
        );
        let mut size_bytes = [0u8; 8];
        buffer.nodes[0].page_data.read_at(LocklessRingBuffer::DATA_SIZE_OFFSET, &mut size_bytes);
        assert_eq!(u64::from_le_bytes(size_bytes), 0);
        assert_eq!(buffer.tail_page.load(Ordering::Relaxed), TailVal::INITIAL.next(1));
    }

    #[test]
    fn test_reserve_on_page_recycled_by_swap() {
        let buffer =
            LocklessRingBuffer::new(5 * (*PAGE_SIZE) as usize, false, fuchsia_trace::Id::new())
                .unwrap();
        let full = (*PAGE_SIZE) as usize - LocklessRingBuffer::PAGE_HEADER_SIZE;
        let write = |size: usize, byte: u8| {
            let (res, _, _) = reserve_without_gap(&buffer, size).unwrap();
            let node_idx = res.node_idx;
            res.write_at(0, &vec![byte; size]);
            buffer.commit(res);
            node_idx
        };
        let read = || {
            let mut dest = VecOutputBuffer::new((*PAGE_SIZE) as usize);
            assert_eq!(buffer.read(&mut dest).unwrap(), (*PAGE_SIZE) as usize);
            dest.data().to_vec()
        };
        // Ring nodes 0 to 3, reader page 4. Fill Nodes 0 and 1 and start Node 2.
        assert_eq!(write(full, 0xaa), 0);
        assert_eq!(write(full, 0xaa), 1);
        assert_eq!(write(32, 0xaa), 2);
        // The first read takes Node 0 and links in the reader page, Node 4, which was never
        // used. The second takes Node 1 and links Node 0 back in, after Node 4.
        read();
        read();
        // Finalize Node 2 and fill Nodes 3 and 4, so that the tail reaches the recycled Node 0.
        assert_eq!(write(full, 0xbb), 3);
        assert_eq!(write(full, 0xbb), 4);

        // Node 0 was finalized and full in its last use. Its reset must let a writer claim it from
        // the start of the record area.
        let (res, _, _) = reserve_without_gap(&buffer, 32).unwrap();
        let recycled_node = res.node_idx;
        let recycled_offset = res.offset - recycled_node * (*PAGE_SIZE) as usize;
        res.write_at(0, &[0x55; 32]);
        buffer.commit(res);
        // Finalize Node 0. The ring is full without overwrite, so the reservation fails after
        // the page is finalized.
        assert_eq!(reserve_without_gap(&buffer, full).unwrap_err(), starnix_uapi::errno!(ENOSPC));
        // Read Node 2, which frees Node 1 for the tail, so Node 0 is no longer the tail. Then
        // read Nodes 3, 4 and 0.
        read();
        assert_eq!(write(32, 0xcc), 1);
        read();
        read();
        let page = read();

        assert_eq!(recycled_node, 0);
        assert_eq!(recycled_offset, LocklessRingBuffer::PAGE_HEADER_SIZE);
        assert_eq!(read_data_size(&page), 32);
        let records =
            LocklessRingBuffer::PAGE_HEADER_SIZE..LocklessRingBuffer::PAGE_HEADER_SIZE + 32;
        assert_eq!(&page[records], &[0x55; 32]);
    }

    #[test]
    fn test_concurrent_reserve() {
        use std::sync::Arc;
        let buffer = Arc::new(
            LocklessRingBuffer::new(3 * (*PAGE_SIZE) as usize, false, fuchsia_trace::Id::new())
                .unwrap(),
        );
        let mut handles = vec![];
        for _ in 0..5 {
            let buffer_clone = Arc::clone(&buffer);
            let handle = std::thread::spawn(move || {
                for _ in 0..20 {
                    if let Ok(res) = buffer_clone.reserve(10) {
                        buffer_clone.commit(res.0);
                    }
                }
            });
            handles.push(handle);
        }
        for handle in handles {
            handle.join().unwrap();
        }
        for i in 0..buffer.nodes.len() {
            assert_eq!(buffer.nodes[i].active_writers.load(Ordering::Relaxed), PAGE_ACTIVE_BIT);
        }
    }
    #[test]
    fn test_reserve_moves_to_next_page() {
        let buffer =
            LocklessRingBuffer::new(3 * (*PAGE_SIZE) as usize, false, fuchsia_trace::Id::new())
                .unwrap();
        // Reserve most of the page, leaving only 50 bytes
        let res1 = buffer
            .reserve((*PAGE_SIZE) as usize - LocklessRingBuffer::PAGE_HEADER_SIZE - 50)
            .unwrap();
        buffer.commit(res1.0);
        // Try to reserve 100 bytes. It shouldn't fit on node 0.
        let res2 = buffer.reserve(100).unwrap();
        // It should be on node 1.
        assert_eq!(res2.0.node_idx, 1);
        assert_eq!(res2.0.offset, (*PAGE_SIZE) as usize + LocklessRingBuffer::PAGE_HEADER_SIZE);
    }
    #[test]
    fn test_reserve_overwrite() {
        let buffer =
            LocklessRingBuffer::new(3 * (*PAGE_SIZE) as usize, true, fuchsia_trace::Id::new())
                .unwrap();
        // Fill node 0 and commit
        let res1 =
            buffer.reserve((*PAGE_SIZE) as usize - LocklessRingBuffer::PAGE_HEADER_SIZE).unwrap();
        buffer.commit(res1.0);
        // Fill node 1 but do NOT commit
        let _res2 =
            buffer.reserve((*PAGE_SIZE) as usize - LocklessRingBuffer::PAGE_HEADER_SIZE).unwrap();
        // Now tail is at node 1. Next reserve wants to move to node 0.
        // But commit is still at node 0.
        // So it should trigger overwrite.
        let res3 = buffer.reserve(100).unwrap();
        // It should succeed and be on node 0.
        assert_eq!(res3.0.node_idx, 0);
        assert_eq!(buffer.dropped_pages(), 1);
        // And head_page should have advanced to 1.
        assert_eq!(buffer.head_page.load(Ordering::Relaxed), 1);
    }
    #[test]
    fn test_read() {
        let buffer =
            LocklessRingBuffer::new(3 * (*PAGE_SIZE) as usize, false, fuchsia_trace::Id::new())
                .unwrap();
        let res1 =
            buffer.reserve((*PAGE_SIZE) as usize - LocklessRingBuffer::PAGE_HEADER_SIZE).unwrap();
        let data = vec![1u8; (*PAGE_SIZE) as usize - LocklessRingBuffer::PAGE_HEADER_SIZE];
        res1.0.write_at(0, &data);
        buffer.commit(res1.0);
        // Advance commit page to node 1
        let res2 = buffer.reserve(100).unwrap();
        buffer.commit(res2.0);
        let mut dest = VecOutputBuffer::new((*PAGE_SIZE) as usize);
        let result = buffer.read(&mut dest);
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), (*PAGE_SIZE) as usize);
        assert_eq!(&dest.data()[LocklessRingBuffer::PAGE_HEADER_SIZE..], &data[..]);
    }
    #[test]
    fn test_enable_disable() {
        let buffer =
            LocklessRingBuffer::new(3 * (*PAGE_SIZE) as usize, false, fuchsia_trace::Id::new())
                .unwrap();
        assert!(buffer.disable().is_ok());
        assert_eq!(buffer.ref_count.load(Ordering::Relaxed) & RING_ENABLED_BIT, 0);
        let res = buffer.reserve(100);
        assert_eq!(res.unwrap_err(), starnix_uapi::errno!(ENOMEM));
        assert!(buffer.enable().is_ok());
        assert_eq!(buffer.size_bytes(), 3 * (*PAGE_SIZE) as usize);
        let res = buffer.reserve(100);
        assert!(res.is_ok());
    }

    // Mirrors how starnix_core's TraceEventQueue uses the ring: create it in overwrite mode with a
    // page-multiple size larger than the minimum, disable it, then enable it.
    #[test]
    fn test_enable_after_disable_restores_requested_size() {
        let size_bytes = 512 * (*PAGE_SIZE) as usize;
        let buffer = LocklessRingBuffer::new(size_bytes, true, fuchsia_trace::Id::new()).unwrap();
        assert_eq!(buffer.size_bytes(), size_bytes);

        buffer.disable().unwrap();
        assert_eq!(buffer.vmo.get_size().unwrap(), 0);

        buffer.enable().unwrap();
        assert_eq!(buffer.size_bytes(), size_bytes);
        assert_eq!(buffer.vmo.get_size().unwrap(), size_bytes as u64);
    }
    // Spawns a reader thread that periodically drains the lockless ring buffer.
    fn start_reader_thread(
        buffer_reader: Arc<LocklessRingBuffer>,
        writers_done_reader: Arc<std::sync::atomic::AtomicBool>,
    ) -> std::thread::JoinHandle<Vec<TestMessage>> {
        start_gated_reader_thread(buffer_reader, writers_done_reader, false)
    }

    // Spawns a reader thread that optionally yields until at least one page has been
    // dropped (overwritten) by writers before draining.
    fn start_gated_reader_thread(
        buffer_reader: Arc<LocklessRingBuffer>,
        writers_done_reader: Arc<std::sync::atomic::AtomicBool>,
        wait_for_dropped_pages: bool,
    ) -> std::thread::JoinHandle<Vec<TestMessage>> {
        std::thread::spawn(move || {
            if wait_for_dropped_pages {
                while buffer_reader.dropped_pages() == 0
                    && !writers_done_reader.load(Ordering::Acquire)
                {
                    std::thread::yield_now();
                }
            }
            let mut all_messages = Vec::new();
            let mut dest = VecOutputBuffer::new((*PAGE_SIZE) as usize);
            let mut consecutive_eagain = 0;
            loop {
                let done_before_read = writers_done_reader.load(Ordering::Acquire);
                dest.reset();
                match buffer_reader.read(&mut dest) {
                    Ok(bytes_read) => {
                        consecutive_eagain = 0;
                        assert_eq!(bytes_read, (*PAGE_SIZE) as usize);
                        let mut header_ts_bytes = [0u8; 8];
                        header_ts_bytes.copy_from_slice(&dest.data()[0..8]);
                        let header_timestamp = u64::from_le_bytes(header_ts_bytes);
                        let data_size = read_data_size(dest.data());
                        let max_offset = LocklessRingBuffer::PAGE_HEADER_SIZE + data_size;
                        let mut offset = LocklessRingBuffer::PAGE_HEADER_SIZE;
                        let mut first_msg = true;
                        while offset + TestMessage::SIZE <= max_offset {
                            // Skip the `TIME_STAMP` record that `reserve()` puts before a message
                            // more than `MAX_TIME_DELTA_NANOS` after the previous one. A message
                            // starts with `thread_index`, which is never `RINGBUF_TYPE_TIME_STAMP`.
                            let header = u32::from_le_bytes(
                                dest.data()[offset..offset + 4].try_into().unwrap(),
                            );
                            if header & ((1 << LocklessRingBuffer::TYPE_OR_LENGTH_BITS) - 1)
                                == LocklessRingBuffer::RINGBUF_TYPE_TIME_STAMP
                            {
                                offset += LocklessRingBuffer::TIME_STAMP_RECORD_SIZE;
                                continue;
                            }
                            let msg_bytes = &dest.data()[offset..offset + TestMessage::SIZE];
                            let msg = TestMessage::from_bytes(msg_bytes);
                            if first_msg {
                                if header_timestamp != msg.timestamp_nanos {
                                    println!(
                                        "HEADER TIMESTAMP MISMATCH: header={}, msg={}",
                                        header_timestamp, msg.timestamp_nanos
                                    );
                                }
                                first_msg = false;
                            }
                            all_messages.push(msg);
                            offset += TestMessage::SIZE;
                        }
                    }
                    Err(e) if e == starnix_uapi::errno!(EAGAIN) => {
                        if done_before_read {
                            let head_val = buffer_reader.head_page.load(Ordering::Relaxed);
                            let tail_val = buffer_reader.tail_page.load(Ordering::Relaxed);
                            // Once `done_before_read` is true, every writer committed before this
                            // `read()` started, so `EAGAIN` with `head_page` on `tail_page` means
                            // all pages including the final partial tail page have been drained.
                            if Node::get_index(head_val) == tail_val.index() as usize {
                                break;
                            }
                            consecutive_eagain += 1;
                            assert!(
                                consecutive_eagain < 500,
                                "LocklessRingBuffer reader stuck: consecutive EAGAIN limit exceeded (5s) after writers finished. head_page={}, tail_page={}, reader_page={}",
                                Node::get_index(head_val),
                                tail_val.index(),
                                buffer_reader.reader_page.load(Ordering::Relaxed)
                            );
                        }
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                    Err(e) => panic!("Unexpected error from read: {:?}", e),
                }
            }
            all_messages
        })
    }
    fn check_all_message_data(all_messages: &[TestMessage], num_threads: u32) {
        let mut prev_timestamp = 0;
        let mut thread_counts = vec![0; num_threads as usize];
        let mut out_of_order = 0;
        let mut corrupted = 0;
        for msg in all_messages {
            if msg.timestamp_nanos < prev_timestamp {
                println!("OUT OF ORDER: prev_timestamp={}, current={:?}", prev_timestamp, msg);
                out_of_order += 1;
            }
            prev_timestamp = msg.timestamp_nanos;
            if &msg.data != b"Event data\0\0" || msg.thread_index >= num_threads {
                println!("CORRUPTED: msg={:?}", msg);
                corrupted += 1;
            } else {
                thread_counts[msg.thread_index as usize] += 1;
            }
        }
        println!(
            "TEST_RESULT: Read {} messages, {} out of order, {} corrupted. Thread counts: {:?}",
            all_messages.len(),
            out_of_order,
            corrupted,
            thread_counts
        );
        // We do not assert out_of_order is 0 because wait-free reservation can cause slight reordering of timestamps.
        assert_eq!(corrupted, 0, "Found corrupted messages");
    }
    #[test]
    fn test_concurrent_read_write_4() {
        let num_threads = 4;
        let msgs_per_thread = 64;
        // 4 threads * 64 msgs * 32 bytes = 8192 bytes.
        // Each page holds (4096 - 16) / 32 = 127 msgs, and a concurrent reader can close a partial
        // tail page mid-run, so use 5 pages (4 circle pages).
        let buffer = Arc::new(
            LocklessRingBuffer::new(5 * (*PAGE_SIZE) as usize, false, fuchsia_trace::Id::new())
                .unwrap(),
        );
        let writers_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut handles = vec![];
        // Spawn reader
        let buffer_reader = Arc::clone(&buffer);
        let writers_done_reader = Arc::clone(&writers_done);
        let reader_handle = start_reader_thread(buffer_reader, writers_done_reader);
        // Spawn writers
        for thread_index in 0..num_threads {
            let buffer_clone = Arc::clone(&buffer);
            let handle = std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(10 + thread_index as u64));
                for _ in 0..msgs_per_thread {
                    // Reserve exactly TestMessage::SIZE bytes
                    let (res, now, delta) =
                        reserve_retrying_enospc(&buffer_clone, TestMessage::SIZE);
                    let msg = TestMessage {
                        thread_index,
                        timestamp_nanos: now.into_nanos() as u64,
                        delta: delta.into_nanos() as u64,
                        data: *b"Event data\0\0",
                    };
                    res.write_at(0, &msg.to_bytes());
                    buffer_clone.commit(res);
                    std::thread::sleep(std::time::Duration::from_nanos(thread_index as u64));
                }
            });
            handles.push(handle);
        }
        for handle in handles {
            handle.join().unwrap();
        }
        writers_done.store(true, Ordering::Release);
        let all_messages = reader_handle.join().unwrap();
        // Check the messages
        check_all_message_data(&all_messages, num_threads);
        assert_eq!(
            all_messages.len(),
            256,
            "Expected all 256 messages, got {}",
            all_messages.len()
        );
    }
    #[test]
    fn test_concurrent_read_write_1_thread() {
        let num_threads = 1;
        let msgs_per_thread = 256;
        // 1 thread * 256 msgs = 256 msgs.
        // Each page holds 127 msgs. 256 msgs requires 3 data pages.
        // We use 5 pages total to provide enough capacity.
        let buffer = Arc::new(
            LocklessRingBuffer::new(5 * (*PAGE_SIZE) as usize, true, fuchsia_trace::Id::new())
                .unwrap(),
        );
        let writers_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut handles = vec![];
        // Spawn reader
        let buffer_reader = Arc::clone(&buffer);
        let writers_done_reader = Arc::clone(&writers_done);
        let reader_handle = start_reader_thread(buffer_reader, writers_done_reader);
        // Spawn writers
        for thread_index in 0..num_threads {
            let buffer_clone = Arc::clone(&buffer);
            let handle = std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(10 + thread_index as u64));
                for _ in 0..msgs_per_thread {
                    let (res, now, delta) =
                        reserve_without_gap(&buffer_clone, TestMessage::SIZE).unwrap();
                    let msg = TestMessage {
                        thread_index,
                        timestamp_nanos: now.into_nanos() as u64,
                        delta: delta.into_nanos() as u64,
                        data: *b"Event data\0\0",
                    };
                    res.write_at(0, &msg.to_bytes());
                    buffer_clone.commit(res);
                    std::thread::sleep(std::time::Duration::from_nanos(thread_index as u64));
                }
            });
            handles.push(handle);
        }
        for handle in handles {
            handle.join().unwrap();
        }
        writers_done.store(true, Ordering::Release);
        let all_messages = reader_handle.join().unwrap();
        check_all_message_data(&all_messages, num_threads);
        assert_eq!(
            all_messages.len(),
            256,
            "Expected all 256 messages, got {}",
            all_messages.len()
        );
    }
    #[test]
    fn test_concurrent_read_write_8_threads() {
        let num_threads = 8;
        let msgs_per_thread = 128;
        // 4 threads * 64 msgs * 32 bytes = 8192 bytes.
        // 8 threads * 128 msgs = 1024 msgs.
        // Each page holds 127 msgs. 1024 msgs requires 9 data pages.
        // We use 12 pages total to provide enough capacity so no pages are overwritten.
        let buffer = Arc::new(
            LocklessRingBuffer::new(12 * (*PAGE_SIZE) as usize, false, fuchsia_trace::Id::new())
                .unwrap(),
        );
        let writers_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let _writers_done_guard = scopeguard::guard(Arc::clone(&writers_done), |done| {
            done.store(true, Ordering::Release);
        });
        let mut handles = vec![];
        // Spawn reader
        let buffer_reader = Arc::clone(&buffer);
        let writers_done_reader = Arc::clone(&writers_done);
        let reader_handle = start_reader_thread(buffer_reader, writers_done_reader);
        // Spawn writers
        for thread_index in 0..num_threads {
            let buffer_clone = Arc::clone(&buffer);
            let handle = std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(10 + thread_index as u64));
                for _ in 0..msgs_per_thread {
                    // Reserve exactly TestMessage::SIZE bytes
                    let (res, now, delta) =
                        reserve_retrying_enospc(&buffer_clone, TestMessage::SIZE);
                    let msg = TestMessage {
                        thread_index,
                        timestamp_nanos: now.into_nanos() as u64,
                        delta: delta.into_nanos() as u64,
                        data: *b"Event data\0\0",
                    };
                    res.write_at(0, &msg.to_bytes());
                    buffer_clone.commit(res);
                    std::thread::sleep(std::time::Duration::from_nanos(thread_index as u64));
                }
            });
            handles.push(handle);
        }
        for handle in handles {
            handle.join().unwrap();
        }

        writers_done.store(true, Ordering::Release);
        let all_messages = reader_handle.join().unwrap();
        // Check the messages
        check_all_message_data(&all_messages, num_threads);
        assert_eq!(
            all_messages.len(),
            1024,
            "Expected all 1024 messages, got {}",
            all_messages.len()
        );
    }
    #[test]
    fn test_disable_waits_for_ref_count() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        let buffer = Arc::new(
            LocklessRingBuffer::new(3 * (*PAGE_SIZE) as usize, true, fuchsia_trace::Id::new())
                .unwrap(),
        );
        // Thread 1: Reserves space, keeping ref_count = 1 (plus enabled bit).
        let res = buffer.reserve(100).unwrap();
        let disable_finished = Arc::new(AtomicBool::new(false));
        let disable_finished_clone = Arc::clone(&disable_finished);
        let buffer_clone = Arc::clone(&buffer);
        // Thread 2: Calls disable. This should block because ref_count has active writers.
        let handle = std::thread::spawn(move || {
            buffer_clone.disable().unwrap();
            disable_finished_clone.store(true, Ordering::Relaxed);
        });
        // Wait for Thread 2 to start and set size_bytes to 0
        while buffer.ref_count.load(Ordering::Acquire) & RING_ENABLED_BIT != 0 {
            std::hint::spin_loop();
        }
        // Verify that disable has NOT finished
        assert!(!disable_finished.load(Ordering::Relaxed));
        // Verify that new reserves fail with ENOMEM because disable() cleared RING_ENABLED_BIT
        let res2 = buffer.reserve(100);
        assert_eq!(res2.unwrap_err(), starnix_uapi::errno!(ENOMEM));
        // Now write data and commit the first reservation.
        // If the VMO had been shrunk, write_data would panic/fault here.
        let data = vec![42u8; 100];
        res.0.write_at(0, &data);
        buffer.commit(res.0);
        // Wait for Thread 2 to finish
        handle.join().unwrap();
        // Verify disable finished
        assert!(disable_finished.load(Ordering::Relaxed));
    }
    #[test]
    fn test_reservation_drop_cancels_writer_count() {
        let buffer =
            LocklessRingBuffer::new(3 * (*PAGE_SIZE) as usize, true, fuchsia_trace::Id::new())
                .unwrap();
        // 1. Reserve space. ref_count becomes 1 (plus enabled + readable bits).
        let res = buffer.reserve(100).unwrap();
        assert_eq!(
            buffer.ref_count.load(Ordering::Relaxed),
            RING_ENABLED_BIT | RING_READABLE_BIT | 1
        );
        // 2. Drop the reservation without commit.
        std::mem::drop(res.0);
        // 3. Verify ref_count becomes 0 (plus enabled + readable bits).
        assert_eq!(buffer.ref_count.load(Ordering::Relaxed), RING_ENABLED_BIT | RING_READABLE_BIT);
        // 4. Verify that a new reservation can be committed (proving the dropped one didn't block).
        let res2 = buffer.reserve(100).unwrap();
        buffer.commit(res2.0);
    }
    #[test]
    fn test_overwrite_and_read_5_pages() {
        let num_threads = 1;
        // 6 pages total gives 5 circle pages plus 1 reader page, so after overwriting 2 pages all
        // 5 remaining data pages are readable, including the final tail page.
        let buffer = Arc::new(
            LocklessRingBuffer::new(6 * (*PAGE_SIZE) as usize, true, fuchsia_trace::Id::new())
                .unwrap(),
        );
        let writers_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        // 5 data pages capacity + 2 overwritten pages = 7 pages to write.
        // Each page holds exactly 127 messages.
        let msgs_per_thread = 7 * 127;
        let buffer_clone = Arc::clone(&buffer);
        let thread_index = 0;
        let writer_handle = std::thread::spawn(move || {
            for _ in 0..msgs_per_thread {
                let (res, now, delta) =
                    reserve_without_gap(&buffer_clone, TestMessage::SIZE).unwrap();
                let msg = TestMessage {
                    thread_index,
                    timestamp_nanos: now.into_nanos() as u64,
                    delta: delta.into_nanos() as u64,
                    data: *b"Event data\0\0",
                };
                res.write_at(0, &msg.to_bytes());
                buffer_clone.commit(res);
            }
        });
        writer_handle.join().unwrap();
        assert_eq!(buffer.dropped_pages(), 2, "Expected 2 pages to be dropped");
        writers_done.store(true, Ordering::Release);
        let buffer_reader = Arc::clone(&buffer);
        let writers_done_reader = Arc::clone(&writers_done);
        let reader_handle = start_reader_thread(buffer_reader, writers_done_reader);
        let all_messages = reader_handle.join().unwrap();
        check_all_message_data(&all_messages, num_threads);
        assert_eq!(all_messages.len(), 5 * 127, "Expected all 5 surviving pages of messages");
    }
    #[test]
    fn test_reserve_full_producer_consumer() {
        let buffer =
            LocklessRingBuffer::new(3 * (*PAGE_SIZE) as usize, false, fuchsia_trace::Id::new())
                .unwrap();
        // Fill node 0
        let res1 =
            buffer.reserve((*PAGE_SIZE) as usize - LocklessRingBuffer::PAGE_HEADER_SIZE).unwrap();
        buffer.commit(res1.0);
        // Fill node 1
        let res2 =
            buffer.reserve((*PAGE_SIZE) as usize - LocklessRingBuffer::PAGE_HEADER_SIZE).unwrap();
        buffer.commit(res2.0);
        // Buffer is full (2 data pages used, head at 0, commit at 1 but next is head).
        // Next reserve should fail with ENOSPC because overwrite is false.
        let res3 = buffer.reserve(100);
        assert_eq!(res3.unwrap_err(), starnix_uapi::errno!(ENOSPC));
    }

    #[test]
    fn test_reserve_zero_size() {
        let buffer =
            LocklessRingBuffer::new(3 * (*PAGE_SIZE) as usize, false, fuchsia_trace::Id::new())
                .unwrap();
        let res = buffer.reserve(0);
        assert_eq!(res.unwrap_err(), starnix_uapi::errno!(EINVAL));
    }
    #[test]
    fn test_concurrent_overwrite_stability() {
        let num_threads = 4;
        let msgs_per_thread = 256;
        // Small buffer to force overwrites
        let buffer = Arc::new(
            LocklessRingBuffer::new(3 * (*PAGE_SIZE) as usize, true, fuchsia_trace::Id::new())
                .unwrap(),
        );
        // Synchronously fill the active circular buffer (2 data pages) to capacity.
        // The reader thread is gated below so it does not drain the buffer until
        // the writer threads wrap around to Node 0 and trigger a dropped page.
        let max_payload = (*PAGE_SIZE) as usize - LocklessRingBuffer::PAGE_HEADER_SIZE;
        let num_msgs = max_payload / TestMessage::SIZE;
        for _ in 0..(2 * num_msgs) {
            let (res, now, delta) = reserve_without_gap(&buffer, TestMessage::SIZE).unwrap();
            let msg = TestMessage {
                thread_index: 0,
                timestamp_nanos: now.into_nanos() as u64,
                delta: delta.into_nanos() as u64,
                data: *b"Event data\0\0",
            };
            res.write_at(0, &msg.to_bytes());
            buffer.commit(res);
        }

        let writers_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut handles = vec![];

        let buffer_reader = Arc::clone(&buffer);
        let writers_done_reader = Arc::clone(&writers_done);
        // Gate reader until writers wrap around and trigger an overwrite (dropped page),
        // guaranteeing overwrite stability is exercised without relying on timing or sleeps.
        let reader_handle = start_gated_reader_thread(buffer_reader, writers_done_reader, true);

        // Spawn writers
        for thread_index in 0..num_threads {
            let buffer_clone = Arc::clone(&buffer);
            let handle = std::thread::spawn(move || {
                for _ in 0..msgs_per_thread {
                    if let Ok((res, now, delta)) = buffer_clone.reserve(TestMessage::SIZE) {
                        let msg = TestMessage {
                            thread_index,
                            timestamp_nanos: now.into_nanos() as u64,
                            delta: delta.into_nanos() as u64,
                            data: *b"Event data\0\0",
                        };
                        res.write_at(0, &msg.to_bytes());
                        buffer_clone.commit(res);
                    }
                    // Yield to allow other threads to run and cause contention
                    std::thread::yield_now();
                }
            });
            handles.push(handle);
        }
        for handle in handles {
            handle.join().unwrap();
        }
        writers_done.store(true, Ordering::Release);
        let all_messages = reader_handle.join().unwrap();
        // Check that data is not corrupted
        check_all_message_data(&all_messages, num_threads);
        // Verify that some pages were dropped (overwritten)
        assert!(buffer.dropped_pages() > 0, "Expected at least some dropped pages");
    }

    #[test]
    fn test_out_of_order_completion_same_page() {
        let buffer =
            LocklessRingBuffer::new(3 * (*PAGE_SIZE) as usize, false, fuchsia_trace::Id::new())
                .unwrap();

        let header_size = LocklessRingBuffer::PAGE_HEADER_SIZE;
        let page_size = (*PAGE_SIZE) as usize;
        let available_space = page_size - header_size;

        let size1 = available_space / 2;
        let size2 = available_space - size1;

        // Reserve first chunk
        let (res1, _, _) = reserve_without_gap(&buffer, size1).unwrap();
        // Reserve second chunk (fills the page)
        let (res2, _, _) = reserve_without_gap(&buffer, size2).unwrap();

        // Commit second chunk first (out of order)
        buffer.commit(res2);

        // Page should not be finalized yet because res1 is still active
        assert!(buffer.swap_reader_page().is_none());

        // Commit first chunk
        buffer.commit(res1);

        // Force advance tail by making a reservation that won't fit on Page 0.
        let _ = reserve_without_gap(&buffer, 10).unwrap();

        // Now page should be finalized
        let swapped = buffer.swap_reader_page();
        assert!(swapped.is_some());
        assert_eq!(swapped.unwrap(), 0); // First data page is node 0
    }

    #[test]
    fn test_concurrent_readers_rejection() {
        #[derive(Debug)]
        struct SleepingOutputBuffer {
            barrier_in_available: Arc<std::sync::Barrier>,
            barrier_test_done: Arc<std::sync::Barrier>,
        }
        impl OutputBuffer for SleepingOutputBuffer {
            fn write_each(
                &mut self,
                _callback: &mut OutputBufferCallback<'_>,
            ) -> Result<usize, Errno> {
                Ok(0)
            }
            fn available(&self) -> usize {
                // Signal the main thread that we are active and holding the read lock, and block
                // until the main thread reaches its wait point.
                self.barrier_in_available.wait();

                // Block here until the main thread has completed its concurrent read assertion.
                self.barrier_test_done.wait();

                (*PAGE_SIZE) as usize
            }
        }

        let buffer = Arc::new(
            LocklessRingBuffer::new(3 * (*PAGE_SIZE) as usize, false, fuchsia_trace::Id::new())
                .unwrap(),
        );

        let barrier_in_available = Arc::new(std::sync::Barrier::new(2));
        let barrier_test_done = Arc::new(std::sync::Barrier::new(2));

        let buffer_clone = Arc::clone(&buffer);
        let barrier_in_available_clone = Arc::clone(&barrier_in_available);
        let barrier_test_done_clone = Arc::clone(&barrier_test_done);
        let handle = std::thread::spawn(move || {
            let mut dest = SleepingOutputBuffer {
                barrier_in_available: barrier_in_available_clone,
                barrier_test_done: barrier_test_done_clone,
            };
            let _ = buffer_clone.read(&mut dest);
        });

        // Wait until the background thread enters `available()` and is holding the read lock.
        barrier_in_available.wait();

        // Perform concurrent read while background thread holds `reader_active` lock.
        let mut dest = VecOutputBuffer::new((*PAGE_SIZE) as usize);
        let res = buffer.read(&mut dest);
        assert_eq!(res.unwrap_err(), starnix_uapi::errno!(EBUSY));

        // Signal the background thread that the assertion is done and it can proceed.
        barrier_test_done.wait();

        handle.join().unwrap();
    }

    #[test]
    fn test_stale_offset_livelock() {
        let num_threads = 8;
        let msgs_per_thread = 200;
        // Small 3-page buffer to force wraparounds and high contention
        let buffer = Arc::new(
            LocklessRingBuffer::new(3 * (*PAGE_SIZE) as usize, true, fuchsia_trace::Id::new())
                .unwrap(),
        );
        let mut handles = vec![];

        for thread_index in 0..num_threads {
            let buffer_clone = Arc::clone(&buffer);
            let handle = std::thread::spawn(move || {
                for _ in 0..msgs_per_thread {
                    if let Ok((res, now, delta)) = buffer_clone.reserve(TestMessage::SIZE) {
                        let msg = TestMessage {
                            thread_index,
                            timestamp_nanos: now.into_nanos() as u64,
                            delta: delta.into_nanos() as u64,
                            data: *b"Event data\0\0",
                        };
                        res.write_at(0, &msg.to_bytes());
                        buffer_clone.commit(res);
                    }
                    std::thread::yield_now();
                }
            });
            handles.push(handle);
        }

        for handle in handles {
            handle.join().unwrap();
        }

        let dropped = buffer.dropped_pages();
        println!("High contention completed. Total dropped pages = {}", dropped);
        // Dropped pages should be reasonable and not spike to infinity or cause deadlock
        assert!(dropped > 0);
    }

    #[test]
    fn test_writer_preemption_and_overwrite_prevention() {
        let buffer = Arc::new(
            LocklessRingBuffer::new(3 * (*PAGE_SIZE) as usize, true, fuchsia_trace::Id::new())
                .unwrap(),
        );

        // 1. Thread 1 reserves space on Node 0, but delays committing (preempted)
        let res1 = reserve_without_gap(&buffer, 100).unwrap();
        assert_eq!(res1.0.node_idx, 0);

        // 2. Thread 2 fills the rest of Node 0, Node 1, and wraps around to Node 0.
        // Thread 2 should block or spin since Node 0 has active writers (active_writers > 0)
        let buffer_clone = Arc::clone(&buffer);
        let writer_finished = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let writer_finished_clone = Arc::clone(&writer_finished);

        let handle = std::thread::spawn(move || {
            // Fill Node 0
            let res2 = reserve_without_gap(
                &buffer_clone,
                (*PAGE_SIZE) as usize - LocklessRingBuffer::PAGE_HEADER_SIZE - 100,
            )
            .unwrap();
            buffer_clone.commit(res2.0);

            // Fill Node 1
            let res3 = reserve_without_gap(
                &buffer_clone,
                (*PAGE_SIZE) as usize - LocklessRingBuffer::PAGE_HEADER_SIZE,
            )
            .unwrap();
            buffer_clone.commit(res3.0);

            // Try to reserve again - wraps around to Node 0 (which still has res1 active)
            // This should block/spin until we commit res1.
            let res4 = reserve_without_gap(&buffer_clone, 100).unwrap();
            buffer_clone.commit(res4.0);

            writer_finished_clone.store(true, Ordering::Release);
        });

        // Give the thread some time to reach the block point
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(!writer_finished.load(Ordering::Acquire));

        // Now commit res1, which unblocks the wraparound writer
        buffer.commit(res1.0);

        handle.join().unwrap();
        assert!(writer_finished.load(Ordering::Acquire));
    }

    #[test]
    fn test_extreme_disable_enable_stress() {
        let num_threads = 8;
        let msgs_per_thread = 100;
        let buffer = Arc::new(
            LocklessRingBuffer::new(5 * (*PAGE_SIZE) as usize, true, fuchsia_trace::Id::new())
                .unwrap(),
        );
        let mut handles = vec![];

        // 1. Spawn 8 writer threads writing continuously until they successfully write msgs_per_thread.
        for thread_index in 0..num_threads {
            let buffer_clone = Arc::clone(&buffer);
            let handle = std::thread::spawn(move || {
                let mut count = 0;
                while count < msgs_per_thread {
                    match buffer_clone.reserve(TestMessage::SIZE) {
                        Ok((res, now, delta)) => {
                            let msg = TestMessage {
                                thread_index,
                                timestamp_nanos: now.into_nanos() as u64,
                                delta: delta.into_nanos() as u64,
                                data: *b"Event data\0\0",
                            };
                            res.write_at(0, &msg.to_bytes());
                            buffer_clone.commit(res);
                            count += 1;
                        }
                        Err(e) if e == starnix_uapi::errno!(ENOMEM) => {
                            // Expected when disabled. Yield and retry.
                            std::thread::yield_now();
                        }
                        Err(e) => panic!("Unexpected error during reserve: {:?}", e),
                    }
                }
                count
            });
            handles.push(handle);
        }

        // 2. Coordinator thread repeatedly disables and enables the ring buffer.
        let buffer_clone = Arc::clone(&buffer);
        let coordinator = std::thread::spawn(move || {
            for _ in 0..20 {
                std::thread::sleep(std::time::Duration::from_millis(5));
                // Disable the ring buffer. This must successfully wait for all active writers.
                let _dropped = buffer_clone.disable().unwrap();

                // Ensure subsequent reservations fail while disabled.
                let res = buffer_clone.reserve(TestMessage::SIZE);
                assert_eq!(res.unwrap_err(), starnix_uapi::errno!(ENOMEM));

                std::thread::sleep(std::time::Duration::from_millis(2));
                // Re-enable the ring buffer.
                let _now = buffer_clone.enable().unwrap();
            }
        });

        coordinator.join().unwrap();
        let mut total_writes = 0;
        for handle in handles {
            total_writes += handle.join().unwrap();
        }
        println!("Disable/enable stress completed. Total writes = {}", total_writes);
        assert_eq!(total_writes, num_threads * msgs_per_thread);
    }

    #[test]
    fn test_reader_loop_swapping_high_contention() {
        let num_threads = 8usize;
        let msgs_per_thread = 100;
        // 8 threads * 100 msgs * 32 bytes = 25600 bytes.
        // Each page holds 127 messages.
        // Let's make a 10-page buffer to have ample space.
        let buffer = Arc::new(
            LocklessRingBuffer::new(10 * (*PAGE_SIZE) as usize, true, fuchsia_trace::Id::new())
                .unwrap(),
        );
        let writers_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut handles = vec![];

        // Spawn unified reader thread that loops read() draining all pages.
        let buffer_reader = Arc::clone(&buffer);
        let writers_done_reader = Arc::clone(&writers_done);
        let reader_handle = start_reader_thread(buffer_reader, writers_done_reader);

        // Spawn 8 writer threads.
        for thread_index in 0..num_threads {
            let buffer_clone = Arc::clone(&buffer);
            let handle = std::thread::spawn(move || {
                for _ in 0..msgs_per_thread {
                    let (res, now, delta) = buffer_clone.reserve(TestMessage::SIZE).unwrap();
                    let msg = TestMessage {
                        thread_index: thread_index as u32,
                        timestamp_nanos: now.into_nanos() as u64,
                        delta: delta.into_nanos() as u64,
                        data: *b"Event data\0\0",
                    };
                    res.write_at(0, &msg.to_bytes());
                    buffer_clone.commit(res);
                    // Yield to cause maximum interleaving
                    std::thread::yield_now();
                }
            });
            handles.push(handle);
        }

        for handle in handles {
            handle.join().unwrap();
        }
        writers_done.store(true, Ordering::Release);
        let all_messages = reader_handle.join().unwrap();
        let messages_read = all_messages.len();
        check_all_message_data(&all_messages, num_threads as u32);
        let dropped = buffer.dropped_pages();
        println!(
            "Reader high contention completed. Messages read = {}, dropped pages = {}",
            messages_read, dropped
        );
        // Verify that the total number of read messages + dropped pages' messages covers all writes.
        let messages_per_page =
            ((*PAGE_SIZE) as usize - LocklessRingBuffer::PAGE_HEADER_SIZE) / TestMessage::SIZE;
        let total_written = num_threads * msgs_per_thread;
        let total_accounted = messages_read + (dropped as usize * messages_per_page);
        assert!(total_accounted >= total_written - messages_per_page);
    }

    #[test]
    fn test_failed_reservation_offset_boundary() {
        let buffer =
            LocklessRingBuffer::new(3 * (*PAGE_SIZE) as usize, true, fuchsia_trace::Id::new())
                .unwrap();
        let page_size = (*PAGE_SIZE) as usize;
        let max_payload = page_size - LocklessRingBuffer::PAGE_HEADER_SIZE;

        // Reserve enough space to almost fill Node 0
        let msg_size = 100;
        let num_msgs = max_payload / msg_size;
        for _ in 0..num_msgs {
            let (res, _, _) = reserve_without_gap(&buffer, msg_size).unwrap();
            buffer.commit(res);
        }

        // Check current write_offset of Node 0
        let expected_offset = LocklessRingBuffer::PAGE_HEADER_SIZE + num_msgs * msg_size;
        assert_eq!(buffer.nodes[0].write_offset.load(Ordering::Relaxed), expected_offset);

        // Now try a reservation that exceeds remaining space on Node 0.
        let (res, _, _) = reserve_without_gap(&buffer, msg_size).unwrap();
        assert_eq!(res.node_idx, 1);
        buffer.commit(res);

        // The failed reservation must not advance Node 0's write_offset, and finalizing Node 0
        // sealed it at that offset.
        assert_eq!(
            buffer.nodes[0].write_offset.load(Ordering::Relaxed),
            expected_offset | WRITE_OFFSET_SEALED_BIT
        );
    }

    #[test]
    fn test_sealed_write_offset_prevents_late_small_reservation() {
        let buffer =
            LocklessRingBuffer::new(3 * (*PAGE_SIZE) as usize, false, fuchsia_trace::Id::new())
                .unwrap();
        let page_size = (*PAGE_SIZE) as usize;
        let header_size = LocklessRingBuffer::PAGE_HEADER_SIZE;

        // Leave 80 bytes remaining on Node 0.
        let initial_size = page_size - header_size - 80;
        let (res0, _, _) = buffer.reserve(initial_size).unwrap();
        res0.write_at(0, &vec![0xAA; initial_size]);
        buffer.commit(res0);

        // A late writer joins Node 0 but has not claimed space yet when another writer finalizes
        // Node 0.
        let late_writer = buffer.nodes[0].try_join().unwrap();
        buffer.nodes[0].try_join().unwrap().finalize_and_leave();

        // The late writer now tries a 32-byte claim. 32 bytes fit in the 80 bytes left, but
        // Node 0 is sealed, so the claim must fail. Otherwise the record would sit past Node 0's
        // published `data_size` and readers would never see it.
        assert!(buffer.try_reserve_on_page(&buffer.nodes[0], 32, &zx::BootInstant::get).is_err());
        // The rejected claim left the sealed offset unchanged.
        assert_eq!(
            buffer.nodes[0].write_offset.load(Ordering::Relaxed),
            (header_size + initial_size) | WRITE_OFFSET_SEALED_BIT
        );
        drop(late_writer);

        // The writer retries through `reserve()` and lands on Node 1.
        let (res_small, _, _) = buffer.reserve(32).unwrap();
        assert_eq!(res_small.node_idx, 1);
        buffer.commit(res_small);

        let mut dest = VecOutputBuffer::new(page_size);
        let bytes_read = buffer.read(&mut dest).unwrap();
        assert_eq!(bytes_read, page_size);
        assert_eq!(read_data_size(dest.data()), initial_size);
    }

    #[test]
    fn test_stale_tail_advance_across_wraparound() {
        let buffer =
            LocklessRingBuffer::new(3 * (*PAGE_SIZE) as usize, true, fuchsia_trace::Id::new())
                .unwrap();
        let max_payload = (*PAGE_SIZE) as usize - LocklessRingBuffer::PAGE_HEADER_SIZE;

        // Capture the initial tail_val on Node 0 (generation 0, index 0).
        let stale_tail_val = buffer.tail_page.load(Ordering::Acquire);
        assert_eq!(stale_tail_val, TailVal::INITIAL);

        // Fill Node 0 and advance to Node 1.
        let (res0, _, _) = buffer.reserve(max_payload).unwrap();
        buffer.commit(res0);
        let (res1, _, _) = buffer.reserve(max_payload).unwrap();
        assert_eq!(res1.node_idx, 1);
        buffer.commit(res1);

        // Overflow Node 1, which forces an overwrite back onto Node 0 and moves head_page to
        // Node 1.
        let (res2, _, _) = buffer.reserve(100).unwrap();
        assert_eq!(res2.node_idx, 0);
        buffer.commit(res2);

        // Now tail_page points to Node 0 again (with an incremented generation counter),
        // head_page is Node 1, and nodes[0].next has FLAG_HEADER pointing to Node 1.
        let current_tail_val = buffer.tail_page.load(Ordering::Acquire);
        assert_eq!(current_tail_val.index(), 0);
        assert_eq!(current_tail_val.generation(), 2);
        assert_eq!(buffer.head_page.load(Ordering::Acquire), 1);
        assert_eq!(buffer.dropped_pages(), 1);

        // Simulate a delayed thread from generation 0 calling `advance_to_next_page()` with
        // `stale_tail_val`. It must return at the entry check without dropping Node 1 or moving
        // `tail_page` or `head_page`. This covers only the entry check.
        let mut yield_tracker = YieldTracker::default();
        let res = buffer.advance_to_next_page(
            &buffer.nodes[0],
            stale_tail_val,
            PageClosed(()),
            &mut yield_tracker,
        );
        assert_eq!(res, AdvanceResult::Advanced);
        assert_eq!(
            buffer.tail_page.load(Ordering::Acquire),
            current_tail_val,
            "Stale advance_to_next_page must not advance tail_page on a later generation"
        );
        assert_eq!(buffer.head_page.load(Ordering::Acquire), 1);
        assert_eq!(buffer.dropped_pages(), 1);
        assert_ne!(
            buffer.nodes[0].active_writers.load(Ordering::Acquire) & PAGE_ACTIVE_BIT,
            0,
            "Stale advance_to_next_page must not clear PAGE_ACTIVE_BIT on the active tail page"
        );

        // Subsequent reservation on Node 0 should still succeed on Node 0.
        let (res3, _, _) = buffer.reserve(100).unwrap();
        assert_eq!(res3.node_idx, 0);
        buffer.commit(res3);
    }

    #[test]
    fn test_new_rejects_more_nodes_than_tail_val_can_index() {
        // The check runs before the VMO is created, so this allocates nothing.
        let size_bytes = (TailVal::MAX_NODES + 1) * (*PAGE_SIZE) as usize;
        assert_eq!(
            LocklessRingBuffer::new(size_bytes, true, fuchsia_trace::Id::new()).err(),
            Some(errno!(ENOMEM))
        );
    }

    #[test]
    fn test_enable_on_new_ring_returns_creation_time() {
        let before_new = zx::BootInstant::get();
        let buffer =
            LocklessRingBuffer::new(3 * (*PAGE_SIZE) as usize, true, fuchsia_trace::Id::new())
                .unwrap();
        let after_new = zx::BootInstant::get();

        // `new()` creates the ring enabled, so enable() is a no-op that returns the time of the
        // reset done by `new()`.
        let created_at = buffer.enable().unwrap();
        assert!(before_new <= created_at && created_at <= after_new);
    }

    // Holds a reservation on the same thread in place of a writer racing on another thread, which
    // is enough because the reservation holds its references until commit.
    #[test]
    fn test_enable_with_reservation_in_flight_is_noop() {
        let buffer =
            LocklessRingBuffer::new(3 * (*PAGE_SIZE) as usize, true, fuchsia_trace::Id::new())
                .unwrap();

        // Start from a reset, as production does, so the reset time is known.
        buffer.disable().unwrap();
        let enabled_at = buffer.enable().unwrap();

        // Hold an in-flight reservation on node 0 while calling enable() on the enabled ring.
        let (res, _, _) = buffer.reserve(100).unwrap();
        assert_eq!(res.node_idx, 0);
        let ref_before = buffer.ref_count.load(Ordering::Acquire);

        // The no-op enable() returns the time of the last reset and leaves node 0 alone.
        assert_eq!(buffer.enable(), Ok(enabled_at));
        assert_eq!(buffer.ref_count.load(Ordering::Acquire), ref_before);
        assert_eq!(
            buffer.nodes[0].write_offset.load(Ordering::Relaxed),
            LocklessRingBuffer::PAGE_HEADER_SIZE + 100
        );

        // Committing the in-flight reservation must not underflow active_writers or ref_count.
        buffer.commit(res);
        assert_eq!(buffer.ref_count.load(Ordering::Acquire), RING_ENABLED_BIT | RING_READABLE_BIT);
        assert_eq!(buffer.nodes[0].active_writers.load(Ordering::Acquire) & ACTIVE_WRITERS_MASK, 0);
    }

    // `read()` takes its reference before it calls `available()`, so calling enable() from
    // `available()` runs it, on the same thread, while the reader holds that reference.
    #[test]
    fn test_enable_with_read_in_flight_is_noop() {
        struct EnablingOutputBuffer<'a> {
            buffer: &'a LocklessRingBuffer,
            enabled_at: zx::BootInstant,
        }
        impl std::fmt::Debug for EnablingOutputBuffer<'_> {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.debug_struct("EnablingOutputBuffer").finish_non_exhaustive()
            }
        }
        impl OutputBuffer for EnablingOutputBuffer<'_> {
            fn write_each(
                &mut self,
                _callback: &mut OutputBufferCallback<'_>,
            ) -> Result<usize, Errno> {
                Ok(0)
            }
            fn available(&self) -> usize {
                // The reader holds RING_READER_REF_BIT. The no-op enable() must keep it.
                assert_eq!(
                    self.buffer.ref_count.load(Ordering::Acquire),
                    RING_ENABLED_BIT | RING_READABLE_BIT | RING_READER_REF_BIT
                );
                assert_eq!(self.buffer.enable(), Ok(self.enabled_at));
                assert_eq!(
                    self.buffer.ref_count.load(Ordering::Acquire),
                    RING_ENABLED_BIT | RING_READABLE_BIT | RING_READER_REF_BIT
                );
                (*PAGE_SIZE) as usize
            }
        }

        let buffer =
            LocklessRingBuffer::new(3 * (*PAGE_SIZE) as usize, true, fuchsia_trace::Id::new())
                .unwrap();
        buffer.disable().unwrap();
        let enabled_at = buffer.enable().unwrap();

        // The ring is empty, so read() returns EAGAIN after `available()` runs.
        let mut dest = EnablingOutputBuffer { buffer: &buffer, enabled_at };
        assert_eq!(buffer.read(&mut dest), error!(EAGAIN));

        // Dropping the reader's reference must not underflow ref_count.
        assert_eq!(buffer.ref_count.load(Ordering::Acquire), RING_ENABLED_BIT | RING_READABLE_BIT);
    }

    #[test]
    fn test_reenable_resets_ring() {
        let buffer =
            LocklessRingBuffer::new(3 * (*PAGE_SIZE) as usize, true, fuchsia_trace::Id::new())
                .unwrap();
        let page_size = (*PAGE_SIZE) as usize;

        // Write one record on node 0, then drain it so read() closes node 0 and advances head and
        // tail to node 1, leaving the ring empty with `tail_before.index() == 1`.
        let (res, _, _) = buffer.reserve(100).unwrap();
        assert_eq!(res.node_idx, 0);
        buffer.commit(res);
        let mut destination_buffer = VecOutputBuffer::new(page_size);
        assert_eq!(buffer.read(&mut destination_buffer).unwrap(), page_size);
        let tail_before = buffer.tail_page.load(Ordering::Acquire);
        assert_eq!(tail_before.index(), 1);

        // Disabling the empty ring shrinks the VMO, so re-enabling resets the ring to node 0 in the
        // next generation, and later no-op enables return the new time. Two clock reads can be
        // equal, so the tail and offset checks, not the time, show that the ring was reset.
        buffer.disable().unwrap();
        assert_eq!(buffer.vmo.get_size().unwrap(), 0);
        let reenabled_at = buffer.enable().unwrap();
        assert_eq!(buffer.tail_page.load(Ordering::Acquire), tail_before.next(0));
        assert_eq!(
            buffer.nodes[0].write_offset.load(Ordering::Relaxed),
            LocklessRingBuffer::PAGE_HEADER_SIZE
        );
        assert_eq!(buffer.enable(), Ok(reenabled_at));
    }

    #[test]
    fn test_decode_ftrace_page_reads_reserved_records() {
        let buffer =
            LocklessRingBuffer::new(3 * (*PAGE_SIZE) as usize, false, fuchsia_trace::Id::new())
                .unwrap();
        // Start after the ring's initial timestamp, so that no time is raised to it.
        let t0 = buffer.prev_timestamp.load(Ordering::Relaxed) + 1_000;
        let times = [t0, t0 + 5, t0 + 5 + LocklessRingBuffer::MAX_TIME_DELTA_NANOS];
        for (i, &t) in times.iter().enumerate() {
            let payload = format!("record {i}").into_bytes();
            let (res, now, delta) =
                reserve_at(&buffer, 8 + payload.len(), zx::BootInstant::from_nanos(t as i64))
                    .unwrap();
            assert_eq!(now.into_nanos() as u64, t);
            assert_eq!(res.header_time_delta() as i64, delta.into_nanos());
            write_ftrace_record(&res, &payload);
            buffer.commit(res);
        }
        // A record that fills a page moves the tail off Node 0, which finalizes it.
        let max_payload = (*PAGE_SIZE) as usize - LocklessRingBuffer::PAGE_HEADER_SIZE;
        let (res, _, _) = reserve_without_gap(&buffer, max_payload).unwrap();
        assert_eq!(res.node_idx, 1);
        buffer.commit(res);

        let mut dest = VecOutputBuffer::new((*PAGE_SIZE) as usize);
        buffer.read(&mut dest).unwrap();
        let (records, stamped) = decode_ftrace_page(dest.data());
        assert_eq!(records.iter().map(|r| r.timestamp).collect::<Vec<_>>(), times);
        assert_eq!(records[2].payload, b"record 2");
        assert!(stamped.is_empty());
    }

    #[test]
    fn test_encode_time_stamp() {
        let max = LocklessRingBuffer::MAX_TIME_DELTA_NANOS;
        for ts in [
            0,
            1,
            max,
            max + 1,
            10_000_000_000,
            1_000_000_000_000_000,
            LocklessRingBuffer::MAX_TIME_STAMP_NANOS,
            LocklessRingBuffer::MAX_TIME_STAMP_NANOS + 1,
            u64::MAX,
        ] {
            // A page that holds a `TIME_STAMP` record and a data record with a delta of 0.
            let mut page = vec![0u8; LocklessRingBuffer::PAGE_HEADER_SIZE];
            page[8..16].copy_from_slice(
                &(LocklessRingBuffer::TIME_STAMP_RECORD_SIZE as u64 + 12).to_le_bytes(),
            );
            page.extend_from_slice(&encode_time_stamp(ts));
            page.extend_from_slice(&0u32.to_le_bytes());
            page.extend_from_slice(&8u32.to_le_bytes());
            page.extend_from_slice(b"data");

            let (records, stamped) = decode_ftrace_page(&page);
            assert_eq!(stamped, vec![0]);
            // A time that doesn't fit in 59 bits saturates instead of wrapping.
            assert_eq!(
                records[0].timestamp,
                ts.min(LocklessRingBuffer::MAX_TIME_STAMP_NANOS),
                "ts {ts}"
            );
        }
    }

    #[test]
    fn test_time_stamp_record_only_for_deltas_over_27_bits() {
        let buffer =
            LocklessRingBuffer::new(3 * (*PAGE_SIZE) as usize, false, fuchsia_trace::Id::new())
                .unwrap();
        let payload = b"launchingActivity#1";
        let record_size = 8 + payload.len();
        let t0 = injected_start(&buffer);
        let t1 = t0 + LocklessRingBuffer::MAX_TIME_DELTA_NANOS;
        let t2 = t1 + LocklessRingBuffer::MAX_TIME_DELTA_NANOS + 1;
        let t3 = t2 + 200_000_000;
        let t4 = t3 + 10_000_000_000;

        assert_eq!(write_record_at(&buffer, t0, payload), (0, 0));
        let mut offset = buffer.nodes[0].write_offset.load(Ordering::Relaxed);
        // A delta of exactly `MAX_TIME_DELTA_NANOS` fits in the header.
        assert_eq!(
            write_record_at(&buffer, t1, payload),
            (0, LocklessRingBuffer::MAX_TIME_DELTA_NANOS)
        );
        offset += record_size;
        assert_eq!(buffer.nodes[0].write_offset.load(Ordering::Relaxed), offset);
        // One more nanosecond, 200 ms, and 10 s each need a `TIME_STAMP` record.
        for (prev, next) in [(t1, t2), (t2, t3), (t3, t4)] {
            assert_eq!(write_record_at(&buffer, next, payload), (0, next - prev));
            offset += LocklessRingBuffer::TIME_STAMP_RECORD_SIZE + record_size;
            assert_eq!(buffer.nodes[0].write_offset.load(Ordering::Relaxed), offset);
        }

        let pages = read_ftrace_pages(&buffer);
        assert_eq!(timestamps(&pages[0]), (vec![t0, t1, t2, t3, t4], 3));
    }

    #[test]
    fn test_time_stamp_records_decode_exactly_across_pages() {
        let buffer =
            LocklessRingBuffer::new(8 * (*PAGE_SIZE) as usize, false, fuchsia_trace::Id::new())
                .unwrap();
        let max = LocklessRingBuffer::MAX_TIME_DELTA_NANOS;
        let gaps = [1, 1_000, max, max + 1, 200_000_000, 7, 10_000_000_000, (3 << 27) + 5, 0];
        let mut now = injected_start(&buffer);
        let mut expected: Vec<Vec<DecodedRecord>> = vec![vec![]];
        // Fill 4 pages with records of varying sizes and gaps.
        for i in 0.. {
            now += gaps[i % gaps.len()];
            let mut payload = format!("event {i}").into_bytes();
            payload.resize(payload.len() + i % 13, b'.');
            let (node_idx, _) = write_record_at(&buffer, now, &payload);
            if node_idx == 4 {
                break;
            }
            if node_idx == expected.len() {
                expected.push(vec![]);
            }
            expected[node_idx].push(DecodedRecord { timestamp: now, payload });
        }

        let pages = read_ftrace_pages(&buffer);
        for (node_idx, records) in expected.iter().enumerate() {
            assert_eq!(&pages[node_idx].0, records, "page {node_idx}");
            // A record has a `TIME_STAMP` record exactly when it comes more than
            // `MAX_TIME_DELTA_NANOS` after the record before it on its page. The first record on
            // a page never has one.
            let expected_stamped: Vec<usize> = (1..records.len())
                .filter(|&j| records[j].timestamp - records[j - 1].timestamp > max)
                .collect();
            assert_eq!(pages[node_idx].1, expected_stamped, "stamped records on page {node_idx}");
        }
        assert!(pages.iter().take(4).map(|page| page.1.len()).sum::<usize>() > 0);
    }

    #[test]
    fn test_first_record_on_page_has_no_time_stamp_record() {
        let buffer =
            LocklessRingBuffer::new(4 * (*PAGE_SIZE) as usize, false, fuchsia_trace::Id::new())
                .unwrap();
        let page_size = (*PAGE_SIZE) as usize;
        let max_payload = page_size - LocklessRingBuffer::PAGE_HEADER_SIZE;
        let t0 = injected_start(&buffer);
        // Leave 10 bytes free on Node 0, so the next record moves to Node 1.
        assert_eq!(write_record_at(&buffer, t0, &vec![0xaa; max_payload - 8 - 10]).0, 0);

        // After a long gap, the record is the first on Node 1. The page header carries its time,
        // so it needs no `TIME_STAMP` record and its delta is 0.
        let t1 = t0 + 1_000_000_000;
        assert_eq!(write_record_at(&buffer, t1, b"first on page"), (1, 0));
        assert_eq!(
            buffer.nodes[1].write_offset.load(Ordering::Relaxed),
            LocklessRingBuffer::PAGE_HEADER_SIZE + 8 + 13
        );

        // A record of the largest size `reserve()` accepts has no room for a `TIME_STAMP`
        // record, but still succeeds on the next empty page.
        let t2 = t1 + 1_000_000_000;
        assert_eq!(write_record_at(&buffer, t2, &vec![0xbb; max_payload - 8]), (2, 0));

        let pages = read_ftrace_pages(&buffer);
        assert_eq!(timestamps(&pages[0]), (vec![t0], 0));
        assert_eq!(timestamps(&pages[1]), (vec![t1], 0));
        assert_eq!(timestamps(&pages[2]), (vec![t2], 0));
    }

    #[test]
    fn test_record_moves_to_next_page_when_time_stamp_record_does_not_fit() {
        let buffer =
            LocklessRingBuffer::new(4 * (*PAGE_SIZE) as usize, false, fuchsia_trace::Id::new())
                .unwrap();
        let page_size = (*PAGE_SIZE) as usize;
        let max_payload = page_size - LocklessRingBuffer::PAGE_HEADER_SIZE;
        let payload = b"rollover";
        let record_size = 8 + payload.len();
        let gap = 500_000_000;
        let t0 = injected_start(&buffer);

        // Node 0: leave room for the record but not for the record and a `TIME_STAMP` record.
        let free = record_size + LocklessRingBuffer::TIME_STAMP_RECORD_SIZE - 1;
        assert_eq!(write_record_at(&buffer, t0, &vec![0xbb; max_payload - 8 - free]).0, 0);
        // The record moves to Node 1 instead of going without its `TIME_STAMP` record.
        let t1 = t0 + gap;
        assert_eq!(write_record_at(&buffer, t1, payload), (1, 0));
        assert_eq!(
            buffer.nodes[0].write_offset.load(Ordering::Relaxed),
            (page_size - free) | WRITE_OFFSET_SEALED_BIT
        );

        // Node 1: leave room for exactly the record and a `TIME_STAMP` record, which then fill it.
        let t2 = t1 + 1;
        let free = record_size + LocklessRingBuffer::TIME_STAMP_RECORD_SIZE;
        let filler = vec![0xcc; max_payload - record_size - 8 - free];
        assert_eq!(write_record_at(&buffer, t2, &filler).0, 1);
        let t3 = t2 + gap;
        assert_eq!(write_record_at(&buffer, t3, payload), (1, gap));
        // Node 1 is full and remains open until a failed claim or a `read()` call closes Node 1.
        assert_eq!(buffer.nodes[1].write_offset.load(Ordering::Relaxed), page_size);

        let pages = read_ftrace_pages(&buffer);
        assert_eq!(timestamps(&pages[0]), (vec![t0], 0));
        assert_eq!(timestamps(&pages[1]), (vec![t1, t2, t3], 1));
    }

    #[test]
    fn test_time_stamp_records_decode_exactly_when_stamped_out_of_order() {
        let buffer =
            LocklessRingBuffer::new(3 * (*PAGE_SIZE) as usize, false, fuchsia_trace::Id::new())
                .unwrap();
        let t0 = injected_start(&buffer);
        write_record_at(&buffer, t0, b"first");
        // After an idle gap, writer A claims space for a record and a `TIME_STAMP` record. Before
        // A stamps them, writer B claims and stamps its own, at a later time.
        let t_a = t0 + 1_000_000_000;
        let t_b = t_a + 10;
        let _hook = set_test_hook(TestHook::AfterClaim, move |buffer| {
            assert_eq!(write_record_at(buffer, t_b, b"writer B"), (0, t_b - t0));
        });
        let (res, now, delta) =
            reserve_at(&buffer, 16, zx::BootInstant::from_nanos(t_a as i64)).unwrap();
        assert!(!test_hook_is_armed());
        // A's `fetch_max` returns B's later time, so A gets that time and a delta of 0. A
        // relative delta would decode from the record before A on the page, at `t0`.
        assert_eq!(now.into_nanos() as u64, t_b);
        assert_eq!(delta.into_nanos(), 0);
        assert_eq!(res.header_time_delta(), 0);
        write_ftrace_record(&res, b"writer A");
        buffer.commit(res);
        let t_c = t_b + 5;
        assert_eq!(write_record_at(&buffer, t_c, b"third"), (0, 5));

        let pages = read_ftrace_pages(&buffer);
        assert_eq!(timestamps(&pages[0]), (vec![t0, t_b, t_b, t_c], 2));
    }

    #[test]
    fn test_time_stamp_record_written_after_page_finalized() {
        let buffer =
            LocklessRingBuffer::new(3 * (*PAGE_SIZE) as usize, false, fuchsia_trace::Id::new())
                .unwrap();
        let t0 = injected_start(&buffer);
        write_record_at(&buffer, t0, b"first");
        // After an idle gap, writer W claims space for a record and a `TIME_STAMP` record. Before
        // W stamps them, another writer finalizes Node 0 and moves the tail to Node 1. W is an
        // active writer on Node 0, which keeps Node 0 from being dropped or reset in the meantime.
        let _hook = set_test_hook(TestHook::AfterClaim, |buffer| {
            buffer.nodes[0].try_join().unwrap().finalize_and_leave();
            let tail_val = buffer.tail_page.load(Ordering::Relaxed);
            let mut yield_tracker = YieldTracker::default();
            assert_eq!(
                buffer.advance_to_next_page(
                    &buffer.nodes[0],
                    tail_val,
                    PageClosed(()),
                    &mut yield_tracker
                ),
                AdvanceResult::Advanced
            );
        });
        let t1 = t0 + 1_000_000_000;
        assert_eq!(write_record_at(&buffer, t1, b"late"), (0, t1 - t0));
        assert!(!test_hook_is_armed());

        // The seal counted W's claim, so the reader gets both records, with exact times.
        let pages = read_ftrace_pages(&buffer);
        assert_eq!(timestamps(&pages[0]), (vec![t0, t1], 1));
    }

    #[test]
    fn test_claim_retry_rechecks_time_stamp_need() {
        let buffer =
            LocklessRingBuffer::new(3 * (*PAGE_SIZE) as usize, false, fuchsia_trace::Id::new())
                .unwrap();
        let t0 = injected_start(&buffer);
        write_record_at(&buffer, t0, b"first");
        // After an idle gap, writer W sizes its claim with a `TIME_STAMP` record. Before W's CAS,
        // writer X claims and stamps a record, with its own `TIME_STAMP` record.
        let t1 = t0 + 1_000_000_000;
        let _hook = set_test_hook(TestHook::BeforeClaim, move |buffer| {
            assert_eq!(write_record_at(buffer, t1, b"writer X"), (0, t1 - t0));
        });
        // W's CAS fails. Its retry reads X's time from `prev_timestamp`, so W needs no
        // `TIME_STAMP` record and its delta fits in the header.
        assert_eq!(write_record_at(&buffer, t1 + 1, b"writer W"), (0, 1));
        assert!(!test_hook_is_armed());

        let pages = read_ftrace_pages(&buffer);
        assert_eq!(timestamps(&pages[0]), (vec![t0, t1, t1 + 1], 1));
    }

    #[test]
    fn test_claim_retry_reads_clock_again() {
        let buffer =
            LocklessRingBuffer::new(3 * (*PAGE_SIZE) as usize, false, fuchsia_trace::Id::new())
                .unwrap();
        let t0 = injected_start(&buffer);
        write_record_at(&buffer, t0, b"first");
        // Writer W reads the time `t1` and sizes its claim without a `TIME_STAMP` record. Before
        // W's CAS, writer X writes a record 1 ms later, and then the system idles for 200 ms.
        let t1 = t0 + 1_000;
        let t_x = t1 + 1_000_000;
        let t2 = t_x + 200_000_000;
        let _hook = set_test_hook(TestHook::BeforeClaim, move |buffer| {
            assert_eq!(write_record_at(buffer, t_x, b"writer X"), (0, t_x - t0));
        });
        let clock_reads = Cell::new(0);
        let current_boot_time = || {
            clock_reads.set(clock_reads.get() + 1);
            zx::BootInstant::from_nanos(if clock_reads.get() == 1 { t1 } else { t2 } as i64)
        };
        let (res, now, delta) = buffer.reserve_with_clock(16, current_boot_time).unwrap();
        assert!(!test_hook_is_armed());
        // W's CAS fails and its retry reads the clock again, so W gets the time it lands at. With
        // `t1`, W would get X's time and a delta of 0, 200 ms before it wrote.
        assert_eq!(now.into_nanos() as u64, t2);
        assert_eq!(delta.into_nanos() as u64, t2 - t_x);
        assert_eq!(res.header_time_delta(), 0);
        write_ftrace_record(&res, b"writer W");
        buffer.commit(res);

        let pages = read_ftrace_pages(&buffer);
        assert_eq!(timestamps(&pages[0]), (vec![t0, t_x, t2], 1));
    }

    #[test]
    fn test_time_stamp_records_survive_overwrite() {
        let buffer =
            LocklessRingBuffer::new(4 * (*PAGE_SIZE) as usize, true, fuchsia_trace::Id::new())
                .unwrap();
        let gaps =
            [1_000, LocklessRingBuffer::MAX_TIME_DELTA_NANOS + 1, 200_000_000, 7, 10_000_000_000];
        let mut now = injected_start(&buffer);
        let mut expected = std::collections::HashMap::new();
        // Write until the ring has wrapped and dropped pages.
        for i in 0.. {
            if buffer.dropped_pages() >= 3 {
                break;
            }
            assert!(i < 100_000, "the ring never dropped pages");
            now += gaps[i % gaps.len()];
            let mut payload = format!("overwrite {i}").into_bytes();
            payload.resize(payload.len() + i % 11, b'.');
            write_record_at(&buffer, now, &payload);
            expected.insert(payload, now);
        }

        // Every page that is left decodes, with exact times.
        let pages = read_ftrace_pages(&buffer);
        assert!(!pages.is_empty());
        for (records, _) in &pages {
            for record in records {
                assert_eq!(record.timestamp, expected[&record.payload]);
            }
        }
        assert!(pages.iter().map(|page| page.1.len()).sum::<usize>() > 0);
    }

    #[test]
    fn test_read_drains_partial_tail_page_and_returns_eagain_when_empty() {
        let buffer =
            LocklessRingBuffer::new(3 * (*PAGE_SIZE) as usize, false, fuchsia_trace::Id::new())
                .unwrap();
        let page_size = (*PAGE_SIZE) as usize;
        let t0 = injected_start(&buffer);

        assert_eq!(write_record_at(&buffer, t0, b"single"), (0, 0));

        let mut dest = VecOutputBuffer::new(page_size);
        assert_eq!(buffer.read(&mut dest).unwrap(), page_size);
        let (records, stamped) = decode_ftrace_page(dest.data());
        assert_eq!(records, vec![DecodedRecord { timestamp: t0, payload: b"single".to_vec() }]);
        assert!(stamped.is_empty());

        // Reading again finds the new tail page empty, returns EAGAIN, and leaves Node 1 open.
        dest.reset();
        assert_eq!(buffer.read(&mut dest), error!(EAGAIN));
        assert_eq!(buffer.nodes[1].active_writers.load(Ordering::Relaxed), PAGE_ACTIVE_BIT);
        assert_eq!(
            buffer.nodes[1].write_offset.load(Ordering::Relaxed),
            LocklessRingBuffer::PAGE_HEADER_SIZE
        );

        // Subsequent writes land on Node 1 with accurate relative and TIME_STAMP timestamps.
        let t1 = t0 + 50;
        let t2 = t1 + LocklessRingBuffer::MAX_TIME_DELTA_NANOS + 10;
        assert_eq!(write_record_at(&buffer, t1, b"second"), (1, 0));
        assert_eq!(write_record_at(&buffer, t2, b"third"), (1, t2 - t1));

        dest.reset();
        assert_eq!(buffer.read(&mut dest).unwrap(), page_size);
        let (records, stamped) = decode_ftrace_page(dest.data());
        assert_eq!(
            records,
            vec![
                DecodedRecord { timestamp: t1, payload: b"second".to_vec() },
                DecodedRecord { timestamp: t2, payload: b"third".to_vec() },
            ]
        );
        assert_eq!(stamped, vec![1]);

        dest.reset();
        assert_eq!(buffer.read(&mut dest), error!(EAGAIN));
    }

    #[test]
    fn test_swap_reader_page_leaves_tail_open_while_writer_active() {
        let buffer =
            LocklessRingBuffer::new(3 * (*PAGE_SIZE) as usize, false, fuchsia_trace::Id::new())
                .unwrap();
        let page_size = (*PAGE_SIZE) as usize;
        let t0 = injected_start(&buffer);
        let payload = b"in-flight";

        let (res, _, _) =
            reserve_at(&buffer, 8 + payload.len(), zx::BootInstant::from_nanos(t0 as i64)).unwrap();
        assert_eq!(res.node_idx, 0);

        // While `res` is uncommitted, `swap_reader_page()` leaves Node 0 open and unsealed.
        assert_eq!(buffer.swap_reader_page(), None);
        assert_eq!(buffer.nodes[0].active_writers.load(Ordering::Relaxed), PAGE_ACTIVE_BIT | 1);
        assert_eq!(
            buffer.nodes[0].write_offset.load(Ordering::Relaxed) & WRITE_OFFSET_SEALED_BIT,
            0
        );
        assert_eq!(buffer.tail_page.load(Ordering::Relaxed).index(), 0);

        write_ftrace_record(&res, payload);
        buffer.commit(res);

        let mut dest = VecOutputBuffer::new(page_size);
        assert_eq!(buffer.read(&mut dest).unwrap(), page_size);
        let (records, _) = decode_ftrace_page(dest.data());
        assert_eq!(records, vec![DecodedRecord { timestamp: t0, payload: payload.to_vec() }]);
    }

    #[test]
    fn test_swap_reader_page_stale_head_does_not_close_wrapped_tail() {
        let buffer =
            LocklessRingBuffer::new(3 * (*PAGE_SIZE) as usize, true, fuchsia_trace::Id::new())
                .unwrap();
        let page_size = (*PAGE_SIZE) as usize;
        let max_payload = page_size - LocklessRingBuffer::PAGE_HEADER_SIZE;
        let t0 = injected_start(&buffer);
        let fill_0 = vec![b'a'; max_payload - 8];
        let fill_1 = vec![b'b'; max_payload - 8];
        let expected_fill_1 = fill_1.clone();

        // Pause the reader after loading `head_page == 0`, then wrap the ring so `head_page` moves
        // to 1 while `tail_page` wraps back to index 0 with one partial record. The reader must
        // deliver Node 1 without closing wrapped Node 0.
        let hook = set_test_hook(TestHook::AfterHeadLoad, move |buf| {
            assert_eq!(write_record_at(buf, t0, &fill_0).0, 0);
            assert_eq!(write_record_at(buf, t0 + 1, &fill_1).0, 1);
            assert_eq!(write_record_at(buf, t0 + 2, b"tail-0").0, 0);
            assert_eq!(buf.dropped_pages(), 1);
            assert_eq!(buf.head_page.load(Ordering::Relaxed), 1);
        });

        let mut dest = VecOutputBuffer::new(page_size);
        assert_eq!(buffer.read(&mut dest).unwrap(), page_size);
        assert!(!test_hook_is_armed());
        drop(hook);

        let (page_1, _) = decode_ftrace_page(dest.data());
        assert_eq!(page_1, vec![DecodedRecord { timestamp: t0 + 1, payload: expected_fill_1 }]);
        assert_eq!(buffer.nodes[0].active_writers.load(Ordering::Relaxed), PAGE_ACTIVE_BIT);
        assert_eq!(
            buffer.nodes[0].write_offset.load(Ordering::Relaxed) & WRITE_OFFSET_SEALED_BIT,
            0
        );
        assert_eq!(buffer.tail_page.load(Ordering::Relaxed).index(), 0);

        dest.reset();
        assert_eq!(buffer.read(&mut dest).unwrap(), page_size);
        let (page_0, _) = decode_ftrace_page(dest.data());
        assert_eq!(page_0, vec![DecodedRecord { timestamp: t0 + 2, payload: b"tail-0".to_vec() }]);
    }

    #[test]
    fn test_swap_reader_page_retries_when_tail_moves_after_join() {
        let buffer =
            LocklessRingBuffer::new(3 * (*PAGE_SIZE) as usize, false, fuchsia_trace::Id::new())
                .unwrap();
        let page_size = (*PAGE_SIZE) as usize;
        let max_payload = page_size - LocklessRingBuffer::PAGE_HEADER_SIZE;
        let t0 = injected_start(&buffer);
        assert_eq!(write_record_at(&buffer, t0, b"page-0"), (0, 0));

        // After the reader joins Node 0 in `try_close_and_advance_tail()`, a concurrent writer
        // overflows Node 0 onto Node 1. The reader sees `tail_page` moved, leaves Node 1 open,
        // and swaps out closed Node 0 on the retry iteration.
        let filler = vec![b'x'; max_payload - 8];
        let hook = set_test_hook(TestHook::AfterJoin, move |buf| {
            assert_eq!(write_record_at(buf, t0 + 1, &filler), (1, 0));
        });

        let mut dest = VecOutputBuffer::new(page_size);
        assert_eq!(buffer.read(&mut dest).unwrap(), page_size);
        assert!(!test_hook_is_armed());
        drop(hook);

        let (records, _) = decode_ftrace_page(dest.data());
        assert_eq!(records, vec![DecodedRecord { timestamp: t0, payload: b"page-0".to_vec() }]);
        assert_eq!(buffer.nodes[1].active_writers.load(Ordering::Relaxed), PAGE_ACTIVE_BIT);
        assert_eq!(
            buffer.nodes[1].write_offset.load(Ordering::Relaxed) & WRITE_OFFSET_SEALED_BIT,
            0
        );

        // The next `read()` closes and swaps out Node 1.
        dest.reset();
        assert_eq!(buffer.read(&mut dest).unwrap(), page_size);
        let (records_1, _) = decode_ftrace_page(dest.data());
        assert_eq!(records_1.len(), 1);
        assert_eq!(records_1[0].timestamp, t0 + 1);
    }

    #[test]
    fn test_swap_reader_page_race_writer_joins_before_tail_seal() {
        let buffer = Arc::new(
            LocklessRingBuffer::new(3 * (*PAGE_SIZE) as usize, false, fuchsia_trace::Id::new())
                .unwrap(),
        );
        let page_size = (*PAGE_SIZE) as usize;
        let t0 = injected_start(&buffer);
        assert_eq!(write_record_at(&buffer, t0, b"first"), (0, 0));

        let reader_joined = Arc::new(Barrier::new(2));
        let writer_claimed = Arc::new(Barrier::new(2));
        let allow_commit = Arc::new(Barrier::new(2));

        let writer_thread = {
            let buffer = Arc::clone(&buffer);
            let reader_joined = Arc::clone(&reader_joined);
            let writer_claimed = Arc::clone(&writer_claimed);
            let allow_commit = Arc::clone(&allow_commit);
            std::thread::spawn(move || {
                reader_joined.wait();
                let payload = b"second";
                let (res, _, _) = reserve_at(
                    &buffer,
                    8 + payload.len(),
                    zx::BootInstant::from_nanos((t0 + 10) as i64),
                )
                .unwrap();
                assert_eq!(res.node_idx, 0);
                write_ftrace_record(&res, payload);
                writer_claimed.wait();
                allow_commit.wait();
                buffer.commit(res);
            })
        };

        let hook = set_test_hook(TestHook::AfterJoin, move |_| {
            reader_joined.wait();
            writer_claimed.wait();
        });

        // The reader closes Node 0 and advances the tail to Node 1, then refuses to swap Node 0
        // out because `writer_thread` has not committed yet.
        let mut dest = VecOutputBuffer::new(page_size);
        assert_eq!(buffer.read(&mut dest), error!(EAGAIN));
        assert!(!test_hook_is_armed());
        drop(hook);
        assert_eq!(buffer.tail_page.load(Ordering::Relaxed).index(), 1);

        allow_commit.wait();
        writer_thread.join().unwrap();

        assert_eq!(buffer.read(&mut dest).unwrap(), page_size);
        let (records, _) = decode_ftrace_page(dest.data());
        assert_eq!(
            records,
            vec![
                DecodedRecord { timestamp: t0, payload: b"first".to_vec() },
                DecodedRecord { timestamp: t0 + 10, payload: b"second".to_vec() },
            ]
        );
    }

    #[test]
    fn test_swap_reader_page_closes_tail_after_two_node_overwrite() {
        let buffer =
            LocklessRingBuffer::new(3 * (*PAGE_SIZE) as usize, true, fuchsia_trace::Id::new())
                .unwrap();
        let page_size = (*PAGE_SIZE) as usize;
        let max_payload = page_size - LocklessRingBuffer::PAGE_HEADER_SIZE;
        let t0 = injected_start(&buffer);

        // Fill Node 0, write one record on Node 1, and close Node 1.
        let stale_payload = vec![b's'; max_payload - 8];
        assert_eq!(write_record_at(&buffer, t0, &stale_payload).0, 0);
        assert_eq!(write_record_at(&buffer, t0 + 1, b"kept").0, 1);
        let closed = buffer.nodes[1].try_join().unwrap().finalize_and_leave();

        // Drop Node 0 without moving the tail yet, leaving `head_page == tail_idx == 1` with the
        // dropped and reset Node 0 behind `nodes[1].next == (0, FLAG_NORMAL)`.
        let tail_on_1 = buffer.tail_page.load(Ordering::Acquire);
        assert_eq!(tail_on_1.index(), 1);
        let mut yield_tracker = YieldTracker::default();
        assert_eq!(
            buffer.advance_to_next_page(&buffer.nodes[1], tail_on_1, closed, &mut yield_tracker),
            AdvanceResult::Advanced
        );
        assert_eq!(buffer.head_page.load(Ordering::Relaxed), 1);
        assert_eq!(buffer.tail_page.load(Ordering::Relaxed), tail_on_1);

        // Reading moves `tail_page` onto Node 0 and drains Node 1 without touching Node 0.
        let mut dest = VecOutputBuffer::new(page_size);
        assert_eq!(buffer.read(&mut dest).unwrap(), page_size);
        let (records, _) = decode_ftrace_page(dest.data());
        assert_eq!(records, vec![DecodedRecord { timestamp: t0 + 1, payload: b"kept".to_vec() }]);

        dest.reset();
        assert_eq!(buffer.read(&mut dest), error!(EAGAIN));
        assert_eq!(buffer.nodes[0].active_writers.load(Ordering::Relaxed), PAGE_ACTIVE_BIT);
        assert_eq!(
            buffer.nodes[0].write_offset.load(Ordering::Relaxed),
            LocklessRingBuffer::PAGE_HEADER_SIZE
        );

        assert_eq!(write_record_at(&buffer, t0 + 2, b"fresh"), (0, 0));
        assert_eq!(write_record_at(&buffer, t0 + 3, b"next"), (0, 1));
        dest.reset();
        assert_eq!(buffer.read(&mut dest).unwrap(), page_size);
        let (records, _) = decode_ftrace_page(dest.data());
        assert_eq!(
            records,
            vec![
                DecodedRecord { timestamp: t0 + 2, payload: b"fresh".to_vec() },
                DecodedRecord { timestamp: t0 + 3, payload: b"next".to_vec() },
            ]
        );
    }

    #[test]
    fn test_swap_reader_page_retries_when_overwriter_drops_closed_tail() {
        let buffer =
            LocklessRingBuffer::new(3 * (*PAGE_SIZE) as usize, true, fuchsia_trace::Id::new())
                .unwrap();
        let page_size = (*PAGE_SIZE) as usize;
        let max_payload = page_size - LocklessRingBuffer::PAGE_HEADER_SIZE;
        let t0 = injected_start(&buffer);
        assert_eq!(write_record_at(&buffer, t0, b"dropped"), (0, 0));
        let tail_on_0 = buffer.tail_page.load(Ordering::Relaxed);

        // After the reader closes Node 0 in `try_close_and_advance_tail()` and checks
        // `tail_page`, writers move the tail onto Node 1 and fill it. The next writer drops
        // Node 0 as the head, which stores `nodes[0].next == (1, FLAG_HEADER)`, and moves the
        // tail back onto Node 0. The reader sees `FLAG_HEADER` and the moved `tail_page`, and
        // swaps out Node 1 on the retry instead of reporting Nothing ready.
        let filler = vec![b'x'; max_payload - 8];
        let hook = set_test_hook(TestHook::BeforeCloseNextLoad, move |buf| {
            assert_eq!(write_record_at(buf, t0 + 1, &filler), (1, 0));
            assert_eq!(write_record_at(buf, t0 + 2, b"fresh"), (0, 0));
            assert_eq!(buf.nodes[0].next.load(Ordering::Relaxed), Node::make_val(1, FLAG_HEADER));
        });

        let mut dest = VecOutputBuffer::new(page_size);
        assert_eq!(buffer.read(&mut dest).unwrap(), page_size);
        assert!(!test_hook_is_armed());
        drop(hook);

        let (records, _) = decode_ftrace_page(dest.data());
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].timestamp, t0 + 1);
        assert_eq!(buffer.dropped_pages.load(Ordering::Relaxed), 1);
        let tail_now = buffer.tail_page.load(Ordering::Relaxed);
        assert_eq!(tail_now.index(), 0);
        assert_ne!(tail_now, tail_on_0);

        // The next `read()` closes and swaps out Node 0, which holds only the new record.
        dest.reset();
        assert_eq!(buffer.read(&mut dest).unwrap(), page_size);
        let (records, _) = decode_ftrace_page(dest.data());
        assert_eq!(records, vec![DecodedRecord { timestamp: t0 + 2, payload: b"fresh".to_vec() }]);
        dest.reset();
        assert_eq!(buffer.read(&mut dest), error!(EAGAIN));
    }

    #[test]
    fn test_read_drains_unread_pages_after_disable() {
        let buffer =
            LocklessRingBuffer::new(4 * (*PAGE_SIZE) as usize, true, fuchsia_trace::Id::new())
                .unwrap();
        let page_size = (*PAGE_SIZE) as usize;
        let max_payload = page_size - LocklessRingBuffer::PAGE_HEADER_SIZE;
        let t0 = injected_start(&buffer);

        let full_0 = vec![b'0'; max_payload - 8];
        let full_1 = vec![b'1'; max_payload - 8];
        let trailing_lmk = b"N|1|lowmemorykiller|lmk,1234,1001,900,900,42";

        assert_eq!(write_record_at(&buffer, t0, &full_0).0, 0);
        assert_eq!(write_record_at(&buffer, t0 + 10, &full_1).0, 1);
        assert_eq!(write_record_at(&buffer, t0 + 20, trailing_lmk).0, 2);

        // Disable stops new writes while keeping committed full and partial pages readable.
        buffer.disable().unwrap();
        assert!(!buffer.is_enabled());
        assert_eq!(buffer.reserve(64).unwrap_err(), errno!(ENOMEM));
        assert_eq!(buffer.vmo.get_size().unwrap(), (4 * page_size) as u64);

        // An undersized read on a non-empty disabled ring must fail with EINVAL while leaving the
        // VMO allocated and preserving all unread pages for subsequent full-page reads.
        let mut undersized_destination = VecOutputBuffer::new(page_size - 1);
        assert_eq!(buffer.read(&mut undersized_destination), error!(EINVAL));
        assert_eq!(buffer.vmo.get_size().unwrap(), (4 * page_size) as u64);
        assert_eq!(buffer.ref_count.load(Ordering::Acquire), RING_READABLE_BIT);

        let pages = read_ftrace_pages(&buffer);
        assert_eq!(pages.len(), 3);
        assert_eq!(pages[0].0, vec![DecodedRecord { timestamp: t0, payload: full_0 }]);
        assert_eq!(pages[1].0, vec![DecodedRecord { timestamp: t0 + 10, payload: full_1 }]);
        assert_eq!(
            pages[2].0,
            vec![DecodedRecord { timestamp: t0 + 20, payload: trailing_lmk.to_vec() }]
        );
        // Draining the last unread page on a disabled ring immediately shrinks the VMO and clears
        // `RING_READABLE_BIT`.
        assert_eq!(buffer.vmo.get_size().unwrap(), 0);
        assert_eq!(buffer.ref_count.load(Ordering::Acquire), 0);

        let mut dest = VecOutputBuffer::new(page_size);
        assert_eq!(buffer.read(&mut dest), error!(EAGAIN));

        // Calling disable() again on the already-shrunk ring is an idempotent no-op.
        buffer.disable().unwrap();
        assert_eq!(buffer.vmo.get_size().unwrap(), 0);
        assert_eq!(buffer.ref_count.load(Ordering::Acquire), 0);

        // Also verify draining a partial page while enabled and then calling disable() shrinks VMO.
        buffer.enable().unwrap();
        let t1 = injected_start(&buffer);
        assert_eq!(write_record_at(&buffer, t1, b"drained-while-enabled").0, 0);
        let drained = read_ftrace_pages(&buffer);
        assert_eq!(drained.len(), 1);
        buffer.disable().unwrap();
        assert_eq!(buffer.vmo.get_size().unwrap(), 0);
    }

    #[test]
    fn test_reenable_after_undrained_disable_preserves_unread_records() {
        let buffer =
            LocklessRingBuffer::new(3 * (*PAGE_SIZE) as usize, true, fuchsia_trace::Id::new())
                .unwrap();
        let page_size = (*PAGE_SIZE) as usize;
        let t0 = injected_start(&buffer);
        assert_eq!(write_record_at(&buffer, t0, b"before-pause").0, 0);

        // Disable without draining, then re-enable (0 -> 1): unread records and backing VMO stay
        // intact, matching Linux ftrace tracing_on semantics.
        buffer.disable().unwrap();
        assert_eq!(buffer.vmo.get_size().unwrap(), (3 * page_size) as u64);
        buffer.enable().unwrap();
        assert_eq!(buffer.vmo.get_size().unwrap(), (3 * page_size) as u64);

        assert_eq!(write_record_at(&buffer, t0 + 5, b"after-resume").0, 0);
        let pages = read_ftrace_pages(&buffer);
        assert_eq!(pages.len(), 1);
        assert_eq!(
            pages[0].0,
            vec![
                DecodedRecord { timestamp: t0, payload: b"before-pause".to_vec() },
                DecodedRecord { timestamp: t0 + 5, payload: b"after-resume".to_vec() },
            ]
        );
    }

    #[test]
    fn test_enable_when_already_enabled_preserves_unread_records() {
        let buffer =
            LocklessRingBuffer::new(3 * (*PAGE_SIZE) as usize, true, fuchsia_trace::Id::new())
                .unwrap();
        let t0 = injected_start(&buffer);
        assert_eq!(write_record_at(&buffer, t0, b"before-noop-enable").0, 0);

        // Calling enable() when already enabled (1 -> 1) is a no-op and preserves live data.
        buffer.enable().unwrap();
        assert_eq!(write_record_at(&buffer, t0 + 5, b"after-noop-enable").0, 0);

        buffer.disable().unwrap();
        let pages = read_ftrace_pages(&buffer);
        assert_eq!(pages.len(), 1);
        assert_eq!(
            pages[0].0,
            vec![
                DecodedRecord { timestamp: t0, payload: b"before-noop-enable".to_vec() },
                DecodedRecord { timestamp: t0 + 5, payload: b"after-noop-enable".to_vec() },
            ]
        );
    }

    #[test]
    fn test_disable_mid_commit_preserves_in_flight_record_for_post_disable_read() {
        let buffer = Arc::new(
            LocklessRingBuffer::new(3 * (*PAGE_SIZE) as usize, true, fuchsia_trace::Id::new())
                .unwrap(),
        );
        let t0 = injected_start(&buffer);
        let payload = b"in-flight-lmk-event";
        let (res, _, _) =
            reserve_at(&buffer, 8 + payload.len(), zx::BootInstant::from_nanos(t0 as i64)).unwrap();

        let disabler = {
            let buffer = Arc::clone(&buffer);
            std::thread::spawn(move || {
                buffer.disable().unwrap();
            })
        };

        while buffer.is_enabled() {
            std::hint::spin_loop();
        }
        write_ftrace_record(&res, payload);
        buffer.commit(res);
        disabler.join().unwrap();

        let pages = read_ftrace_pages(&buffer);
        assert_eq!(pages.len(), 1);
        assert_eq!(pages[0].0, vec![DecodedRecord { timestamp: t0, payload: payload.to_vec() }]);
        // Draining the final unread page on a disabled ring must reclaim its backing VMO.
        assert_eq!(buffer.vmo.get_size().unwrap(), 0);
        assert_eq!(buffer.ref_count.load(Ordering::Acquire), 0);
    }

    #[test]
    fn test_concurrent_post_disable_read_and_reenable() {
        let buffer = Arc::new(
            LocklessRingBuffer::new(4 * (*PAGE_SIZE) as usize, true, fuchsia_trace::Id::new())
                .unwrap(),
        );
        let page_size = (*PAGE_SIZE) as usize;

        for round in 0..100u64 {
            let t0 = injected_start(&buffer);
            let payload = format!("round-{round}").into_bytes();
            write_record_at(&buffer, t0, &payload);
            buffer.disable().unwrap();

            let barrier = Arc::new(Barrier::new(2));
            let reader = {
                let buffer = Arc::clone(&buffer);
                let barrier = Arc::clone(&barrier);
                let expected_payload = payload.clone();
                std::thread::spawn(move || {
                    let mut dest = VecOutputBuffer::new(page_size);
                    barrier.wait();
                    assert_eq!(buffer.read(&mut dest).unwrap(), page_size);
                    let (records, _) = decode_ftrace_page(dest.data());
                    assert_eq!(records.len(), 1);
                    assert_eq!(records[0].payload, expected_payload);
                })
            };

            barrier.wait();
            buffer.enable().unwrap();
            reader.join().unwrap();
            assert_eq!(
                buffer.ref_count.load(Ordering::Acquire),
                RING_ENABLED_BIT | RING_READABLE_BIT
            );
        }
    }

    /// `OutputBuffer` test helper that synchronizes on barriers inside `write_each` so tests can
    /// interleave concurrent `enable()` or `disable()` calls while `read()` holds
    /// `RING_READER_REF_BIT`.
    struct BlockingOutputBuffer {
        entered_copy_barrier: Arc<Barrier>,
        release_copy_barrier: Arc<Barrier>,
        destination_buffer: VecOutputBuffer,
    }

    impl std::fmt::Debug for BlockingOutputBuffer {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("BlockingOutputBuffer").finish_non_exhaustive()
        }
    }

    impl OutputBuffer for BlockingOutputBuffer {
        fn available(&self) -> usize {
            self.destination_buffer.available()
        }

        fn write_each(&mut self, callback: &mut OutputBufferCallback<'_>) -> Result<usize, Errno> {
            self.entered_copy_barrier.wait();
            self.release_copy_barrier.wait();
            self.destination_buffer.write_each(callback)
        }
    }

    #[test]
    fn test_enable_while_post_disable_read_in_flight_preserves_reader_and_vmo() {
        let buffer = Arc::new(
            LocklessRingBuffer::new(4 * (*PAGE_SIZE) as usize, true, fuchsia_trace::Id::new())
                .unwrap(),
        );
        let page_size = (*PAGE_SIZE) as usize;
        let t0 = injected_start(&buffer);
        assert_eq!(write_record_at(&buffer, t0, b"pre-disable").0, 0);
        buffer.disable().unwrap();

        let entered_copy_barrier = Arc::new(Barrier::new(2));
        let release_copy_barrier = Arc::new(Barrier::new(2));
        let reader = {
            let buffer = Arc::clone(&buffer);
            let entered_copy_barrier = Arc::clone(&entered_copy_barrier);
            let release_copy_barrier = Arc::clone(&release_copy_barrier);
            std::thread::spawn(move || {
                let mut blocking_buffer = BlockingOutputBuffer {
                    entered_copy_barrier,
                    release_copy_barrier,
                    destination_buffer: VecOutputBuffer::new(page_size),
                };
                let bytes_read = buffer.read(&mut blocking_buffer).unwrap();
                assert_eq!(bytes_read, page_size);
                blocking_buffer.destination_buffer
            })
        };

        // Pause the post-disable reader mid-copy while it holds `RING_READER_REF_BIT`.
        entered_copy_barrier.wait();
        assert_eq!(
            buffer.ref_count.load(Ordering::Acquire),
            RING_READABLE_BIT | RING_READER_REF_BIT
        );

        // `enable()` must resume in place immediately without waiting on `release_copy_barrier`,
        // preserving `RING_READER_REF_BIT` and allowing concurrent writes.
        buffer.enable().unwrap();
        assert_eq!(
            buffer.ref_count.load(Ordering::Acquire),
            RING_ENABLED_BIT | RING_READABLE_BIT | RING_READER_REF_BIT
        );
        assert_eq!(write_record_at(&buffer, t0 + 10, b"post-resume").0, 1);

        // Release the reader and verify it received the intact pre-disable record without shrinking
        // the re-enabled VMO or dropping `RING_READABLE_BIT`.
        release_copy_barrier.wait();
        let destination_buffer = reader.join().unwrap();
        let (records, _) = decode_ftrace_page(destination_buffer.data());
        assert_eq!(
            records,
            vec![DecodedRecord { timestamp: t0, payload: b"pre-disable".to_vec() }]
        );
        assert_eq!(buffer.vmo.get_size().unwrap(), (4 * page_size) as u64);
        assert_eq!(buffer.ref_count.load(Ordering::Acquire), RING_ENABLED_BIT | RING_READABLE_BIT);

        let pages = read_ftrace_pages(&buffer);
        assert_eq!(pages.len(), 1);
        assert_eq!(
            pages[0].0,
            vec![DecodedRecord { timestamp: t0 + 10, payload: b"post-resume".to_vec() }]
        );
    }

    #[test]
    fn test_undersized_read_still_shrinks_empty_disabled_ring() {
        struct DisablingUndersizedBuffer<'a> {
            buffer: &'a LocklessRingBuffer,
        }
        impl std::fmt::Debug for DisablingUndersizedBuffer<'_> {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.debug_struct("DisablingUndersizedBuffer").finish_non_exhaustive()
            }
        }
        impl OutputBuffer for DisablingUndersizedBuffer<'_> {
            fn write_each(
                &mut self,
                _callback: &mut OutputBufferCallback<'_>,
            ) -> Result<usize, Errno> {
                Ok(0)
            }
            fn available(&self) -> usize {
                // Disabling while the reader holds RING_READER_REF_BIT leaves the empty ring
                // unshrunk until read() releases its guard and runs try_shrink_empty_disabled_locked.
                self.buffer.disable().unwrap();
                assert_ne!(self.buffer.vmo.get_size().unwrap(), 0);
                0
            }
        }

        let buffer =
            LocklessRingBuffer::new(3 * (*PAGE_SIZE) as usize, true, fuchsia_trace::Id::new())
                .unwrap();
        let mut dest = DisablingUndersizedBuffer { buffer: &buffer };
        assert_eq!(buffer.read(&mut dest), error!(EINVAL));
        assert_eq!(buffer.vmo.get_size().unwrap(), 0);
        assert_eq!(buffer.ref_count.load(Ordering::Acquire), 0);
    }

    #[test]
    fn test_read_drains_page_while_disable_waits_for_in_flight_reservation() {
        let page_size = (*PAGE_SIZE) as usize;
        let buffer = Arc::new(
            LocklessRingBuffer::new(4 * page_size, true, fuchsia_trace::Id::new()).unwrap(),
        );
        let initial_timestamp = injected_start(&buffer);

        // Fill page 0 completely so the next reservation advances `tail_page` onto page 1.
        let page_zero_payload = vec![0xABu8; page_size - LocklessRingBuffer::PAGE_HEADER_SIZE - 8];
        let (first_node_index, _) = write_record_at(&buffer, initial_timestamp, &page_zero_payload);
        assert_eq!(first_node_index, 0);

        // Hold an uncommitted reservation on page 1 so `disable()` blocks inside `state_mutex`
        // waiting for the active reservation count to drain.
        let in_flight_payload = b"in-flight-after-page-zero";
        let (in_flight_reservation, _, _) = reserve_at(
            &buffer,
            8 + in_flight_payload.len(),
            zx::BootInstant::from_nanos((initial_timestamp + 5) as i64),
        )
        .unwrap();
        assert_eq!(in_flight_reservation.node_idx, 1);

        let disabler_thread = {
            let buffer = Arc::clone(&buffer);
            std::thread::spawn(move || {
                buffer.disable().unwrap();
            })
        };

        // Wait until `disable()` holds `state_mutex` and has cleared `RING_ENABLED_BIT`.
        while buffer.is_enabled() {
            std::hint::spin_loop();
        }

        // Guarantee 13: `read()` must drain page 0 without attempting to acquire `state_mutex`
        // while `disable()` is waiting on the held reservation.
        let mut destination = VecOutputBuffer::new(page_size);
        assert_eq!(buffer.read(&mut destination).unwrap(), page_size);
        let (decoded_records, _) = decode_ftrace_page(destination.data());
        assert_eq!(
            decoded_records,
            vec![DecodedRecord { timestamp: initial_timestamp, payload: page_zero_payload }]
        );
        assert_eq!(buffer.vmo.get_size().unwrap(), (4 * page_size) as u64);

        // Complete the held reservation so `disable()` can finish; page 1 remains unread.
        write_ftrace_record(&in_flight_reservation, in_flight_payload);
        buffer.commit(in_flight_reservation);
        disabler_thread.join().unwrap();
        assert_eq!(buffer.vmo.get_size().unwrap(), (4 * page_size) as u64);

        // Draining page 1 delivers the in-flight record and reclaims the empty disabled VMO.
        let remaining_pages = read_ftrace_pages(&buffer);
        assert_eq!(remaining_pages.len(), 1);
        assert_eq!(
            remaining_pages[0].0,
            vec![DecodedRecord {
                timestamp: initial_timestamp + 5,
                payload: in_flight_payload.to_vec(),
            }]
        );
        assert_eq!(buffer.vmo.get_size().unwrap(), 0);
        assert_eq!(buffer.ref_count.load(Ordering::Acquire), 0);
    }

    #[test]
    fn test_disable_while_read_in_flight_defers_shrink_until_read_exits() {
        let page_size = (*PAGE_SIZE) as usize;
        let capacity_bytes = 4 * page_size;
        let buffer = Arc::new(
            LocklessRingBuffer::new(capacity_bytes, true, fuchsia_trace::Id::new()).unwrap(),
        );
        let initial_timestamp = injected_start(&buffer);
        let record_payload = b"record-being-copied";
        assert_eq!(write_record_at(&buffer, initial_timestamp, record_payload).0, 0);

        let entered_copy_barrier = Arc::new(Barrier::new(2));
        let release_copy_barrier = Arc::new(Barrier::new(2));
        let reader_thread = {
            let buffer = Arc::clone(&buffer);
            let entered_copy_barrier = Arc::clone(&entered_copy_barrier);
            let release_copy_barrier = Arc::clone(&release_copy_barrier);
            std::thread::spawn(move || {
                let mut blocking_buffer = BlockingOutputBuffer {
                    entered_copy_barrier,
                    release_copy_barrier,
                    destination_buffer: VecOutputBuffer::new(page_size),
                };
                let bytes_read = buffer.read(&mut blocking_buffer).unwrap();
                assert_eq!(bytes_read, page_size);
                blocking_buffer.destination_buffer
            })
        };

        // Wait until `swap_reader_page()` has drained page 0 (leaving the ring empty) and the
        // reader is paused inside `write_each()` while holding `RING_READER_REF_BIT`.
        entered_copy_barrier.wait();
        assert_eq!(
            buffer.ref_count.load(Ordering::Acquire),
            RING_ENABLED_BIT | RING_READABLE_BIT | RING_READER_REF_BIT
        );

        // Disabling now must return without waiting for the reader, and must defer VMO shrinking
        // because `RING_READER_REF_BIT` is still held.
        buffer.disable().unwrap();
        assert_eq!(buffer.vmo.get_size().unwrap(), capacity_bytes as u64);
        assert_eq!(
            buffer.ref_count.load(Ordering::Acquire),
            RING_READABLE_BIT | RING_READER_REF_BIT
        );

        // Once the paused reader completes its copy and drops `RING_READER_REF_BIT`, `read()`
        // performs the deferred VMO shrink and clears `RING_READABLE_BIT`.
        release_copy_barrier.wait();
        let destination_buffer = reader_thread.join().unwrap();
        let (decoded_records, _) = decode_ftrace_page(destination_buffer.data());
        assert_eq!(
            decoded_records,
            vec![DecodedRecord { timestamp: initial_timestamp, payload: record_payload.to_vec() }]
        );
        assert_eq!(buffer.vmo.get_size().unwrap(), 0);
        assert_eq!(buffer.ref_count.load(Ordering::Acquire), 0);
    }
}
