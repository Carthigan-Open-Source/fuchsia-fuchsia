// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#![recursion_limit = "256"]

mod adb_policy;
mod endpoint_actor;
mod slot_pool;

use crate::adb_policy::AdbSessionPolicy;
use crate::endpoint_actor::{
    AcquirePermitError, ActorHandle, ActorReceivers, ReadRequest, WakeCounter, WriteRequest,
    drain_closed_receivers, run_endpoint_actor,
};
use crate::slot_pool::{BULK_PIPELINE_DEPTH, BULK_RX_SG_SLOT_SIZE};
use fidl_fuchsia_hardware_adb as fadb;
use fidl_fuchsia_hardware_usb_endpoint as fendpoint;
use fuchsia_async::{self as fasync, TimeoutExt as _};
use fuchsia_component::client::Service;
use fuchsia_inspect as inspect;
use futures::{FutureExt, StreamExt, pin_mut};
use starnix_core::power::create_proxy_for_wake_events_counter_zero;
use starnix_core::task::{CurrentTask, EventHandler, Kernel, WaitCanceler, WaitQueue, Waiter};
use starnix_core::vfs::pseudo::vec_directory::{VecDirectory, VecDirectoryEntry};
use starnix_core::vfs::{
    AsyncIoCanceler, AsyncReadCompleter, AsyncWriteCompleter, Buffer, CacheMode, DirEntry,
    DirectoryEntryType, FileObject, FileObjectState, FileOps, FileSystem, FileSystemHandle,
    FileSystemOps, FileSystemOptions, FsNode, FsNodeInfo, FsNodeOps, FsStr, InputBuffer,
    OutputBuffer, OutputBufferCallback, PeekBufferSegmentsCallback, fileops_impl_noop_sync,
    fileops_impl_seekless, fs_node_impl_dir_readonly, fs_node_impl_not_dir,
};
use starnix_logging::{log_warn, track_stub};
use starnix_sync::{FunctionFsResultLock, FunctionFsStateLock, InterruptibleEvent, LockDepMutex};
use starnix_types::user_buffer::UserBuffer;
use starnix_types::vfs::default_statfs;
use starnix_uapi::auth::FsCred;
use starnix_uapi::errors::Errno;
use starnix_uapi::file_mode::mode;
use starnix_uapi::open_flags::OpenFlags;
use starnix_uapi::user_address::UserAddress;
use starnix_uapi::vfs::FdEvents;
use starnix_uapi::{
    errno, error, gid_t, ino_t, statfs, uid_t, usb_functionfs_event,
    usb_functionfs_event_type_FUNCTIONFS_BIND, usb_functionfs_event_type_FUNCTIONFS_UNBIND,
};
use std::borrow::Cow;
use std::collections::VecDeque;
use std::future::Future;
use std::ops::Deref;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use zerocopy::IntoBytes;

// The node identifiers of different nodes in FunctionFS.
const ROOT_NODE_ID: ino_t = 1;

// Control endpoint is always present in a mounted FunctionFS.
const CONTROL_ENDPOINT: &str = "ep0";
const CONTROL_ENDPOINT_NODE_ID: ino_t = 2;

const OUTPUT_ENDPOINT: &str = "ep1";
const OUTPUT_ENDPOINT_NODE_ID: ino_t = 3;

const INPUT_ENDPOINT: &str = "ep2";
const INPUT_ENDPOINT_NODE_ID: ino_t = 4;

// Magic number of the file system, different from the magic used for Descriptors and Strings.
// Set to the same value as Linux.
const FUNCTIONFS_MAGIC: u32 = 0xa647361;

const ADB_DIRECTORY: &str = "/svc/fuchsia.hardware.adb.Service";

// How long to keep Starnix awake after an ADB interaction. If no ADB reads or
// writes occur within this time period, Starnix will be allowed to suspend.
pub(crate) const ADB_INTERACTION_TIMEOUT: zx::Duration<zx::MonotonicTimeline> =
    zx::Duration::from_seconds(2);

// Maximum time to wait for StartAdb / StopAdb control RPCs so an unresponsive driver or role
// switch cannot stall subsequent FunctionFS sessions indefinitely.
const ADB_CONTROL_RPC_TIMEOUT: zx::MonotonicDuration = zx::MonotonicDuration::from_seconds(5);

// Delay between failed ADB device connection attempts when no watcher event wakes the loop.
const ADB_RECONNECT_RETRY_DELAY: zx::MonotonicDuration = zx::MonotonicDuration::from_millis(500);

enum PendingState<T> {
    Waiting,
    Ready(Result<T, Errno>),
    Cancelled,
}

pub(crate) struct PendingResult<T> {
    pub(crate) event: Arc<InterruptibleEvent>,
    state: LockDepMutex<PendingState<T>, FunctionFsResultLock>,
    #[cfg(test)]
    pub(crate) waker: futures::task::AtomicWaker,
}

impl<T> Default for PendingResult<T> {
    fn default() -> Self {
        Self {
            event: InterruptibleEvent::new(),
            state: LockDepMutex::new(PendingState::Waiting),
            #[cfg(test)]
            waker: futures::task::AtomicWaker::new(),
        }
    }
}

impl<T> PendingResult<T> {
    #[cfg(test)]
    pub(crate) fn is_waiting(&self) -> bool {
        matches!(*self.state.lock(), PendingState::Waiting)
    }

    /// Atomically checks that the waiter is still waiting, produces the result via `f` while
    /// holding `FunctionFsResultLock`, and transitions to `Ready` so a concurrent cancel cannot
    /// discard bytes already popped from the endpoint pipeline.
    pub(crate) fn try_deliver_with(&self, f: impl FnOnce() -> Result<T, Errno>) -> bool {
        let mut state = self.state.lock();
        if matches!(*state, PendingState::Waiting) {
            *state = PendingState::Ready(f());
            drop(state);
            self.event.notify();
            #[cfg(test)]
            self.waker.wake();
            true
        } else {
            false
        }
    }

    pub(crate) fn try_deliver(&self, res: Result<T, Errno>) -> bool {
        self.try_deliver_with(|| res)
    }

    pub(crate) fn take_or_cancel(&self, wait_result: Result<(), Errno>) -> Result<T, Errno> {
        let prev = std::mem::replace(&mut *self.state.lock(), PendingState::Cancelled);
        match prev {
            PendingState::Ready(res) => res,
            PendingState::Waiting => {
                wait_result?;
                error!(EINTR)
            }
            PendingState::Cancelled => {
                debug_assert!(false, "PendingResult::take_or_cancel called more than once");
                wait_result?;
                error!(EINTR)
            }
        }
    }
}

/// Grow-on-write `OutputBuffer` backed by a `Vec<u8>` capped at `max_len`, avoiding upfront
/// allocation of the caller's full read buffer when USB transfers complete as short packets.
#[derive(Debug)]
struct BoundedVecOutputBuffer {
    buffer: Vec<u8>,
    max_len: usize,
}

impl BoundedVecOutputBuffer {
    fn new(max_len: usize) -> Self {
        Self { buffer: Vec::new(), max_len }
    }

    fn into_vec(self) -> Vec<u8> {
        self.buffer
    }
}

impl Buffer for BoundedVecOutputBuffer {
    fn segments_count(&self) -> Result<usize, Errno> {
        Ok(1)
    }

    fn peek_each_segment(
        &mut self,
        callback: &mut PeekBufferSegmentsCallback<'_>,
    ) -> Result<(), Errno> {
        let avail = self.available();
        self.buffer.reserve(avail);
        let spare = &mut self.buffer.spare_capacity_mut()[..avail];
        callback(&UserBuffer {
            address: UserAddress::from(spare.as_mut_ptr() as u64),
            length: spare.len(),
        });
        Ok(())
    }
}

impl OutputBuffer for BoundedVecOutputBuffer {
    fn write(&mut self, buffer: &[u8]) -> Result<usize, Errno> {
        let to_write = buffer.len().min(self.available());
        self.buffer.extend_from_slice(&buffer[..to_write]);
        Ok(to_write)
    }

    fn write_each(&mut self, callback: &mut OutputBufferCallback<'_>) -> Result<usize, Errno> {
        let avail = self.available();
        self.buffer.reserve(avail);
        let current_len = self.buffer.len();
        let written = callback(&mut self.buffer.spare_capacity_mut()[..avail])?;
        if written > avail {
            return error!(EINVAL);
        }
        // SAFETY: `callback` initialized `written <= avail` bytes of `spare_capacity_mut()`.
        unsafe { self.buffer.set_len(current_len + written) };
        Ok(written)
    }

    fn available(&self) -> usize {
        self.max_len - self.buffer.len()
    }

    fn bytes_written(&self) -> usize {
        self.buffer.len()
    }

    fn zero(&mut self) -> Result<usize, Errno> {
        let zeroed = self.available();
        self.buffer.resize(self.max_len, 0);
        Ok(zeroed)
    }

    unsafe fn advance(&mut self, length: usize) -> Result<(), Errno> {
        if length > self.available() {
            return error!(EINVAL);
        }
        let new_len = self.buffer.len() + length;
        if new_len > self.buffer.capacity() {
            return error!(EINVAL);
        }
        // SAFETY: Caller guarantees the next `length` bytes are initialized, and `new_len` is
        // within both `self.max_len` and `self.buffer.capacity()`.
        unsafe { self.buffer.set_len(new_len) };
        Ok(())
    }
}

const MAX_INSPECT_EVENTS: usize = 32;

#[derive(Clone)]
struct EventRecord {
    id: usize,
    timestamp: zx::BootInstant,
    event: Cow<'static, str>,
}

#[derive(Default)]
pub(crate) struct FunctionFsStats {
    pub(crate) ep1_total_bytes_read: AtomicU64,
    pub(crate) ep1_read_count: AtomicU64,
    pub(crate) ep1_read_errors: AtomicU64,
    pub(crate) ep1_buffer_overflow_errors: AtomicU64,

    pub(crate) ep2_total_bytes_written: AtomicU64,
    pub(crate) ep2_write_count: AtomicU64,
    pub(crate) ep2_write_errors: AtomicU64,
    pub(crate) ep2_dropped_stale_tx: AtomicU64,
}

fn create_lazy_inspect_node(
    parent: &inspect::Node,
    state: &Arc<LockDepMutex<FunctionFsState, FunctionFsStateLock>>,
    stats: &Arc<FunctionFsStats>,
) -> inspect::LazyNode {
    let state_weak = Arc::downgrade(state);
    let stats_weak = Arc::downgrade(stats);
    parent.create_lazy_child("usb-functionfs", move || {
        let state_weak = state_weak.clone();
        let stats_weak = stats_weak.clone();
        Box::pin(async move {
            let inspector = inspect::Inspector::default();
            let root = inspector.root();

            if let Some(state_arc) = state_weak.upgrade() {
                let (
                    is_online,
                    num_open_file_objects,
                    event_queue_depth,
                    has_input_output_endpoints,
                    control_resets,
                    events,
                ) = {
                    let state = state_arc.lock();
                    (
                        state.is_online,
                        state.num_open_file_objects as u64,
                        state.event_queue.len() as u64,
                        state.has_input_output_endpoints,
                        state.control_resets,
                        state.event_history.iter().cloned().collect::<Vec<_>>(),
                    )
                };

                root.record_bool("is_online", is_online);
                root.record_uint("num_open_file_objects", num_open_file_objects);
                root.record_uint("event_queue_depth", event_queue_depth);
                root.record_bool("has_input_output_endpoints", has_input_output_endpoints);
                root.record_uint("control_resets", control_resets);

                root.record_child("event_history", |history_node| {
                    for record in events {
                        history_node.record_child(record.id.to_string(), |entry_node| {
                            entry_node.record_int("@time", record.timestamp.into_nanos());
                            entry_node.record_string("event", record.event.as_ref());
                        });
                    }
                });
            }

            if let Some(stats) = stats_weak.upgrade() {
                root.record_child("ep1_bulk_out", |ep1_node| {
                    ep1_node.record_uint(
                        "total_bytes_read",
                        stats.ep1_total_bytes_read.load(Ordering::Relaxed),
                    );
                    ep1_node
                        .record_uint("read_count", stats.ep1_read_count.load(Ordering::Relaxed));
                    ep1_node
                        .record_uint("read_errors", stats.ep1_read_errors.load(Ordering::Relaxed));
                    ep1_node.record_uint(
                        "buffer_overflow_errors",
                        stats.ep1_buffer_overflow_errors.load(Ordering::Relaxed),
                    );
                });

                root.record_child("ep2_bulk_in", |ep2_node| {
                    ep2_node.record_uint(
                        "total_bytes_written",
                        stats.ep2_total_bytes_written.load(Ordering::Relaxed),
                    );
                    ep2_node
                        .record_uint("write_count", stats.ep2_write_count.load(Ordering::Relaxed));
                    ep2_node.record_uint(
                        "write_errors",
                        stats.ep2_write_errors.load(Ordering::Relaxed),
                    );
                    ep2_node.record_uint(
                        "dropped_stale_tx",
                        stats.ep2_dropped_stale_tx.load(Ordering::Relaxed),
                    );
                });
            }

            Ok(inspector)
        })
    })
}

pub struct FunctionFs;
impl FunctionFs {
    pub fn new_fs(
        current_task: &CurrentTask,
        options: FileSystemOptions,
    ) -> Result<FileSystemHandle, Errno> {
        if options.source != "adb" {
            track_stub!(TODO("https://fxbug.dev/329699340"), "FunctionFS supports other uses");
            return error!(ENODEV);
        }

        // ADB daemon assumes that ADB works over USB if FunctionFS is able to mount.
        // Check that the ADB directory capability is provided to the kernel, and fail to mount
        // if it is not.
        if let Err(e) = std::fs::read_dir(ADB_DIRECTORY) {
            log_warn!(
                "Attempted to mount FunctionFS for adb, but could not read {ADB_DIRECTORY}: {e}"
            );
            return error!(ENODEV);
        }

        let uid = if let Some(uid) = options.params.get(b"uid") {
            fs_args::parse::<uid_t>(uid.as_ref())?
        } else {
            0
        };
        let gid = if let Some(gid) = options.params.get(b"gid") {
            fs_args::parse::<gid_t>(gid.as_ref())?
        } else {
            0
        };

        let fs = FileSystem::new(current_task.kernel(), CacheMode::Uncached, FunctionFs, options)?;

        let creds = FsCred { uid, gid };
        let info = FsNodeInfo::new(mode!(IFDIR, 0o755), creds);
        fs.create_root_with_info(
            ROOT_NODE_ID,
            FunctionFsRootDir::new(&current_task.kernel().inspect_node),
            info,
        );
        Ok(fs)
    }
}

impl FileSystemOps for FunctionFs {
    fn statfs(&self, _fs: &FileSystem, _current_task: &CurrentTask) -> Result<statfs, Errno> {
        Ok(default_statfs(FUNCTIONFS_MAGIC))
    }

    fn name(&self) -> &'static FsStr {
        b"functionfs".into()
    }
}

#[derive(Default)]
pub(crate) struct FunctionFsState {
    // Keeps track of the number of open FileObjects across FunctionFS endpoints (ep0, ep1, ep2).
    // When all FileObjects are closed, the filesystem resets to its initial state (`ffs->opened`).
    // See https://docs.kernel.org/usb/functionfs.html.
    pub(crate) num_open_file_objects: usize,

    // Monotonically increasing session ID to prevent stale async event streams from
    // injecting FUNCTIONFS_UNBIND/DISABLE into a newly opened control session.
    pub(crate) session_id: u64,

    // Whether the FunctionFS has input/output endpoints, which are /ep2 and /ep1
    // respectively. /ep0 is the control endpoint and is always available.
    pub(crate) has_input_output_endpoints: bool,

    // Whether the FunctionFS is currently online (host connected).
    pub(crate) is_online: bool,

    // Number of times all control endpoints have closed and reset the filesystem.
    pub(crate) control_resets: u64,

    // Bounded ring buffer of lifecycle events exposed via lazy Inspect.
    event_history: VecDeque<EventRecord>,
    next_event_id: usize,

    pub(crate) adb_actor: Option<ActorHandle>,

    // Latest pending session waiting for the sequential background worker, paired with a bounded(1)
    // wake channel so each session's `StopAdb` completes before the next session's `StartAdb`
    // begins without queuing superseded dead sessions.
    pending_session: Option<SessionSpec>,
    session_wake_tx: Option<async_channel::Sender<()>>,

    // FunctionFs events that indicate the connection state, to be read through
    // the control endpoint.
    pub(crate) event_queue: VecDeque<usb_functionfs_event>,

    pub(crate) waiters: WaitQueue,
}

impl FunctionFsState {
    pub(crate) fn record_event(&mut self, event: impl Into<Cow<'static, str>>) {
        if self.event_history.len() == MAX_INSPECT_EVENTS {
            self.event_history.pop_front();
        }
        let id = self.next_event_id;
        self.next_event_id += 1;
        self.event_history.push_back(EventRecord {
            id,
            timestamp: zx::BootInstant::get(),
            event: event.into(),
        });
    }

    #[cfg(test)]
    pub(crate) fn event_names(&self) -> Vec<String> {
        self.event_history.iter().map(|r| r.event.to_string()).collect()
    }

    #[cfg(test)]
    pub(crate) fn set_test_active_session(
        &mut self,
    ) -> async_channel::Receiver<std::convert::Infallible> {
        let (actor, receivers) = ActorHandle::new_pair();
        self.adb_actor = Some(actor);
        receivers.closed_rx
    }

    #[cfg(test)]
    pub(crate) fn has_active_session(&self) -> bool {
        self.adb_actor.is_some()
    }
}

/// Clears active session state and enqueues `FUNCTIONFS_UNBIND` when the ADB driver disconnects.
///
/// `adbd` expects `FUNCTIONFS_BIND`, `FUNCTIONFS_ENABLE`, `FUNCTIONFS_DISABLE`, and
/// `FUNCTIONFS_UNBIND` in order (see `StartMonitor` in `UsbFfsConnection` of `adb/daemon/usb.cpp`).
pub(crate) fn teardown_session_state(
    state: &Arc<LockDepMutex<FunctionFsState, FunctionFsStateLock>>,
    session_id: u64,
) {
    let stale_actor = {
        let mut state_locked = state.lock();
        if state_locked.session_id != session_id {
            return;
        }
        state_locked.is_online = false;
        state_locked.has_input_output_endpoints = false;
        let actor = state_locked.adb_actor.take();
        state_locked.event_queue.push_back(usb_functionfs_event {
            type_: usb_functionfs_event_type_FUNCTIONFS_UNBIND as u8,
            ..Default::default()
        });
        state_locked.record_event("UNBIND");
        state_locked.waiters.notify_fd_events(FdEvents::POLLIN);
        state_locked.waiters.notify_all();
        actor
    };
    if let Some(actor) = stale_actor {
        actor.close();
    }
}

#[derive(Clone, Copy, Debug)]
pub enum AdbProxyMode {
    /// Don't proxy events at all.
    None,

    /// Have the Starnix runner proxy events such that the container
    /// will wake up if events are received while the container is
    /// suspended.
    WakeContainer,
}

type ConnectedAdbHandles = (
    fadb::DeviceProxy,
    fadb::UsbAdbImpl_Proxy,
    fendpoint::EndpointProxy,
    fendpoint::EndpointProxy,
    Option<WakeCounter>,
    Option<WakeCounter>,
);

struct SessionSpec {
    receivers: ActorReceivers,
    session_id: u64,
}

#[derive(Debug, PartialEq, Eq)]
enum StartAdbError {
    TimedOut,
    DriverError(zx::Status),
    FidlClosed,
    FidlError(String),
    NoDevice,
}

impl StartAdbError {
    fn log_if_needed(&self, last_logged: &mut Option<Self>) {
        match self {
            Self::TimedOut => {
                log_warn!(
                    "Timed out after {}s waiting for StartAdb",
                    ADB_CONTROL_RPC_TIMEOUT.into_seconds()
                );
                *last_logged = Some(Self::TimedOut);
            }
            Self::DriverError(status) => {
                if last_logged.as_ref() != Some(self) {
                    log_warn!("Failed to start adb driver: {status}");
                    *last_logged = Some(Self::DriverError(*status));
                }
            }
            Self::FidlError(msg) => {
                if last_logged.as_ref() != Some(self) {
                    log_warn!("FIDL error calling StartAdb: {msg}");
                    *last_logged = Some(Self::FidlError(msg.clone()));
                }
            }
            Self::FidlClosed | Self::NoDevice => {}
        }
    }
}

