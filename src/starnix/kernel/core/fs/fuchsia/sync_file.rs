// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::fs::fuchsia::RemoteCounter;
use crate::mm::MemoryAccessorExt;
use crate::task::{
    CurrentTask, EventHandler, Kernel, ManyZxHandleSignalHandler, SignalHandler,
    SignalHandlerInner, WaitCanceler, Waiter,
};
use crate::vfs::buffers::{InputBuffer, OutputBuffer};
use crate::vfs::{
    Anon, FdFlags, FdNumber, FileHandle, FileObject, FileOps, fileops_impl_nonseekable,
    fileops_impl_noop_sync,
};

use fidl_fuchsia_starnix_binder as fbinder;
use fuchsia_async as fasync;
use once_cell::sync::OnceCell;
use starnix_lifecycle::AtomicCounter;
use starnix_logging::{impossible_error, log_warn};
use starnix_sync::{LockDepMutex, SyncFileAggregationsLock};
use starnix_syscalls::{SUCCESS, SyscallArg, SyscallResult};
use starnix_uapi::errors::Errno;
use starnix_uapi::open_flags::OpenFlags;
use starnix_uapi::user_address::{UserAddress, UserRef};
use starnix_uapi::vfs::FdEvents;
use starnix_uapi::{
    EIO, SYNC_IOC_FILE_INFO, SYNC_IOC_MERGE, c_char, error, pid_t, sync_fence_info, sync_file_info,
    sync_merge_data,
};
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, Ordering};

// Implementation of the sync framework described at:
// https://source.android.com/docs/core/graphics/sync
//
// A sync point "is a single value or point on a sync_timeline. A point has three states: active,
// signaled, and error. Points start in the active state and transition to the signaled or error
// states."  A timestamp of the state transition is returned by the ioctl SYNC_IOC_FILE_INFO,
// so we use VMOs to implement the sync point.  The timestamp is stored in the first 8 bytes of
// the VMO and should be stored before the object signal state change.  This timestamp is always
// early; while in most cases only by a slight amount, the difference could be substantial if the
// signaling thread is de-scheduled in the middle of the two syscalls.
// TODO(b/305781995) - use events instead of VMOs.
//

const TRACE_CATEGORY: &'static str = "gfx";

/// Fence status values returned by `SYNC_IOC_FILE_INFO` (matching Linux `sync_file`/fence UAPI
/// status semantics):
/// - `0` ([`STATUS_ACTIVE`]): active (unsignaled)
/// - `1` ([`STATUS_SIGNALED`]): signaled without error
/// - `< 0`: signaled with error (negative Linux errno)
pub const STATUS_ACTIVE: i32 = 0;
pub const STATUS_SIGNALED: i32 = 1;

/// Maximum number of concurrent in-flight async `sync_file_aggregate` tasks per [`Kernel`].
///
/// Bounding active aggregation tasks prevents abandoned or unsignaled user-controlled counters
/// from retaining unbounded detached futures and `zx::Counter` handles in the kernel. Sized
/// substantially larger than [`MAX_CONCURRENT_AGGREGATIONS_PER_PROCESS`] so a small number of
/// processes cannot easily exhaust kernel-wide headroom.
pub const MAX_CONCURRENT_AGGREGATIONS: usize = 256;

/// Maximum number of concurrent in-flight async `sync_file_aggregate` tasks charged to a single
/// thread group (process) within a [`Kernel`].
///
/// Enforcing a per-process cap alongside [`MAX_CONCURRENT_AGGREGATIONS`] prevents a single process
/// from pinning all kernel-wide aggregation slots and starving other processes (such as system
/// compositors). Slots are charged to the thread group that initiates aggregation (e.g., via
/// `SyncFile::get_handles()`) and outlive that process until every pending input counter asserts
/// `COUNTER_SIGNALED` or fails to wait, because `zx::Counter` has no peer-closed signal and
/// exported handles can legitimately outlive the sender.
pub const MAX_CONCURRENT_AGGREGATIONS_PER_PROCESS: usize = 16;

#[derive(Clone, Debug)]
pub enum Timeline {
    Magma,
    Hwc,
}

#[derive(Clone)]
pub struct SyncPoint {
    pub timeline: Timeline,
    pub counter: Arc<zx::Counter>,
    koid: std::sync::OnceLock<zx::Koid>,
    /// Optional shared atomic error status (negative Linux errno, or `0` for no error).
    ///
    /// Producers must store the error with `Ordering::Release` before writing a positive
    /// timestamp to `counter` (not just before signaling `COUNTER_SIGNALED`), because readers
    /// treat `counter.read() > 0` as signaled and load `error` with `Ordering::Acquire`.
    error: Option<Arc<AtomicI32>>,
}

impl SyncPoint {
    pub fn new(timeline: Timeline, counter: zx::Counter) -> SyncPoint {
        SyncPoint {
            timeline,
            counter: Arc::new(counter),
            koid: std::sync::OnceLock::new(),
            error: None,
        }
    }

    pub fn with_koid(timeline: Timeline, counter: zx::Counter, koid: zx::Koid) -> SyncPoint {
        let once_lock = std::sync::OnceLock::new();
        let _ = once_lock.set(koid);
        SyncPoint { timeline, counter: Arc::new(counter), koid: once_lock, error: None }
    }

    /// Attaches a shared atomic error status to this sync point.
    ///
    /// Producers must store any negative Linux errno with `Ordering::Release` before writing a
    /// positive timestamp to `counter` (not just before signaling `COUNTER_SIGNALED`). Once
    /// `counter` has a positive timestamp, a negative errno stored in `error` is reported by
    /// `SYNC_IOC_FILE_INFO` instead of [`STATUS_SIGNALED`], matching Linux `sync_file`/fence
    /// UAPI status semantics.
    pub fn with_error(mut self, error: Arc<AtomicI32>) -> SyncPoint {
        self.error = Some(error);
        self
    }

    pub fn koid(&self) -> zx::Koid {
        *self.koid.get_or_init(|| self.counter.koid().unwrap())
    }

    /// Returns the error code stored on this sync point (loaded with `Ordering::Acquire`), or
    /// `0` when unset.
    ///
    /// Producers must store any negative Linux errno with `Ordering::Release` before writing a
    /// positive timestamp to `counter` (not just before signaling `COUNTER_SIGNALED`).
    pub fn error(&self) -> i32 {
        let err = self.error.as_ref().map_or(0, |e| e.load(Ordering::Acquire));
        debug_assert!(err <= 0, "SyncPoint error must be 0 or a negative Linux errno, got {err}");
        err
    }

    fn fence_state(&self) -> FenceState {
        let timestamp_ns = self.counter.read().unwrap_or(0);
        if timestamp_ns > 0 {
            let err = self.error();
            let status = if err < 0 { err } else { STATUS_SIGNALED };
            FenceState { status, timestamp_ns: timestamp_ns as u64 }
        } else {
            FenceState { status: STATUS_ACTIVE, timestamp_ns: 0 }
        }
    }
}

pub struct SyncFence {
    pub sync_points: Vec<SyncPoint>,
}

/// Checks whether `sync_point` should be kept as pending (active, not yet signaled with
/// [`SyncFile::SIGNALS`], or signaled with error).
///
/// If `sync_point` has signaled without error and [`SyncFile::SIGNALS`] is asserted, updates
/// `last_signaled` when its timestamp is at least as recent as the previously recorded signaled
/// point and returns `false`.
fn should_retain_sync_point<T>(
    sync_point: &SyncPoint,
    last_signaled: &mut Option<(u64, T)>,
    make_entry: impl FnOnce() -> T,
) -> bool {
    let state = sync_point.fence_state();
    if state.status != STATUS_SIGNALED
        || sync_point
            .counter
            .wait_one(SyncFile::SIGNALS, zx::MonotonicInstant::ZERO)
            .to_result()
            .is_err()
    {
        // Retain active points (`STATUS_ACTIVE`), signaled errored points (`< 0`), and points
        // whose timestamp was written before `COUNTER_SIGNALED` has been asserted.
        return true;
    }

    if last_signaled.as_ref().is_none_or(|(ts, _)| state.timestamp_ns >= *ts) {
        *last_signaled = Some((state.timestamp_ns, make_entry()));
    }
    false
}

/// Filters `sync_points` in-place, dropping signaled non-error sync points while retaining active
/// points and signaled errored points. If all sync points succeeded, retains the single
/// most-recently-signaled point.
///
/// Whenever `sync_points` starts non-empty (which holds for all valid `SyncFile`/`SYNC_IOC_MERGE`
/// fences), at least one point is always retained; an empty vector is only possible on return if
/// the input `sync_points` was already empty.
fn retain_pending_sync_points(sync_points: &mut Vec<SyncPoint>) {
    let mut last_signaled: Option<(u64, SyncPoint)> = None;

    sync_points.retain(|sync_point| {
        should_retain_sync_point(sync_point, &mut last_signaled, || sync_point.clone())
    });

    if sync_points.is_empty() {
        if let Some((_, sp)) = last_signaled {
            sync_points.push(sp);
        }
    }
}

/// Collects the active and errored sync points from `sync_points`, dropping signaled non-error
/// points (or retaining the most-recently-signaled point if all succeeded).
///
/// Whenever `sync_points` is non-empty, the returned vector always contains at least one point.
fn collect_pending_sync_points(sync_points: &[SyncPoint]) -> Vec<SyncPoint> {
    let mut result = Vec::with_capacity(sync_points.len());
    let mut last_signaled: Option<(u64, &SyncPoint)> = None;

    for sync_point in sync_points {
        if should_retain_sync_point(sync_point, &mut last_signaled, || sync_point) {
            result.push(sync_point.clone());
        }
    }

    if result.is_empty() {
        if let Some((_, sp)) = last_signaled {
            result.push(sp.clone());
        }
    }

    result
}

#[derive(Default)]
struct ActiveSyncAggregationsState {
    total: usize,
    per_tgid: HashMap<pid_t, usize>,
}

/// Tracks the number of in-flight async `sync_file_aggregate` tasks for a [`Kernel`], enforcing
/// both the kernel-wide [`MAX_CONCURRENT_AGGREGATIONS`] ceiling and the per-thread-group
/// [`MAX_CONCURRENT_AGGREGATIONS_PER_PROCESS`] cap.
///
/// Note: A slot is charged to the thread group that initiates aggregation and outlives that
/// process until all pending input counters assert `COUNTER_SIGNALED` or return a wait error.
#[derive(Default)]
struct ActiveSyncAggregations {
    state: LockDepMutex<ActiveSyncAggregationsState, SyncFileAggregationsLock>,
}

struct SyncAggregationGuard {
    tracker: Arc<ActiveSyncAggregations>,
    tgid: pid_t,
}

impl Drop for SyncAggregationGuard {
    fn drop(&mut self) {
        let mut state = self.tracker.state.lock();
        debug_assert!(state.total > 0, "ActiveSyncAggregations total count underflow");
        state.total -= 1;
        match state.per_tgid.entry(self.tgid) {
            Entry::Occupied(mut entry) => {
                debug_assert!(*entry.get() > 0, "ActiveSyncAggregations per-tgid count underflow");
                *entry.get_mut() -= 1;
                if *entry.get() == 0 {
                    entry.remove();
                }
            }
            Entry::Vacant(_) => {
                debug_assert!(false, "ActiveSyncAggregations missing per-tgid entry on drop");
            }
        }
    }
}

impl ActiveSyncAggregations {
    fn try_acquire(kernel: &Kernel, tgid: pid_t) -> Result<SyncAggregationGuard, Errno> {
        let tracker = kernel.expando.get::<Self>();
        let mut state = tracker.state.lock();
        let tgid_count = state.per_tgid.get(&tgid).copied().unwrap_or(0);
        if state.total >= MAX_CONCURRENT_AGGREGATIONS
            || tgid_count >= MAX_CONCURRENT_AGGREGATIONS_PER_PROCESS
        {
            return error!(ENOMEM);
        }
        state.total += 1;
        state.per_tgid.insert(tgid, tgid_count + 1);
        drop(state);
        Ok(SyncAggregationGuard { tracker, tgid })
    }
}

fn record_signaled_sync_point(sp: &SyncPoint, max_timestamp_ns: &mut i64, first_error: &mut i32) {
    let ts = sp.counter.read().unwrap_or(0);
    if ts > 0 {
        *max_timestamp_ns = (*max_timestamp_ns).max(ts);
    }
    let err = sp.error();
    if err < 0 && *first_error == 0 {
        *first_error = err;
    }
}

fn record_wait_error(first_error: &mut i32) {
    if *first_error == 0 {
        *first_error = -(EIO as i32);
    }
}

