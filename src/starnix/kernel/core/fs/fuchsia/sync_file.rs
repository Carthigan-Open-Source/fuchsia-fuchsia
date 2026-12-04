// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::fs::fuchsia::RemoteCounter;
use crate::mm::MemoryAccessorExt;
use crate::task::{
    CurrentTask, EventHandler, ManyZxHandleSignalHandler, SignalHandler, SignalHandlerInner,
    WaitCanceler, Waiter,
};
use crate::vfs::buffers::{InputBuffer, OutputBuffer};
use crate::vfs::{
    Anon, FdFlags, FdNumber, FileHandle, FileObject, FileOps, fileops_impl_nonseekable,
    fileops_impl_noop_sync,
};

use starnix_lifecycle::AtomicCounter;
use starnix_logging::{impossible_error, log_warn};
use starnix_syscalls::{SUCCESS, SyscallArg, SyscallResult};
use starnix_uapi::errors::Errno;
use starnix_uapi::open_flags::OpenFlags;
use starnix_uapi::user_address::{UserAddress, UserRef};
use starnix_uapi::vfs::FdEvents;
use starnix_uapi::{
    SYNC_IOC_MAGIC, c_char, error, sync_fence_info, sync_file_info, sync_merge_data,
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

const SYNC_IOC_MERGE: u8 = 3;
const SYNC_IOC_FILE_INFO: u8 = 4;
const TRACE_CATEGORY: &'static str = "gfx";

/// Fence status values returned by `SYNC_IOC_FILE_INFO` (matching Linux `sync_file`/fence UAPI
/// status semantics):
/// - `0` ([`STATUS_ACTIVE`]): active (unsignaled)
/// - `1` ([`STATUS_SIGNALED`]): signaled without error
/// - `< 0`: signaled with error (negative Linux errno)
pub const STATUS_ACTIVE: i32 = 0;
pub const STATUS_SIGNALED: i32 = 1;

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
        let state = sync_point.fence_state();
        if state.status != STATUS_SIGNALED {
            // Retain active points (`STATUS_ACTIVE`) and signaled errored points (`< 0`).
            return true;
        }

        if last_signaled.as_ref().is_none_or(|(ts, _)| state.timestamp_ns >= *ts) {
            last_signaled = Some((state.timestamp_ns, sync_point.clone()));
        }
        false
    });

    if sync_points.is_empty() {
        if let Some((_, sp)) = last_signaled {
            sync_points.push(sp);
        }
    }
}

pub struct SyncFile {
    pub name: [u8; 32],
    pub fence: SyncFence,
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
        SyncFile { name, fence }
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
        _current_task: &CurrentTask,
    ) -> Result<Vec<zx::NullableHandle>, Errno> {
        let mut handles = Vec::with_capacity(self.fence.sync_points.len());
        for sync_point in &self.fence.sync_points {
            let handle = sync_point
                .counter
                .duplicate_handle(zx::Rights::SAME_RIGHTS)
                .map_err(impossible_error)?
                .into();
            handles.push(handle);
        }
        Ok(handles)
    }

    fn ioctl(
        &self,
        _file: &FileObject,
        current_task: &CurrentTask,
        request: u32,
        arg: SyscallArg,
    ) -> Result<SyscallResult, Errno> {
        let user_addr = UserAddress::from(arg);
        let ioctl_type = (request >> 8) as u8;
        let ioctl_number = request as u8;

        if ioctl_type != SYNC_IOC_MAGIC {
            log_warn!("Unexpected type {:?}", ioctl_type);
            return error!(EINVAL);
        }

        match ioctl_number {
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
            _ => {
                error!(EINVAL)
            }
        }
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
            return None;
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
                    return None;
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
        ECANCELED, EIO, ETIMEDOUT, errno, sync_fence_info, sync_file_info, sync_merge_data,
    };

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

        let request = ((SYNC_IOC_MAGIC as u32) << 8) | (SYNC_IOC_FILE_INFO as u32);
        let sync_file = file.downcast_file::<SyncFile>().unwrap();
        let res = sync_file.ioctl(file, current_task, request, user_addr.into()).unwrap();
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

        let request = ((SYNC_IOC_MAGIC as u32) << 8) | (SYNC_IOC_MERGE as u32);
        let res = file1.ops().ioctl(file1, current_task, request, user_addr.into()).unwrap();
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

            let request = ((SYNC_IOC_MAGIC as u32) << 8) | (SYNC_IOC_MERGE as u32);

            let sync_file1 = file1.downcast_file::<SyncFile>().unwrap();
            let res = sync_file1.ioctl(&file1, &current_task, request, user_addr.into()).unwrap();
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

            let request = ((SYNC_IOC_MAGIC as u32) << 8) | (SYNC_IOC_MERGE as u32);
            let err = file1
                .ops()
                .ioctl(&file1, &current_task, request, user_addr.into())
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

            let request = ((SYNC_IOC_MAGIC as u32) << 8) | (SYNC_IOC_FILE_INFO as u32);
            let sync_file = file.downcast_file::<SyncFile>().unwrap();
            let err = sync_file
                .ioctl(&file, &current_task, request, user_addr.into())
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
}