async fn start_adb_on_device(
    device_proxy: fadb::DeviceProxy,
    proxy: AdbProxyMode,
) -> Result<ConnectedAdbHandles, StartAdbError> {
    let (adb_client, server_end) = fidl::endpoints::create_endpoints::<fadb::UsbAdbImpl_Marker>();
    let (bulk_out_client, bulk_out_server) =
        fidl::endpoints::create_endpoints::<fendpoint::EndpointMarker>();
    let (bulk_in_client, bulk_in_server) =
        fidl::endpoints::create_endpoints::<fendpoint::EndpointMarker>();

    let (adb_counter, out_counter, adb_channel, bulk_out_channel, bulk_in_channel) = match proxy {
        AdbProxyMode::None => (
            None,
            None,
            adb_client.into_channel(),
            bulk_out_client.into_channel(),
            bulk_in_client.into_channel(),
        ),
        AdbProxyMode::WakeContainer => {
            let (adb_channel, adb_counter) = create_proxy_for_wake_events_counter_zero(
                adb_client.into_channel(),
                "adb".to_string(),
            );
            let (bulk_out_channel, out_counter) = create_proxy_for_wake_events_counter_zero(
                bulk_out_client.into_channel(),
                "adb-bulk-out".to_string(),
            );
            (
                Some(WakeCounter::new(adb_counter)),
                Some(WakeCounter::new(out_counter)),
                adb_channel,
                bulk_out_channel,
                bulk_in_client.into_channel(),
            )
        }
    };
    // Bind channels after `WakeCounter`s so early error or cancellation drops the channels before
    // `WakeCounter::drop` zeroes any unhandled message counts.
    let (adb_channel, bulk_out_channel, bulk_in_channel) =
        (adb_channel, bulk_out_channel, bulk_in_channel);

    let start_res = device_proxy
        .start_adb(server_end, Some(bulk_out_server), Some(bulk_in_server))
        .map(Some)
        .on_timeout(fasync::MonotonicInstant::after(ADB_CONTROL_RPC_TIMEOUT), || None)
        .await;

    match start_res {
        Some(Ok(Ok(()))) => {}
        Some(Ok(Err(status))) => {
            return Err(StartAdbError::DriverError(zx::Status::err_from_raw(status)));
        }
        Some(Err(err)) => {
            return Err(if err.is_closed() {
                StartAdbError::FidlClosed
            } else {
                StartAdbError::FidlError(err.to_string())
            });
        }
        None => return Err(StartAdbError::TimedOut),
    }

    let adb_proxy = fadb::UsbAdbImpl_Proxy::new(fidl::AsyncChannel::from_channel(adb_channel));
    let bulk_out_proxy =
        fendpoint::EndpointProxy::new(fidl::AsyncChannel::from_channel(bulk_out_channel));
    let bulk_in_proxy =
        fendpoint::EndpointProxy::new(fidl::AsyncChannel::from_channel(bulk_in_channel));
    Ok((device_proxy, adb_proxy, bulk_out_proxy, bulk_in_proxy, adb_counter, out_counter))
}

async fn connect_to_device(proxy: AdbProxyMode) -> Result<ConnectedAdbHandles, StartAdbError> {
    let service = Service::open(fadb::ServiceMarker).map_err(|_| StartAdbError::NoDevice)?;
    let instances = service.enumerate().await.map_err(|_| StartAdbError::NoDevice)?;
    let mut last_err = StartAdbError::NoDevice;

    for instance in instances {
        let Ok(device_proxy) = instance.connect_to_adb() else {
            continue;
        };
        match start_adb_on_device(device_proxy, proxy).await {
            Ok(connected) => return Ok(connected),
            Err(err) => last_err = err,
        }
    }

    Err(last_err)
}

async fn stop_adb_bounded(device_proxy: &fadb::DeviceProxy) {
    // Bound StopAdb so an unresponsive driver or role switch cannot stall subsequent FunctionFS
    // sessions indefinitely.
    match device_proxy
        .stop_adb()
        .map(Some)
        .on_timeout(fasync::MonotonicInstant::after(ADB_CONTROL_RPC_TIMEOUT), || None)
        .await
    {
        Some(Ok(Ok(()))) => {}
        Some(Ok(Err(status))) => {
            log_warn!("Failed to stop adb driver: {}", zx::Status::err_from_raw(status));
        }
        Some(Err(err)) => {
            if !err.is_closed() {
                log_warn!("FIDL error calling StopAdb: {err}");
            }
        }
        None => {
            log_warn!(
                "Timed out after {}s waiting for StopAdb",
                ADB_CONTROL_RPC_TIMEOUT.into_seconds()
            );
        }
    }
}

fn is_session_active(
    state: &LockDepMutex<FunctionFsState, FunctionFsStateLock>,
    session_id: u64,
) -> bool {
    let state_locked = state.lock();
    state_locked.session_id == session_id
        && state_locked.has_input_output_endpoints
        && state_locked.num_open_file_objects > 0
}

fn take_pending_session(
    state: &LockDepMutex<FunctionFsState, FunctionFsStateLock>,
    session_wake_rx: &async_channel::Receiver<()>,
) -> Option<SessionSpec> {
    let mut state_locked = state.lock();
    while session_wake_rx.try_recv().is_ok() {}
    state_locked.pending_session.take()
}

async fn wait_for_pending_session(
    state: &LockDepMutex<FunctionFsState, FunctionFsStateLock>,
    session_wake_rx: &async_channel::Receiver<()>,
) -> Option<SessionSpec> {
    loop {
        if let Some(session) = take_pending_session(state, session_wake_rx) {
            return Some(session);
        }
        if session_wake_rx.recv().await.is_err() {
            return take_pending_session(state, session_wake_rx);
        }
    }
}

async fn wait_retry_delay(
    closed_rx: &async_channel::Receiver<std::convert::Infallible>,
    session_wake_rx: &async_channel::Receiver<()>,
) -> bool {
    let retry_timer =
        fasync::Timer::new(fasync::MonotonicInstant::after(ADB_RECONNECT_RETRY_DELAY)).fuse();
    let closed_fut = closed_rx.recv().fuse();
    let next_session_fut = session_wake_rx.recv().fuse();
    pin_mut!(retry_timer, closed_fut, next_session_fut);
    futures::select_biased! {
        _ = next_session_fut => true,
        _ = closed_fut => true,
        _ = retry_timer => false,
    }
}

async fn run_adb_sessions<C, CFut, H, HFut, W, WFut, S, PFn>(
    session_wake_rx: async_channel::Receiver<()>,
    mut connect_fn: C,
    mut has_instances_fn: H,
    mut open_watcher_fn: W,
    mut make_policy: PFn,
    state: Arc<LockDepMutex<FunctionFsState, FunctionFsStateLock>>,
    stats: Arc<FunctionFsStats>,
) where
    C: FnMut() -> CFut,
    CFut: Future<Output = Result<ConnectedAdbHandles, StartAdbError>>,
    H: FnMut() -> HFut,
    HFut: Future<Output = bool>,
    W: FnMut() -> WFut,
    WFut: Future<Output = Option<S>>,
    S: futures::Stream + Unpin,
    PFn: FnMut() -> Option<AdbSessionPolicy>,
{
    while let Some(session) = wait_for_pending_session(&state, &session_wake_rx).await {
        let SessionSpec { receivers, session_id } = session;
        let mut last_connect_err = None;
        loop {
            if receivers.closed_rx.is_closed()
                || !is_session_active(&state, session_id)
                || state.lock().pending_session.is_some()
            {
                break;
            }

            // Try connecting to the ADB device asynchronously.
            match connect_fn().await {
                Ok((
                    device_proxy,
                    adb_proxy,
                    bulk_out_proxy,
                    bulk_in_proxy,
                    adb_counter,
                    out_counter,
                )) => {
                    last_connect_err = None;
                    // Bind `WakeCounter`s before FIDL proxies so dropping handles on early exit
                    // closes the proxies before zeroing unhandled wake counts.
                    let (adb_counter, out_counter) = (adb_counter, out_counter);
                    let (adb_proxy, bulk_out_proxy, bulk_in_proxy) =
                        (adb_proxy, bulk_out_proxy, bulk_in_proxy);
                    if !receivers.closed_rx.is_closed() && is_session_active(&state, session_id) {
                        let next_session_fut = session_wake_rx.recv().map(|_| ()).fuse();
                        pin_mut!(next_session_fut);
                        run_endpoint_actor(
                            adb_proxy,
                            adb_counter,
                            bulk_out_proxy,
                            out_counter,
                            bulk_in_proxy,
                            &receivers,
                            &mut next_session_fut,
                            Arc::clone(&state),
                            Arc::clone(&stats),
                            session_id,
                            make_policy(),
                        )
                        .await;
                    } else {
                        drop((adb_proxy, bulk_out_proxy, bulk_in_proxy));
                        drop((adb_counter, out_counter));
                    }

                    stop_adb_bounded(&device_proxy).await;
                }
                Err(err) => {
                    err.log_if_needed(&mut last_connect_err);
                    // Retry failed connection after 500ms, waking early if the session closes or
                    // a successor session arrives.
                    if wait_retry_delay(&receivers.closed_rx, &session_wake_rx).await {
                        break;
                    }
                }
            }

            if receivers.closed_rx.is_closed()
                || !is_session_active(&state, session_id)
                || state.lock().pending_session.is_some()
            {
                break;
            }

            // If no ADB instances currently exist, open a watcher lazily and park until an
            // instance appears so stale EXISTING/ADD_FILE events do not accumulate while connected.
            if !has_instances_fn().await {
                if let Some(mut watcher) = open_watcher_fn().await {
                    let watcher_ended = {
                        let closed_fut = receivers.closed_rx.recv().fuse();
                        let next_session_fut = session_wake_rx.recv().fuse();
                        let watch_fut = watcher.next().fuse();
                        pin_mut!(closed_fut, next_session_fut, watch_fut);
                        futures::select_biased! {
                            _ = next_session_fut => break,
                            _ = closed_fut => break,
                            item = watch_fut => item.is_none(),
                        }
                    };
                    drop(watcher);
                    if watcher_ended
                        && wait_retry_delay(&receivers.closed_rx, &session_wake_rx).await
                    {
                        break;
                    }
                } else if wait_retry_delay(&receivers.closed_rx, &session_wake_rx).await {
                    break;
                }
            }
        }
        drain_closed_receivers(&receivers);
    }
}

async fn manage_adb_sessions(
    session_wake_rx: async_channel::Receiver<()>,
    state: Arc<LockDepMutex<FunctionFsState, FunctionFsStateLock>>,
    stats: Arc<FunctionFsStats>,
) {
    let connect_fn = || connect_to_device(AdbProxyMode::WakeContainer);
    let has_instances_fn = || async {
        match Service::open(fadb::ServiceMarker) {
            Ok(service) => {
                service.enumerate().await.map(|instances| !instances.is_empty()).unwrap_or(false)
            }
            Err(_) => false,
        }
    };
    let open_watcher_fn = || async {
        let service = Service::open(fadb::ServiceMarker).ok()?;
        let stream = service.watch().await.ok()?;
        Some(stream.take_while(|res| futures::future::ready(res.is_ok())))
    };
    run_adb_sessions(
        session_wake_rx,
        connect_fn,
        has_instances_fn,
        open_watcher_fn,
        || Some(AdbSessionPolicy::new()),
        state,
        stats,
    )
    .await;
}

#[derive(Default)]
struct FunctionFsRootDir {
    state: Arc<LockDepMutex<FunctionFsState, FunctionFsStateLock>>,
    stats: Arc<FunctionFsStats>,
    _inspect_node: inspect::LazyNode,
}

impl Drop for FunctionFsRootDir {
    fn drop(&mut self) {
        let (session_wake_tx, pending_session, old_actor) = {
            let mut state = self.state.lock();
            state.has_input_output_endpoints = false;
            (state.session_wake_tx.take(), state.pending_session.take(), state.adb_actor.take())
        };
        if let Some(sender) = session_wake_tx {
            sender.close();
        }
        if let Some(pending) = pending_session {
            drain_closed_receivers(&pending.receivers);
        }
        if let Some(actor) = old_actor {
            actor.close();
        }
    }
}

impl FunctionFsRootDir {
    fn new(parent_inspect_node: &inspect::Node) -> Self {
        let stats = Arc::new(FunctionFsStats::default());
        let state = Arc::new(LockDepMutex::new(FunctionFsState {
            event_history: VecDeque::with_capacity(MAX_INSPECT_EVENTS),
            ..Default::default()
        }));
        let inspect_node = create_lazy_inspect_node(parent_inspect_node, &state, &stats);
        Self { state, stats, _inspect_node: inspect_node }
    }

    fn prepare_session(&self) -> Option<async_channel::Receiver<()>> {
        let (new_worker_rx, old_actor, superseded_pending) = {
            let mut state = self.state.lock();

            // create_endpoints can be called multiple times as descriptors are written
            // to the control endpoint.
            if state.has_input_output_endpoints {
                return None;
            }

            let new_worker_rx = if state.session_wake_tx.is_none() {
                let (tx, rx) = async_channel::bounded(1);
                state.session_wake_tx = Some(tx);
                Some(rx)
            } else {
                None
            };

            state.session_id = state.session_id.wrapping_add(1);
            state.is_online = false;
            let session_id = state.session_id;

            let (actor_handle, receivers) = ActorHandle::new_pair();
            let old_actor = state.adb_actor.replace(actor_handle);
            let superseded_pending =
                state.pending_session.replace(SessionSpec { receivers, session_id });
            let _ =
                state.session_wake_tx.as_ref().expect("session_wake_tx initialized").try_send(());

            state.event_queue.clear();
            state.event_queue.push_back(usb_functionfs_event {
                type_: usb_functionfs_event_type_FUNCTIONFS_BIND as u8,
                ..Default::default()
            });
            state.record_event("BIND");
            state.waiters.notify_fd_events(FdEvents::POLLIN);
            state.waiters.notify_all();
            state.has_input_output_endpoints = true;
            state.record_event("ENDPOINTS_CREATED");
            (new_worker_rx, old_actor, superseded_pending)
        };

        if let Some(actor) = old_actor {
            actor.close();
        }
        if let Some(pending) = superseded_pending {
            drain_closed_receivers(&pending.receivers);
        }
        new_worker_rx
    }

    fn create_endpoints(&self, kernel: &Kernel) -> Result<(), Errno> {
        if let Some(session_wake_rx) = self.prepare_session() {
            let state_copy = Arc::clone(&self.state);
            let stats_copy = Arc::clone(&self.stats);
            // Spawn a single background worker to serialize connection lifecycles across sessions.
            kernel.kthreads.spawn_future(
                move || async move {
                    manage_adb_sessions(session_wake_rx, state_copy, stats_copy).await
                },
                "functionfs_adb_worker",
            );
        }

        Ok(())
    }

    fn from_fs(fs: &FileSystem) -> &Self {
        fs.root()
            .node
            .downcast_ops::<FunctionFsRootDir>()
            .expect("failed to downcast functionfs root dir")
    }

    fn from_file(file: &FileObject) -> &Self {
        Self::from_fs(&file.fs)
    }

    fn on_control_opened(&self) {
        let mut state = self.state.lock();
        state.num_open_file_objects += 1;
        state.record_event("CONTROL_OPENED");
    }

    fn on_endpoint_opened(&self) {
        let mut state = self.state.lock();
        state.num_open_file_objects += 1;
        state.record_event("ENDPOINT_OPENED");
    }

    fn on_control_closed(&self) {
        self.on_file_closed("CONTROL_CLOSED");
    }

    fn on_endpoint_closed(&self) {
        self.on_file_closed("ENDPOINT_CLOSED");
    }

    fn on_file_closed(&self, event: &'static str) {
        // When all open endpoint file objects are closed (`ffs->opened == 0`), the filesystem
        // resets to its initial state and signals the session worker to drain any in-flight TX
        // before calling `StopAdb`.
        let (old_actor, old_pending) = {
            let mut state = self.state.lock();
            state.num_open_file_objects -= 1;
            state.record_event(event);
            if state.num_open_file_objects == 0 {
                state.session_id = state.session_id.wrapping_add(1);
                let old_actor = state.adb_actor.take();
                let old_pending = state.pending_session.take();
                state.has_input_output_endpoints = false;
                state.is_online = false;
                state.event_queue.clear();
                state.control_resets += 1;
                state.record_event("CONTROL_RESET");
                state.waiters.notify_all();
                (old_actor, old_pending)
            } else {
                (None, None)
            }
        };

        if let Some(actor) = old_actor {
            actor.close();
        }
        if let Some(pending) = old_pending {
            drain_closed_receivers(&pending.receivers);
        }
    }

    fn wait_until_online(
        &self,
        current_task: &CurrentTask,
        file: &FileObject,
    ) -> Result<ActorHandle, Errno> {
        let initial_session_id = self.state.lock().session_id;
        loop {
            let waiter = {
                let state = self.state.lock();
                if !state.has_input_output_endpoints || state.session_id != initial_session_id {
                    return error!(ESHUTDOWN);
                }
                if state.is_online {
                    return state.adb_actor.clone().ok_or_else(|| {
                        log_warn!(
                            "FunctionFs endpoint I/O called by task {} (pid {}), but adb_actor is None (ENODEV)",
                            current_task.command(),
                            current_task.get_pid(),
                        );
                        errno!(ENODEV)
                    });
                }
                if file.flags().contains(OpenFlags::NONBLOCK) {
                    return error!(EAGAIN);
                }
                let waiter = Waiter::new();
                state.waiters.wait_async(&waiter);
                waiter
            };
            waiter.wait(current_task)?;
        }
    }

    fn lookup_async_actor(
        &self,
        current_task: &CurrentTask,
        file: &FileObject,
        endpoint_desc: &str,
    ) -> Result<ActorHandle, Errno> {
        let res = {
            let state = self.state.lock();
            if !state.has_input_output_endpoints {
                Err(errno!(ESHUTDOWN))
            } else if !state.is_online && file.flags().contains(OpenFlags::NONBLOCK) {
                Err(errno!(EAGAIN))
            } else {
                state.adb_actor.clone().ok_or_else(|| errno!(ENODEV))
            }
        };
        if let Err(ref err) = res
            && *err == errno!(ENODEV)
        {
            log_warn!(
                "{endpoint_desc} called by task {} (pid {}), but adb_actor is None (ENODEV)",
                current_task.command(),
                current_task.get_pid(),
            );
        }
        res
    }

    fn available(&self) -> usize {
        let state = self.state.lock();
        state.event_queue.len()
    }

    fn write(
        &self,
        current_task: &CurrentTask,
        file: &FileObject,
        data: &mut dyn InputBuffer,
    ) -> Result<usize, Errno> {
        let avail = data.available();
        let (actor, mut permit) = loop {
            let actor = self.wait_until_online(current_task, file)?;
            if avail == 0 {
                return Ok(0);
            }
            if file.flags().contains(OpenFlags::NONBLOCK) {
                match actor.tx_budget.try_acquire(avail) {
                    Ok(permit) => break (actor, permit),
                    Err(AcquirePermitError::Full) => return error!(EAGAIN),
                    Err(AcquirePermitError::Closed) => return error!(ESHUTDOWN),
                }
            }
            let waiter = Waiter::new();
            match actor.tx_budget.try_acquire_or_register_waiter(avail, &waiter) {
                Ok(permit) => break (actor, permit),
                Err(AcquirePermitError::Closed) => return error!(ESHUTDOWN),
                Err(AcquirePermitError::Full) => {
                    drop(actor);
                    waiter.wait(current_task)?;
                }
            }
        };

        let bytes = data.read_all().map_err(|err| {
            log_warn!(
                "FunctionFsInputEndpoint (ep2 bulk IN) input buffer read failed for task {} (pid {}): {err}",
                current_task.command(),
                current_task.get_pid()
            );
            err
        })?;
        if bytes.is_empty() {
            return Ok(0);
        }
        permit.update_bytes(bytes.len());

        let pending = Arc::<PendingResult<usize>>::default();
        let guard = pending.event.begin_wait();
        let pending_clone = Arc::clone(&pending);
        let cancel_wake_tx = actor.cancel_wake_tx.clone();
        let (req, cancelled) = WriteRequest::new(
            bytes,
            AsyncWriteCompleter::new(move |res| {
                let _ = pending_clone.try_deliver(res);
            }),
            Some(permit),
        );
        if let Err(err) = actor.write_tx.try_send(req) {
            err.into_inner().disarm();
            return error!(ESHUTDOWN);
        }
        drop(actor);

        let wait_result = current_task.block_until(guard, zx::MonotonicInstant::INFINITE);
        if wait_result.is_err() {
            cancelled.store(true, Ordering::Release);
            let _ = cancel_wake_tx.try_send(());
        }
        pending.take_or_cancel(wait_result)
    }