fn finish_aggregated_sync_point(
    agg_counter: &zx::Counter,
    agg_error: &AtomicI32,
    first_error: i32,
    max_timestamp_ns: i64,
) {
    if first_error < 0 {
        agg_error.store(first_error, Ordering::Release);
    }
    let timestamp_ns = if max_timestamp_ns > 0 {
        max_timestamp_ns
    } else {
        zx::MonotonicInstant::get().into_nanos().max(1)
    };
    let _ = agg_counter.write(timestamp_ns);
    let _ = agg_counter.signal(zx::Signals::empty(), SyncFile::SIGNALS);
}

/// Aggregates `sync_points` into a single synthetic [`SyncPoint`] backed by a fresh `zx::Counter`.
///
/// If any input sync points do not yet have [`SyncFile::SIGNALS`] asserted, spawns an async
/// kthread task (bounded by [`MAX_CONCURRENT_AGGREGATIONS_PER_PROCESS`] per thread group and
/// [`MAX_CONCURRENT_AGGREGATIONS`] per [`Kernel`], returning `ENOMEM` when saturated) that waits
/// for all of them to signal, propagates the first negative error (if any), writes the maximum
/// timestamp, and signals the aggregated counter. If all inputs are already signaled (or fail
/// `wait_one` with an unexpected status), signals the aggregated counter synchronously before
/// returning.
pub fn aggregate_sync_points(
    current_task: &CurrentTask,
    sync_points: Vec<SyncPoint>,
) -> Result<SyncPoint, Errno> {
    fuchsia_trace::duration!(TRACE_CATEGORY, "SyncFileAggregate", "count" => sync_points.len());
    let timeline = sync_points.first().map(|sp| sp.timeline.clone()).unwrap_or(Timeline::Hwc);
    let mut first_error = 0i32;
    let mut max_timestamp_ns = 0i64;
    let mut pending_indices = Vec::new();

    for (i, sp) in sync_points.iter().enumerate() {
        match sp.counter.wait_one(SyncFile::SIGNALS, zx::MonotonicInstant::ZERO).to_result() {
            Ok(_) => {
                record_signaled_sync_point(sp, &mut max_timestamp_ns, &mut first_error);
            }
            Err(zx::Status::TIMED_OUT) => {
                pending_indices.push(i);
            }
            Err(status) => {
                log_warn!("Unexpected error waiting on sync point counter: {status:?}");
                record_wait_error(&mut first_error);
            }
        }
    }

    if pending_indices.is_empty() {
        let agg_error = Arc::new(AtomicI32::new(0));
        let agg_sp =
            SyncPoint::new(timeline, zx::Counter::create()).with_error(Arc::clone(&agg_error));
        finish_aggregated_sync_point(&agg_sp.counter, &agg_error, first_error, max_timestamp_ns);
        return Ok(agg_sp);
    }

    let kernel = current_task.kernel();
    let guard = ActiveSyncAggregations::try_acquire(kernel, current_task.get_pid())?;

    let mut pending_iter = pending_indices.into_iter().peekable();
    let pending: Vec<SyncPoint> = sync_points
        .into_iter()
        .enumerate()
        .filter_map(|(i, sp)| if pending_iter.next_if_eq(&i).is_some() { Some(sp) } else { None })
        .collect();

    let agg_error = Arc::new(AtomicI32::new(0));
    let agg_sp = SyncPoint::new(timeline, zx::Counter::create()).with_error(Arc::clone(&agg_error));
    let agg_counter = Arc::clone(&agg_sp.counter);
    let flow_id = fuchsia_trace::category_enabled(TRACE_CATEGORY).then(fuchsia_trace::Id::new);
    if let Some(flow_id) = flow_id {
        fuchsia_trace::flow_begin!(
            TRACE_CATEGORY,
            "SyncFileAggregateFlow",
            flow_id,
            "pending_count" => pending.len()
        );
    }

    kernel.kthreads.spawn_future(
        move || async move {
            for sp in pending {
                match fasync::OnSignals::new(sp.counter.as_ref(), SyncFile::SIGNALS).await {
                    Ok(_) => {
                        record_signaled_sync_point(&sp, &mut max_timestamp_ns, &mut first_error);
                    }
                    Err(status) => {
                        log_warn!(
                            "Unexpected error awaiting sync point counter signals: {status:?}"
                        );
                        record_wait_error(&mut first_error);
                    }
                }
            }

            // Release the concurrency slot before signaling `agg_counter` so waiters woken by
            // `COUNTER_SIGNALED` immediately observe the freed slot.
            drop(guard);
            {
                fuchsia_trace::duration!(
                    TRACE_CATEGORY,
                    "SyncFileAggregateSignal",
                    "error" => first_error
                );
                if let Some(flow_id) = flow_id {
                    fuchsia_trace::flow_end!(TRACE_CATEGORY, "SyncFileAggregateFlow", flow_id);
                }
                finish_aggregated_sync_point(
                    &agg_counter,
                    &agg_error,
                    first_error,
                    max_timestamp_ns,
                );
            }
        },
        "sync_file_aggregate",
    );

    Ok(agg_sp)
}

fn duplicate_sync_point_handles(
    sync_points: &[SyncPoint],
) -> Result<Vec<zx::NullableHandle>, Errno> {
    let mut handles = Vec::with_capacity(sync_points.len());
    for sync_point in sync_points {
        let handle = sync_point
            .counter
            .duplicate_handle(zx::Rights::SAME_RIGHTS)
            .map_err(impossible_error)?
            .into();
        handles.push(handle);
    }
    Ok(handles)
}

pub struct SyncFile {
    pub name: [u8; 32],
    pub fence: SyncFence,
    /// Lazily cached single synthetic [`SyncPoint`] created when `get_handles()` needs to
    /// aggregate more than `fbinder::MAX_HANDLE_COUNT` pending sync points, so transferring the
    /// same `SyncFile` to multiple Binder clients reuses one counter and aggregation slot.
    binder_aggregate: OnceCell<SyncPoint>,
}

struct FenceState {
    status: i32,
    timestamp_ns: u64,
}

impl SyncFile {
    const SIGNALS: zx::Signals = zx::Signals::COUNTER_SIGNALED;

    /// Returns a `FileHandle` with the specified `name` and `fence`.
    pub fn new_file(
        current_task: &CurrentTask,
        name: [u8; 32],
        fence: SyncFence,
    ) -> Result<FileHandle, Errno> {
        // The Linux `create_sync_file()` helper is described as using `anon_inode_getfile()` to
        // wrap the file-ops into a file, which means using the singleton private anonymous inode.
        Ok(Anon::new_private_file(
            current_task,
            Box::new(SyncFile::new(name, fence)),
            OpenFlags::RDWR,
            "sync_file",
        ))
    }

    pub fn new(name: [u8; 32], fence: SyncFence) -> SyncFile {
        SyncFile { name, fence, binder_aggregate: OnceCell::new() }
    }

    /// Returns whether `request` is a sync_file ioctl handled by [`SyncFile::ioctl`].
    pub(crate) fn supports_ioctl(request: u32) -> bool {
        matches!(request, SYNC_IOC_MERGE | SYNC_IOC_FILE_INFO)
    }

    fn combine_fence_status(current: i32, next: i32) -> i32 {
        if current == STATUS_ACTIVE || next == STATUS_ACTIVE {
            STATUS_ACTIVE
        } else if current == STATUS_SIGNALED && next < 0 {
            next
        } else {
            current
        }
    }

    fn combined_status(mut status: i32, states: impl Iterator<Item = FenceState>) -> i32 {
        if status == STATUS_ACTIVE {
            return STATUS_ACTIVE;
        }
        for state in states {
            status = Self::combine_fence_status(status, state.status);
            if status == STATUS_ACTIVE {
                return STATUS_ACTIVE;
            }
        }
        status
    }
}

impl FileOps for SyncFile {
    fileops_impl_nonseekable!();
    fileops_impl_noop_sync!();

    fn to_handle(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
    ) -> Result<Option<zx::NullableHandle>, Errno> {
        error!(ENOTSUP)
    }

    fn get_handles(
        &self,
        _file: &FileObject,
        current_task: &CurrentTask,
    ) -> Result<Vec<zx::NullableHandle>, Errno> {
        let max_handles = fbinder::MAX_HANDLE_COUNT as usize;

        // Fast path for empty or single-point fences (the common case on Binder transfers):
        // filtering and capping always preserve 0 or 1 sync points unchanged.
        if self.fence.sync_points.len() <= 1 {
            return duplicate_sync_point_handles(&self.fence.sync_points);
        }

        // Fences with at most `fbinder::MAX_HANDLE_COUNT` points never need aggregation.
        if self.fence.sync_points.len() <= max_handles {
            let pending = collect_pending_sync_points(&self.fence.sync_points);
            return duplicate_sync_point_handles(&pending);
        }

        // `RemoteResourceAccessor::add_files_with_flags()` sends these handles in
        // `fbinder::FileHandle::bag`, which is FIDL-bounded at `fbinder::MAX_HANDLE_COUNT`.
        // Reuse the lazily cached aggregate once created so transferring the same `SyncFile` to
        // multiple Binder clients uses at most one task and counter.
        if let Some(agg_sp) = self.binder_aggregate.get() {
            return duplicate_sync_point_handles(std::slice::from_ref(agg_sp));
        }

        let pending = collect_pending_sync_points(&self.fence.sync_points);
        if pending.len() > max_handles {
            let agg_sp = self
                .binder_aggregate
                .get_or_try_init(|| aggregate_sync_points(current_task, pending))?;
            duplicate_sync_point_handles(std::slice::from_ref(agg_sp))
        } else {
            duplicate_sync_point_handles(&pending)
        }
    }