    fn async_write(
        &self,
        current_task: &CurrentTask,
        file: &FileObject,
        data: &mut dyn InputBuffer,
        mut completer: AsyncWriteCompleter,
    ) -> Result<Option<AsyncIoCanceler>, Errno> {
        let actor = match self.lookup_async_actor(
            current_task,
            file,
            "FunctionFsRootDir::async_write (ep2 bulk IN)",
        ) {
            Ok(actor) => actor,
            Err(err) => {
                completer.disarm();
                return Err(err);
            }
        };

        let avail = data.available();
        if avail == 0 {
            if actor.write_tx.is_closed() {
                completer.disarm();
                return error!(ESHUTDOWN);
            }
            completer.complete(Ok(0));
            return Ok(Some(AsyncIoCanceler::new(|| {})));
        }

        let mut permit = match actor.tx_budget.try_acquire(avail) {
            Ok(permit) => permit,
            Err(AcquirePermitError::Closed) => {
                completer.disarm();
                return error!(ESHUTDOWN);
            }
            Err(AcquirePermitError::Full) => {
                completer.disarm();
                return if file.flags().contains(OpenFlags::NONBLOCK) {
                    error!(EAGAIN)
                } else {
                    Ok(None)
                };
            }
        };

        let bytes = match data.read_all() {
            Ok(b) => b,
            Err(err) => {
                log_warn!(
                    "FunctionFsInputEndpoint (ep2 bulk IN) input buffer read failed for task {} (pid {}): {err}",
                    current_task.command(),
                    current_task.get_pid()
                );
                drop(permit);
                completer.disarm();
                return Err(err);
            }
        };
        if bytes.is_empty() {
            drop(permit);
            completer.complete(Ok(0));
            return Ok(Some(AsyncIoCanceler::new(|| {})));
        }
        permit.update_bytes(bytes.len());

        let cancel_wake_tx = actor.cancel_wake_tx.clone();
        let (req, cancelled) = WriteRequest::new(bytes, completer, Some(permit));
        if let Err(err) = actor.write_tx.try_send(req) {
            err.into_inner().disarm();
            return error!(ESHUTDOWN);
        }
        Ok(Some(AsyncIoCanceler::new(move || {
            cancelled.store(true, Ordering::Release);
            let _ = cancel_wake_tx.try_send(());
        })))
    }

    fn read(
        &self,
        current_task: &CurrentTask,
        file: &FileObject,
        data: &mut dyn OutputBuffer,
    ) -> Result<usize, Errno> {
        let actor = self.wait_until_online(current_task, file)?;
        let max_len = data.available().min(BULK_PIPELINE_DEPTH * BULK_RX_SG_SLOT_SIZE);
        if max_len == 0 {
            return Ok(0);
        }

        let pending = Arc::<PendingResult<Vec<u8>>>::default();
        let guard = pending.event.begin_wait();
        let pending_clone = Arc::clone(&pending);
        let cancel_wake_tx = actor.cancel_wake_tx.clone();
        let (req, cancelled) = ReadRequest::new(
            max_len,
            AsyncReadCompleter::new(move |res| match res {
                Ok(writer) => {
                    let _ = pending_clone.try_deliver_with(|| {
                        let mut buf = BoundedVecOutputBuffer::new(max_len);
                        let n = writer(&mut buf)?;
                        let mut bytes = buf.into_vec();
                        bytes.truncate(n);
                        Ok(bytes)
                    });
                }
                Err(err) => {
                    let _ = pending_clone.try_deliver(Err(err));
                }
            }),
        );
        if let Err(err) = actor.read_tx.try_send(req) {
            err.into_inner().disarm();
            return error!(ESHUTDOWN);
        }
        drop(actor);

        let wait_result = current_task.block_until(guard, zx::MonotonicInstant::INFINITE);
        if wait_result.is_err() {
            cancelled.store(true, Ordering::Release);
            let _ = cancel_wake_tx.try_send(());
        }
        let bytes = pending.take_or_cancel(wait_result)?;
        data.write(&bytes).map_err(|err| {
            log_warn!(
                "FunctionFsOutputFileObject (ep1 bulk OUT) output buffer write failed for task {} (pid {}): {err}",
                current_task.command(),
                current_task.get_pid()
            );
            err
        })
    }

    fn async_read(
        &self,
        current_task: &CurrentTask,
        file: &FileObject,
        max_len: usize,
        mut completer: AsyncReadCompleter,
    ) -> Result<Option<AsyncIoCanceler>, Errno> {
        let actor = match self.lookup_async_actor(
            current_task,
            file,
            "FunctionFsRootDir::async_read (ep1 bulk OUT)",
        ) {
            Ok(actor) => actor,
            Err(err) => {
                completer.disarm();
                return Err(err);
            }
        };

        let cancel_wake_tx = actor.cancel_wake_tx.clone();
        let (req, cancelled) = ReadRequest::new(max_len, completer);
        if let Err(err) = actor.read_tx.try_send(req) {
            err.into_inner().disarm();
            return error!(ESHUTDOWN);
        }
        Ok(Some(AsyncIoCanceler::new(move || {
            cancelled.store(true, Ordering::Release);
            let _ = cancel_wake_tx.try_send(());
        })))
    }
}

impl FsNodeOps for FunctionFsRootDir {
    fs_node_impl_dir_readonly!();

    fn create_file_ops(
        &self,
        _node: &FsNode,
        _current_task: &CurrentTask,
        _flags: OpenFlags,
    ) -> Result<Box<dyn FileOps>, Errno> {
        let mut entries = vec![];
        entries.push(VecDirectoryEntry {
            entry_type: DirectoryEntryType::REG,
            name: CONTROL_ENDPOINT.into(),
            inode: Some(CONTROL_ENDPOINT_NODE_ID),
        });

        let state = self.state.lock();
        if state.has_input_output_endpoints {
            entries.push(VecDirectoryEntry {
                entry_type: DirectoryEntryType::REG,
                name: INPUT_ENDPOINT.into(),
                inode: Some(INPUT_ENDPOINT_NODE_ID),
            });
            entries.push(VecDirectoryEntry {
                entry_type: DirectoryEntryType::REG,
                name: OUTPUT_ENDPOINT.into(),
                inode: Some(OUTPUT_ENDPOINT_NODE_ID),
            });
        }

        Ok(VecDirectory::new_file(entries))
    }

    fn lookup(
        &self,
        entry: &DirEntry,
        _current_task: &CurrentTask,
        name: &FsStr,
    ) -> Result<starnix_core::vfs::FsNodeHandle, Errno> {
        let name = std::str::from_utf8(name).map_err(|_| errno!(ENOENT))?;
        let cred = entry.node.info().cred();
        match name {
            CONTROL_ENDPOINT => Ok(entry.node.fs().create_node(
                CONTROL_ENDPOINT_NODE_ID,
                FunctionFsControlEndpoint,
                FsNodeInfo::new(mode!(IFREG, 0o600), cred),
            )),
            OUTPUT_ENDPOINT => Ok(entry.node.fs().create_node(
                OUTPUT_ENDPOINT_NODE_ID,
                FunctionFsOutputEndpoint,
                FsNodeInfo::new(mode!(IFREG, 0o600), cred),
            )),
            INPUT_ENDPOINT => Ok(entry.node.fs().create_node(
                INPUT_ENDPOINT_NODE_ID,
                FunctionFsInputEndpoint,
                FsNodeInfo::new(mode!(IFREG, 0o600), cred),
            )),
            _ => error!(ENOENT),
        }
    }
}

// FunctionFS Control Endpoint is both readable and writable.
// Clients should write USB descriptors to the endpoint to setup the USB connection.
// Clients can read `usb_functionfs_event`s to know about the USB connection state.
struct FunctionFsControlEndpoint;

impl FsNodeOps for FunctionFsControlEndpoint {
    fs_node_impl_not_dir!();

    fn create_file_ops(
        &self,
        node: &FsNode,
        _current_task: &CurrentTask,
        _flags: OpenFlags,
    ) -> Result<Box<dyn FileOps>, Errno> {
        let fs = node.fs();
        let rootdir = FunctionFsRootDir::from_fs(&fs);
        rootdir.on_control_opened();
        Ok(Box::new(FunctionFsControlEndpoint))
    }
}

impl FileOps for FunctionFsControlEndpoint {
    fileops_impl_seekless!();
    fileops_impl_noop_sync!();

    fn close(self: Box<Self>, file: &FileObjectState, _current_task: &CurrentTask) {
        let rootdir = FunctionFsRootDir::from_fs(&file.fs);
        rootdir.on_control_closed();
    }

    fn read(
        &self,
        file: &FileObject,
        _current_task: &CurrentTask,
        _offset: usize,
        data: &mut dyn OutputBuffer,
    ) -> Result<usize, Errno> {
        // The control endpoint does not currently implement blocking read.
        // ADB would only read from this endpoint after polling it.
        track_stub!(
            TODO("https://fxbug.dev/329699340"),
            "FunctionFS blocking read on control endpoint"
        );

        let rootdir = FunctionFsRootDir::from_file(file);

        let mut state = rootdir.state.lock();
        if !state.event_queue.is_empty() {
            if data.available() < std::mem::size_of::<usb_functionfs_event>() {
                return error!(EINVAL);
            }
        } else {
            return error!(EAGAIN);
        }
        let front = state.event_queue.pop_front().expect("pop from non-empty event queue");
        data.write(front.as_bytes())
    }

    fn write(
        &self,
        file: &FileObject,
        current_task: &CurrentTask,
        _offset: usize,
        data: &mut dyn InputBuffer,
    ) -> Result<usize, Errno> {
        // The ADB driver creates and passes its own descriptors to the host system over the wire,
        // and so, Starnix does not need to parse the descriptors that Android sends.
        // Here we directly attempt to connect to the driver via FIDL, and create endpoints for data transfer.
        track_stub!(TODO("https://fxbug.dev/329699340"), "FunctionFS should parse descriptors");

        let rootdir = FunctionFsRootDir::from_file(file);
        rootdir.create_endpoints(current_task.kernel().deref())?;

        Ok(data.drain())
    }

    fn supports_epoll(&self) -> bool {
        true
    }

    fn wait_async(
        &self,
        file: &FileObject,
        _current_task: &CurrentTask,
        waiter: &Waiter,
        events: FdEvents,
        handler: EventHandler,
    ) -> Option<WaitCanceler> {
        let rootdir = FunctionFsRootDir::from_file(file);
        let state = rootdir.state.lock();
        Some(state.waiters.wait_async_fd_events(waiter, events, handler))
    }

    fn query_events(
        &self,
        file: &FileObject,
        _current_task: &CurrentTask,
    ) -> Result<FdEvents, Errno> {
        let rootdir = FunctionFsRootDir::from_file(file);
        if rootdir.available() > 0 { Ok(FdEvents::POLLIN) } else { Ok(FdEvents::empty()) }
    }
}

// FunctionFSInputEndpoint is device to host communication, a.k.a. the "IN" USB direction.
// This endpoint is writable, and not readable.
struct FunctionFsInputEndpoint;
impl FsNodeOps for FunctionFsInputEndpoint {
    fs_node_impl_not_dir!();

    fn create_file_ops(
        &self,
        node: &FsNode,
        _current_task: &CurrentTask,
        _flags: OpenFlags,
    ) -> Result<Box<dyn FileOps>, Errno> {
        FunctionFsRootDir::from_fs(&node.fs()).on_endpoint_opened();
        Ok(Box::new(FunctionFsInputEndpoint))
    }
}

impl FileOps for FunctionFsInputEndpoint {
    fileops_impl_seekless!();
    fileops_impl_noop_sync!();

    fn supports_async_io(&self) -> bool {
        true
    }

    fn close(self: Box<Self>, file: &FileObjectState, _current_task: &CurrentTask) {
        FunctionFsRootDir::from_fs(&file.fs).on_endpoint_closed();
    }

    fn read(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
        _offset: usize,
        _data: &mut dyn OutputBuffer,
    ) -> Result<usize, Errno> {
        error!(EINVAL)
    }

    fn write(
        &self,
        file: &FileObject,
        current_task: &CurrentTask,
        _offset: usize,
        data: &mut dyn InputBuffer,
    ) -> Result<usize, Errno> {
        FunctionFsRootDir::from_file(file).write(current_task, file, data)
    }

    fn async_write(
        &self,
        file: &FileObject,
        current_task: &CurrentTask,
        _offset: usize,
        data: &mut dyn InputBuffer,
        completer: AsyncWriteCompleter,
    ) -> Result<Option<AsyncIoCanceler>, Errno> {
        FunctionFsRootDir::from_file(file).async_write(current_task, file, data, completer)
    }
}

// FunctionFSOutputEndpoint is host to device communication, a.k.a. the "OUT" USB direction.
// This endpoint is readable, and not writable.
struct FunctionFsOutputEndpoint;
impl FsNodeOps for FunctionFsOutputEndpoint {
    fs_node_impl_not_dir!();

    fn create_file_ops(
        &self,
        node: &FsNode,
        _current_task: &CurrentTask,
        _flags: OpenFlags,
    ) -> Result<Box<dyn FileOps>, Errno> {
        FunctionFsRootDir::from_fs(&node.fs()).on_endpoint_opened();
        Ok(Box::new(FunctionFsOutputFileObject))
    }
}

struct FunctionFsOutputFileObject;

impl FileOps for FunctionFsOutputFileObject {
    fileops_impl_seekless!();
    fileops_impl_noop_sync!();

    fn supports_async_io(&self) -> bool {
        true
    }

    fn close(self: Box<Self>, file: &FileObjectState, _current_task: &CurrentTask) {
        FunctionFsRootDir::from_fs(&file.fs).on_endpoint_closed();
    }

    fn read(
        &self,
        file: &FileObject,
        current_task: &CurrentTask,
        _offset: usize,
        data: &mut dyn OutputBuffer,
    ) -> Result<usize, Errno> {
        FunctionFsRootDir::from_file(file).read(current_task, file, data)
    }

    fn async_read(
        &self,
        file: &FileObject,
        current_task: &CurrentTask,
        _offset: usize,
        max_len: usize,
        completer: AsyncReadCompleter,
    ) -> Result<Option<AsyncIoCanceler>, Errno> {
        FunctionFsRootDir::from_file(file).async_read(current_task, file, max_len, completer)
    }

    fn write(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
        _offset: usize,
        _data: &mut dyn InputBuffer,
    ) -> Result<usize, Errno> {
        error!(EINVAL)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adb_policy::tests::{make_adb_cnxn_header, make_adb_header};
    use crate::adb_policy::{
        EVENT_HOST_RECONNECTED_CNXN_IN_PLACE, EVENT_HOST_RECONNECTED_CNXN_TX_BUSY,
    };
    use crate::endpoint_actor::MAX_PENDING_TX_BYTES;
    use crate::slot_pool::tests::TestEndpoint;
    use diagnostics_assertions::{AnyProperty, TreeAssertion, assert_data_tree};
    use fidl::endpoints::RequestStream;
    use futures::future::Fuse;
    use starnix_core::vfs::{VecInputBuffer, VecOutputBuffer};
    use std::pin::pin;
    use std::task::Poll;

    const ADB_COMMAND_AUTH: u32 = u32::from_le_bytes(*b"AUTH");
    const ADB_COMMAND_WRTE: u32 = u32::from_le_bytes(*b"WRTE");

    async fn wait_pending<T>(pending: &Arc<PendingResult<T>>) {
        futures::future::poll_fn(|cx| {
            pending.waker.register(cx.waker());
            if pending.is_waiting() { std::task::Poll::Pending } else { std::task::Poll::Ready(()) }
        })
        .await;
    }

    fn enqueue_test_read(actor: &ActorHandle, max_len: usize) -> Arc<PendingResult<Vec<u8>>> {
        let pending = Arc::<PendingResult<Vec<u8>>>::default();
        let pending_clone = Arc::clone(&pending);
        let req = ReadRequest::new_unshared(
            max_len,
            AsyncReadCompleter::new(move |res| match res {
                Ok(writer) => {
                    let _ = pending_clone.try_deliver_with(|| {
                        let mut buf = BoundedVecOutputBuffer::new(max_len);
                        let n = writer(&mut buf)?;
                        let mut bytes = buf.into_vec();
                        bytes.truncate(n);
                        Ok(bytes)
                    });
                }
                Err(err) => {
                    let _ = pending_clone.try_deliver(Err(err));
                }
            }),
        );
        if let Err(err) = actor.read_tx.try_send(req) {
            err.into_inner().disarm();
            let _ = pending.try_deliver(error!(ESHUTDOWN));
        }
        pending
    }

    fn enqueue_test_write(actor: &ActorHandle, data: &[u8]) -> Arc<PendingResult<usize>> {
        let pending = Arc::<PendingResult<usize>>::default();
        let pending_clone = Arc::clone(&pending);
        let req = WriteRequest::new_unshared(
            data.to_vec(),
            AsyncWriteCompleter::new(move |res| {
                let _ = pending_clone.try_deliver(res);
            }),
        );
        if let Err(err) = actor.write_tx.try_send(req) {
            err.into_inner().disarm();
            let _ = pending.try_deliver(error!(ESHUTDOWN));
        }
        pending
    }

    fn setup_session_worker_harness() -> (
        inspect::Inspector,
        FunctionFsRootDir,
        fadb::DeviceProxy,
        fadb::DeviceRequestStream,
        async_channel::Receiver<()>,
    ) {
        let inspector = inspect::Inspector::default();
        let rootdir = FunctionFsRootDir::new(inspector.root());
        let (device_proxy, device_stream) =
            fidl::endpoints::create_proxy_and_stream::<fadb::DeviceMarker>();
        rootdir.on_control_opened();
        let session_wake_rx =
            rootdir.prepare_session().expect("expected initial session wake receiver");
        (inspector, rootdir, device_proxy, device_stream, session_wake_rx)
    }

    fn make_default_worker(
        rootdir: &FunctionFsRootDir,
        device_proxy: fadb::DeviceProxy,
        session_wake_rx: async_channel::Receiver<()>,
        enable_policy: bool,
    ) -> impl Future<Output = ()> + use<> {
        let worker_state = Arc::clone(&rootdir.state);
        let worker_stats = Arc::clone(&rootdir.stats);
        run_adb_sessions(
            session_wake_rx,
            move || start_adb_on_device(device_proxy.clone(), AdbProxyMode::None),
            || futures::future::ready(true),
            || futures::future::ready(Option::<futures::stream::Pending<()>>::None),
            move || if enable_policy { Some(AdbSessionPolicy::new()) } else { None },
            worker_state,
            worker_stats,
        )
    }

    #[fuchsia::test]
    async fn test_inspect_initial_hierarchy() {
        let inspector = inspect::Inspector::default();
        let _rootdir = FunctionFsRootDir::new(inspector.root());

        assert_data_tree!(inspector, root: {
            "usb-functionfs": {
                is_online: false,
                num_open_file_objects: 0u64,
                event_queue_depth: 0u64,
                has_input_output_endpoints: false,
                control_resets: 0u64,
                event_history: {},
                ep1_bulk_out: {
                    total_bytes_read: 0u64,
                    read_count: 0u64,
                    read_errors: 0u64,
                    buffer_overflow_errors: 0u64,
                },
                ep2_bulk_in: {
                    total_bytes_written: 0u64,
                    write_count: 0u64,
                    write_errors: 0u64,
                    dropped_stale_tx: 0u64,
                },
            }
        });
    }

    #[fuchsia::test]
    async fn test_control_endpoint_lifecycle_and_reset() {
        let inspector = inspect::Inspector::default();
        let rootdir = FunctionFsRootDir::new(inspector.root());

        // Open two control file objects.
        rootdir.on_control_opened();
        rootdir.on_control_opened();

        // Simulate active endpoints, online state, and a queued event before closing.
        {
            let mut state_locked = rootdir.state.lock();
            state_locked.has_input_output_endpoints = true;
            state_locked.is_online = true;
            state_locked.event_queue.push_back(usb_functionfs_event::default());
        }

        assert_data_tree!(inspector, root: {
            "usb-functionfs": contains {
                num_open_file_objects: 2u64,
                has_input_output_endpoints: true,
                is_online: true,
                event_queue_depth: 1u64,
                control_resets: 0u64,
                event_history: {
                    "0": {
                        "@time": AnyProperty,
                        event: "CONTROL_OPENED",
                    },
                    "1": {
                        "@time": AnyProperty,
                        event: "CONTROL_OPENED",
                    },
                },
            }
        });

        // Closing the first control file object decrements the count to 1 without resetting state.
        rootdir.on_control_closed();
        {
            let state_locked = rootdir.state.lock();
            assert_eq!(state_locked.num_open_file_objects, 1);
            assert!(state_locked.has_input_output_endpoints);
            assert!(state_locked.is_online);
            assert_eq!(state_locked.event_queue.len(), 1);
        }

        assert_data_tree!(inspector, root: {
            "usb-functionfs": contains {
                num_open_file_objects: 1u64,
                has_input_output_endpoints: true,
                is_online: true,
                event_queue_depth: 1u64,
                control_resets: 0u64,
                event_history: {
                    "0": {
                        "@time": AnyProperty,
                        event: "CONTROL_OPENED",
                    },
                    "1": {
                        "@time": AnyProperty,
                        event: "CONTROL_OPENED",
                    },
                    "2": {
                        "@time": AnyProperty,
                        event: "CONTROL_CLOSED",
                    },
                },
            }
        });

        // Closing the last control file object resets state and logs CONTROL_RESET.
        rootdir.on_control_closed();
        {
            let state_locked = rootdir.state.lock();
            assert_eq!(state_locked.num_open_file_objects, 0);
            assert!(!state_locked.has_input_output_endpoints);
            assert!(!state_locked.is_online);
            assert!(state_locked.event_queue.is_empty());
        }

        assert_data_tree!(inspector, root: {
            "usb-functionfs": contains {
                num_open_file_objects: 0u64,
                has_input_output_endpoints: false,
                is_online: false,
                event_queue_depth: 0u64,
                control_resets: 1u64,
                event_history: {
                    "0": {
                        "@time": AnyProperty,
                        event: "CONTROL_OPENED",
                    },
                    "1": {
                        "@time": AnyProperty,
                        event: "CONTROL_OPENED",
                    },
                    "2": {
                        "@time": AnyProperty,
                        event: "CONTROL_CLOSED",
                    },
                    "3": {
                        "@time": AnyProperty,
                        event: "CONTROL_CLOSED",
                    },
                    "4": {
                        "@time": AnyProperty,
                        event: "CONTROL_RESET",
                    },
                },
            }
        });
    }

    #[fuchsia::test]
    async fn test_event_history_ring_buffer_eviction() {
        let inspector = inspect::Inspector::default();
        let rootdir = FunctionFsRootDir::new(inspector.root());

        {
            let mut state = rootdir.state.lock();
            for i in 0..35 {
                state.record_event(format!("event_{i}"));
            }
        }

        let mut event_history_assertion = TreeAssertion::new("event_history", true);
        for i in 3..35 {
            let mut child = TreeAssertion::new(&i.to_string(), true);
            child.add_property_assertion("@time", Arc::new(AnyProperty));
            child.add_property_assertion("event", Arc::new(format!("event_{i}")));
            event_history_assertion.add_child_assertion(child);
        }

        assert_data_tree!(inspector, root: {
            "usb-functionfs": contains {
                event_history_assertion,
            }
        });
    }

    #[fuchsia::test]
    fn test_handle_adb_inspect_updates_and_error_filtering() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();

        let mut test_fut = pin!(async {
            let inspector = inspect::Inspector::default();
            let rootdir = FunctionFsRootDir::new(inspector.root());

            let (proxy, stream) =
                fidl::endpoints::create_proxy_and_stream::<fadb::UsbAdbImpl_Marker>();
            let (bulk_out_proxy, bulk_out_stream) =
                fidl::endpoints::create_proxy_and_stream::<fendpoint::EndpointMarker>();
            let (bulk_in_proxy, bulk_in_stream) =
                fidl::endpoints::create_proxy_and_stream::<fendpoint::EndpointMarker>();
            let mut bulk_out_ep = TestEndpoint::new(bulk_out_stream);
            let mut bulk_in_ep = TestEndpoint::new(bulk_in_stream);
            let (actor_handle, receivers) = ActorHandle::new_pair();

            // Simulate the BIND event and endpoints established by create_endpoints().
            {
                let mut state = rootdir.state.lock();
                state.has_input_output_endpoints = true;
                state.adb_actor = Some(actor_handle.clone());
                state.event_queue.push_back(usb_functionfs_event {
                    type_: usb_functionfs_event_type_FUNCTIONFS_BIND as u8,
                    ..Default::default()
                });
                state.record_event("BIND");
            }

            let mut next_session_fut: Fuse<futures::future::Pending<()>> = Fuse::terminated();
            let adb_fut = run_endpoint_actor(
                proxy,
                None,
                bulk_out_proxy,
                None,
                bulk_in_proxy,
                &receivers,
                &mut next_session_fut,
                Arc::clone(&rootdir.state),
                Arc::clone(&rootdir.stats),
                0,
                None,
            );

            let driver_fut = async move {
                futures::join!(bulk_out_ep.handle_init(), bulk_in_ep.handle_init());
                stream
                    .control_handle()
                    .send_on_status_changed(fadb::StatusFlags::ONLINE)
                    .expect("send ONLINE status");

                // 1. Successful RX read (4 bytes).
                let read_ok = enqueue_test_read(&actor_handle, 64);
                let rx_req1 = bulk_out_ep.next_queued_request().await;
                bulk_out_ep.write_request_data(&rx_req1, &[1, 2, 3, 4]);
                bulk_out_ep.complete(rx_req1, Ok(()), 4);
                wait_pending(&read_ok).await;

                // 2. Genuine driver error on RX (ZX_ERR_IO) -> increments read_errors.
                let read_io_err = enqueue_test_read(&actor_handle, 64);
                let rx_req2 = bulk_out_ep.next_queued_request().await;
                bulk_out_ep.complete(rx_req2, Err(zx::Status::IO), 0);
                wait_pending(&read_io_err).await;

                // 3. Shutdown errors on RX: IO_NOT_PRESENT parks while online, whereas
                // non-disconnect shutdown statuses (BAD_STATE, CANCELED, PEER_CLOSED) fail
                // immediately with ESHUTDOWN without incrementing read_errors.
                let mut read_shutdown_errs = Vec::new();
                let rx_io_not_present = enqueue_test_read(&actor_handle, 64);
                let rx_req_np = bulk_out_ep.next_queued_request().await;
                bulk_out_ep.complete(rx_req_np, Err(zx::Status::IO_NOT_PRESENT), 0);
                fasync::Timer::new(fasync::MonotonicInstant::after(zx::Duration::from_millis(1)))
                    .await;
                assert!(rx_io_not_present.is_waiting());
                read_shutdown_errs.push(rx_io_not_present);

                for status in [zx::Status::BAD_STATE, zx::Status::CANCELED, zx::Status::PEER_CLOSED]
                {
                    let pending = enqueue_test_read(&actor_handle, 64);
                    let rx_req = bulk_out_ep.next_queued_request().await;
                    bulk_out_ep.complete(rx_req, Err(status), 0);
                    wait_pending(&pending).await;
                    read_shutdown_errs.push(pending);
                }
                wait_pending(&read_shutdown_errs[0]).await;

                // 4. Successful TX write (5 bytes).
                let write_ok = enqueue_test_write(&actor_handle, &[10, 20, 30, 40, 50]);
                let tx_req1 = bulk_in_ep.next_queued_request().await;
                assert_eq!(bulk_in_ep.read_request_data(&tx_req1), vec![10, 20, 30, 40, 50]);
                bulk_in_ep.complete(tx_req1, Ok(()), 5);
                wait_pending(&write_ok).await;

                // 5. Genuine driver error on TX (ZX_ERR_IO) -> increments write_errors.
                let write_io_err = enqueue_test_write(&actor_handle, &[1, 2]);
                let tx_req2 = bulk_in_ep.next_queued_request().await;
                bulk_in_ep.complete(tx_req2, Err(zx::Status::IO), 0);
                wait_pending(&write_io_err).await;

                // 6. Shutdown errors on TX: IO_NOT_PRESENT parks while online, whereas
                // non-disconnect shutdown statuses (BAD_STATE, CANCELED, PEER_CLOSED) fail
                // immediately with ESHUTDOWN without incrementing write_errors. Queue all 4 before
                // completing so each status is delivered to an in-flight slot before tx halts.
                let shutdown_statuses = [
                    zx::Status::IO_NOT_PRESENT,
                    zx::Status::BAD_STATE,
                    zx::Status::CANCELED,
                    zx::Status::PEER_CLOSED,
                ];
                let write_shutdown_errs: Vec<_> = shutdown_statuses
                    .iter()
                    .map(|_| enqueue_test_write(&actor_handle, &[1]))
                    .collect();
                let mut tx_reqs = Vec::with_capacity(shutdown_statuses.len());
                for _ in &shutdown_statuses {
                    tx_reqs.push(bulk_in_ep.next_queued_request().await);
                }
                let mut tx_reqs_iter = tx_reqs.into_iter();
                bulk_in_ep.complete(
                    tx_reqs_iter.next().expect("tx_req 0"),
                    Err(zx::Status::IO_NOT_PRESENT),
                    0,
                );
                fasync::Timer::new(fasync::MonotonicInstant::after(zx::Duration::from_millis(1)))
                    .await;
                assert!(write_shutdown_errs[0].is_waiting());

                for (tx_req, status) in tx_reqs_iter.zip(&shutdown_statuses[1..]) {
                    bulk_in_ep.complete(tx_req, Err(*status), 0);
                }
                for pending in &write_shutdown_errs {
                    wait_pending(pending).await;
                }

                stream
                    .control_handle()
                    .send_on_status_changed(fadb::StatusFlags::empty())
                    .expect("send offline status");

                drop(stream);
                drop(bulk_out_ep);
                drop(bulk_in_ep);

                (
                    read_ok,
                    read_io_err,
                    read_shutdown_errs,
                    write_ok,
                    write_io_err,
                    write_shutdown_errs,
                    actor_handle,
                )
            };

            let (
                (),
                (
                    read_ok,
                    read_io_err,
                    read_shutdown_errs,
                    write_ok,
                    write_io_err,
                    write_shutdown_errs,
                    actor_handle,
                ),
            ) = futures::join!(adb_fut, driver_fut);

            // 7. Closed actor channels -> must return ESHUTDOWN and NOT increment error counters.
            let read_closed = enqueue_test_read(&actor_handle, 64);
            let write_closed = enqueue_test_write(&actor_handle, &[9]);

            assert_eq!(read_ok.take_or_cancel(Ok(())), Ok(vec![1, 2, 3, 4]));
            assert_eq!(read_io_err.take_or_cancel(Ok(())), error!(EINVAL));
            for pending in read_shutdown_errs {
                assert_eq!(pending.take_or_cancel(Ok(())), error!(ESHUTDOWN));
            }
            assert_eq!(write_ok.take_or_cancel(Ok(())), Ok(5));
            assert_eq!(write_io_err.take_or_cancel(Ok(())), error!(EINVAL));
            for pending in write_shutdown_errs {
                assert_eq!(pending.take_or_cancel(Ok(())), error!(ESHUTDOWN));
            }
            assert_eq!(read_closed.take_or_cancel(Ok(())), error!(ESHUTDOWN));
            assert_eq!(write_closed.take_or_cancel(Ok(())), error!(ESHUTDOWN));

            assert_data_tree!(inspector, root: {
                "usb-functionfs": {
                    is_online: false,
                    num_open_file_objects: 0u64,
                    event_queue_depth: 4u64,
                    has_input_output_endpoints: false,
                    control_resets: 0u64,
                    event_history: {
                        "0": {
                            "@time": AnyProperty,
                            event: "BIND",
                        },
                        "1": {
                            "@time": AnyProperty,
                            event: "ENABLE",
                        },
                        "2": {
                            "@time": AnyProperty,
                            event: "DISABLE",
                        },
                        "3": {
                            "@time": AnyProperty,
                            event: "UNBIND",
                        },
                    },
                    ep1_bulk_out: {
                        total_bytes_read: 4u64,
                        read_count: 1u64,
                        read_errors: 1u64,
                        buffer_overflow_errors: 0u64,
                    },
                    ep2_bulk_in: {
                        total_bytes_written: 5u64,
                        write_count: 1u64,
                        write_errors: 1u64,
                        dropped_stale_tx: 0u64,
                    },
                }
            });
        });

        while exec.run_until_stalled(&mut test_fut).is_pending() {
            assert!(exec.wake_next_timer().is_some(), "Executor stalled with no pending timers");
        }
    }

    #[fuchsia::test]
    fn test_stale_session_stream_closure_does_not_inject_unbind() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();

        let mut test_fut = pin!(async {
            let inspector = inspect::Inspector::default();
            let rootdir = FunctionFsRootDir::new(inspector.root());

            let (proxy1, stream1) =
                fidl::endpoints::create_proxy_and_stream::<fadb::UsbAdbImpl_Marker>();
            let (bulk_out_proxy1, bulk_out_stream1) =
                fidl::endpoints::create_proxy_and_stream::<fendpoint::EndpointMarker>();
            let (bulk_in_proxy1, bulk_in_stream1) =
                fidl::endpoints::create_proxy_and_stream::<fendpoint::EndpointMarker>();
            let (actor1, receivers1) = ActorHandle::new_pair();

            rootdir.state.lock().session_id = 1;
            rootdir.state.lock().is_online = true;

            let mut next_session_fut1: Fuse<futures::future::Pending<()>> = Fuse::terminated();
            let adb_fut1 = run_endpoint_actor(
                proxy1,
                None,
                bulk_out_proxy1,
                None,
                bulk_in_proxy1,
                &receivers1,
                &mut next_session_fut1,
                Arc::clone(&rootdir.state),
                Arc::clone(&rootdir.stats),
                1,
                None,
            );

            // Simulate opening session 2 while session 1's async task is still running.
            let (actor2, receivers2) = ActorHandle::new_pair();
            {
                let mut state = rootdir.state.lock();
                state.session_id = 2;
                state.is_online = true;
                state.adb_actor = Some(actor2);
                state.event_queue.clear();
            }

            actor1.close();
            drop(stream1);
            drop(bulk_out_stream1);
            drop(bulk_in_stream1);

            adb_fut1.await;

            // Verify that the stale stream1 did NOT set is_online to false, close session 2's
            // adb_actor, or push UNBIND into session 2's event queue.
            let state = rootdir.state.lock();
            assert!(state.is_online, "Stale session termination must not set is_online to false");
            assert!(
                state.adb_actor.is_some() && !receivers2.closed_rx.is_closed(),
                "Stale session termination must not close the active session's adb_actor"
            );
            assert!(
                state.event_queue.is_empty(),
                "Stale session termination must not push UNBIND into the active session queue"
            );
        });