    fn ioctl(
        &self,
        _file: &FileObject,
        current_task: &CurrentTask,
        request: u32,
        arg: SyscallArg,
    ) -> Result<SyscallResult, Errno> {
        let user_addr = UserAddress::from(arg);

        match request {
            SYNC_IOC_MERGE => {
                fuchsia_trace::duration!(TRACE_CATEGORY, "SyncFileMerge");
                let user_ref = UserRef::new(user_addr);
                let mut merge_data: sync_merge_data = current_task.read_object(user_ref)?;
                let file2 = current_task.files().get(FdNumber::from_raw(merge_data.fd2))?;

                enum MergeTarget<'a> {
                    SyncFile(&'a SyncFile),
                    RemoteCounter(&'a RemoteCounter),
                }

                let merge_target = if let Some(sync_file) = file2.downcast_file::<SyncFile>() {
                    MergeTarget::SyncFile(*sync_file)
                } else if let Some(remote_counter) = file2.downcast_file::<RemoteCounter>() {
                    MergeTarget::RemoteCounter(*remote_counter)
                } else {
                    return error!(EINVAL);
                };

                let max_capacity = self.fence.sync_points.len()
                    + match merge_target {
                        MergeTarget::SyncFile(sync_file) => sync_file.fence.sync_points.len(),
                        // Remote counter is represented by a single sync point.
                        MergeTarget::RemoteCounter(_) => 1,
                    };

                let mut fence = SyncFence { sync_points: Vec::with_capacity(max_capacity) };
                let mut seen = HashMap::<zx::Koid, usize>::with_capacity(max_capacity);

                let mut insert_sync_point = |sync_point: &SyncPoint| {
                    let koid = sync_point.koid();
                    match seen.entry(koid) {
                        Entry::Vacant(entry) => {
                            entry.insert(fence.sync_points.len());
                            fence.sync_points.push(sync_point.clone());
                        }
                        Entry::Occupied(entry) => {
                            let existing = &mut fence.sync_points[*entry.get()];
                            if existing.error.is_none() && sync_point.error.is_some() {
                                existing.error = sync_point.error.clone();
                            }
                        }
                    }
                };

                for sync_point in &self.fence.sync_points {
                    insert_sync_point(sync_point);
                }

                match merge_target {
                    MergeTarget::SyncFile(sync_file) => {
                        for sync_point in &sync_file.fence.sync_points {
                            insert_sync_point(sync_point);
                        }
                    }
                    MergeTarget::RemoteCounter(remote_counter) => {
                        let koid = remote_counter.koid();
                        if let Entry::Vacant(entry) = seen.entry(koid) {
                            let counter = remote_counter.duplicate_handle()?;
                            let sp = SyncPoint::with_koid(Timeline::Hwc, counter.into(), koid);
                            entry.insert(fence.sync_points.len());
                            fence.sync_points.push(sp);
                        }
                    }
                }

                // Filter out signaled non-error sync points in-place with zero heap allocations.
                retain_pending_sync_points(&mut fence.sync_points);

                let name = merge_data.name.map(|x| x as u8);
                let file = SyncFile::new_file(current_task, name, fence)?;

                let fd = current_task.add_file(file, FdFlags::empty())?;
                merge_data.fence = fd.raw();

                current_task.write_object(user_ref, &merge_data)?;
                Ok(SUCCESS)
            }
            SYNC_IOC_FILE_INFO => {
                fuchsia_trace::duration!(TRACE_CATEGORY, "SyncFileInfo");
                let user_ref = UserRef::new(user_addr);
                let mut info: sync_file_info = current_task.read_object(user_ref)?;

                for i in 0..self.name.len() {
                    info.name[i] = self.name[i] as c_char;
                }

                let num_fences = info.num_fences as usize;
                if num_fences > self.fence.sync_points.len() {
                    return error!(EINVAL);
                }

                if num_fences == 0 {
                    info.num_fences = self.fence.sync_points.len() as u32;
                    info.status = Self::combined_status(
                        STATUS_SIGNALED,
                        self.fence.sync_points.iter().map(SyncPoint::fence_state),
                    );
                } else {
                    let (reported, rest) = self.fence.sync_points.split_at(num_fences);
                    let mut status = STATUS_SIGNALED;
                    let mut fence_user_ref: UserRef<sync_fence_info> =
                        UserRef::new(UserAddress::from(info.sync_fence_info));
                    for (i, sync_point) in reported.iter().enumerate() {
                        let state = sync_point.fence_state();
                        status = Self::combine_fence_status(status, state.status);

                        // Note: obj_name not supported.
                        let mut fence_info = sync_fence_info {
                            status: state.status,
                            timestamp_ns: state.timestamp_ns,
                            ..sync_fence_info::default()
                        };
                        let driver_name = match sync_point.timeline {
                            Timeline::Magma => b"Magma\0",
                            Timeline::Hwc => b"Hwc\0\0\0",
                        };
                        assert!(driver_name.len() <= fence_info.driver_name.len());
                        for (dst, &src) in fence_info.driver_name.iter_mut().zip(driver_name) {
                            *dst = src as c_char;
                        }

                        current_task.write_object(fence_user_ref, &fence_info)?;
                        if i + 1 < reported.len() {
                            fence_user_ref = fence_user_ref.next()?;
                        }
                    }
                    info.status =
                        Self::combined_status(status, rest.iter().map(SyncPoint::fence_state));
                }

                current_task.write_object(user_ref, &info)?;
                Ok(SUCCESS)
            }
            _ => error!(ENOTTY),
        }
    }

    fn supports_epoll(&self) -> bool {
        true
    }

    fn wait_async(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
        waiter: &Waiter,
        events: FdEvents,
        event_handler: EventHandler,
    ) -> Option<WaitCanceler> {
        if !events.contains(FdEvents::POLLIN) {
            return Some(WaitCanceler::new_noop());
        }

        let count = Arc::<AtomicCounter<usize>>::new(0.into());

        let mut canceler = WaitCanceler::new_noop();

        for sync_point in &self.fence.sync_points {
            let signal_handler = SignalHandler {
                inner: SignalHandlerInner::ManyZxHandle(ManyZxHandleSignalHandler {
                    count: self.fence.sync_points.len(),
                    counter: count.clone(),
                    expected_signals: Self::SIGNALS,
                    events: FdEvents::POLLIN,
                }),
                event_handler: event_handler.clone(),
                err_code: None,
            };

            let canceler_result = waiter.wake_on_zircon_signals(
                sync_point.counter.as_ref(),
                Self::SIGNALS,
                signal_handler,
            );
            let canceler_result = match canceler_result {
                Ok(o) => o,
                Err(e) => {
                    log_warn!("Error returned from wake_on_zircon_signals: {:?}", e);
                    canceler.cancel();
                    return Some(WaitCanceler::new_noop());
                }
            };

            // The wakeup is edge triggered, so handles that were already signaled will never get
            // a callback. Normally the "already signaled" case is handled by a call to
            // query_events() after this query_async() returns; however that works only if all
            // handles are signaled.  Here we perform the counting, and cancel waits, for any
            // handles currently signaled.
            if sync_point.counter.wait_one(Self::SIGNALS, zx::MonotonicInstant::ZERO).to_result()
                == Err(zx::Status::TIMED_OUT)
            {
                canceler = WaitCanceler::merge_unbounded(
                    canceler,
                    WaitCanceler::new_port(canceler_result),
                );
            } else {
                canceler_result.cancel();
                count.next();
            }
        }

        Some(canceler)
    }

    fn query_events(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
    ) -> Result<FdEvents, Errno> {
        if self.fence.sync_points.iter().any(|sp| sp.fence_state().status == STATUS_ACTIVE) {
            return Ok(FdEvents::empty());
        }

        Ok(FdEvents::POLLIN)
    }

    fn can_query_events_without_wait(&self) -> bool {
        // `wait_async` only arms waits on the sync point counters, whose state `query_events`
        // reads directly.
        true
    }

    fn read(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
        _offset: usize,
        _data: &mut dyn OutputBuffer,
    ) -> Result<usize, Errno> {
        error!(ENODEV)
    }

    fn write(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
        _offset: usize,
        _data: &mut dyn InputBuffer,
    ) -> Result<usize, Errno> {
        error!(ENODEV)
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::mm::PAGE_SIZE;
    use crate::testing::*;
    use crate::vfs::{FdFlags, FdNumber};
    use starnix_uapi::user_address::UserRef;
    use starnix_uapi::{
        _IOC_DIRSHIFT, _IOC_NONE, _IOC_NRSHIFT, _IOC_READ, _IOC_SIZESHIFT, _IOC_TYPESHIFT,
        _IOC_WRITE, ECANCELED, ETIMEDOUT, SYNC_IOC_MAGIC, TCGETS, errno, sync_fence_info,
        sync_file_info, sync_merge_data,
    };

    fn make_ioc(dir: u32, ty: u8, nr: u8, size: usize) -> u32 {
        (dir << _IOC_DIRSHIFT)
            | ((size as u32) << _IOC_SIZESHIFT)
            | ((ty as u32) << _IOC_TYPESHIFT)
            | ((nr as u32) << _IOC_NRSHIFT)
    }

    fn signal_counter(counter: &zx::Counter, timestamp_ns: i64) {
        counter.write(timestamp_ns).expect("counter write");
        counter.signal(zx::Signals::empty(), SyncFile::SIGNALS).expect("counter signal");
    }

    fn ioctl_file_info(
        current_task: &CurrentTask,
        file: &FileHandle,
        num_fences: u32,
    ) -> (sync_file_info, Vec<sync_fence_info>) {
        let user_addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
        let fence_info_addr =
            (user_addr + std::mem::size_of::<sync_file_info>() as u64).expect("fence info addr");
        let info = sync_file_info {
            num_fences,
            sync_fence_info: if num_fences > 0 { fence_info_addr.ptr() as u64 } else { 0 },
            ..sync_file_info::default()
        };
        current_task.write_object(UserRef::new(user_addr), &info).unwrap();

        let res =
            file.ops().ioctl(file, current_task, SYNC_IOC_FILE_INFO, user_addr.into()).unwrap();
        assert_eq!(res, SUCCESS);

        let out_info: sync_file_info = current_task.read_object(UserRef::new(user_addr)).unwrap();
        let mut fences = Vec::with_capacity(num_fences as usize);
        for i in 0..num_fences as usize {
            let addr = (fence_info_addr + (i * std::mem::size_of::<sync_fence_info>()) as u64)
                .expect("fence entry addr");
            fences.push(current_task.read_object(UserRef::new(addr)).unwrap());
        }
        (out_info, fences)
    }

    fn ioctl_merge(
        current_task: &CurrentTask,
        file1: &FileHandle,
        file2: FileHandle,
    ) -> FileHandle {
        let fd2 = current_task.add_file(file2, FdFlags::empty()).unwrap();
        let merge_data =
            sync_merge_data { name: [0; 32], fd2: fd2.raw(), fence: 0, flags: 0, pad: 0 };
        let user_addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
        current_task.write_object(UserRef::new(user_addr), &merge_data).unwrap();

        let res = file1.ops().ioctl(file1, current_task, SYNC_IOC_MERGE, user_addr.into()).unwrap();
        assert_eq!(res, SUCCESS);

        let updated_merge_data: sync_merge_data =
            current_task.read_object(UserRef::new(user_addr)).unwrap();
        let new_fd = FdNumber::from_raw(updated_merge_data.fence);
        current_task.files().get(new_fd).unwrap()
    }

    #[::fuchsia::test]
    async fn test_sync_file_merge() {
        spawn_kernel_and_run(async |current_task| {
            let counter1 = zx::Counter::create();
            let counter2 = zx::Counter::create();

            let sp1 = SyncPoint::new(Timeline::Magma, counter1);
            let sp2 = SyncPoint::new(Timeline::Hwc, counter2);

            let file1 = SyncFile::new_file(
                &current_task,
                [0; 32],
                SyncFence { sync_points: vec![sp1.clone()] },
            )
            .unwrap();
            let file2 = SyncFile::new_file(
                &current_task,
                [0; 32],
                SyncFence { sync_points: vec![sp2.clone()] },
            )
            .unwrap();

            let fd2 = current_task.add_file(file2, FdFlags::empty()).unwrap();

            let merge_data =
                sync_merge_data { name: [0; 32], fd2: fd2.raw(), fence: 0, flags: 0, pad: 0 };

            let user_addr = map_memory(&current_task, UserAddress::default(), *PAGE_SIZE);
            current_task.write_object(UserRef::new(user_addr), &merge_data).unwrap();

            let sync_file1 = file1.downcast_file::<SyncFile>().unwrap();
            let res =
                sync_file1.ioctl(&file1, &current_task, SYNC_IOC_MERGE, user_addr.into()).unwrap();
            assert_eq!(res, SUCCESS);

            let updated_merge_data: sync_merge_data =
                current_task.read_object(UserRef::new(user_addr)).unwrap();
            let new_fd = FdNumber::from_raw(updated_merge_data.fence);

            let new_file = current_task.files().get(new_fd).unwrap();
            let merged_sync_file = new_file.downcast_file::<SyncFile>().unwrap();

            assert_eq!(merged_sync_file.fence.sync_points.len(), 2);
            assert_eq!(merged_sync_file.fence.sync_points[0].koid(), sp1.koid());
            assert_eq!(merged_sync_file.fence.sync_points[1].koid(), sp2.koid());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_sync_file_merge_invalid_fd2_returns_einval() {
        spawn_kernel_and_run(async |current_task| {
            let sp1 = SyncPoint::new(Timeline::Magma, zx::Counter::create());
            let file1 =
                SyncFile::new_file(&current_task, [0; 32], SyncFence { sync_points: vec![sp1] })
                    .unwrap();
            let invalid_file2 = PanickingFile::new_file(&current_task);
            let fd2 = current_task.add_file(invalid_file2, FdFlags::empty()).unwrap();

            let merge_data =
                sync_merge_data { name: [0; 32], fd2: fd2.raw(), fence: 0, flags: 0, pad: 0 };
            let user_addr = map_memory(&current_task, UserAddress::default(), *PAGE_SIZE);
            current_task.write_object(UserRef::new(user_addr), &merge_data).unwrap();

            let err = file1
                .ops()
                .ioctl(&file1, &current_task, SYNC_IOC_MERGE, user_addr.into())
                .expect_err("merging a non-sync file should return EINVAL");
            assert_eq!(err, errno!(EINVAL));

            // Confirm `file2` was validated before inspecting `self.fence.sync_points` (so
            // `koid()` was never lazily populated).
            let sync_file1 = file1.downcast_file::<SyncFile>().unwrap();
            assert!(sync_file1.fence.sync_points[0].koid.get().is_none());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_sync_file_info_out_of_range_num_fences_returns_einval() {
        spawn_kernel_and_run(async |current_task| {
            let sync_file = SyncFile::new_file(
                &current_task,
                [0; 32],
                SyncFence {
                    sync_points: vec![SyncPoint::new(Timeline::Magma, zx::Counter::create())],
                },
            )
            .unwrap();
            let empty_sync_file =
                SyncFile::new_file(&current_task, [0; 32], SyncFence { sync_points: vec![] })
                    .unwrap();
            let remote_file = crate::fs::fuchsia::new_remote_file(
                &current_task,
                zx::Counter::create().into(),
                OpenFlags::RDWR,
            )
            .unwrap();

            let user_addr = map_memory(&current_task, UserAddress::default(), *PAGE_SIZE);
            let fence_info_addr = (user_addr + std::mem::size_of::<sync_file_info>() as u64)
                .expect("fence info addr");

            for (label, file, num_fences) in [
                ("SyncFile(1 sync point, num_fences=2)", &sync_file, 2u32),
                ("SyncFile(0 sync points, num_fences=1)", &empty_sync_file, 1u32),
                ("RemoteCounter(1 sync point, num_fences=2)", &remote_file, 2u32),
            ] {
                let info = sync_file_info {
                    num_fences,
                    sync_fence_info: fence_info_addr.ptr() as u64,
                    ..sync_file_info::default()
                };
                current_task.write_object(UserRef::new(user_addr), &info).unwrap();

                let err = file
                    .ops()
                    .ioctl(file, &current_task, SYNC_IOC_FILE_INFO, user_addr.into())
                    .expect_err(&format!("{label} should return EINVAL"));
                assert_eq!(err, errno!(EINVAL), "{label}");
            }

            assert!(!remote_file.downcast_file::<RemoteCounter>().unwrap().has_cached_koid());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_sync_file_error_status_active_vs_signaled() {
        spawn_kernel_and_run(async |current_task| {
            let plain_sp = SyncPoint::new(Timeline::Hwc, zx::Counter::create());
            assert_eq!(plain_sp.error(), 0);

            let err = Arc::new(AtomicI32::new(0));
            let sp =
                SyncPoint::new(Timeline::Hwc, zx::Counter::create()).with_error(Arc::clone(&err));
            assert_eq!(sp.error(), 0);

            let file = SyncFile::new_file(
                &current_task,
                [0; 32],
                SyncFence { sync_points: vec![sp.clone()] },
            )
            .unwrap();

            // Store a negative errno before signaling the counter. Matching Linux `sync_file`/fence
            // UAPI status semantics, status must stay STATUS_ACTIVE until signaled.
            let expected_err = -(ETIMEDOUT as i32);
            err.store(expected_err, Ordering::Release);
            assert_eq!(sp.error(), expected_err);

            let (info_zero, _) = ioctl_file_info(&current_task, &file, 0);
            assert_eq!(info_zero.num_fences, 1);
            assert_eq!(info_zero.status, STATUS_ACTIVE);

            let (info, fences) = ioctl_file_info(&current_task, &file, 1);
            assert_eq!(info.status, STATUS_ACTIVE);
            assert_eq!(fences[0].status, STATUS_ACTIVE);
            assert_eq!(fences[0].timestamp_ns, 0);
            assert_eq!(file.query_events(&current_task).unwrap(), FdEvents::empty());

            // Once signaled, SYNC_IOC_FILE_INFO reports the negative errno and poll is ready.
            signal_counter(&sp.counter, 12_345);

            let (info_zero, _) = ioctl_file_info(&current_task, &file, 0);
            assert_eq!(info_zero.num_fences, 1);
            assert_eq!(info_zero.status, expected_err);

            let (info, fences) = ioctl_file_info(&current_task, &file, 1);
            assert_eq!(info.status, expected_err);
            assert_eq!(fences[0].status, expected_err);
            assert_eq!(fences[0].timestamp_ns, 12_345);
            assert!(file.query_events(&current_task).unwrap().contains(FdEvents::POLLIN));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_sync_file_info_combined_status_active_and_error() {
        spawn_kernel_and_run(async |current_task| {
            let err = Arc::new(AtomicI32::new(-(EIO as i32)));
            let sp_err = SyncPoint::new(Timeline::Hwc, zx::Counter::create()).with_error(err);
            signal_counter(&sp_err.counter, 1_000);

            let sp_active = SyncPoint::new(Timeline::Magma, zx::Counter::create());

            let file = SyncFile::new_file(
                &current_task,
                [0; 32],
                SyncFence { sync_points: vec![sp_err.clone(), sp_active.clone()] },
            )
            .unwrap();

            // While one sync point is still active, overall sync_file status is STATUS_ACTIVE,
            // while individual fence_info reports each fence's own status.
            let (info_zero, _) = ioctl_file_info(&current_task, &file, 0);
            assert_eq!(info_zero.num_fences, 2);
            assert_eq!(info_zero.status, STATUS_ACTIVE);

            let (info, fences) = ioctl_file_info(&current_task, &file, 2);
            assert_eq!(info.status, STATUS_ACTIVE);
            assert_eq!(fences[0].status, -(EIO as i32));
            assert_eq!(fences[0].timestamp_ns, 1_000);
            assert_eq!(fences[1].status, STATUS_ACTIVE);
            assert_eq!(fences[1].timestamp_ns, 0);
            assert_eq!(file.query_events(&current_task).unwrap(), FdEvents::empty());

            // Once the remaining active sync point signals without error, overall status
            // transitions to the negative errno.
            signal_counter(&sp_active.counter, 2_000);

            let (info_zero, _) = ioctl_file_info(&current_task, &file, 0);
            assert_eq!(info_zero.status, -(EIO as i32));

            let (info, fences) = ioctl_file_info(&current_task, &file, 2);
            assert_eq!(info.status, -(EIO as i32));
            assert_eq!(fences[0].status, -(EIO as i32));
            assert_eq!(fences[1].status, STATUS_SIGNALED);
            assert_eq!(fences[1].timestamp_ns, 2_000);
            assert!(file.query_events(&current_task).unwrap().contains(FdEvents::POLLIN));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_sync_file_info_partial_queries_and_first_error_precedence() {
        spawn_kernel_and_run(async |current_task| {
            let sp_ok = SyncPoint::new(Timeline::Hwc, zx::Counter::create());
            signal_counter(&sp_ok.counter, 1_000);

            let sp_active = SyncPoint::new(Timeline::Magma, zx::Counter::create());

            let err1 = Arc::new(AtomicI32::new(-(ETIMEDOUT as i32)));
            let sp_err1 = SyncPoint::new(Timeline::Hwc, zx::Counter::create()).with_error(err1);
            signal_counter(&sp_err1.counter, 2_000);

            let err2 = Arc::new(AtomicI32::new(-(ECANCELED as i32)));
            let sp_err2 = SyncPoint::new(Timeline::Magma, zx::Counter::create()).with_error(err2);
            signal_counter(&sp_err2.counter, 3_000);

            // Partial query (num_fences = 1) on [sp_ok, sp_active]: reported entry is signaled,
            // trailing active entry makes combined status STATUS_ACTIVE.
            let file_ok_active = SyncFile::new_file(
                &current_task,
                [0; 32],
                SyncFence { sync_points: vec![sp_ok.clone(), sp_active.clone()] },
            )
            .unwrap();
            let (info, fences) = ioctl_file_info(&current_task, &file_ok_active, 1);
            assert_eq!(info.num_fences, 1);
            assert_eq!(info.status, STATUS_ACTIVE);
            assert_eq!(fences.len(), 1);
            assert_eq!(fences[0].status, STATUS_SIGNALED);
            assert_eq!(fences[0].timestamp_ns, 1_000);

            // Partial query (num_fences = 1) on [sp_ok, sp_err1]: reported entry is signaled,
            // trailing errored entry propagates its negative errno to info.status.
            let file_ok_err = SyncFile::new_file(
                &current_task,
                [0; 32],
                SyncFence { sync_points: vec![sp_ok.clone(), sp_err1.clone()] },
            )
            .unwrap();
            let (info, fences) = ioctl_file_info(&current_task, &file_ok_err, 1);
            assert_eq!(info.num_fences, 1);
            assert_eq!(info.status, -(ETIMEDOUT as i32));
            assert_eq!(fences.len(), 1);
            assert_eq!(fences[0].status, STATUS_SIGNALED);
            assert_eq!(fences[0].timestamp_ns, 1_000);

            // Partial query (num_fences = 1) on [sp_active, sp_err1] and
            // [sp_ok, sp_active, sp_err1]: STATUS_ACTIVE takes precedence over trailing errors.
            let file_active_err = SyncFile::new_file(
                &current_task,
                [0; 32],
                SyncFence { sync_points: vec![sp_active.clone(), sp_err1.clone()] },
            )
            .unwrap();
            let (info, fences) = ioctl_file_info(&current_task, &file_active_err, 1);
            assert_eq!(info.num_fences, 1);
            assert_eq!(info.status, STATUS_ACTIVE);
            assert_eq!(fences[0].status, STATUS_ACTIVE);
            assert_eq!(fences[0].timestamp_ns, 0);

            let file_ok_active_err = SyncFile::new_file(
                &current_task,
                [0; 32],
                SyncFence { sync_points: vec![sp_ok.clone(), sp_active, sp_err1.clone()] },
            )
            .unwrap();
            let (info, fences) = ioctl_file_info(&current_task, &file_ok_active_err, 1);
            assert_eq!(info.num_fences, 1);
            assert_eq!(info.status, STATUS_ACTIVE);
            assert_eq!(fences[0].status, STATUS_SIGNALED);

            // First-error precedence on [sp_err1, sp_err2] across num_fences = 0, 1, and 2.
            let file_two_errs = SyncFile::new_file(
                &current_task,
                [0; 32],
                SyncFence { sync_points: vec![sp_err1.clone(), sp_err2.clone()] },
            )
            .unwrap();
            let (info_zero, _) = ioctl_file_info(&current_task, &file_two_errs, 0);
            assert_eq!(info_zero.num_fences, 2);
            assert_eq!(info_zero.status, -(ETIMEDOUT as i32));

            let (info_one, fences_one) = ioctl_file_info(&current_task, &file_two_errs, 1);
            assert_eq!(info_one.num_fences, 1);
            assert_eq!(info_one.status, -(ETIMEDOUT as i32));
            assert_eq!(fences_one[0].status, -(ETIMEDOUT as i32));
            assert_eq!(fences_one[0].timestamp_ns, 2_000);

            let (info_two, fences_two) = ioctl_file_info(&current_task, &file_two_errs, 2);
            assert_eq!(info_two.num_fences, 2);
            assert_eq!(info_two.status, -(ETIMEDOUT as i32));
            assert_eq!(fences_two[0].status, -(ETIMEDOUT as i32));
            assert_eq!(fences_two[0].timestamp_ns, 2_000);
            assert_eq!(fences_two[1].status, -(ECANCELED as i32));
            assert_eq!(fences_two[1].timestamp_ns, 3_000);

            // First-error precedence among trailing unreported fences on [sp_ok, sp_err1, sp_err2].
            let file_ok_two_errs = SyncFile::new_file(
                &current_task,
                [0; 32],
                SyncFence { sync_points: vec![sp_ok, sp_err1, sp_err2] },
            )
            .unwrap();
            let (info, fences) = ioctl_file_info(&current_task, &file_ok_two_errs, 1);
            assert_eq!(info.num_fences, 1);
            assert_eq!(info.status, -(ETIMEDOUT as i32));
            assert_eq!(fences[0].status, STATUS_SIGNALED);
        })
        .await;
    }

    #[::fuchsia::test]
    fn test_retain_pending_sync_points_drops_signaled_and_keeps_errored() {
        let sp_ok_signaled = SyncPoint::new(Timeline::Hwc, zx::Counter::create());
        signal_counter(&sp_ok_signaled.counter, 5_000);

        let err = Arc::new(AtomicI32::new(-(EIO as i32)));
        let sp_errored = SyncPoint::new(Timeline::Hwc, zx::Counter::create()).with_error(err);
        signal_counter(&sp_errored.counter, 1_000);

        let sp_active = SyncPoint::new(Timeline::Magma, zx::Counter::create());

        // Mix of active, signaled-ok, and signaled-error: drops signaled-ok, keeps active and
        // errored.
        let mut points = vec![sp_ok_signaled.clone(), sp_errored.clone(), sp_active.clone()];
        retain_pending_sync_points(&mut points);
        assert_eq!(points.len(), 2);
        assert_eq!(points[0].koid(), sp_errored.koid());
        assert_eq!(points[1].koid(), sp_active.koid());

        // Only signaled-ok (newer timestamp) + signaled-error: keeps only the errored point.
        let mut points = vec![sp_ok_signaled, sp_errored.clone()];
        retain_pending_sync_points(&mut points);
        assert_eq!(points.len(), 1);
        assert_eq!(points[0].koid(), sp_errored.koid());
        assert_eq!(points[0].error(), -(EIO as i32));
    }

    #[::fuchsia::test]
    fn test_retain_pending_sync_points_keeps_most_recently_signaled_when_all_succeeded() {
        let sp1 = SyncPoint::new(Timeline::Hwc, zx::Counter::create());
        let sp2 = SyncPoint::new(Timeline::Hwc, zx::Counter::create());
        let sp3 = SyncPoint::new(Timeline::Hwc, zx::Counter::create());

        signal_counter(&sp1.counter, 100);
        signal_counter(&sp2.counter, 500);
        signal_counter(&sp3.counter, 300);

        let mut points = vec![sp1, sp2.clone(), sp3];
        retain_pending_sync_points(&mut points);
        assert_eq!(points.len(), 1);
        assert_eq!(points[0].koid(), sp2.koid());
        assert_eq!(points[0].counter.read().unwrap(), 500);
    }

    #[::fuchsia::test]
    async fn test_sync_file_merge_preserves_errored_point() {
        spawn_kernel_and_run(async |current_task| {
            let err = Arc::new(AtomicI32::new(-(ECANCELED as i32)));
            let sp_err = SyncPoint::new(Timeline::Hwc, zx::Counter::create()).with_error(err);
            signal_counter(&sp_err.counter, 100);

            let sp_ok = SyncPoint::new(Timeline::Hwc, zx::Counter::create());
            signal_counter(&sp_ok.counter, 999);

            let file1 = SyncFile::new_file(
                &current_task,
                [0; 32],
                SyncFence { sync_points: vec![sp_err.clone()] },
            )
            .unwrap();
            let file2 =
                SyncFile::new_file(&current_task, [0; 32], SyncFence { sync_points: vec![sp_ok] })
                    .unwrap();

            let merged = ioctl_merge(&current_task, &file1, file2);
            let merged_sf = merged.downcast_file::<SyncFile>().unwrap();
            assert_eq!(merged_sf.fence.sync_points.len(), 1);
            assert_eq!(merged_sf.fence.sync_points[0].koid(), sp_err.koid());

            let (info, fences) = ioctl_file_info(&current_task, &merged, 1);
            assert_eq!(info.status, -(ECANCELED as i32));
            assert_eq!(fences[0].status, -(ECANCELED as i32));
            assert_eq!(fences[0].timestamp_ns, 100);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_sync_file_merge_dedup_preserves_error_regardless_of_order() {
        spawn_kernel_and_run(async |current_task| {
            let expected_err = -(EIO as i32);

            // Case 1: Active counter merged before signaling; error is stored and counter is
            // signaled afterwards, proving the shared Arc<AtomicI32> handle was preserved across
            // both merge orders (plain as fd1 + errored as fd2, and errored as fd1 + plain as fd2).
            let counter = zx::Counter::create();
            let err = Arc::new(AtomicI32::new(0));
            let sp_plain = SyncPoint::new(
                Timeline::Hwc,
                counter.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
            );
            let sp_err = SyncPoint::new(
                Timeline::Hwc,
                counter.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
            )
            .with_error(Arc::clone(&err));

            let plain_then_err = ioctl_merge(
                &current_task,
                &SyncFile::new_file(
                    &current_task,
                    [0; 32],
                    SyncFence { sync_points: vec![sp_plain.clone()] },
                )
                .unwrap(),
                SyncFile::new_file(
                    &current_task,
                    [0; 32],
                    SyncFence { sync_points: vec![sp_err.clone()] },
                )
                .unwrap(),
            );
            let err_then_plain = ioctl_merge(
                &current_task,
                &SyncFile::new_file(
                    &current_task,
                    [0; 32],
                    SyncFence { sync_points: vec![sp_err.clone()] },
                )
                .unwrap(),
                SyncFile::new_file(
                    &current_task,
                    [0; 32],
                    SyncFence { sync_points: vec![sp_plain.clone()] },
                )
                .unwrap(),
            );

            // Also cover merging a RemoteCounter (which wraps itself with error: None in
            // RemoteCounter::ioctl) as fd1 with an error-bearing SyncFile as fd2, and vice versa.
            let remote_counter = crate::fs::fuchsia::new_remote_file(
                &current_task,
                counter.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap().into(),
                OpenFlags::RDWR,
            )
            .unwrap();
            let remote_then_err = ioctl_merge(
                &current_task,
                &remote_counter,
                SyncFile::new_file(
                    &current_task,
                    [0; 32],
                    SyncFence { sync_points: vec![sp_err.clone()] },
                )
                .unwrap(),
            );
            // Strip `ZX_RIGHT_DUPLICATE` on the duplicate `RemoteCounter` handle to verify that
            // merging a `RemoteCounter` whose koid is already in `self` skips `duplicate_handle()`.
            let rights_without_duplicate =
                counter.basic_info().unwrap().rights & !zx::Rights::DUPLICATE;
            let err_then_remote = ioctl_merge(
                &current_task,
                &SyncFile::new_file(
                    &current_task,
                    [0; 32],
                    SyncFence { sync_points: vec![sp_err.clone()] },
                )
                .unwrap(),
                crate::fs::fuchsia::new_remote_file(
                    &current_task,
                    counter.duplicate_handle(rights_without_duplicate).unwrap().into(),
                    OpenFlags::RDWR,
                )
                .unwrap(),
            );

            err.store(expected_err, Ordering::Release);
            signal_counter(&counter, 2_500);

            for merged in [&plain_then_err, &err_then_plain, &remote_then_err, &err_then_remote] {
                let merged_sf = merged.downcast_file::<SyncFile>().unwrap();
                assert_eq!(merged_sf.fence.sync_points.len(), 1);
                assert_eq!(merged_sf.fence.sync_points[0].koid(), sp_err.koid());

                let (info_zero, _) = ioctl_file_info(&current_task, merged, 0);
                assert_eq!(info_zero.num_fences, 1);
                assert_eq!(info_zero.status, expected_err);

                let (info, fences) = ioctl_file_info(&current_task, merged, 1);
                assert_eq!(info.status, expected_err);
                assert_eq!(fences[0].status, expected_err);
                assert_eq!(fences[0].timestamp_ns, 2_500);
            }

            // Case 2: Already-signaled counter with error merged with a plain SyncPoint for the
            // same koid as fd1 (plus an unrelated newer signaled-ok point), ensuring
            // retain_pending_sync_points sees the preserved error and keeps the errored point.
            let sp_newer_ok = SyncPoint::new(Timeline::Hwc, zx::Counter::create());
            signal_counter(&sp_newer_ok.counter, 9_999);
            let merged_already_signaled = ioctl_merge(
                &current_task,
                &SyncFile::new_file(
                    &current_task,
                    [0; 32],
                    SyncFence { sync_points: vec![sp_plain, sp_newer_ok] },
                )
                .unwrap(),
                SyncFile::new_file(&current_task, [0; 32], SyncFence { sync_points: vec![sp_err] })
                    .unwrap(),
            );
            let merged_sf = merged_already_signaled.downcast_file::<SyncFile>().unwrap();
            assert_eq!(merged_sf.fence.sync_points.len(), 1);
            let (info, fences) = ioctl_file_info(&current_task, &merged_already_signaled, 1);
            assert_eq!(info.status, expected_err);
            assert_eq!(fences[0].status, expected_err);
            assert_eq!(fences[0].timestamp_ns, 2_500);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_sync_file_info_overflowing_fence_info_addr_returns_efault() {
        spawn_kernel_and_run(async |current_task| {
            let sp = SyncPoint::new(Timeline::Hwc, zx::Counter::create());
            let file =
                SyncFile::new_file(&current_task, [0; 32], SyncFence { sync_points: vec![sp] })
                    .unwrap();

            let user_addr = map_memory(&current_task, UserAddress::default(), *PAGE_SIZE);
            let info = sync_file_info {
                num_fences: 1,
                sync_fence_info: u64::MAX,
                ..sync_file_info::default()
            };
            current_task.write_object(UserRef::new(user_addr), &info).unwrap();

            let sync_file = file.downcast_file::<SyncFile>().unwrap();
            let err = sync_file
                .ioctl(&file, &current_task, SYNC_IOC_FILE_INFO, user_addr.into())
                .expect_err("overflowing fence_info address should return EFAULT");
            assert_eq!(err, errno!(EFAULT));
        })
        .await;
    }

    #[cfg(debug_assertions)]
    #[::fuchsia::test]
    #[should_panic(expected = "SyncPoint error must be 0 or a negative Linux errno")]
    fn test_sync_point_positive_error_panics_in_debug() {
        let err = Arc::new(AtomicI32::new(EIO as i32));
        let sp = SyncPoint::new(Timeline::Hwc, zx::Counter::create()).with_error(err);
        let _ = sp.error();
    }

    #[::fuchsia::test]
    fn test_collect_pending_sync_points_drops_signaled_and_keeps_errored() {
        let sp_ok_signaled = SyncPoint::new(Timeline::Hwc, zx::Counter::create());
        signal_counter(&sp_ok_signaled.counter, 5_000);

        let err = Arc::new(AtomicI32::new(-(EIO as i32)));
        let sp_errored = SyncPoint::new(Timeline::Hwc, zx::Counter::create()).with_error(err);
        signal_counter(&sp_errored.counter, 1_000);

        let sp_active = SyncPoint::new(Timeline::Magma, zx::Counter::create());

        // Mix of active, signaled-ok, and signaled-error: drops signaled-ok, keeps active
        // and errored.
        let pending = collect_pending_sync_points(&[
            sp_ok_signaled.clone(),
            sp_errored.clone(),
            sp_active.clone(),
        ]);
        assert_eq!(pending.len(), 2);
        assert_eq!(pending[0].koid(), sp_errored.koid());
        assert_eq!(pending[1].koid(), sp_active.koid());

        // Only signaled-ok (newer timestamp) + signaled-error: keeps only the errored point.
        let pending = collect_pending_sync_points(&[sp_ok_signaled, sp_errored.clone()]);
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].koid(), sp_errored.koid());
        assert_eq!(pending[0].error(), -(EIO as i32));
    }

    #[::fuchsia::test]
    fn test_collect_pending_sync_points_keeps_most_recently_signaled_when_all_succeeded() {
        let sp1 = SyncPoint::new(Timeline::Hwc, zx::Counter::create());
        let sp2 = SyncPoint::new(Timeline::Hwc, zx::Counter::create());
        let sp3 = SyncPoint::new(Timeline::Hwc, zx::Counter::create());

        signal_counter(&sp1.counter, 100);
        signal_counter(&sp2.counter, 500);
        signal_counter(&sp3.counter, 300);

        let pending = collect_pending_sync_points(&[sp1, sp2.clone(), sp3]);
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].koid(), sp2.koid());
        assert_eq!(pending[0].counter.read().unwrap(), 500);
    }

    #[::fuchsia::test]
    async fn test_sync_file_get_handles_filters_signaled_and_keeps_errored() {
        spawn_kernel_and_run(async |current_task| {
            let sp_ok_signaled = SyncPoint::new(Timeline::Hwc, zx::Counter::create());
            signal_counter(&sp_ok_signaled.counter, 5_000);

            let err = Arc::new(AtomicI32::new(-(EIO as i32)));
            let sp_errored = SyncPoint::new(Timeline::Hwc, zx::Counter::create()).with_error(err);
            signal_counter(&sp_errored.counter, 1_000);

            let sp_active = SyncPoint::new(Timeline::Magma, zx::Counter::create());

            // Fast path (`len() <= 1`): empty and single-point fences return handles directly.
            let empty_file =
                SyncFile::new_file(&current_task, [0; 32], SyncFence { sync_points: vec![] })
                    .unwrap();
            assert!(empty_file.get_handles(&current_task).unwrap().is_empty());

            for single_sp in [&sp_active, &sp_ok_signaled] {
                let single_file = SyncFile::new_file(
                    &current_task,
                    [0; 32],
                    SyncFence { sync_points: vec![single_sp.clone()] },
                )
                .unwrap();
                let handles = single_file.get_handles(&current_task).unwrap();
                let koids: Vec<zx::Koid> = handles.iter().map(|h| h.koid().unwrap()).collect();
                assert_eq!(koids, vec![single_sp.koid()]);
            }

            // Mix of signaled-ok, signaled-error, and active: drops signaled-ok, keeps errored
            // and active handles.
            let file = SyncFile::new_file(
                &current_task,
                [0; 32],
                SyncFence {
                    sync_points: vec![
                        sp_ok_signaled.clone(),
                        sp_errored.clone(),
                        sp_active.clone(),
                    ],
                },
            )
            .unwrap();
            let handles = file.get_handles(&current_task).unwrap();
            let koids: Vec<zx::Koid> = handles.iter().map(|h| h.koid().unwrap()).collect();
            assert_eq!(koids, vec![sp_errored.koid(), sp_active.koid()]);

            // Only signaled-ok (newer) + signaled-error (older): keeps only the errored handle.
            let file = SyncFile::new_file(
                &current_task,
                [0; 32],
                SyncFence { sync_points: vec![sp_ok_signaled.clone(), sp_errored.clone()] },
            )
            .unwrap();
            let handles = file.get_handles(&current_task).unwrap();
            let koids: Vec<zx::Koid> = handles.iter().map(|h| h.koid().unwrap()).collect();
            assert_eq!(koids, vec![sp_errored.koid()]);

            // All signaled-ok: keeps only the most-recently-signaled handle.
            let sp_older_ok = SyncPoint::new(Timeline::Hwc, zx::Counter::create());
            signal_counter(&sp_older_ok.counter, 1_000);
            let file = SyncFile::new_file(
                &current_task,
                [0; 32],
                SyncFence { sync_points: vec![sp_older_ok, sp_ok_signaled.clone()] },
            )
            .unwrap();
            let handles = file.get_handles(&current_task).unwrap();
            let koids: Vec<zx::Koid> = handles.iter().map(|h| h.koid().unwrap()).collect();
            assert_eq!(koids, vec![sp_ok_signaled.koid()]);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_sync_file_merge_and_get_handles_retain_timestamp_without_signal() {
        spawn_kernel_and_run(async |current_task| {
            // Producer wrote a positive timestamp but has not yet asserted COUNTER_SIGNALED.
            let sp_ts_only = SyncPoint::new(Timeline::Hwc, zx::Counter::create());
            sp_ts_only.counter.write(12_345).expect("counter write");

            let sp_signaled = SyncPoint::new(Timeline::Hwc, zx::Counter::create());
            signal_counter(&sp_signaled.counter, 99_999);

            let sp_active = SyncPoint::new(Timeline::Magma, zx::Counter::create());

            // collect_pending_sync_points must retain sp_ts_only and drop fully-signaled sp_signaled.
            let pending = collect_pending_sync_points(&[sp_ts_only.clone(), sp_signaled.clone()]);
            assert_eq!(pending.len(), 1);
            assert_eq!(pending[0].koid(), sp_ts_only.koid());

            // SYNC_IOC_MERGE filtering must retain sp_ts_only while dropping fully-signaled points.
            let merge_file1 = SyncFile::new_file(
                &current_task,
                [0; 32],
                SyncFence { sync_points: vec![sp_ts_only.clone(), sp_active.clone()] },
            )
            .unwrap();
            let merge_file2 = SyncFile::new_file(
                &current_task,
                [0; 32],
                SyncFence { sync_points: vec![sp_signaled.clone()] },
            )
            .unwrap();
            let merged = ioctl_merge(&current_task, &merge_file1, merge_file2);
            let merged_sf = merged.downcast_file::<SyncFile>().unwrap();
            let merged_koids: Vec<zx::Koid> =
                merged_sf.fence.sync_points.iter().map(SyncPoint::koid).collect();
            assert_eq!(merged_koids, vec![sp_ts_only.koid(), sp_active.koid()]);

            // SyncFile::get_handles() must retain sp_ts_only (both with and without other active
            // points) until COUNTER_SIGNALED is asserted.
            let file_with_active = SyncFile::new_file(
                &current_task,
                [0; 32],
                SyncFence {
                    sync_points: vec![sp_ts_only.clone(), sp_signaled.clone(), sp_active.clone()],
                },
            )
            .unwrap();
            let handles = file_with_active.get_handles(&current_task).unwrap();
            let koids: Vec<zx::Koid> = handles.iter().map(|h| h.koid().unwrap()).collect();
            assert_eq!(koids, vec![sp_ts_only.koid(), sp_active.koid()]);

            let file_ts_and_signaled = SyncFile::new_file(
                &current_task,
                [0; 32],
                SyncFence { sync_points: vec![sp_ts_only.clone(), sp_signaled.clone()] },
            )
            .unwrap();
            let handles = file_ts_and_signaled.get_handles(&current_task).unwrap();
            let koids: Vec<zx::Koid> = handles.iter().map(|h| h.koid().unwrap()).collect();
            assert_eq!(koids, vec![sp_ts_only.koid()]);

            // Once COUNTER_SIGNALED is asserted on sp_ts_only, both points are signaled without
            // error, so get_handles() drops sp_ts_only and keeps the newer sp_signaled.
            sp_ts_only
                .counter
                .signal(zx::Signals::empty(), SyncFile::SIGNALS)
                .expect("counter signal");
            let handles = file_ts_and_signaled.get_handles(&current_task).unwrap();
            let koids: Vec<zx::Koid> = handles.iter().map(|h| h.koid().unwrap()).collect();
            assert_eq!(koids, vec![sp_signaled.koid()]);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_sync_file_get_handles_caps_at_binder_max_handle_count() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let max_handles = fbinder::MAX_HANDLE_COUNT as usize;

            // Exactly `fbinder::MAX_HANDLE_COUNT` active points: returned directly without
            // aggregation.
            let exact_points: Vec<SyncPoint> = (0..max_handles)
                .map(|_| SyncPoint::new(Timeline::Hwc, zx::Counter::create()))
                .collect();
            let exact_koids: Vec<zx::Koid> = exact_points.iter().map(SyncPoint::koid).collect();
            let exact_file =
                SyncFile::new_file(&current_task, [0; 32], SyncFence { sync_points: exact_points })
                    .unwrap();
            let exact_handles = exact_file.get_handles(&current_task).unwrap();
            let returned_koids: Vec<zx::Koid> =
                exact_handles.iter().map(|h| h.koid().unwrap()).collect();
            assert_eq!(returned_koids, exact_koids);

            // Above `fbinder::MAX_HANDLE_COUNT` total points, but filtering signaled-ok points
            // brings the pending count to `<= MAX_HANDLE_COUNT`: returned directly without
            // aggregation or consuming a slot.
            let mut mixed_points: Vec<SyncPoint> = (0..max_handles)
                .map(|_| SyncPoint::new(Timeline::Hwc, zx::Counter::create()))
                .collect();
            let expected_mixed_koids: Vec<zx::Koid> =
                mixed_points.iter().map(SyncPoint::koid).collect();
            for i in 0..3 {
                let sp = SyncPoint::new(Timeline::Hwc, zx::Counter::create());
                signal_counter(&sp.counter, (i as i64) + 10);
                mixed_points.push(sp);
            }
            let mixed_file =
                SyncFile::new_file(&current_task, [0; 32], SyncFence { sync_points: mixed_points })
                    .unwrap();
            let mixed_handles = mixed_file.get_handles(&current_task).unwrap();
            let mixed_koids: Vec<zx::Koid> =
                mixed_handles.iter().map(|h| h.koid().unwrap()).collect();
            assert_eq!(mixed_koids, expected_mixed_koids);
            assert_eq!(kernel.expando.get::<ActiveSyncAggregations>().state.lock().total, 0);

            // Above `fbinder::MAX_HANDLE_COUNT` pending points: lazily aggregated into a single
            // synthetic counter handle and cached on `SyncFile` so repeated `get_handles()` calls
            // reuse the same counter and consume only one aggregation slot.
            let over_points: Vec<SyncPoint> = (0..(max_handles + 1))
                .map(|_| SyncPoint::new(Timeline::Hwc, zx::Counter::create()))
                .collect();
            let over_file = SyncFile::new_file(
                &current_task,
                [0; 32],
                SyncFence { sync_points: over_points.clone() },
            )
            .unwrap();
            assert_eq!(
                over_file.downcast_file::<SyncFile>().unwrap().fence.sync_points.len(),
                max_handles + 1
            );

            let handles1 = over_file.get_handles(&current_task).unwrap();
            assert_eq!(handles1.len(), 1);
            let agg_counter = zx::Counter::from(handles1.into_iter().next().unwrap());
            let agg_koid = agg_counter.koid().unwrap();

            // Subsequent calls (e.g., transferring the same fence to additional Binder clients)
            // reuse the cached synthetic counter without allocating new counters or slots.
            let handles2 = over_file.get_handles(&current_task).unwrap();
            assert_eq!(handles2.len(), 1);
            assert_eq!(handles2[0].koid().unwrap(), agg_koid);

            let handles3 = over_file.get_handles(&current_task).unwrap();
            assert_eq!(handles3.len(), 1);
            assert_eq!(handles3[0].koid().unwrap(), agg_koid);

            {
                let tracker = kernel.expando.get::<ActiveSyncAggregations>();
                let state = tracker.state.lock();
                assert_eq!(state.total, 1);
                assert_eq!(state.per_tgid.get(&current_task.get_pid()), Some(&1));
            }

            // Must remain unsignaled until all underlying sync points signal.
            for (idx, sp) in over_points.iter().take(max_handles).enumerate() {
                signal_counter(&sp.counter, (idx as i64) + 100);
            }
            assert_eq!(
                agg_counter.wait_one(SyncFile::SIGNALS, zx::MonotonicInstant::ZERO).to_result(),
                Err(zx::Status::TIMED_OUT)
            );

            let final_ts = 77_777i64;
            signal_counter(&over_points[max_handles].counter, final_ts);
            fasync::OnSignals::new(&agg_counter, SyncFile::SIGNALS)
                .await
                .expect("aggregated binder handle signaled");
            assert_eq!(agg_counter.read().unwrap(), final_ts);
            assert_eq!(kernel.expando.get::<ActiveSyncAggregations>().state.lock().total, 0);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_sync_file_merge_preserves_per_fence_info_and_aggregates_lazily_on_get_handles() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let half = 20usize; // 20 + 20 = 40 > fbinder::MAX_HANDLE_COUNT
            let points1: Vec<SyncPoint> =
                (0..half).map(|_| SyncPoint::new(Timeline::Magma, zx::Counter::create())).collect();
            let points2: Vec<SyncPoint> =
                (0..half).map(|_| SyncPoint::new(Timeline::Hwc, zx::Counter::create())).collect();

            let file1 = SyncFile::new_file(
                &current_task,
                [0; 32],
                SyncFence { sync_points: points1.clone() },
            )
            .unwrap();
            let file2 = SyncFile::new_file(
                &current_task,
                [0; 32],
                SyncFence { sync_points: points2.clone() },
            )
            .unwrap();

            // `SYNC_IOC_MERGE` preserves all pending sync points with full `SYNC_IOC_FILE_INFO`
            // fidelity without eagerly spawning an aggregation task.
            let merged = ioctl_merge(&current_task, &file1, file2);
            let merged_sf = merged.downcast_file::<SyncFile>().unwrap();
            assert_eq!(merged_sf.fence.sync_points.len(), half * 2);
            assert_eq!(kernel.expando.get::<ActiveSyncAggregations>().state.lock().total, 0);

            let (info, _) = ioctl_file_info(&current_task, &merged, 0);
            assert_eq!(info.num_fences as usize, half * 2);
            assert_eq!(info.status, STATUS_ACTIVE);

            // Calling `get_handles()` lazily aggregates all 40 pending points into a single
            // synthetic counter handle for Binder transfer.
            let handles = merged.get_handles(&current_task).unwrap();
            assert_eq!(handles.len(), 1);
            let agg_counter = zx::Counter::from(handles.into_iter().next().unwrap());
            assert_eq!(kernel.expando.get::<ActiveSyncAggregations>().state.lock().total, 1);

            for (idx, sp) in points1.iter().enumerate() {
                signal_counter(&sp.counter, (idx as i64) + 100);
            }
            for (idx, sp) in points2.iter().take(half - 1).enumerate() {
                signal_counter(&sp.counter, (idx as i64) + 200);
            }
            assert_eq!(
                agg_counter.wait_one(SyncFile::SIGNALS, zx::MonotonicInstant::ZERO).to_result(),
                Err(zx::Status::TIMED_OUT)
            );

            let final_ts = 999_999i64;
            signal_counter(&points2[half - 1].counter, final_ts);
            fasync::OnSignals::new(&agg_counter, SyncFile::SIGNALS)
                .await
                .expect("aggregated counter signaled");
            assert_eq!(agg_counter.read().unwrap(), final_ts);
            assert_eq!(kernel.expando.get::<ActiveSyncAggregations>().state.lock().total, 0);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_aggregate_sync_points_propagates_error() {
        spawn_kernel_and_run(async |current_task| {
            let total = (fbinder::MAX_HANDLE_COUNT as usize) + 3;
            let err_idx = 3;
            let err_atomic = Arc::new(AtomicI32::new(0));

            let sync_points: Vec<SyncPoint> = (0..total)
                .map(|i| {
                    let sp = SyncPoint::new(Timeline::Hwc, zx::Counter::create());
                    if i == err_idx { sp.with_error(Arc::clone(&err_atomic)) } else { sp }
                })
                .collect();

            let agg_sp = aggregate_sync_points(&current_task, sync_points.clone()).unwrap();
            let agg_file = SyncFile::new_file(
                &current_task,
                [0; 32],
                SyncFence { sync_points: vec![agg_sp.clone()] },
            )
            .unwrap();

            // Signal every point, recording -ECANCELED on the errored point before signaling it.
            for (i, sp) in sync_points.iter().enumerate() {
                if i == err_idx {
                    err_atomic.store(-(ECANCELED as i32), Ordering::Release);
                }
                signal_counter(&sp.counter, (i as i64) + 1_000);
            }

            fasync::OnSignals::new(agg_sp.counter.as_ref(), SyncFile::SIGNALS)
                .await
                .expect("aggregated counter signaled");

            assert_eq!(agg_sp.error(), -(ECANCELED as i32));
            let (info, fences) = ioctl_file_info(&current_task, &agg_file, 1);
            assert_eq!(info.status, -(ECANCELED as i32));
            assert_eq!(fences[0].status, -(ECANCELED as i32));
            assert_eq!(fences[0].timestamp_ns, (total as u64 - 1) + 1_000);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_aggregate_sync_points_already_signaled_errored() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let total = (fbinder::MAX_HANDLE_COUNT as usize) + 3;
            let sync_points: Vec<SyncPoint> = (0..total)
                .map(|i| {
                    let err = Arc::new(AtomicI32::new(-(EIO as i32)));
                    let sp = SyncPoint::new(Timeline::Hwc, zx::Counter::create()).with_error(err);
                    signal_counter(&sp.counter, (i as i64) + 500);
                    sp
                })
                .collect();

            // Direct aggregate_sync_points() completes synchronously when all inputs are signaled.
            let agg_sp = aggregate_sync_points(&current_task, sync_points.clone()).unwrap();
            assert_eq!(agg_sp.error(), -(EIO as i32));
            assert_eq!(agg_sp.counter.read().unwrap(), (total as i64 - 1) + 500);

            // `SyncFile::get_handles()` also aggregates > MAX_HANDLE_COUNT already-signaled
            // errored points synchronously without taking an async slot.
            let file =
                SyncFile::new_file(&current_task, [0; 32], SyncFence { sync_points }).unwrap();
            let handles = file.get_handles(&current_task).unwrap();
            assert_eq!(handles.len(), 1);
            let agg_counter = zx::Counter::from(handles.into_iter().next().unwrap());
            assert!(
                agg_counter
                    .wait_one(SyncFile::SIGNALS, zx::MonotonicInstant::ZERO)
                    .to_result()
                    .is_ok()
            );
            assert_eq!(agg_counter.read().unwrap(), (total as i64 - 1) + 500);
            assert_eq!(kernel.expando.get::<ActiveSyncAggregations>().state.lock().total, 0);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_aggregate_sync_points_waits_for_counter_signaled_even_with_timestamp() {
        spawn_kernel_and_run(async |current_task| {
            let sp = SyncPoint::new(Timeline::Hwc, zx::Counter::create());
            // Write a positive timestamp without asserting COUNTER_SIGNALED yet.
            sp.counter.write(12_345).expect("counter write");

            let agg_sp = aggregate_sync_points(&current_task, vec![sp.clone()]).unwrap();
            assert_eq!(
                agg_sp.counter.wait_one(SyncFile::SIGNALS, zx::MonotonicInstant::ZERO).to_result(),
                Err(zx::Status::TIMED_OUT)
            );

            // Asserting COUNTER_SIGNALED allows the aggregation task to complete.
            sp.counter.signal(zx::Signals::empty(), SyncFile::SIGNALS).expect("counter signal");
            fasync::OnSignals::new(agg_sp.counter.as_ref(), SyncFile::SIGNALS)
                .await
                .expect("aggregated counter signaled");
            assert_eq!(agg_sp.counter.read().unwrap(), 12_345);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_aggregate_sync_points_wait_error_propagates_negative_error() {
        spawn_kernel_and_run(async |current_task| {
            let raw_counter = zx::Counter::create();
            let rights_without_wait = raw_counter.basic_info().unwrap().rights & !zx::Rights::WAIT;
            let no_wait_counter = raw_counter.duplicate_handle(rights_without_wait).unwrap();
            let sp_no_wait = SyncPoint::new(Timeline::Hwc, no_wait_counter);

            // Case 1: Only the unwaitable handle -> wait_one returns ACCESS_DENIED; completes
            // synchronously with -EIO rather than signaling healthy.
            let agg_sync = aggregate_sync_points(&current_task, vec![sp_no_wait.clone()]).unwrap();
            assert!(
                agg_sync
                    .counter
                    .wait_one(SyncFile::SIGNALS, zx::MonotonicInstant::ZERO)
                    .to_result()
                    .is_ok()
            );
            assert_eq!(agg_sync.error(), -(EIO as i32));
            let agg_sync_file = SyncFile::new_file(
                &current_task,
                [0; 32],
                SyncFence { sync_points: vec![agg_sync] },
            )
            .unwrap();
            let (info_zero, _) = ioctl_file_info(&current_task, &agg_sync_file, 0);
            assert_eq!(info_zero.status, -(EIO as i32));
            let (info, fences) = ioctl_file_info(&current_task, &agg_sync_file, 1);
            assert_eq!(info.status, -(EIO as i32));
            assert_eq!(fences[0].status, -(EIO as i32));
            assert!(fences[0].timestamp_ns > 0);

            // Case 2: Unwaitable handle combined with a valid active handle -> waits for the valid
            // handle to signal, then finishes with -EIO instead of STATUS_SIGNALED.
            let sp_active = SyncPoint::new(Timeline::Magma, zx::Counter::create());
            let agg_async =
                aggregate_sync_points(&current_task, vec![sp_no_wait.clone(), sp_active.clone()])
                    .unwrap();
            assert_eq!(
                agg_async
                    .counter
                    .wait_one(SyncFile::SIGNALS, zx::MonotonicInstant::ZERO)
                    .to_result(),
                Err(zx::Status::TIMED_OUT)
            );
            signal_counter(&sp_active.counter, 42_000);
            fasync::OnSignals::new(agg_async.counter.as_ref(), SyncFile::SIGNALS)
                .await
                .expect("aggregated counter signaled");
            assert_eq!(agg_async.error(), -(EIO as i32));
            assert_eq!(agg_async.counter.read().unwrap(), 42_000);

            // Case 3: Earlier negative error from a signaled point is preserved over -EIO.
            let earlier_err = Arc::new(AtomicI32::new(-(ECANCELED as i32)));
            let sp_earlier_err =
                SyncPoint::new(Timeline::Hwc, zx::Counter::create()).with_error(earlier_err);
            signal_counter(&sp_earlier_err.counter, 10_000);
            let agg_preserved =
                aggregate_sync_points(&current_task, vec![sp_earlier_err, sp_no_wait]).unwrap();
            assert_eq!(agg_preserved.error(), -(ECANCELED as i32));
            assert_eq!(agg_preserved.counter.read().unwrap(), 10_000);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_aggregate_sync_points_concurrency_cap_and_per_process_isolation() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let mut in_flight: Vec<(SyncPoint, SyncPoint)> =
                Vec::with_capacity(MAX_CONCURRENT_AGGREGATIONS);

            // Saturate `current_task`'s per-process cap with unsignaled counters.
            for _ in 0..MAX_CONCURRENT_AGGREGATIONS_PER_PROCESS {
                let input = SyncPoint::new(Timeline::Hwc, zx::Counter::create());
                let agg = aggregate_sync_points(&current_task, vec![input.clone()]).unwrap();
                in_flight.push((input, agg));
            }

            // While `current_task` is at its per-process cap, direct async aggregation and Binder
            // `get_handles()` over `MAX_HANDLE_COUNT` fail with `ENOMEM`.
            let extra_input = SyncPoint::new(Timeline::Hwc, zx::Counter::create());
            assert_eq!(
                aggregate_sync_points(&current_task, vec![extra_input]).err(),
                Some(errno!(ENOMEM))
            );

            let retry_binder_points: Vec<SyncPoint> = (0..=(fbinder::MAX_HANDLE_COUNT as usize))
                .map(|_| SyncPoint::new(Timeline::Hwc, zx::Counter::create()))
                .collect();
            let retry_binder_file = SyncFile::new_file(
                &current_task,
                [0; 32],
                SyncFence { sync_points: retry_binder_points.clone() },
            )
            .unwrap();
            assert_eq!(retry_binder_file.get_handles(&current_task).err(), Some(errno!(ENOMEM)));

            // `SyncFile::new_file()` and `SYNC_IOC_MERGE` never consume aggregation slots, so
            // creating and merging large fences still succeed while slots are saturated.
            let large_file1 = SyncFile::new_file(
                &current_task,
                [0; 32],
                SyncFence {
                    sync_points: (0..20)
                        .map(|_| SyncPoint::new(Timeline::Magma, zx::Counter::create()))
                        .collect(),
                },
            )
            .unwrap();
            let large_file2 = SyncFile::new_file(
                &current_task,
                [0; 32],
                SyncFence {
                    sync_points: (0..20)
                        .map(|_| SyncPoint::new(Timeline::Hwc, zx::Counter::create()))
                        .collect(),
                },
            )
            .unwrap();
            let merged_large = ioctl_merge(&current_task, &large_file1, large_file2);
            assert_eq!(
                merged_large.downcast_file::<SyncFile>().unwrap().fence.sync_points.len(),
                40
            );

            // Per-process isolation: a separate thread group (e.g. a system compositor) is
            // unaffected by `current_task` saturating its per-process cap.
            let other_task = create_task(kernel, "other-process");
            assert_ne!(other_task.get_pid(), current_task.get_pid());

            let other_binder_points: Vec<SyncPoint> = (0..=(fbinder::MAX_HANDLE_COUNT as usize))
                .map(|_| SyncPoint::new(Timeline::Hwc, zx::Counter::create()))
                .collect();
            let other_binder_file = SyncFile::new_file(
                &other_task,
                [0; 32],
                SyncFence { sync_points: other_binder_points.clone() },
            )
            .unwrap();
            let other_handles = other_binder_file
                .get_handles(&other_task)
                .expect("other process must not be starved by current_task");
            assert_eq!(other_handles.len(), 1);
            let other_agg_counter = zx::Counter::from(other_handles.into_iter().next().unwrap());

            // Signal `other_binder_points` so `other_task`'s slot is freed cleanly.
            for (i, sp) in other_binder_points.iter().enumerate() {
                signal_counter(&sp.counter, (i as i64) + 500);
            }
            fasync::OnSignals::new(&other_agg_counter, SyncFile::SIGNALS)
                .await
                .expect("other process aggregated handle signaled");

            // Fill remaining global slots across distinct processes up to
            // `MAX_CONCURRENT_AGGREGATIONS`.
            let processes_for_global =
                MAX_CONCURRENT_AGGREGATIONS / MAX_CONCURRENT_AGGREGATIONS_PER_PROCESS;
            let mut extra_tasks = vec![other_task];
            for idx in 2..processes_for_global {
                extra_tasks.push(create_task(kernel, &format!("extra-process-{idx}")));
            }
            for task in &extra_tasks {
                for _ in 0..MAX_CONCURRENT_AGGREGATIONS_PER_PROCESS {
                    let input = SyncPoint::new(Timeline::Hwc, zx::Counter::create());
                    let agg = aggregate_sync_points(task, vec![input.clone()]).unwrap();
                    in_flight.push((input, agg));
                }
            }
            assert_eq!(in_flight.len(), MAX_CONCURRENT_AGGREGATIONS);

            // At the global ceiling, a fresh process gets `ENOMEM` for async aggregation, while
            // synchronous aggregation (all inputs signaled) still succeeds.
            let overflow_task = create_task(kernel, "overflow-process");
            let blocked_input = SyncPoint::new(Timeline::Hwc, zx::Counter::create());
            assert_eq!(
                aggregate_sync_points(&overflow_task, vec![blocked_input]).err(),
                Some(errno!(ENOMEM))
            );
            let signaled_sp = SyncPoint::new(Timeline::Hwc, zx::Counter::create());
            signal_counter(&signaled_sp.counter, 7_777);
            let sync_agg = aggregate_sync_points(&overflow_task, vec![signaled_sp]).unwrap();
            assert_eq!(sync_agg.counter.read().unwrap(), 7_777);

            // Release one slot from `current_task` and verify `retry_binder_file.get_handles()`
            // succeeds on retry (confirming the earlier `ENOMEM` did not poison its cache).
            let (first_input, first_agg) = in_flight.remove(0);
            signal_counter(&first_input.counter, 1_000);
            fasync::OnSignals::new(first_agg.counter.as_ref(), SyncFile::SIGNALS)
                .await
                .expect("first aggregated counter signaled");

            let retried_handles = retry_binder_file
                .get_handles(&current_task)
                .expect("get_handles should succeed once a slot is released");
            assert_eq!(retried_handles.len(), 1);
            let retried_agg_counter =
                zx::Counter::from(retried_handles.into_iter().next().unwrap());

            // Now `current_task` is saturated again, yet calling `get_handles()` again on
            // `retry_binder_file` still succeeds from its cache!
            let cached_handles = retry_binder_file
                .get_handles(&current_task)
                .expect("cached binder aggregate must not need another slot");
            assert_eq!(cached_handles.len(), 1);
            assert_eq!(cached_handles[0].koid().unwrap(), retried_agg_counter.koid().unwrap());

            // Signal `retry_binder_points` and all remaining in-flight tasks, then verify every
            // global and per-tgid slot is released.
            for (idx, sp) in retry_binder_points.iter().enumerate() {
                signal_counter(&sp.counter, (idx as i64) + 1_500);
            }
            fasync::OnSignals::new(&retried_agg_counter, SyncFile::SIGNALS)
                .await
                .expect("retried binder aggregate signaled");

            for (idx, (input, _)) in in_flight.iter().enumerate() {
                signal_counter(&input.counter, (idx as i64) + 2_000);
            }
            for (_, agg) in &in_flight {
                fasync::OnSignals::new(agg.counter.as_ref(), SyncFile::SIGNALS)
                    .await
                    .expect("aggregated counter signaled");
            }
            {
                let tracker = kernel.expando.get::<ActiveSyncAggregations>();
                let state = tracker.state.lock();
                assert_eq!(state.total, 0);
                assert!(state.per_tgid.is_empty());
            }
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_sync_file_remote_counter_ioctl_file_info_and_merge() {
        spawn_kernel_and_run(async |current_task| {
            let counter1 = zx::Counter::create();
            let remote_file1 = crate::fs::fuchsia::new_remote_file(
                &current_task,
                counter1.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap().into(),
                OpenFlags::RDWR,
            )
            .unwrap();
            let remote_counter1 = remote_file1.downcast_file::<RemoteCounter>().unwrap();

            // `SYNC_IOC_FILE_INFO` on an unsignaled RemoteCounter reports STATUS_ACTIVE and
            // does not fetch `koid()`.
            let (info_zero, _) = ioctl_file_info(&current_task, &remote_file1, 0);
            assert_eq!(info_zero.num_fences, 1);
            assert_eq!(info_zero.status, STATUS_ACTIVE);
            let name_bytes: Vec<u8> = info_zero.name.iter().map(|&c| c as u8).collect();
            assert!(name_bytes.starts_with(b"remote counter\0"));
            assert!(!remote_counter1.has_cached_koid());

            // After signaling, `SYNC_IOC_FILE_INFO` reports STATUS_SIGNALED with timestamp and
            // driver name while still avoiding `koid()`.
            signal_counter(&counter1, 42_000);
            let (info, fences) = ioctl_file_info(&current_task, &remote_file1, 1);
            assert_eq!(info.status, STATUS_SIGNALED);
            assert_eq!(fences.len(), 1);
            assert_eq!(fences[0].status, STATUS_SIGNALED);
            assert_eq!(fences[0].timestamp_ns, 42_000);
            let driver_bytes: Vec<u8> = fences[0].driver_name.iter().map(|&c| c as u8).collect();
            assert!(driver_bytes.starts_with(b"Hwc\0"));
            assert!(!remote_counter1.has_cached_koid());

            // `SYNC_IOC_MERGE` on an unsignaled RemoteCounter merges with another SyncFile and
            // caches `koid()`.
            let active_counter = zx::Counter::create();
            let active_koid = active_counter.koid().unwrap();
            let active_remote = crate::fs::fuchsia::new_remote_file(
                &current_task,
                active_counter.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap().into(),
                OpenFlags::RDWR,
            )
            .unwrap();
            let sp2 = SyncPoint::new(Timeline::Magma, zx::Counter::create());
            let file2 = SyncFile::new_file(
                &current_task,
                [0; 32],
                SyncFence { sync_points: vec![sp2.clone()] },
            )
            .unwrap();

            let merged = ioctl_merge(&current_task, &active_remote, file2);
            assert!(active_remote.downcast_file::<RemoteCounter>().unwrap().has_cached_koid());
            let merged_sf = merged.downcast_file::<SyncFile>().unwrap();
            assert_eq!(merged_sf.fence.sync_points.len(), 2);
            assert_eq!(merged_sf.fence.sync_points[0].koid(), active_koid);
            assert_eq!(merged_sf.fence.sync_points[1].koid(), sp2.koid());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_sync_file_and_remote_counter_invalid_ioctl_returns_enotty() {
        const IOC_RW: u32 = _IOC_READ | _IOC_WRITE;
        const MERGE_SIZE: usize = std::mem::size_of::<sync_merge_data>();
        const INFO_SIZE: usize = std::mem::size_of::<sync_file_info>();

        // Verify UAPI constants match the standard Linux _IOWR encoding from <linux/sync_file.h>.
        assert_eq!(make_ioc(IOC_RW, SYNC_IOC_MAGIC, 3, MERGE_SIZE), SYNC_IOC_MERGE);
        assert_eq!(make_ioc(IOC_RW, SYNC_IOC_MAGIC, 4, INFO_SIZE), SYNC_IOC_FILE_INFO);
        assert!(SyncFile::supports_ioctl(SYNC_IOC_MERGE));
        assert!(SyncFile::supports_ioctl(SYNC_IOC_FILE_INFO));

        spawn_kernel_and_run(async |current_task| {
            let sync_file = SyncFile::new_file(
                &current_task,
                [0; 32],
                SyncFence {
                    sync_points: vec![SyncPoint::new(Timeline::Hwc, zx::Counter::create())],
                },
            )
            .unwrap();

            let remote_counter_handle = zx::Counter::create();
            let remote_file = crate::fs::fuchsia::new_remote_file(
                &current_task,
                remote_counter_handle.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap().into(),
                OpenFlags::RDWR,
            )
            .unwrap();

            // Strip ZX_RIGHT_DUPLICATE to ensure RemoteCounter::ioctl rejects invalid requests
            // before calling `duplicate_handle()`.
            let no_dup_rights =
                remote_counter_handle.basic_info().unwrap().rights & !zx::Rights::DUPLICATE;
            let remote_no_dup_file = crate::fs::fuchsia::new_remote_file(
                &current_task,
                remote_counter_handle.duplicate_handle(no_dup_rights).unwrap().into(),
                OpenFlags::RDWR,
            )
            .unwrap();

            // Prepare valid userspace buffers for both sync_merge_data and sync_file_info so an
            // accidental dispatch cannot hide behind EFAULT/EINVAL.
            let peer_sync_file = SyncFile::new_file(
                &current_task,
                [0; 32],
                SyncFence {
                    sync_points: vec![SyncPoint::new(Timeline::Hwc, zx::Counter::create())],
                },
            )
            .unwrap();
            let peer_fd = current_task.add_file(peer_sync_file, FdFlags::empty()).unwrap();

            let page_addr = map_memory(&current_task, UserAddress::default(), *PAGE_SIZE);
            let merge_addr = page_addr;
            let info_addr = (page_addr + 256u64).unwrap();
            current_task
                .write_object(
                    UserRef::new(merge_addr),
                    &sync_merge_data {
                        name: [0; 32],
                        fd2: peer_fd.raw(),
                        fence: 0,
                        flags: 0,
                        pad: 0,
                    },
                )
                .unwrap();
            current_task.write_object(UserRef::new(info_addr), &sync_file_info::default()).unwrap();

            let invalid_requests: &[(&str, u32, UserAddress)] = &[
                // Wrong _IOC_DIR for SYNC_IOC_MERGE (valid magic, nr=3, size=sizeof(sync_merge_data)).
                ("merge _IOC_NONE", make_ioc(_IOC_NONE, SYNC_IOC_MAGIC, 3, MERGE_SIZE), merge_addr),
                ("merge _IOC_READ", make_ioc(_IOC_READ, SYNC_IOC_MAGIC, 3, MERGE_SIZE), merge_addr),
                (
                    "merge _IOC_WRITE",
                    make_ioc(_IOC_WRITE, SYNC_IOC_MAGIC, 3, MERGE_SIZE),
                    merge_addr,
                ),
                // Wrong _IOC_DIR for SYNC_IOC_FILE_INFO (valid magic, nr=4, size=sizeof(sync_file_info)).
                (
                    "file_info _IOC_NONE",
                    make_ioc(_IOC_NONE, SYNC_IOC_MAGIC, 4, INFO_SIZE),
                    info_addr,
                ),
                (
                    "file_info _IOC_READ",
                    make_ioc(_IOC_READ, SYNC_IOC_MAGIC, 4, INFO_SIZE),
                    info_addr,
                ),
                (
                    "file_info _IOC_WRITE",
                    make_ioc(_IOC_WRITE, SYNC_IOC_MAGIC, 4, INFO_SIZE),
                    info_addr,
                ),
                // Wrong _IOC_SIZE for SYNC_IOC_MERGE.
                ("merge size=0", make_ioc(IOC_RW, SYNC_IOC_MAGIC, 3, 0), merge_addr),
                ("merge size-1", make_ioc(IOC_RW, SYNC_IOC_MAGIC, 3, MERGE_SIZE - 1), merge_addr),
                ("merge size+1", make_ioc(IOC_RW, SYNC_IOC_MAGIC, 3, MERGE_SIZE + 1), merge_addr),
                ("merge info_size", make_ioc(IOC_RW, SYNC_IOC_MAGIC, 3, INFO_SIZE), merge_addr),
                // Wrong _IOC_SIZE for SYNC_IOC_FILE_INFO.
                ("file_info size=0", make_ioc(IOC_RW, SYNC_IOC_MAGIC, 4, 0), info_addr),
                ("file_info size-1", make_ioc(IOC_RW, SYNC_IOC_MAGIC, 4, INFO_SIZE - 1), info_addr),
                ("file_info size+1", make_ioc(IOC_RW, SYNC_IOC_MAGIC, 4, INFO_SIZE + 1), info_addr),
                (
                    "file_info merge_size",
                    make_ioc(IOC_RW, SYNC_IOC_MAGIC, 4, MERGE_SIZE),
                    info_addr,
                ),
                // Unsupported command numbers under SYNC_IOC_MAGIC (skip nr=5, which is
                // `SYNC_IOC_SET_DEADLINE` in `<linux/sync_file.h>`, so future support for it
                // won't break this test).
                ("magic nr=0 none", make_ioc(_IOC_NONE, SYNC_IOC_MAGIC, 0, 0), info_addr),
                (
                    "magic nr=0 merge_size",
                    make_ioc(IOC_RW, SYNC_IOC_MAGIC, 0, MERGE_SIZE),
                    merge_addr,
                ),
                ("magic nr=6 _IOW(16)", make_ioc(_IOC_WRITE, SYNC_IOC_MAGIC, 6, 16), info_addr),
                ("magic nr=6 _IOWR(16)", make_ioc(IOC_RW, SYNC_IOC_MAGIC, 6, 16), info_addr),
                ("magic nr=0xff", make_ioc(IOC_RW, SYNC_IOC_MAGIC, 0xff, INFO_SIZE), info_addr),
                // Legacy truncated low-16-bit encodings.
                ("truncated merge", ((SYNC_IOC_MAGIC as u32) << 8) | 3, merge_addr),
                ("truncated file_info", ((SYNC_IOC_MAGIC as u32) << 8) | 4, info_addr),
                // Non-sync ioctls.
                ("TCGETS", TCGETS, info_addr),
                ("zero", 0, info_addr),
                ("u32::MAX", u32::MAX, info_addr),
            ];

            let targets: &[(&str, &FileHandle)] = &[
                ("SyncFile", &sync_file),
                ("RemoteCounter", &remote_file),
                ("RemoteCounter(no ZX_RIGHT_DUPLICATE)", &remote_no_dup_file),
            ];

            for &(case_name, request, _) in invalid_requests {
                assert!(
                    !SyncFile::supports_ioctl(request),
                    "SyncFile::supports_ioctl should reject {case_name} ({request:#x})"
                );
            }

            for (target_name, file) in targets {
                for &(case_name, request, arg_addr) in invalid_requests {
                    let ops_err = file
                        .ops()
                        .ioctl(file, &current_task, request, arg_addr.into())
                        .expect_err(&format!(
                            "{target_name} ops().ioctl should reject {case_name} ({request:#x})"
                        ));
                    assert_eq!(
                        ops_err,
                        errno!(ENOTTY),
                        "{target_name} ops().ioctl for {case_name} ({request:#x})"
                    );

                    let file_err =
                        file.ioctl(&current_task, request, arg_addr.into()).expect_err(&format!(
                            "{target_name} file.ioctl should reject {case_name} ({request:#x})"
                        ));
                    assert_eq!(
                        file_err,
                        errno!(ENOTTY),
                        "{target_name} file.ioctl for {case_name} ({request:#x})"
                    );
                }
            }

            assert!(!remote_file.downcast_file::<RemoteCounter>().unwrap().has_cached_koid());
            assert!(
                !remote_no_dup_file.downcast_file::<RemoteCounter>().unwrap().has_cached_koid()
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_sync_file_supports_epoll_without_pollin() {
        spawn_kernel_and_run(async |current_task| {
            let sync_file =
                SyncFile::new_file(current_task, [0u8; 32], SyncFence { sync_points: vec![] })
                    .expect("create sync file");
            assert!(sync_file.supports_epoll());
            let waiter = Waiter::new();
            sync_file
                .wait_async(current_task, &waiter, FdEvents::POLLOUT, EventHandler::None)
                .expect("wait_async should return Some")
                .cancel();
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_sync_file_wait_async_error_cancels_earlier_waits_and_returns_some() {
        spawn_kernel_and_run(async |current_task| {
            let valid_counter = zx::Counter::create();
            let valid_sp = SyncPoint::new(
                Timeline::Hwc,
                valid_counter.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
            );
            let no_wait_counter = zx::Counter::create()
                .duplicate_handle(zx::Rights::TRANSFER | zx::Rights::DUPLICATE)
                .expect("duplicate counter without ZX_RIGHT_WAIT");
            let bad_sp = SyncPoint::new(Timeline::Magma, no_wait_counter);
            let sync_file = SyncFile::new_file(
                current_task,
                [0u8; 32],
                SyncFence { sync_points: vec![valid_sp, bad_sp] },
            )
            .expect("create sync file");

            let waiter = Waiter::new();
            sync_file
                .wait_async(current_task, &waiter, FdEvents::POLLIN, EventHandler::None)
                .expect("wait_async should return Some")
                .cancel();

            // Signaling the first counter must not wake the waiter since its wait was canceled.
            signal_counter(&valid_counter, 1);
            assert_eq!(
                waiter.wait_until(current_task, zx::MonotonicInstant::ZERO),
                error!(ETIMEDOUT)
            );
        })
        .await;
    }
}