        while exec.run_until_stalled(&mut test_fut).is_pending() {
            assert!(exec.wake_next_timer().is_some(), "Executor stalled with no pending timers");
        }
    }

    #[fuchsia::test]
    fn test_stale_session_status_changed_is_ignored() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();

        let mut test_fut = pin!(async {
            let inspector = inspect::Inspector::default();
            let rootdir = FunctionFsRootDir::new(inspector.root());

            let (proxy1, stream1) =
                fidl::endpoints::create_proxy_and_stream::<fadb::UsbAdbImpl_Marker>();
            let (bulk_out_proxy1, bulk_out_stream1) =
                fidl::endpoints::create_proxy_and_stream::<fendpoint::EndpointMarker>();
            let (bulk_in_proxy1, bulk_in_stream1) =
                fidl::endpoints::create_proxy_and_stream::<fendpoint::EndpointMarker>();
            let mut bulk_out_ep1 = TestEndpoint::new(bulk_out_stream1);
            let mut bulk_in_ep1 = TestEndpoint::new(bulk_in_stream1);
            let (actor1, receivers1) = ActorHandle::new_pair();

            rootdir.state.lock().session_id = 1;

            let mut next_session_fut1: Fuse<futures::future::Pending<()>> = Fuse::terminated();
            let adb_fut1 = run_endpoint_actor(
                proxy1,
                None,
                bulk_out_proxy1,
                None,
                bulk_in_proxy1,
                &receivers1,
                &mut next_session_fut1,
                Arc::clone(&rootdir.state),
                Arc::clone(&rootdir.stats),
                1,
                None,
            );

            let driver_state = Arc::clone(&rootdir.state);
            let driver_fut = async move {
                futures::join!(bulk_out_ep1.handle_init(), bulk_in_ep1.handle_init());
                // Advance session_id to 2 before sending event from stream1.
                {
                    let mut state = driver_state.lock();
                    state.session_id = 2;
                    state.is_online = true;
                    state.event_queue.clear();
                }

                // Send OnStatusChanged on the stale stream1.
                stream1
                    .control_handle()
                    .send_on_status_changed(fadb::StatusFlags::empty())
                    .expect("send offline status");

                actor1.close();
                drop(stream1);
                drop(bulk_out_ep1);
                drop(bulk_in_ep1);
            };

            futures::join!(adb_fut1, driver_fut);

            let state = rootdir.state.lock();
            assert!(state.is_online, "Stale status change must not overwrite is_online");
            assert!(
                state.event_queue.is_empty(),
                "Stale status change must not push events to active session"
            );
        });

        while exec.run_until_stalled(&mut test_fut).is_pending() {
            assert!(exec.wake_next_timer().is_some(), "Executor stalled with no pending timers");
        }
    }

    #[fuchsia::test]
    fn test_unbind_clears_endpoints_and_channels() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();

        let mut test_fut = pin!(async {
            let inspector = inspect::Inspector::default();
            let rootdir = FunctionFsRootDir::new(inspector.root());

            let (proxy, stream) =
                fidl::endpoints::create_proxy_and_stream::<fadb::UsbAdbImpl_Marker>();
            let (bulk_out_proxy, bulk_out_stream) =
                fidl::endpoints::create_proxy_and_stream::<fendpoint::EndpointMarker>();
            let (bulk_in_proxy, bulk_in_stream) =
                fidl::endpoints::create_proxy_and_stream::<fendpoint::EndpointMarker>();
            let (actor_handle, receivers) = ActorHandle::new_pair();

            {
                let mut state = rootdir.state.lock();
                state.session_id = 1;
                state.has_input_output_endpoints = true;
                state.adb_actor = Some(actor_handle);
                state.event_queue.push_back(usb_functionfs_event {
                    type_: usb_functionfs_event_type_FUNCTIONFS_BIND as u8,
                    ..Default::default()
                });
                state.record_event("BIND");
            }

            // Drop the driver streams to simulate USB driver unbind (e.g. role switch to Host mode).
            drop(stream);
            drop(bulk_out_stream);
            drop(bulk_in_stream);

            let mut next_session_fut: Fuse<futures::future::Pending<()>> = Fuse::terminated();
            run_endpoint_actor(
                proxy,
                None,
                bulk_out_proxy,
                None,
                bulk_in_proxy,
                &receivers,
                &mut next_session_fut,
                Arc::clone(&rootdir.state),
                Arc::clone(&rootdir.stats),
                1,
                None,
            )
            .await;

            let state = rootdir.state.lock();
            assert!(!state.is_online);
            assert!(
                state.adb_actor.is_none() && receivers.closed_rx.is_closed(),
                "UNBIND must close and clear adb_actor for the active session"
            );
            assert!(
                !state.has_input_output_endpoints,
                "UNBIND must clear has_input_output_endpoints so wait_until_online aborts"
            );
            let events: Vec<u8> = state.event_queue.iter().map(|e| e.type_).collect();
            assert_eq!(
                events,
                vec![
                    usb_functionfs_event_type_FUNCTIONFS_BIND as u8,
                    usb_functionfs_event_type_FUNCTIONFS_UNBIND as u8,
                ],
                "Exactly one BIND and one UNBIND event should be queued"
            );
        });

        while exec.run_until_stalled(&mut test_fut).is_pending() {
            assert!(exec.wake_next_timer().is_some(), "Executor stalled with no pending timers");
        }
    }

    #[fuchsia::test]
    async fn test_create_endpoints_without_hardware_service() {
        starnix_core::testing::spawn_kernel_and_run_sync(|current_task| {
            let inspector = inspect::Inspector::default();
            let rootdir = FunctionFsRootDir::new(inspector.root());

            let result = rootdir.create_endpoints(current_task.kernel());
            assert_eq!(result, Ok(()));
            assert!(rootdir.state.lock().has_input_output_endpoints);
            assert!(rootdir.state.lock().adb_actor.is_some());
            assert!(rootdir.state.lock().session_wake_tx.is_some());
            assert_eq!(
                rootdir.state.lock().event_queue.front().map(|e| e.type_),
                Some(usb_functionfs_event_type_FUNCTIONFS_BIND as u8)
            );
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_connect_to_device_without_hardware_service() {
        let result = connect_to_device(AdbProxyMode::None).await;
        assert!(result.is_err());
    }

    #[fuchsia::test]
    fn test_on_control_closed_signals_session_closed_without_blocking() {
        let inspector = inspect::Inspector::default();
        let rootdir = FunctionFsRootDir::new(inspector.root());

        let (actor, receivers) = ActorHandle::new_pair();
        {
            let mut state = rootdir.state.lock();
            state.num_open_file_objects = 1;
            state.has_input_output_endpoints = true;
            state.adb_actor = Some(actor);
        }

        rootdir.on_control_closed();

        let state = rootdir.state.lock();
        assert_eq!(state.num_open_file_objects, 0);
        assert!(state.adb_actor.is_none());
        assert!(receivers.closed_rx.is_closed());
        assert!(receivers.read_rx.is_closed());
        assert!(receivers.write_rx.is_closed());
    }

    struct StartedDeviceHandles {
        adb_stream: fadb::UsbAdbImpl_RequestStream,
        bulk_out_ep: TestEndpoint,
        bulk_in_ep: TestEndpoint,
    }

    fn accept_start_adb_and_init(
        exec: &mut fasync::TestExecutor,
        worker_fut: &mut std::pin::Pin<&mut impl std::future::Future<Output = ()>>,
        device_stream: &mut fadb::DeviceRequestStream,
    ) -> StartedDeviceHandles {
        let _ = exec.run_until_stalled(worker_fut);
        let (adb_stream, mut bulk_out_ep, mut bulk_in_ep) =
            match exec.run_until_stalled(&mut pin!(device_stream.next())) {
                std::task::Poll::Ready(Some(Ok(fadb::DeviceRequest::StartAdb {
                    interface,
                    bulk_out,
                    bulk_in,
                    responder,
                }))) => {
                    responder.send(Ok(())).expect("reply StartAdb");
                    (
                        interface.into_stream(),
                        TestEndpoint::new(bulk_out.expect("bulk_out").into_stream()),
                        TestEndpoint::new(bulk_in.expect("bulk_in").into_stream()),
                    )
                }
                other => panic!("Expected StartAdb request, got {other:?}"),
            };

        {
            let mut init_fut = pin!(async {
                futures::join!(bulk_out_ep.handle_init(), bulk_in_ep.handle_init());
            });
            loop {
                let _ = exec.run_until_stalled(worker_fut);
                if exec.run_until_stalled(&mut init_fut).is_ready() {
                    break;
                }
            }
            let _ = exec.run_until_stalled(worker_fut);
        }

        StartedDeviceHandles { adb_stream, bulk_out_ep, bulk_in_ep }
    }

    #[fuchsia::test]
    fn test_sequential_sessions_serialize_stop_adb_before_next_start_adb() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();

        let mut test_fut = pin!(async {
            let (_inspector, rootdir, device_proxy, mut device_stream, session_wake_rx) =
                setup_session_worker_harness();
            let session1_id = rootdir.state.lock().session_id;
            assert!(rootdir.prepare_session().is_none());
            assert_eq!(rootdir.state.lock().session_id, session1_id);

            let worker_fut = make_default_worker(&rootdir, device_proxy, session_wake_rx, true);

            let driver_fut = async move {
                // 1. Session 1 calls StartAdb and initializes bulk endpoint slot pools.
                let (adb_stream1, mut bulk_out_ep1, mut bulk_in_ep1) =
                    match device_stream.next().await {
                        Some(Ok(fadb::DeviceRequest::StartAdb {
                            interface,
                            bulk_out,
                            bulk_in,
                            responder,
                        })) => {
                            responder.send(Ok(())).expect("send StartAdb #1 Ok");
                            (
                                interface.into_stream(),
                                TestEndpoint::new(bulk_out.expect("bulk_out").into_stream()),
                                TestEndpoint::new(bulk_in.expect("bulk_in").into_stream()),
                            )
                        }
                        other => panic!("Expected StartAdb #1, got {other:?}"),
                    };
                futures::join!(bulk_out_ep1.handle_init(), bulk_in_ep1.handle_init());

                adb_stream1
                    .control_handle()
                    .send_on_status_changed(fadb::StatusFlags::ONLINE)
                    .expect("send ONLINE #1");
                let _ = bulk_out_ep1.next_queued_batch().await;
                assert!(rootdir.state.lock().is_online);

                // Queue farewell TX on Session 1 and immediately close Session 1 (`adb root`).
                let actor1 = rootdir.state.lock().adb_actor.clone().expect("session 1 actor");
                let farewell = enqueue_test_write(&actor1, b"restarting");
                drop(actor1);
                rootdir.on_control_closed();

                // Farewell TX must be queued on bulk_in and StopAdb must wait until it completes.
                let tx_req = bulk_in_ep1.next_queued_request().await;
                assert_eq!(bulk_in_ep1.read_request_data(&tx_req), b"restarting");
                assert!(device_stream.next().now_or_never().is_none());
                bulk_in_ep1.complete(tx_req, Ok(()), b"restarting".len() as u64);

                // StopAdb #1 arrives without needing any timer expiration, after farewell write
                // wire completion.
                let stop_responder1 = match device_stream.next().await {
                    Some(Ok(fadb::DeviceRequest::StopAdb { responder })) => responder,
                    other => panic!("Expected StopAdb #1, got {other:?}"),
                };
                assert_eq!(farewell.take_or_cancel(Ok(())), Ok(b"restarting".len()));

                // Open Session 2 while StopAdb #1 is still in flight in the driver.
                rootdir.on_control_opened();
                assert!(
                    rootdir.prepare_session().is_none(),
                    "existing session worker must be reused"
                );
                assert!(rootdir.state.lock().pending_session.is_some());

                // Yield so worker_fut is polled after Session 2 is enqueued; StartAdb #2 must NOT
                // arrive before StopAdb #1 completes.
                fasync::Task::local(async {}).await;
                assert!(device_stream.next().now_or_never().is_none());

                // Completing StopAdb #1 immediately unblocks StartAdb #2.
                stop_responder1.send(Ok(())).expect("send StopAdb #1 Ok");
                let (_adb_stream2, _bulk_out2, _bulk_in2) = match device_stream.next().await {
                    Some(Ok(fadb::DeviceRequest::StartAdb {
                        interface,
                        bulk_out,
                        bulk_in,
                        responder,
                    })) => {
                        responder.send(Ok(())).expect("send StartAdb #2 Ok");
                        (interface.into_stream(), bulk_out, bulk_in)
                    }
                    other => panic!("Expected StartAdb #2, got {other:?}"),
                };

                // Close Session 2 and drop rootdir so worker_fut exits cleanly.
                rootdir.on_control_closed();
                match device_stream.next().await {
                    Some(Ok(fadb::DeviceRequest::StopAdb { responder })) => {
                        responder.send(Ok(())).expect("send StopAdb #2 Ok");
                    }
                    other => panic!("Expected StopAdb #2, got {other:?}"),
                }
                drop(rootdir);
            };

            futures::join!(worker_fut, driver_fut);
        });

        assert!(
            exec.run_until_stalled(&mut test_fut).is_ready(),
            "Sequential StopAdb -> StartAdb handoff must complete without waiting on any timer"
        );
    }

    #[fuchsia::test]
    fn test_session_closed_during_start_adb_still_calls_stop_adb() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        let (_inspector, rootdir, device_proxy, mut device_stream, session_wake_rx) =
            setup_session_worker_harness();
        let mut worker_fut =
            pin!(make_default_worker(&rootdir, device_proxy, session_wake_rx, true));

        assert!(exec.run_until_stalled(&mut worker_fut).is_pending());
        let start_responder = match exec.run_until_stalled(&mut device_stream.next()) {
            Poll::Ready(Some(Ok(fadb::DeviceRequest::StartAdb { responder, .. }))) => responder,
            other => panic!("Expected StartAdb, got {other:?}"),
        };

        // Close the session while StartAdb is still in flight.
        rootdir.on_control_closed();
        start_responder.send(Ok(())).expect("complete StartAdb Ok");

        assert!(exec.run_until_stalled(&mut worker_fut).is_pending());
        match exec.run_until_stalled(&mut device_stream.next()) {
            Poll::Ready(Some(Ok(fadb::DeviceRequest::StopAdb { responder }))) => {
                responder.send(Ok(())).expect("send StopAdb Ok");
            }
            other => panic!("Expected StopAdb after closed StartAdb, got {other:?}"),
        }

        drop(rootdir);
        assert!(exec.run_until_stalled(&mut worker_fut).is_ready());
    }

    #[fuchsia::test]
    fn test_stop_adb_bounded_times_out_after_5s_and_unblocks_next_session() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(0));

        let (_inspector, rootdir, device_proxy, mut device_stream, session_wake_rx) =
            setup_session_worker_harness();
        let mut worker_fut =
            pin!(make_default_worker(&rootdir, device_proxy, session_wake_rx, true));

        let _ = exec.run_until_stalled(&mut worker_fut);
        let (_adb_stream1, _bulk_out1, _bulk_in1) =
            match exec.run_until_stalled(&mut device_stream.next()) {
                Poll::Ready(Some(Ok(fadb::DeviceRequest::StartAdb {
                    interface,
                    bulk_out,
                    bulk_in,
                    responder,
                }))) => {
                    responder.send(Ok(())).expect("send StartAdb #1 Ok");
                    (interface.into_stream(), bulk_out, bulk_in)
                }
                other => panic!("Expected StartAdb #1, got {other:?}"),
            };
        let _ = exec.run_until_stalled(&mut worker_fut);

        // Close Session 1 and immediately enqueue Session 2.
        rootdir.on_control_closed();
        rootdir.on_control_opened();
        assert!(rootdir.prepare_session().is_none());
        assert!(rootdir.state.lock().pending_session.is_some());

        let _ = exec.run_until_stalled(&mut worker_fut);
        let _hung_stop_responder = match exec.run_until_stalled(&mut device_stream.next()) {
            Poll::Ready(Some(Ok(fadb::DeviceRequest::StopAdb { responder }))) => responder,
            other => panic!("Expected StopAdb #1, got {other:?}"),
        };

        // At 4.9s, StopAdb #1 is still hung so StartAdb #2 must not have started.
        exec.set_fake_time(
            fasync::MonotonicInstant::from_nanos(0) + ADB_CONTROL_RPC_TIMEOUT
                - zx::MonotonicDuration::from_millis(100),
        );
        assert!(!exec.wake_expired_timers());
        let _ = exec.run_until_stalled(&mut worker_fut);
        assert!(exec.run_until_stalled(&mut device_stream.next()).is_pending());

        // At 5.0s, the 5-second StopAdb timeout fires and StartAdb #2 proceeds.
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(0) + ADB_CONTROL_RPC_TIMEOUT);
        assert!(exec.wake_expired_timers());
        let _ = exec.run_until_stalled(&mut worker_fut);
        match exec.run_until_stalled(&mut device_stream.next()) {
            Poll::Ready(Some(Ok(fadb::DeviceRequest::StartAdb { responder, .. }))) => {
                responder.send(Ok(())).expect("send StartAdb #2 Ok");
            }
            other => panic!("Expected StartAdb #2 after 5s StopAdb timeout, got {other:?}"),
        }
    }

    #[fuchsia::test]
    fn test_start_adb_times_out_after_5s_and_retries() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(0));

        let (_inspector, rootdir, device_proxy, mut device_stream, session_wake_rx) =
            setup_session_worker_harness();
        let mut worker_fut =
            pin!(make_default_worker(&rootdir, device_proxy, session_wake_rx, true));

        // StartAdb #1 hangs without replying.
        assert!(exec.run_until_stalled(&mut worker_fut).is_pending());
        let _hung_start_responder = match exec.run_until_stalled(&mut device_stream.next()) {
            Poll::Ready(Some(Ok(fadb::DeviceRequest::StartAdb { responder, .. }))) => responder,
            other => panic!("Expected StartAdb #1, got {other:?}"),
        };

        // Just before ADB_CONTROL_RPC_TIMEOUT, StartAdb #1 has not timed out yet.
        exec.set_fake_time(
            fasync::MonotonicInstant::from_nanos(0) + ADB_CONTROL_RPC_TIMEOUT
                - zx::MonotonicDuration::from_millis(100),
        );
        assert!(!exec.wake_expired_timers());
        assert!(exec.run_until_stalled(&mut worker_fut).is_pending());
        assert!(exec.run_until_stalled(&mut device_stream.next()).is_pending());

        // At ADB_CONTROL_RPC_TIMEOUT, StartAdb #1 times out and enters the 500ms retry delay.
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(0) + ADB_CONTROL_RPC_TIMEOUT);
        assert!(exec.wake_expired_timers());
        assert!(exec.run_until_stalled(&mut worker_fut).is_pending());
        assert!(exec.run_until_stalled(&mut device_stream.next()).is_pending());

        // After ADB_RECONNECT_RETRY_DELAY, StartAdb #2 is sent and succeeds.
        exec.set_fake_time(
            fasync::MonotonicInstant::from_nanos(0)
                + ADB_CONTROL_RPC_TIMEOUT
                + ADB_RECONNECT_RETRY_DELAY,
        );
        assert!(exec.wake_expired_timers());
        assert!(exec.run_until_stalled(&mut worker_fut).is_pending());
        match exec.run_until_stalled(&mut device_stream.next()) {
            Poll::Ready(Some(Ok(fadb::DeviceRequest::StartAdb { responder, .. }))) => {
                responder.send(Ok(())).expect("send StartAdb #2 Ok");
            }
            other => panic!("Expected StartAdb #2 after timeout + retry delay, got {other:?}"),
        }

        drop(rootdir);
        assert!(exec.run_until_stalled(&mut worker_fut).is_pending());
        match exec.run_until_stalled(&mut device_stream.next()) {
            Poll::Ready(Some(Ok(fadb::DeviceRequest::StopAdb { responder }))) => {
                responder.send(Ok(())).expect("send StopAdb Ok");
            }
            other => panic!("Expected StopAdb on drop, got {other:?}"),
        }
        assert!(exec.run_until_stalled(&mut worker_fut).is_ready());
    }

    #[fuchsia::test]
    fn test_lazy_watcher_waits_for_instance_and_delays_reopen_on_stream_end() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(0));

        let (_inspector, rootdir, device_proxy, mut device_stream, session_wake_rx) =
            setup_session_worker_harness();

        let has_instances = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let has_instances_worker = Arc::clone(&has_instances);
        let watcher_opens = Arc::new(AtomicU64::new(0));
        let watcher_opens_worker = Arc::clone(&watcher_opens);
        let (w1_tx, w1_rx) = async_channel::unbounded::<()>();
        let (w2_tx, w2_rx) = async_channel::unbounded::<()>();
        let mut watchers = VecDeque::from([w1_rx, w2_rx]);

        let worker_state = Arc::clone(&rootdir.state);
        let worker_stats = Arc::clone(&rootdir.stats);
        let worker_device = device_proxy.clone();
        let mut worker_fut = pin!(run_adb_sessions(
            session_wake_rx,
            move || {
                let present = has_instances_worker.load(Ordering::Relaxed);
                let dev = worker_device.clone();
                async move {
                    if !present {
                        Err(StartAdbError::NoDevice)
                    } else {
                        start_adb_on_device(dev, AdbProxyMode::None).await
                    }
                }
            },
            {
                let has_instances = Arc::clone(&has_instances);
                move || futures::future::ready(has_instances.load(Ordering::Relaxed))
            },
            move || {
                watcher_opens_worker.fetch_add(1, Ordering::Relaxed);
                futures::future::ready(watchers.pop_front().map(Box::pin))
            },
            || None,
            worker_state,
            worker_stats,
        ));

        // Initial connect fails (no instances), parks on retry delay WITHOUT opening watcher yet.
        assert!(exec.run_until_stalled(&mut worker_fut).is_pending());
        assert_eq!(watcher_opens.load(Ordering::Relaxed), 0);

        // After retry delay, !has_instances_fn() opens watcher #1 lazily.
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(0) + ADB_RECONNECT_RETRY_DELAY);
        assert!(exec.wake_expired_timers());
        assert!(exec.run_until_stalled(&mut worker_fut).is_pending());
        assert_eq!(watcher_opens.load(Ordering::Relaxed), 1);

        // Closing watcher #1 (item.is_none()) must wait ADB_RECONNECT_RETRY_DELAY before reopening.
        drop(w1_tx);
        assert!(exec.run_until_stalled(&mut worker_fut).is_pending());
        assert_eq!(watcher_opens.load(Ordering::Relaxed), 1);

        exec.set_fake_time(
            fasync::MonotonicInstant::from_nanos(0) + ADB_RECONNECT_RETRY_DELAY * 2
                - zx::MonotonicDuration::from_millis(100),
        );
        assert!(!exec.wake_expired_timers());
        assert!(exec.run_until_stalled(&mut worker_fut).is_pending());
        assert_eq!(watcher_opens.load(Ordering::Relaxed), 1);

        // At 2 * retry_delay, retry timer fires -> connect fails -> retry delay -> watcher #2.
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(0) + ADB_RECONNECT_RETRY_DELAY * 2);
        assert!(exec.wake_expired_timers());
        assert!(exec.run_until_stalled(&mut worker_fut).is_pending());
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(0) + ADB_RECONNECT_RETRY_DELAY * 3);
        assert!(exec.wake_expired_timers());
        assert!(exec.run_until_stalled(&mut worker_fut).is_pending());
        assert_eq!(watcher_opens.load(Ordering::Relaxed), 2);

        // Device appears and watcher #2 yields an event -> immediate StartAdb without waiting.
        has_instances.store(true, Ordering::Relaxed);
        w2_tx.try_send(()).expect("notify watcher #2");
        assert!(exec.run_until_stalled(&mut worker_fut).is_pending());
        match exec.run_until_stalled(&mut device_stream.next()) {
            Poll::Ready(Some(Ok(fadb::DeviceRequest::StartAdb { responder, .. }))) => {
                responder.send(Ok(())).expect("send StartAdb Ok");
            }
            other => panic!("Expected StartAdb after watcher event, got {other:?}"),
        }

        drop(rootdir);
        assert!(exec.run_until_stalled(&mut worker_fut).is_pending());
        match exec.run_until_stalled(&mut device_stream.next()) {
            Poll::Ready(Some(Ok(fadb::DeviceRequest::StopAdb { responder }))) => {
                responder.send(Ok(())).expect("send StopAdb Ok");
            }
            other => panic!("Expected StopAdb on drop, got {other:?}"),
        }
        assert!(exec.run_until_stalled(&mut worker_fut).is_ready());
    }

    #[fuchsia::test]
    fn test_rapid_ep0_cycles_keep_only_latest_pending_session() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        let (_inspector, rootdir, device_proxy, mut device_stream, session_wake_rx) =
            setup_session_worker_harness();
        let mut worker_fut =
            pin!(make_default_worker(&rootdir, device_proxy, session_wake_rx, true));

        assert!(exec.run_until_stalled(&mut worker_fut).is_pending());
        let (_adb_stream1, _out1, _in1) = match exec.run_until_stalled(&mut device_stream.next()) {
            Poll::Ready(Some(Ok(fadb::DeviceRequest::StartAdb {
                interface,
                bulk_out,
                bulk_in,
                responder,
            }))) => {
                responder.send(Ok(())).expect("send StartAdb #1 Ok");
                (interface.into_stream(), bulk_out, bulk_in)
            }
            other => panic!("Expected StartAdb #1, got {other:?}"),
        };
        assert!(exec.run_until_stalled(&mut worker_fut).is_pending());

        // Close session 1 and hold StopAdb #1 open while cycling ep0 rapidly multiple times.
        rootdir.on_control_closed();
        assert!(exec.run_until_stalled(&mut worker_fut).is_pending());
        let stop_responder1 = match exec.run_until_stalled(&mut device_stream.next()) {
            Poll::Ready(Some(Ok(fadb::DeviceRequest::StopAdb { responder }))) => responder,
            other => panic!("Expected StopAdb #1, got {other:?}"),
        };

        for _ in 0..5 {
            rootdir.on_control_opened();
            assert!(rootdir.prepare_session().is_none());
            rootdir.on_control_closed();
        }
        assert!(rootdir.state.lock().pending_session.is_none());

        rootdir.on_control_opened();
        assert!(rootdir.prepare_session().is_none());
        let latest_id = rootdir.state.lock().session_id;
        assert_eq!(
            rootdir.state.lock().pending_session.as_ref().map(|s| s.session_id),
            Some(latest_id)
        );

        // Completing StopAdb #1 launches only the latest session directly.
        stop_responder1.send(Ok(())).expect("send StopAdb #1 Ok");
        assert!(exec.run_until_stalled(&mut worker_fut).is_pending());
        match exec.run_until_stalled(&mut device_stream.next()) {
            Poll::Ready(Some(Ok(fadb::DeviceRequest::StartAdb { responder, .. }))) => {
                responder.send(Ok(())).expect("send latest StartAdb Ok");
            }
            other => panic!("Expected StartAdb for latest session, got {other:?}"),
        }
        assert!(rootdir.state.lock().pending_session.is_none());

        drop(rootdir);
        assert!(exec.run_until_stalled(&mut worker_fut).is_pending());
        match exec.run_until_stalled(&mut device_stream.next()) {
            Poll::Ready(Some(Ok(fadb::DeviceRequest::StopAdb { responder }))) => {
                responder.send(Ok(())).expect("send final StopAdb Ok");
            }
            other => panic!("Expected final StopAdb, got {other:?}"),
        }
        assert!(exec.run_until_stalled(&mut worker_fut).is_ready());
    }

    #[fuchsia::test]
    fn test_retry_delay_wakes_immediately_on_session_close_and_preemption() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(0));

        let (_inspector, rootdir, device_proxy, mut device_stream, session_wake_rx) =
            setup_session_worker_harness();

        let attempts = Arc::new(AtomicU64::new(0));
        let attempts_worker = Arc::clone(&attempts);
        let worker_state = Arc::clone(&rootdir.state);
        let worker_stats = Arc::clone(&rootdir.stats);
        let worker_device = device_proxy.clone();
        let mut worker_fut = pin!(run_adb_sessions(
            session_wake_rx,
            move || {
                let attempt = attempts_worker.fetch_add(1, Ordering::Relaxed);
                let dev = worker_device.clone();
                async move {
                    if attempt == 0 {
                        Err(StartAdbError::DriverError(zx::Status::ALREADY_BOUND))
                    } else {
                        start_adb_on_device(dev, AdbProxyMode::None).await
                    }
                }
            },
            || futures::future::ready(true),
            || futures::future::ready(Option::<futures::stream::Pending<()>>::None),
            || Some(AdbSessionPolicy::new()),
            worker_state,
            worker_stats,
        ));

        // Attempt 0 fails with ALREADY_BOUND and parks on the 500 ms retry timer.
        assert!(exec.run_until_stalled(&mut worker_fut).is_pending());
        assert_eq!(attempts.load(Ordering::Relaxed), 1);

        // At 10 ms (well before ADB_RECONNECT_RETRY_DELAY), closing Session 1 and starting
        // Session 2 must wake the retry sleep immediately without advancing to 500 ms.
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(10_000_000));
        assert!(!exec.wake_expired_timers());
        rootdir.on_control_closed();
        rootdir.on_control_opened();
        assert!(rootdir.prepare_session().is_none());
        assert!(rootdir.state.lock().pending_session.is_some());

        assert!(exec.run_until_stalled(&mut worker_fut).is_pending());
        assert_eq!(attempts.load(Ordering::Relaxed), 2);
        match exec.run_until_stalled(&mut device_stream.next()) {
            Poll::Ready(Some(Ok(fadb::DeviceRequest::StartAdb { responder, .. }))) => {
                responder.send(Ok(())).expect("send StartAdb #2 Ok");
            }
            other => panic!("Expected immediate StartAdb #2 on preemption, got {other:?}"),
        }
    }

    #[fuchsia::test]
    fn test_fast_respawn_during_farewell_tx_drain_completes_farewell_and_starts_session_2() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(0));
        let (_inspector, rootdir, device_proxy, mut device_stream, session_wake_rx) =
            setup_session_worker_harness();
        rootdir.on_endpoint_opened(); // ep2

        let mut worker_fut =
            pin!(make_default_worker(&rootdir, device_proxy, session_wake_rx, true));

        let StartedDeviceHandles {
            adb_stream: adb_stream1,
            bulk_out_ep: mut bulk_out_ep1,
            bulk_in_ep: mut bulk_in_ep1,
        } = accept_start_adb_and_init(&mut exec, &mut worker_fut, &mut device_stream);

        adb_stream1
            .control_handle()
            .send_on_status_changed(fadb::StatusFlags::ONLINE)
            .expect("send ONLINE #1");
        let _ = exec.run_until_stalled(&mut worker_fut);
        let _ = exec.run_until_stalled(&mut pin!(bulk_out_ep1.next_queued_batch()));
        assert!(rootdir.state.lock().is_online);

        // Session 1 queues a farewell write and exits: both ep0 and ep2 close synchronously on
        // exit, triggering CONTROL_RESET -> actor.close() -> bounded farewell drain.
        let actor1 = rootdir.state.lock().adb_actor.clone().expect("actor 1");
        let farewell = enqueue_test_write(&actor1, b"restarting");
        drop(actor1);
        let _ = exec.run_until_stalled(&mut worker_fut);
        let tx_req = match exec.run_until_stalled(&mut pin!(bulk_in_ep1.next_queued_request())) {
            std::task::Poll::Ready(req) => req,
            other => panic!("Expected farewell TX request, got {other:?}"),
        };
        assert_eq!(bulk_in_ep1.read_request_data(&tx_req), b"restarting");

        rootdir.on_control_closed();
        rootdir.on_endpoint_closed();
        assert_eq!(rootdir.state.lock().num_open_file_objects, 0);
        assert_eq!(rootdir.state.lock().control_resets, 1);

        // New daemon immediately respawns while farewell TX is still in flight on bulk_in.
        rootdir.on_control_opened();
        assert!(rootdir.prepare_session().is_none());
        assert_eq!(
            rootdir.state.lock().event_queue.front().map(|e| e.type_),
            Some(usb_functionfs_event_type_FUNCTIONFS_BIND as u8)
        );

        // Poll worker: Session 1 must stay in farewell drain without aborting the TX or calling
        // StopAdb prematurely.
        let _ = exec.run_until_stalled(&mut worker_fut);
        assert!(farewell.is_waiting());
        assert!(exec.run_until_stalled(&mut pin!(device_stream.next())).is_pending());

        // Host reads the farewell packet; completion delivers Ok(len) and unblocks StopAdb #1.
        bulk_in_ep1.complete(tx_req, Ok(()), b"restarting".len() as u64);
        let _ = exec.run_until_stalled(&mut worker_fut);
        assert_eq!(farewell.take_or_cancel(Ok(())), Ok(b"restarting".len()));

        let stop_responder1 = match exec.run_until_stalled(&mut pin!(device_stream.next())) {
            std::task::Poll::Ready(Some(Ok(fadb::DeviceRequest::StopAdb { responder }))) => {
                responder
            }
            other => panic!("Expected StopAdb #1 after farewell completion, got {other:?}"),
        };
        stop_responder1.send(Ok(())).expect("reply StopAdb #1");
        let _ = exec.run_until_stalled(&mut worker_fut);

        match exec.run_until_stalled(&mut pin!(device_stream.next())) {
            std::task::Poll::Ready(Some(Ok(fadb::DeviceRequest::StartAdb {
                responder, ..
            }))) => {
                responder.send(Ok(())).expect("reply StartAdb #2");
            }
            other => panic!("Expected StartAdb #2 after StopAdb #1, got {other:?}"),
        }

        rootdir.on_control_closed();
        let _ = exec.run_until_stalled(&mut worker_fut);
        match exec.run_until_stalled(&mut pin!(device_stream.next())) {
            std::task::Poll::Ready(Some(Ok(fadb::DeviceRequest::StopAdb { responder }))) => {
                responder.send(Ok(())).expect("reply StopAdb #2");
            }
            other => panic!("Expected StopAdb #2, got {other:?}"),
        }
        drop(rootdir);
        assert!(exec.run_until_stalled(&mut worker_fut).is_ready());
    }

    #[fuchsia::test]
    fn test_wedged_in_nak_during_fast_respawn_bounded_by_interaction_timeout() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(0));

        let (_inspector, rootdir, device_proxy, mut device_stream, session_wake_rx) =
            setup_session_worker_harness();
        rootdir.on_endpoint_opened(); // ep2

        let mut worker_fut =
            pin!(make_default_worker(&rootdir, device_proxy, session_wake_rx, true));

        let StartedDeviceHandles {
            adb_stream: adb_stream1,
            bulk_out_ep: mut bulk_out_ep1,
            bulk_in_ep: mut bulk_in_ep1,
        } = accept_start_adb_and_init(&mut exec, &mut worker_fut, &mut device_stream);

        adb_stream1
            .control_handle()
            .send_on_status_changed(fadb::StatusFlags::ONLINE)
            .expect("send ONLINE #1");
        let _ = exec.run_until_stalled(&mut worker_fut);
        let _ = exec.run_until_stalled(&mut pin!(bulk_out_ep1.next_queued_batch()));

        let actor1 = rootdir.state.lock().adb_actor.clone().expect("actor 1");
        let wedged = enqueue_test_write(&actor1, b"wedged");
        drop(actor1);
        let _ = exec.run_until_stalled(&mut worker_fut);
        let _wedged_tx_req =
            match exec.run_until_stalled(&mut pin!(bulk_in_ep1.next_queued_request())) {
                std::task::Poll::Ready(req) => req,
                other => panic!("Expected wedged TX request, got {other:?}"),
            };

        // Session 1 exits (closing ep0 and ep2) and Session 2 immediately opens ep0 while bulk IN
        // is wedged (host IN-NAK).
        rootdir.on_control_closed();
        rootdir.on_endpoint_closed();
        assert_eq!(rootdir.state.lock().control_resets, 1);
        rootdir.on_control_opened();
        assert!(rootdir.prepare_session().is_none());
        let _ = exec.run_until_stalled(&mut worker_fut);

        // Before ADB_INTERACTION_TIMEOUT (2s), drain remains active and StopAdb has not fired.
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(1_900_000_000));
        assert!(!exec.wake_expired_timers());
        let _ = exec.run_until_stalled(&mut worker_fut);
        assert!(wedged.is_waiting());
        assert!(exec.run_until_stalled(&mut pin!(device_stream.next())).is_pending());

        // At 2.0s, ADB_INTERACTION_TIMEOUT aborts the wedged farewell TX and unblocks Session 2.
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(2_000_000_000));
        assert!(exec.wake_expired_timers());
        let _ = exec.run_until_stalled(&mut worker_fut);
        assert_eq!(wedged.take_or_cancel(Ok(())), error!(ESHUTDOWN));

        let stop_responder1 = match exec.run_until_stalled(&mut pin!(device_stream.next())) {
            std::task::Poll::Ready(Some(Ok(fadb::DeviceRequest::StopAdb { responder }))) => {
                responder
            }
            other => panic!("Expected StopAdb #1 after interaction timeout, got {other:?}"),
        };
        stop_responder1.send(Ok(())).expect("reply StopAdb #1");
        let _ = exec.run_until_stalled(&mut worker_fut);

        match exec.run_until_stalled(&mut pin!(device_stream.next())) {
            std::task::Poll::Ready(Some(Ok(fadb::DeviceRequest::StartAdb {
                responder, ..
            }))) => {
                responder.send(Ok(())).expect("reply StartAdb #2");
            }
            other => panic!("Expected StartAdb #2 after wedged drain timeout, got {other:?}"),
        }

        rootdir.on_control_closed();
        let _ = exec.run_until_stalled(&mut worker_fut);
        match exec.run_until_stalled(&mut pin!(device_stream.next())) {
            std::task::Poll::Ready(Some(Ok(fadb::DeviceRequest::StopAdb { responder }))) => {
                responder.send(Ok(())).expect("reply StopAdb #2");
            }
            other => panic!("Expected StopAdb #2, got {other:?}"),
        }
        drop(rootdir);
        assert!(exec.run_until_stalled(&mut worker_fut).is_ready());
    }

    #[fuchsia::test]
    fn test_tx_drain_exits_immediately_on_io_not_present_or_offline() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(0));
        let (_inspector, rootdir, device_proxy, mut device_stream, session_wake_rx) =
            setup_session_worker_harness();
        let mut worker_fut =
            pin!(make_default_worker(&rootdir, device_proxy, session_wake_rx, true));

        // Case 1: bulk_in completes with ZX_ERR_IO_NOT_PRESENT during drain.
        let StartedDeviceHandles {
            adb_stream: adb_stream1,
            bulk_out_ep: mut bulk_out_ep1,
            bulk_in_ep: mut bulk_in_ep1,
        } = accept_start_adb_and_init(&mut exec, &mut worker_fut, &mut device_stream);

        adb_stream1
            .control_handle()
            .send_on_status_changed(fadb::StatusFlags::ONLINE)
            .expect("send ONLINE");
        let _ = exec.run_until_stalled(&mut worker_fut);
        let _ = exec.run_until_stalled(&mut pin!(bulk_out_ep1.next_queued_batch()));

        let actor1 = rootdir.state.lock().adb_actor.clone().expect("actor 1");
        let w1 = enqueue_test_write(&actor1, b"cable yank");
        drop(actor1);
        rootdir.on_control_closed();
        let _ = exec.run_until_stalled(&mut worker_fut);
        let tx_req1 = match exec.run_until_stalled(&mut pin!(bulk_in_ep1.next_queued_request())) {
            std::task::Poll::Ready(req) => req,
            other => panic!("Expected TX request 1, got {other:?}"),
        };
        bulk_in_ep1.complete(tx_req1, Err(zx::Status::IO_NOT_PRESENT), 0);
        let _ = exec.run_until_stalled(&mut worker_fut);
        assert_eq!(w1.take_or_cancel(Ok(())), error!(ESHUTDOWN));

        match exec.run_until_stalled(&mut pin!(device_stream.next())) {
            std::task::Poll::Ready(Some(Ok(fadb::DeviceRequest::StopAdb { responder }))) => {
                responder.send(Ok(())).expect("reply StopAdb 1");
            }
            other => panic!("Expected StopAdb on IO_NOT_PRESENT, got {other:?}"),
        }
        let _ = exec.run_until_stalled(&mut worker_fut);

        // Case 2: OnStatusChanged(empty) arrives during drain while bulk_in has not completed.
        rootdir.on_control_opened();
        assert!(rootdir.prepare_session().is_none());
        let StartedDeviceHandles {
            adb_stream: adb_stream2,
            bulk_out_ep: mut bulk_out_ep2,
            bulk_in_ep: mut bulk_in_ep2,
        } = accept_start_adb_and_init(&mut exec, &mut worker_fut, &mut device_stream);

        adb_stream2
            .control_handle()
            .send_on_status_changed(fadb::StatusFlags::ONLINE)
            .expect("send ONLINE 2");
        let _ = exec.run_until_stalled(&mut worker_fut);
        let _ = exec.run_until_stalled(&mut pin!(bulk_out_ep2.next_queued_batch()));

        let actor2 = rootdir.state.lock().adb_actor.clone().expect("actor 2");
        let w2 = enqueue_test_write(&actor2, b"offline event");
        drop(actor2);
        rootdir.on_control_closed();
        let _ = exec.run_until_stalled(&mut worker_fut);
        let _tx_req2 = match exec.run_until_stalled(&mut pin!(bulk_in_ep2.next_queued_request())) {
            std::task::Poll::Ready(req) => req,
            other => panic!("Expected TX request 2, got {other:?}"),
        };

        adb_stream2
            .control_handle()
            .send_on_status_changed(fadb::StatusFlags::empty())
            .expect("send OFFLINE 2");
        let _ = exec.run_until_stalled(&mut worker_fut);
        assert_eq!(w2.take_or_cancel(Ok(())), error!(ESHUTDOWN));

        match exec.run_until_stalled(&mut pin!(device_stream.next())) {
            std::task::Poll::Ready(Some(Ok(fadb::DeviceRequest::StopAdb { responder }))) => {
                responder.send(Ok(())).expect("reply StopAdb 2");
            }
            other => panic!("Expected StopAdb on offline transition, got {other:?}"),
        }
        drop(rootdir);
        assert!(exec.run_until_stalled(&mut worker_fut).is_ready());
    }

    #[fuchsia::test]
    fn test_mid_session_cnxn_reset_awaits_stop_adb_before_successor_start() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(0));
        let (inspector, rootdir, device_proxy, mut device_stream, session_wake_rx) =
            setup_session_worker_harness();
        let mut worker_fut =
            pin!(make_default_worker(&rootdir, device_proxy, session_wake_rx, true));

        let StartedDeviceHandles {
            adb_stream: adb_stream1,
            bulk_out_ep: mut bulk_out_ep1,
            bulk_in_ep: mut bulk_in_ep1,
        } = accept_start_adb_and_init(&mut exec, &mut worker_fut, &mut device_stream);

        adb_stream1
            .control_handle()
            .send_on_status_changed(fadb::StatusFlags::ONLINE)
            .expect("send ONLINE");
        let _ = exec.run_until_stalled(&mut worker_fut);

        let actor1 = rootdir.state.lock().adb_actor.clone().expect("actor 1");
        let cnxn_empty = make_adb_cnxn_header(0x01000001, 0);

        // Establish host session (RX CNXN + TX CNXN reply).
        let r_init = enqueue_test_read(&actor1, 64);
        let rx_req0 = match exec.run_until_stalled(&mut pin!(bulk_out_ep1.next_queued_request())) {
            std::task::Poll::Ready(req) => req,
            other => panic!("Expected initial RX request, got {other:?}"),
        };
        bulk_out_ep1.write_request_data(&rx_req0, &cnxn_empty);
        bulk_out_ep1.complete(rx_req0, Ok(()), cnxn_empty.len() as u64);
        let _ = exec.run_until_stalled(&mut worker_fut);
        assert_eq!(r_init.take_or_cancel(Ok(())), Ok(cnxn_empty.to_vec()));

        let w_init = enqueue_test_write(&actor1, &cnxn_empty);
        let _ = exec.run_until_stalled(&mut worker_fut);
        let tx_req0 = match exec.run_until_stalled(&mut pin!(bulk_in_ep1.next_queued_request())) {
            std::task::Poll::Ready(req) => req,
            other => panic!("Expected initial TX request, got {other:?}"),
        };
        bulk_in_ep1.complete(tx_req0, Ok(()), cnxn_empty.len() as u64);
        let _ = exec.run_until_stalled(&mut worker_fut);
        assert_eq!(w_init.take_or_cancel(Ok(())), Ok(cnxn_empty.len()));

        // Part 1 (Idle in-place reset): nothing is in flight on RX or TX. Host sends a new CNXN
        // with a 16-byte banner. Session resets in place without calling StopAdb, records
        // "host_reconnected: CNXN in-place", and drops stale writes until the full CNXN is read and
        // answered with AUTH/CNXN/STLS.
        let cnxn_with_banner = make_adb_cnxn_header(0x01000001, 16);
        let banner = [b'b'; 16];
        let rx_req1 = match exec.run_until_stalled(&mut pin!(bulk_out_ep1.next_queued_request())) {
            std::task::Poll::Ready(req) => req,
            other => panic!("Expected idle CNXN RX request, got {other:?}"),
        };
        bulk_out_ep1.write_request_data(&rx_req1, &cnxn_with_banner);
        bulk_out_ep1.complete(rx_req1, Ok(()), cnxn_with_banner.len() as u64);
        let _ = exec.run_until_stalled(&mut worker_fut);

        assert!(rootdir.state.lock().has_input_output_endpoints);
        assert!(
            exec.run_until_stalled(&mut pin!(device_stream.next())).is_pending(),
            "Idle CNXN in-place reset must not call StopAdb"
        );
        assert!(
            rootdir
                .state
                .lock()
                .event_history
                .iter()
                .any(|e| e.event.as_ref() == EVENT_HOST_RECONNECTED_CNXN_IN_PLACE),
            "Inspect event_history must record in-place CNXN reset"
        );

        // Read the 24-byte CNXN header (16-byte banner payload still unread).
        let r_cnxn_hdr = enqueue_test_read(&actor1, 64);
        let _ = exec.run_until_stalled(&mut worker_fut);
        assert_eq!(r_cnxn_hdr.take_or_cancel(Ok(())), Ok(cnxn_with_banner.to_vec()));

        // Stale WRTE while banner is still unread is dropped immediately and increments counter.
        let stale_wrte = make_adb_header(ADB_COMMAND_WRTE, 1, 0);
        let w_stale1 = enqueue_test_write(&actor1, &stale_wrte);
        let _ = exec.run_until_stalled(&mut worker_fut);
        assert_eq!(w_stale1.take_or_cancel(Ok(())), Ok(stale_wrte.len()));
        assert!(exec.run_until_stalled(&mut pin!(bulk_in_ep1.next_queued_request())).is_pending());

        // Deliver and read the 16-byte CNXN banner.
        let rx_req2 = match exec.run_until_stalled(&mut pin!(bulk_out_ep1.next_queued_request())) {
            std::task::Poll::Ready(req) => req,
            other => panic!("Expected banner RX request, got {other:?}"),
        };
        bulk_out_ep1.write_request_data(&rx_req2, &banner);
        bulk_out_ep1.complete(rx_req2, Ok(()), banner.len() as u64);
        let r_banner = enqueue_test_read(&actor1, 64);
        let _ = exec.run_until_stalled(&mut worker_fut);
        assert_eq!(r_banner.take_or_cancel(Ok(())), Ok(banner.to_vec()));

        // Stale WRTE after reading banner is still dropped because it is not CNXN/AUTH/STLS.
        let w_stale2 = enqueue_test_write(&actor1, &stale_wrte);
        let _ = exec.run_until_stalled(&mut worker_fut);
        assert_eq!(w_stale2.take_or_cancel(Ok(())), Ok(stale_wrte.len()));
        assert!(exec.run_until_stalled(&mut pin!(bulk_in_ep1.next_queued_request())).is_pending());
        assert_eq!(rootdir.stats.ep2_dropped_stale_tx.load(Ordering::Relaxed), 2);

        // Client answers with a valid 24-byte AUTH header -> transmitted on bulk IN.
        let auth_hdr = make_adb_header(ADB_COMMAND_AUTH, 1, 0);
        let w_auth = enqueue_test_write(&actor1, &auth_hdr);
        let _ = exec.run_until_stalled(&mut worker_fut);
        let tx_auth = match exec.run_until_stalled(&mut pin!(bulk_in_ep1.next_queued_request())) {
            std::task::Poll::Ready(req) => req,
            other => panic!("Expected AUTH TX request, got {other:?}"),
        };
        assert_eq!(bulk_in_ep1.read_request_data(&tx_auth), auth_hdr);
        bulk_in_ep1.complete(tx_auth, Ok(()), auth_hdr.len() as u64);
        let _ = exec.run_until_stalled(&mut worker_fut);
        assert_eq!(w_auth.take_or_cancel(Ok(())), Ok(auth_hdr.len()));

        // Part 2 (Busy reset): leave a TX request in flight on bulk IN, then deliver a new CNXN.
        // Policy must record "host_reconnected: CNXN tx-busy" and serialize StopAdb before
        // Session 2 StartAdb.
        let w_busy = enqueue_test_write(&actor1, &stale_wrte);
        let _ = exec.run_until_stalled(&mut worker_fut);
        let _tx_in_flight =
            match exec.run_until_stalled(&mut pin!(bulk_in_ep1.next_queued_request())) {
                std::task::Poll::Ready(req) => req,
                other => panic!("Expected in-flight busy TX request, got {other:?}"),
            };
        drop(actor1);

        let rx_req3 = match exec.run_until_stalled(&mut pin!(bulk_out_ep1.next_queued_request())) {
            std::task::Poll::Ready(req) => req,
            other => panic!("Expected busy CNXN RX request, got {other:?}"),
        };
        bulk_out_ep1.write_request_data(&rx_req3, &cnxn_empty);
        bulk_out_ep1.complete(rx_req3, Ok(()), cnxn_empty.len() as u64);
        let _ = exec.run_until_stalled(&mut worker_fut);

        assert!(!rootdir.state.lock().has_input_output_endpoints);
        assert_eq!(w_busy.take_or_cancel(Ok(())), error!(ESHUTDOWN));
        assert!(
            rootdir
                .state
                .lock()
                .event_history
                .iter()
                .any(|e| e.event.as_ref() == EVENT_HOST_RECONNECTED_CNXN_TX_BUSY),
            "Inspect event_history must record tx-busy CNXN reset"
        );

        assert!(
            exec.run_until_stalled(&mut pin!(async {
                assert_data_tree!(inspector, root: {
                    "usb-functionfs": contains {
                        ep2_bulk_in: contains {
                            dropped_stale_tx: 2u64,
                        },
                    }
                });
            }))
            .is_ready()
        );

        let stop_responder = match exec.run_until_stalled(&mut pin!(device_stream.next())) {
            std::task::Poll::Ready(Some(Ok(fadb::DeviceRequest::StopAdb { responder }))) => {
                responder
            }
            other => panic!("Expected StopAdb after busy CNXN reset, got {other:?}"),
        };

        // adbd reacts to UNBIND by closing ep0 and opening Session 2 while StopAdb is in flight.
        rootdir.on_control_closed();
        rootdir.on_control_opened();
        assert!(rootdir.prepare_session().is_none());
        let _ = exec.run_until_stalled(&mut worker_fut);
        assert!(
            exec.run_until_stalled(&mut pin!(device_stream.next())).is_pending(),
            "Session 2 must await Session 1 StopAdb completion before calling StartAdb"
        );

        stop_responder.send(Ok(())).expect("reply StopAdb");
        let _ = exec.run_until_stalled(&mut worker_fut);

        match exec.run_until_stalled(&mut pin!(device_stream.next())) {
            std::task::Poll::Ready(Some(Ok(fadb::DeviceRequest::StartAdb {
                responder, ..
            }))) => {
                responder.send(Ok(())).expect("reply Session 2 StartAdb");
            }
            other => panic!("Expected Session 2 StartAdb after CNXN reset StopAdb, got {other:?}"),
        }
        rootdir.on_control_closed();
    }

    #[fuchsia::test]
    fn test_partial_and_oversized_read_remainder_and_offline_flush() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(0));
        let inspector = inspect::Inspector::default();
        let rootdir = Arc::new(FunctionFsRootDir::new(inspector.root()));
        let (proxy, stream) = fidl::endpoints::create_proxy_and_stream::<fadb::UsbAdbImpl_Marker>();
        let (bulk_out_proxy, bulk_out_stream) =
            fidl::endpoints::create_proxy_and_stream::<fendpoint::EndpointMarker>();
        let (bulk_in_proxy, bulk_in_stream) =
            fidl::endpoints::create_proxy_and_stream::<fendpoint::EndpointMarker>();
        let mut bulk_out_ep = TestEndpoint::new(bulk_out_stream);
        let mut bulk_in_ep = TestEndpoint::new(bulk_in_stream);
        let (actor, receivers) = ActorHandle::new_pair();
        let mut next_session_fut: Fuse<futures::future::Pending<()>> = Fuse::terminated();

        {
            let mut state = rootdir.state.lock();
            state.session_id = 1;
            state.has_input_output_endpoints = true;
            state.adb_actor = Some(actor.clone());
        }

        let mut worker = Box::pin(run_endpoint_actor(
            proxy,
            None,
            bulk_out_proxy,
            None,
            bulk_in_proxy,
            &receivers,
            &mut next_session_fut,
            Arc::clone(&rootdir.state),
            Arc::clone(&rootdir.stats),
            1,
            None,
        ));

        {
            let mut init_fut = pin!(async {
                futures::join!(bulk_out_ep.handle_init(), bulk_in_ep.handle_init());
            });
            loop {
                let _ = exec.run_until_stalled(&mut worker);
                if exec.run_until_stalled(&mut init_fut).is_ready() {
                    break;
                }
            }
            let _ = exec.run_until_stalled(&mut worker);
        }

        stream
            .control_handle()
            .send_on_status_changed(fadb::StatusFlags::ONLINE)
            .expect("send ONLINE");
        let _ = exec.run_until_stalled(&mut worker);
        let initial_batch = match exec.run_until_stalled(&mut pin!(bulk_out_ep.next_queued_batch()))
        {
            std::task::Poll::Ready(b) => b,
            other => panic!("expected initial RX batch, got {other:?}"),
        };
        assert_eq!(initial_batch.len(), BULK_PIPELINE_DEPTH);
        assert!(rootdir.state.lock().is_online);
        let mut queued_rx = initial_batch.into_iter();

        macro_rules! read_chunk {
            ($max_len:expr) => {{
                let pending = enqueue_test_read(&actor, $max_len);
                let mut fut = pin!(wait_pending(&pending));
                loop {
                    let _ = exec.run_until_stalled(&mut worker);
                    if exec.run_until_stalled(&mut fut).is_ready() {
                        let _ = exec.run_until_stalled(&mut worker);
                        break pending.take_or_cancel(Ok(()));
                    }
                }
            }};
        }

        // Complete an oversized 5000-byte packet into slot 0; read 24-byte header, then 4096, then 880.
        let mut packet = Vec::with_capacity(5000);
        for i in 0..5000usize {
            packet.push((i % 251) as u8);
        }
        let req0 = queued_rx.next().expect("expected req0");
        bulk_out_ep.write_request_data(&req0, &packet);
        bulk_out_ep.complete(req0, Ok(()), packet.len() as u64);

        let hdr = read_chunk!(24).expect("24-byte header read");
        assert_eq!(hdr, &packet[..24]);

        let mid = read_chunk!(4096).expect("4096-byte read");
        assert_eq!(mid, &packet[24..4120]);

        let tail = read_chunk!(4096).expect("remainder read");
        assert_eq!(tail, &packet[4120..5000]);

        // Verify that an offline transition flushes unread slot remainders and queued `ready_rx`.
        let req1 = queued_rx.next().expect("expected req1");
        bulk_out_ep.write_request_data(&req1, &[0xaa; 100]);
        bulk_out_ep.complete(req1, Ok(()), 100);
        let first_part = read_chunk!(24).expect("partial read");
        assert_eq!(first_part, vec![0xaa; 24]);

        let req2 = queued_rx.next().expect("expected req2");
        bulk_out_ep.write_request_data(&req2, &[0xbb; 32]);
        bulk_out_ep.complete(req2, Ok(()), 32);
        let _ = exec.run_until_stalled(&mut worker);

        stream
            .control_handle()
            .send_on_status_changed(fadb::StatusFlags::empty())
            .expect("send OFFLINE");
        let _ = exec.run_until_stalled(&mut worker);
        assert!(!rootdir.state.lock().is_online);

        stream
            .control_handle()
            .send_on_status_changed(fadb::StatusFlags::ONLINE)
            .expect("send second ONLINE");
        let _ = exec.run_until_stalled(&mut worker);
        assert!(rootdir.state.lock().is_online);

        // Stale epoch-1 slot completed after reconnect is recycled without leaking prior-session
        // bytes, triggering a fresh epoch-3 RX refill batch (4 free slots total).
        let stale_req = queued_rx.next().expect("expected stale req3");
        bulk_out_ep.write_request_data(&stale_req, &[0xdd; 16]);
        bulk_out_ep.complete(stale_req, Ok(()), 16);
        let _ = exec.run_until_stalled(&mut worker);

        let refill_batch = match exec.run_until_stalled(&mut pin!(bulk_out_ep.next_queued_batch()))
        {
            std::task::Poll::Ready(b) => b,
            other => panic!("expected fresh epoch RX refill batch, got {other:?}"),
        };
        let fresh_req = refill_batch.into_iter().next().expect("fresh epoch req");
        bulk_out_ep.write_request_data(&fresh_req, &[0xcc; 16]);
        bulk_out_ep.complete(fresh_req, Ok(()), 16);
        let fresh = read_chunk!(64).expect("fresh online read");
        assert_eq!(fresh, vec![0xcc; 16]);

        actor.close();
        drop(stream);
        drop(bulk_out_ep);
        drop(bulk_in_ep);
        assert!(exec.run_until_stalled(&mut worker).is_ready());
    }

    #[::fuchsia::test]
    fn test_functionfs_reset_waits_for_all_endpoint_file_objects() {
        let inspector = inspect::Inspector::default();
        let rootdir = FunctionFsRootDir::new(inspector.root());

        // Open ep0, ep1, and ep2 as adbd does after writing descriptors.
        rootdir.on_control_opened();
        {
            let mut state = rootdir.state.lock();
            state.has_input_output_endpoints = true;
            state.is_online = true;
        }
        rootdir.on_endpoint_opened(); // ep1 (bulk OUT)
        rootdir.on_endpoint_opened(); // ep2 (bulk IN)

        // Closing ep0 while ep1 and ep2 remain open must NOT tear down active endpoints
        // (matching Linux drivers/usb/gadget/function/f_fs.c `ffs->opened`).
        rootdir.on_control_closed();
        assert!(rootdir.state.lock().has_input_output_endpoints);
        assert_eq!(rootdir.state.lock().control_resets, 0);

        // Closing ep1 still leaves ep2 open (e.g. an in-flight AIO write holding FileHandle).
        rootdir.on_endpoint_closed();
        assert!(rootdir.state.lock().has_input_output_endpoints);
        assert_eq!(rootdir.state.lock().control_resets, 0);

        // Closing the final open FileObject (`ffs->opened == 0`) resets FunctionFS.
        rootdir.on_endpoint_closed();
        assert!(!rootdir.state.lock().has_input_output_endpoints);
        assert!(!rootdir.state.lock().is_online);
        assert_eq!(rootdir.state.lock().control_resets, 1);
    }

    #[fuchsia::test]
    async fn test_async_read_and_write_submission_and_cancellation() {
        starnix_core::testing::spawn_kernel_and_run_sync(|current_task| {
            let fs = FileSystem::new(
                current_task.kernel(),
                CacheMode::Uncached,
                FunctionFs,
                FileSystemOptions::default(),
            )
            .expect("create FunctionFs");
            let info = FsNodeInfo::new(mode!(IFDIR, 0o755), FsCred::root());
            fs.create_root_with_info(
                ROOT_NODE_ID,
                FunctionFsRootDir::new(&current_task.kernel().inspect_node),
                info,
            );
            let rootdir = FunctionFsRootDir::from_fs(&fs);
            let dir = starnix_core::vfs::Namespace::new(Arc::clone(&fs)).root();

            let ep0 = current_task
                .open_namespace_node_at(
                    dir.clone(),
                    CONTROL_ENDPOINT.into(),
                    OpenFlags::RDWR,
                    mode!(IFREG, 0o600),
                    starnix_uapi::vfs::ResolveFlags::empty(),
                )
                .expect("open ep0");
            let ep1_nonblock = current_task
                .open_namespace_node_at(
                    dir.clone(),
                    OUTPUT_ENDPOINT.into(),
                    OpenFlags::RDONLY | OpenFlags::NONBLOCK,
                    mode!(IFREG, 0o600),
                    starnix_uapi::vfs::ResolveFlags::empty(),
                )
                .expect("open ep1 nonblock");
            let ep1_blocking = current_task
                .open_namespace_node_at(
                    dir.clone(),
                    OUTPUT_ENDPOINT.into(),
                    OpenFlags::RDONLY,
                    mode!(IFREG, 0o600),
                    starnix_uapi::vfs::ResolveFlags::empty(),
                )
                .expect("open ep1 blocking");
            let ep2_nonblock = current_task
                .open_namespace_node_at(
                    dir.clone(),
                    INPUT_ENDPOINT.into(),
                    OpenFlags::WRONLY | OpenFlags::NONBLOCK,
                    mode!(IFREG, 0o600),
                    starnix_uapi::vfs::ResolveFlags::empty(),
                )
                .expect("open ep2 nonblock");
            let ep2_blocking = current_task
                .open_namespace_node_at(
                    dir,
                    INPUT_ENDPOINT.into(),
                    OpenFlags::WRONLY,
                    mode!(IFREG, 0o600),
                    starnix_uapi::vfs::ResolveFlags::empty(),
                )
                .expect("open ep2 blocking");

            assert!(!ep0.ops().supports_async_io());
            assert!(ep1_nonblock.ops().supports_async_io());
            assert!(ep2_nonblock.ops().supports_async_io());

            // Before endpoints are created, async_read and async_write return ESHUTDOWN without
            // firing the completer.
            let cb_fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let cb_fired_clone = Arc::clone(&cb_fired);
            let err = ep1_nonblock
                .async_read(
                    current_task,
                    None,
                    64,
                    AsyncReadCompleter::new(move |_| {
                        cb_fired_clone.store(true, Ordering::SeqCst);
                    }),
                )
                .err()
                .expect("expected ESHUTDOWN");
            assert_eq!(err, errno!(ESHUTDOWN));
            assert!(!cb_fired.load(Ordering::SeqCst));

            let (actor, receivers) = ActorHandle::new_pair();
            {
                let mut state = rootdir.state.lock();
                state.session_id = 1;
                state.has_input_output_endpoints = true;
                state.is_online = false;
                state.adb_actor = Some(actor.clone());
            }

            // Offline + NONBLOCK async_write returns EAGAIN without consuming input.
            let cb_fired_clone = Arc::clone(&cb_fired);
            let mut input = VecInputBuffer::new(b"hello");
            let err = ep2_nonblock
                .async_write(
                    current_task,
                    None,
                    &mut input,
                    AsyncWriteCompleter::new(move |_| {
                        cb_fired_clone.store(true, Ordering::SeqCst);
                    }),
                )
                .err()
                .expect("expected EAGAIN");
            assert_eq!(err, errno!(EAGAIN));
            assert_eq!(input.available(), 5);
            assert!(!cb_fired.load(Ordering::SeqCst));

            // Offline + blocking async_write queues directly to the actor under TxWriteBudget
            // instead of falling back to a blocking sync worker, and returns an AsyncIoCanceler.
            let offline_res = Arc::<PendingResult<usize>>::default();
            let offline_res_clone = Arc::clone(&offline_res);
            let mut input = VecInputBuffer::new(b"hello");
            let offline_canceler = ep2_blocking
                .async_write(
                    current_task,
                    None,
                    &mut input,
                    AsyncWriteCompleter::new(move |res| {
                        let _ = offline_res_clone.try_deliver(res);
                    }),
                )
                .expect("offline blocking async_write queues to actor")
                .expect("offline blocking async_write returns canceler");
            assert_eq!(input.available(), 0);
            assert!(offline_res.is_waiting());
            let offline_req = receivers.write_rx.try_recv().expect("queued offline write");
            assert_eq!(offline_req.data, b"hello");
            offline_canceler.cancel();
            assert!(offline_req.is_cancelled());
            drop(offline_req);
            assert!(offline_res.is_waiting());

            // Offline + full TxWriteBudget: blocking async_write returns Ok(None) without
            // consuming input so AIO can queue a DeferredWrite behind the full actor budget.
            let offline_full_permit =
                actor.tx_budget.try_acquire(MAX_PENDING_TX_BYTES).expect("fill offline tx budget");
            let cb_fired_clone = Arc::clone(&cb_fired);
            let mut offline_full_in = VecInputBuffer::new(b"full-offline");
            assert!(
                ep2_blocking
                    .async_write(
                        current_task,
                        None,
                        &mut offline_full_in,
                        AsyncWriteCompleter::new(move |_| {
                            cb_fired_clone.store(true, Ordering::SeqCst);
                        }),
                    )
                    .expect("offline blocking full falls back")
                    .is_none()
            );
            assert_eq!(offline_full_in.available(), 12);
            assert!(!cb_fired.load(Ordering::SeqCst));
            drop(offline_full_permit);

            // Online + full TxWriteBudget: NONBLOCK returns EAGAIN, blocking returns Ok(None),
            // neither consumes input.
            rootdir.state.lock().is_online = true;
            let full_permit =
                actor.tx_budget.try_acquire(MAX_PENDING_TX_BYTES).expect("fill tx budget");

            let cb_fired_clone = Arc::clone(&cb_fired);
            let mut input_nb = VecInputBuffer::new(b"full!");
            assert_eq!(
                ep2_nonblock
                    .async_write(
                        current_task,
                        None,
                        &mut input_nb,
                        AsyncWriteCompleter::new(move |_| {
                            cb_fired_clone.store(true, Ordering::SeqCst);
                        }),
                    )
                    .err(),
                Some(errno!(EAGAIN))
            );
            assert_eq!(input_nb.available(), 5);

            let cb_fired_clone = Arc::clone(&cb_fired);
            let mut input_blk = VecInputBuffer::new(b"full!");
            assert!(
                ep2_blocking
                    .async_write(
                        current_task,
                        None,
                        &mut input_blk,
                        AsyncWriteCompleter::new(move |_| {
                            cb_fired_clone.store(true, Ordering::SeqCst);
                        }),
                    )
                    .expect("blocking full falls back")
                    .is_none()
            );
            assert_eq!(input_blk.available(), 5);
            assert!(!cb_fired.load(Ordering::SeqCst));
            drop(full_permit);

            // Online 0-byte async_write completes immediately with Ok(0) without queuing to actor.
            let zero_res = Arc::<PendingResult<usize>>::default();
            let zero_res_clone = Arc::clone(&zero_res);
            let mut empty_input = VecInputBuffer::new(&[]);
            let _zero_canceler = ep2_nonblock
                .async_write(
                    current_task,
                    None,
                    &mut empty_input,
                    AsyncWriteCompleter::new(move |res| {
                        let _ = zero_res_clone.try_deliver(res);
                    }),
                )
                .expect("zero write ok")
                .expect("zero write handled");
            assert_eq!(zero_res.take_or_cancel(Ok(())), Ok(0));
            assert!(receivers.write_rx.is_empty());

            // Drive AsyncIoCanceler and offline->online FIFO queuing through a live
            // `run_endpoint_actor`: cancelling wakes the actor via cancel_wake_tx, disarms
            // completers, and releases the TxWritePermit without waiting for online/IO, while
            // uncancelled offline writes flush in strict FIFO order once ONLINE arrives.
            rootdir.state.lock().is_online = false;
            let mut exec = fasync::TestExecutor::new_with_fake_time();
            exec.set_fake_time(fasync::MonotonicInstant::from_nanos(0));
            let (adb_proxy, adb_stream) =
                fidl::endpoints::create_proxy_and_stream::<fadb::UsbAdbImpl_Marker>();
            let (bulk_out_proxy, bulk_out_stream) =
                fidl::endpoints::create_proxy_and_stream::<fendpoint::EndpointMarker>();
            let (bulk_in_proxy, bulk_in_stream) =
                fidl::endpoints::create_proxy_and_stream::<fendpoint::EndpointMarker>();
            let mut bulk_out_ep = TestEndpoint::new(bulk_out_stream);
            let mut bulk_in_ep = TestEndpoint::new(bulk_in_stream);
            let mut next_session_fut: Fuse<futures::future::Pending<()>> = Fuse::terminated();

            let mut actor_fut = Box::pin(
                run_endpoint_actor(
                    adb_proxy,
                    None,
                    bulk_out_proxy,
                    None,
                    bulk_in_proxy,
                    &receivers,
                    &mut next_session_fut,
                    Arc::clone(&rootdir.state),
                    Arc::clone(&rootdir.stats),
                    1,
                    None,
                )
                .fuse(),
            );
            {
                let mut init_fut = pin!(async {
                    futures::join!(bulk_out_ep.handle_init(), bulk_in_ep.handle_init());
                });
                loop {
                    let _ = exec.run_until_stalled(&mut actor_fut);
                    if exec.run_until_stalled(&mut init_fut).is_ready() {
                        break;
                    }
                }
                let _ = exec.run_until_stalled(&mut actor_fut);
            }

            // Submit an async read and a full-budget blocking async write while offline.
            let cb_fired_clone = Arc::clone(&cb_fired);
            let read_canceler = ep1_blocking
                .async_read(
                    current_task,
                    None,
                    64,
                    AsyncReadCompleter::new(move |_| {
                        cb_fired_clone.store(true, Ordering::SeqCst);
                    }),
                )
                .expect("async_read submit")
                .expect("async_read supported");

            let cb_fired_clone = Arc::clone(&cb_fired);
            let mut big_input = VecInputBuffer::new(&vec![0x5au8; MAX_PENDING_TX_BYTES]);
            let write_canceler = ep2_blocking
                .async_write(
                    current_task,
                    None,
                    &mut big_input,
                    AsyncWriteCompleter::new(move |_| {
                        cb_fired_clone.store(true, Ordering::SeqCst);
                    }),
                )
                .expect("async_write submit")
                .expect("async_write supported");

            assert!(exec.run_until_stalled(&mut actor_fut).is_pending());
            assert_eq!(actor.tx_budget.try_acquire(1).err(), Some(AcquirePermitError::Full));

            read_canceler.cancel();
            write_canceler.cancel();
            assert!(exec.run_until_stalled(&mut actor_fut).is_pending());

            // The live actor swept both cancelled requests immediately and released the TX budget.
            let check_permit = actor.tx_budget.try_acquire(1).expect("budget freed by cancel wake");
            drop(check_permit);
            assert!(!cb_fired.load(Ordering::SeqCst));

            // Queue two offline blocking writes, deliver an initial OFFLINE status (must not abort
            // pre-online writes), then go ONLINE and verify both flush in strict FIFO order.
            let fifo1_res = Arc::<PendingResult<usize>>::default();
            let fifo1_res_c = Arc::clone(&fifo1_res);
            let mut fifo1_in = VecInputBuffer::new(b"offline-1");
            let _fifo1_canceler = ep2_blocking
                .async_write(
                    current_task,
                    None,
                    &mut fifo1_in,
                    AsyncWriteCompleter::new(move |res| {
                        let _ = fifo1_res_c.try_deliver(res);
                    }),
                )
                .expect("fifo1 submit")
                .expect("fifo1 queued");

            let fifo2_res = Arc::<PendingResult<usize>>::default();
            let fifo2_res_c = Arc::clone(&fifo2_res);
            let mut fifo2_in = VecInputBuffer::new(b"offline-2");
            let _fifo2_canceler = ep2_blocking
                .async_write(
                    current_task,
                    None,
                    &mut fifo2_in,
                    AsyncWriteCompleter::new(move |res| {
                        let _ = fifo2_res_c.try_deliver(res);
                    }),
                )
                .expect("fifo2 submit")
                .expect("fifo2 queued");

            assert!(exec.run_until_stalled(&mut actor_fut).is_pending());
            {
                use fidl::endpoints::RequestStream;
                adb_stream
                    .control_handle()
                    .send_on_status_changed(fadb::StatusFlags::empty())
                    .expect("send initial offline");
                assert!(exec.run_until_stalled(&mut actor_fut).is_pending());
                assert!(fifo1_res.is_waiting());
                assert!(fifo2_res.is_waiting());

                adb_stream
                    .control_handle()
                    .send_on_status_changed(fadb::StatusFlags::ONLINE)
                    .expect("send ONLINE");
            }
            assert!(exec.run_until_stalled(&mut actor_fut).is_pending());
            let tx_batch =
                match exec.run_until_stalled(&mut Box::pin(bulk_in_ep.next_queued_batch())) {
                    std::task::Poll::Ready(b) => b,
                    std::task::Poll::Pending => panic!("expected queued offline writes on ONLINE"),
                };
            assert_eq!(tx_batch.len(), 2);
            assert_eq!(bulk_in_ep.read_request_data(&tx_batch[0]), b"offline-1");
            assert_eq!(bulk_in_ep.read_request_data(&tx_batch[1]), b"offline-2");
            bulk_in_ep.complete(
                crate::endpoint_actor::tests::clone_vmo_id_request(&tx_batch[0]),
                Ok(()),
                9,
            );
            bulk_in_ep.complete(
                crate::endpoint_actor::tests::clone_vmo_id_request(&tx_batch[1]),
                Ok(()),
                9,
            );
            assert!(exec.run_until_stalled(&mut actor_fut).is_pending());
            assert_eq!(fifo1_res.take_or_cancel(Ok(())), Ok(9));
            assert_eq!(fifo2_res.take_or_cancel(Ok(())), Ok(9));

            actor.close();
            assert!(exec.run_until_stalled(&mut actor_fut).is_ready());
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_wait_until_online_and_sync_read_write_roundtrip() {
        // Verify WakeCounter RAII zeroes unhandled wake count on drop.
        let counter = zx::Counter::create();
        let counter_dup =
            counter.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("duplicate wake counter");
        counter.add(3).expect("seed wake counter");
        let guard = WakeCounter::new(counter);
        assert_eq!(counter_dup.read().expect("read counter"), 3);
        drop(guard);
        assert_eq!(counter_dup.read().expect("read zeroed counter"), 0);

        // Verify BoundedVecOutputBuffer grows lazily on write and caps at max_len.
        let mut bounded = BoundedVecOutputBuffer::new(512 * 1024);
        assert_eq!(bounded.available(), 512 * 1024);
        assert_eq!(bounded.write(b"24-byte-adb-header-bytes").expect("write"), 24);
        let bytes = bounded.into_vec();
        assert_eq!(bytes.len(), 24);
        assert!(bytes.capacity() < 4096, "buffer must not pre-allocate full max_len");

        starnix_core::testing::spawn_kernel_and_run_sync(|current_task| {
            let fs = FileSystem::new(
                current_task.kernel(),
                CacheMode::Uncached,
                FunctionFs,
                FileSystemOptions::default(),
            )
            .expect("create functionfs");
            fs.create_root_with_info(
                ROOT_NODE_ID,
                FunctionFsRootDir::new(&current_task.kernel().inspect_node),
                FsNodeInfo::new(mode!(IFDIR, 0o755), FsCred::root()),
            );
            let rootdir = FunctionFsRootDir::from_fs(&fs);

            let ep1_node = rootdir
                .lookup(fs.root(), current_task, OUTPUT_ENDPOINT.into())
                .expect("lookup ep1");
            let ep1_ops =
                ep1_node.create_file_ops(current_task, OpenFlags::RDONLY).expect("open ep1");
            let ep1 = FileObject::new_anonymous(current_task, ep1_ops, ep1_node, OpenFlags::RDONLY);

            let ep2_node =
                rootdir.lookup(fs.root(), current_task, INPUT_ENDPOINT.into()).expect("lookup ep2");
            let ep2_ops =
                ep2_node.create_file_ops(current_task, OpenFlags::WRONLY).expect("open ep2");
            let ep2 = FileObject::new_anonymous(
                current_task,
                ep2_ops,
                Arc::clone(&ep2_node),
                OpenFlags::WRONLY,
            );
            let ep2_nb_ops = ep2_node
                .create_file_ops(current_task, OpenFlags::WRONLY | OpenFlags::NONBLOCK)
                .expect("open ep2 nonblock");
            let ep2_nb = FileObject::new_anonymous(
                current_task,
                ep2_nb_ops,
                ep2_node,
                OpenFlags::WRONLY | OpenFlags::NONBLOCK,
            );

            // 1. wait_until_online: ESHUTDOWN when no endpoints, EAGAIN when offline + NONBLOCK,
            //    and wakes once another thread sets is_online = true.
            assert_eq!(
                rootdir.wait_until_online(current_task, &ep2_nb).err(),
                Some(errno!(ESHUTDOWN))
            );

            let (actor, receivers) = ActorHandle::new_pair();
            {
                let mut state = rootdir.state.lock();
                state.session_id = 1;
                state.has_input_output_endpoints = true;
                state.is_online = false;
                state.adb_actor = Some(actor.clone());
            }
            assert_eq!(
                rootdir.wait_until_online(current_task, &ep2_nb).err(),
                Some(errno!(EAGAIN))
            );

            let state_waker = Arc::clone(&rootdir.state);
            let waker_thread = std::thread::spawn(move || {
                std::thread::yield_now();
                let mut state = state_waker.lock();
                state.is_online = true;
                state.waiters.notify_all();
            });
            let _online_actor = rootdir
                .wait_until_online(current_task, &ep2)
                .expect("wait_until_online wakes on ONLINE");
            waker_thread.join().expect("waker thread joined");

            // 2. Sync 0-byte write returns Ok(0) immediately without queuing.
            let mut empty_in = VecInputBuffer::new(&[]);
            assert_eq!(rootdir.write(current_task, &ep2, &mut empty_in), Ok(0));
            assert!(receivers.write_rx.is_empty());

            // 3. Sync write blocks on full TxWriteBudget WaitQueue until permit drops, then sends.
            let hold_permit =
                actor.tx_budget.try_acquire(MAX_PENDING_TX_BYTES).expect("fill budget");
            let mut nb_in = VecInputBuffer::new(b"nonblock");
            assert_eq!(rootdir.write(current_task, &ep2_nb, &mut nb_in), error!(EAGAIN));
            assert_eq!(nb_in.available(), 8);

            let worker_rx = receivers.write_rx.clone();
            let read_rx = receivers.read_rx.clone();
            let responder_thread = std::thread::spawn(move || {
                std::thread::yield_now();
                drop(hold_permit);
                let write_req = worker_rx.recv_blocking().expect("receive sync write");
                assert_eq!(write_req.data, b"sync-payload");
                let len = write_req.data.len();
                assert!(write_req.complete(Ok(len)));

                let mut read_req = read_rx.recv_blocking().expect("receive sync read");
                let completer = read_req.take_completer().expect("completer");
                completer.complete_with(|out| out.write(b"sync-reply"));
            });

            let mut sync_in = VecInputBuffer::new(b"sync-payload");
            assert_eq!(rootdir.write(current_task, &ep2, &mut sync_in), Ok(12));

            let mut sync_out = VecOutputBuffer::new(64);
            assert_eq!(rootdir.read(current_task, &ep1, &mut sync_out), Ok(10));
            assert_eq!(sync_out.data(), b"sync-reply");

            responder_thread.join().expect("responder thread joined");
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_pending_result_cancel_rejects_late_delivery() {
        let pending = PendingResult::<usize>::default();
        assert_eq!(pending.take_or_cancel(error!(ERESTARTSYS)), error!(ERESTARTSYS));
        assert!(!pending.try_deliver(Ok(42)));
        let mut closure_ran = false;
        assert!(!pending.try_deliver_with(|| {
            closure_ran = true;
            Ok(42)
        }));
        assert!(!closure_ran, "try_deliver_with must not run closure after cancellation");

        let ready = PendingResult::<usize>::default();
        assert!(ready.try_deliver_with(|| Ok(99)));
        assert!(!ready.try_deliver(Ok(100)));
        assert_eq!(ready.take_or_cancel(error!(ERESTARTSYS)), Ok(99));

        let spurious = PendingResult::<usize>::default();
        assert_eq!(spurious.take_or_cancel(Ok(())), error!(EINTR));

        starnix_core::testing::spawn_kernel_and_run_sync(|current_task| {
            let notified = Arc::new(PendingResult::<usize>::default());
            let guard = notified.event.begin_wait();
            let producer = Arc::clone(&notified);
            let handle = std::thread::spawn(move || {
                assert!(producer.try_deliver(Ok(7)));
                assert!(!producer.try_deliver(Ok(8)));
            });
            let wait_result = current_task.block_until(guard, zx::MonotonicInstant::INFINITE);
            handle.join().expect("producer thread joined");
            assert_eq!(notified.take_or_cancel(wait_result), Ok(7));
        })
        .await;
    }

    #[fuchsia::test]
    fn test_dropping_rootdir_terminates_worker_and_releases_state() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();

        let (_inspector, rootdir, device_proxy, mut device_stream, session_wake_rx) =
            setup_session_worker_harness();
        let state_weak = Arc::downgrade(&rootdir.state);
        let mut worker_fut =
            pin!(make_default_worker(&rootdir, device_proxy, session_wake_rx, false));

        assert!(exec.run_until_stalled(&mut worker_fut).is_pending());
        let (_adb_stream1, _out_stream1, _in_stream1) =
            match exec.run_until_stalled(&mut device_stream.next()) {
                Poll::Ready(Some(Ok(fadb::DeviceRequest::StartAdb {
                    interface,
                    bulk_out,
                    bulk_in,
                    responder,
                }))) => {
                    responder.send(Ok(())).expect("send StartAdb #1 Ok");
                    (
                        interface.into_stream(),
                        bulk_out.expect("bulk_out").into_stream(),
                        bulk_in.expect("bulk_in").into_stream(),
                    )
                }
                other => panic!("Expected StartAdb #1, got {other:?}"),
            };
        assert!(exec.run_until_stalled(&mut worker_fut).is_pending());

        // Dropping rootdir closes both session_wake_tx and active actor, driving StopAdb and worker exit.
        drop(rootdir);
        assert!(exec.run_until_stalled(&mut worker_fut).is_pending());
        match exec.run_until_stalled(&mut device_stream.next()) {
            Poll::Ready(Some(Ok(fadb::DeviceRequest::StopAdb { responder }))) => {
                responder.send(Ok(())).expect("send StopAdb #1 Ok");
            }
            other => panic!("Expected StopAdb on rootdir drop, got {other:?}"),
        }
        assert!(exec.run_until_stalled(&mut worker_fut).is_ready());
        drop(worker_fut);
        assert!(state_weak.upgrade().is_none(), "worker must release rootdir state on exit");
    }

    #[fuchsia::test]
    async fn test_read_write_return_eshutdown_when_receiver_dropped() {
        starnix_core::testing::spawn_kernel_and_run_sync(|current_task| {
            let fs = FileSystem::new(
                current_task.kernel(),
                CacheMode::Uncached,
                FunctionFs,
                FileSystemOptions::default(),
            )
            .expect("create functionfs");
            fs.create_root_with_info(
                ROOT_NODE_ID,
                FunctionFsRootDir::new(&current_task.kernel().inspect_node),
                FsNodeInfo::new(mode!(IFDIR, 0o755), FsCred::root()),
            );
            let rootdir = FunctionFsRootDir::from_fs(&fs);

            let ep1_node = rootdir
                .lookup(fs.root(), current_task, OUTPUT_ENDPOINT.into())
                .expect("lookup ep1");
            let ep1_ops =
                ep1_node.create_file_ops(current_task, OpenFlags::RDONLY).expect("open ep1");
            let ep1 = FileObject::new_anonymous(current_task, ep1_ops, ep1_node, OpenFlags::RDONLY);

            let ep2_node =
                rootdir.lookup(fs.root(), current_task, INPUT_ENDPOINT.into()).expect("lookup ep2");
            let ep2_ops =
                ep2_node.create_file_ops(current_task, OpenFlags::WRONLY).expect("open ep2");
            let ep2 = FileObject::new_anonymous(current_task, ep2_ops, ep2_node, OpenFlags::WRONLY);

            let (actor, receivers) = ActorHandle::new_pair();
            {
                let mut state = rootdir.state.lock();
                state.has_input_output_endpoints = true;
                state.is_online = true;
                state.adb_actor = Some(actor);
            }
            drop(receivers);

            let mut out = VecOutputBuffer::new(16);
            assert_eq!(rootdir.read(current_task, &ep1, &mut out), error!(ESHUTDOWN));
            let mut input = VecInputBuffer::new(b"abc");
            assert_eq!(rootdir.write(current_task, &ep2, &mut input), error!(ESHUTDOWN));
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_sync_read_write_drop_actor_before_blocking() {
        starnix_core::testing::spawn_kernel_and_run_sync(|current_task| {
            let fs = FileSystem::new(
                current_task.kernel(),
                CacheMode::Uncached,
                FunctionFs,
                FileSystemOptions::default(),
            )
            .expect("create functionfs");
            fs.create_root_with_info(
                ROOT_NODE_ID,
                FunctionFsRootDir::new(&current_task.kernel().inspect_node),
                FsNodeInfo::new(mode!(IFDIR, 0o755), FsCred::root()),
            );
            let rootdir = FunctionFsRootDir::from_fs(&fs);

            let ep1_node = rootdir
                .lookup(fs.root(), current_task, OUTPUT_ENDPOINT.into())
                .expect("lookup ep1");
            let ep1_ops =
                ep1_node.create_file_ops(current_task, OpenFlags::RDONLY).expect("open ep1");
            let ep1 = FileObject::new_anonymous(current_task, ep1_ops, ep1_node, OpenFlags::RDONLY);

            let ep2_node =
                rootdir.lookup(fs.root(), current_task, INPUT_ENDPOINT.into()).expect("lookup ep2");
            let ep2_ops =
                ep2_node.create_file_ops(current_task, OpenFlags::WRONLY).expect("open ep2");
            let ep2 = FileObject::new_anonymous(current_task, ep2_ops, ep2_node, OpenFlags::WRONLY);

            for test_write in [true, false] {
                let (actor, receivers) = ActorHandle::new_pair();
                {
                    let mut state = rootdir.state.lock();
                    state.has_input_output_endpoints = true;
                    state.is_online = true;
                    state.adb_actor = Some(actor);
                }

                let state_for_worker = Arc::clone(&rootdir.state);
                let handle = std::thread::spawn(move || {
                    if test_write {
                        while receivers.write_rx.is_empty() {
                            std::thread::yield_now();
                        }
                    } else {
                        while receivers.read_rx.is_empty() {
                            std::thread::yield_now();
                        }
                    }
                    state_for_worker.lock().adb_actor = None;
                    drop(receivers);
                });

                // Dropping `receivers` and `state.adb_actor` drops the queued request only when
                // the caller did not retain its cloned `ActorHandle` across `block_until`, waking
                // the caller via `Async{Read,Write}Completer::drop` (`ECANCELED`).
                if test_write {
                    let mut input = VecInputBuffer::new(b"queued");
                    assert_eq!(rootdir.write(current_task, &ep2, &mut input), error!(ECANCELED));
                } else {
                    let mut out = VecOutputBuffer::new(16);
                    assert_eq!(rootdir.read(current_task, &ep1, &mut out), error!(ECANCELED));
                }
                handle.join().expect("worker thread joined");
            }
        })
        .await;
    }
}
