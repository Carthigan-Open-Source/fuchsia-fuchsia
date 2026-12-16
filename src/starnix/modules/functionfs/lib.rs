// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#![recursion_limit = "256"]

mod adb_policy;
mod endpoint_actor;
mod slot_pool;

use fidl_fuchsia_hardware_adb as fadb;
use fuchsia_async::{self as fasync, TimeoutExt as _};
use fuchsia_component::client::Service;
use fuchsia_inspect as inspect;
use futures::{FutureExt, StreamExt, pin_mut};
use futures_util as _;
use starnix_core::power::{
    OwnedMessageCounter, OwnedMessageCounterHandle, create_proxy_for_wake_events_counter_zero,
};
use starnix_core::task::{CurrentTask, EventHandler, Kernel, WaitCanceler, WaitQueue, Waiter};
use starnix_core::vfs::pseudo::vec_directory::{VecDirectory, VecDirectoryEntry};
use starnix_core::vfs::{
    CacheMode, DirEntry, DirectoryEntryType, FileObject, FileObjectState, FileOps, FileSystem,
    FileSystemHandle, FileSystemOps, FileSystemOptions, FsNode, FsNodeInfo, FsNodeOps, FsStr,
    InputBuffer, OutputBuffer, fileops_impl_noop_sync, fileops_impl_seekless,
    fs_node_impl_dir_readonly, fs_node_impl_not_dir,
};
use starnix_logging::{log_info, log_warn, track_stub};
use starnix_sync::{FunctionFsResultLock, FunctionFsStateLock, InterruptibleEvent, LockDepMutex};
use starnix_types::vfs::default_statfs;
use starnix_uapi::auth::FsCred;
use starnix_uapi::errors::Errno;
use starnix_uapi::file_mode::mode;
use starnix_uapi::open_flags::OpenFlags;
use starnix_uapi::vfs::FdEvents;
use starnix_uapi::{
    errno, error, gid_t, ino_t, statfs, uid_t, usb_functionfs_event,
    usb_functionfs_event_type_FUNCTIONFS_BIND, usb_functionfs_event_type_FUNCTIONFS_DISABLE,
    usb_functionfs_event_type_FUNCTIONFS_ENABLE, usb_functionfs_event_type_FUNCTIONFS_UNBIND,
};
use std::borrow::Cow;
use std::collections::VecDeque;
use std::convert::Infallible;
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
}

impl<T> Default for PendingResult<T> {
    fn default() -> Self {
        Self { event: InterruptibleEvent::new(), state: LockDepMutex::new(PendingState::Waiting) }
    }
}

impl<T> PendingResult<T> {
    pub(crate) fn try_deliver(&self, res: Result<T, Errno>) -> bool {
        let mut state = self.state.lock();
        if matches!(*state, PendingState::Waiting) {
            *state = PendingState::Ready(res);
            drop(state);
            self.event.notify();
            true
        } else {
            false
        }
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

    #[cfg(test)]
    pub(crate) fn is_waiting(&self) -> bool {
        matches!(*self.state.lock(), PendingState::Waiting)
    }
}

struct ReadCommand {
    pending: Arc<PendingResult<Vec<u8>>>,
}

impl Drop for ReadCommand {
    fn drop(&mut self) {
        let _ = self.pending.try_deliver(error!(ESHUTDOWN));
    }
}

struct WriteCommand {
    data: Vec<u8>,
    pending: Arc<PendingResult<usize>>,
}

impl Drop for WriteCommand {
    fn drop(&mut self) {
        let _ = self.pending.try_deliver(error!(ESHUTDOWN));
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
                });
            }

            Ok(inspector)
        })
    })
}

/// Handle all of the ADB messages in an async context.
/// We receive commands from the main thread and then proxy them into the ADB channel.
/// We want to hold the wakelock until we have at least one outstanding read, because we
/// are always woken up on a new message. (If we have no outstanding reads we will not
/// receive any new messages).
///
/// At the same time we still need to handle writes and events. These are handled by always
/// clearing the proxy signal, but only clearing the kernel signal if we have an outstanding read.
async fn handle_adb(
    proxy: fadb::UsbAdbImpl_Proxy,
    message_counter: Option<OwnedMessageCounterHandle>,
    read_commands: async_channel::Receiver<ReadCommand>,
    write_commands: async_channel::Receiver<WriteCommand>,
    closed_rx: async_channel::Receiver<Infallible>,
    state: Arc<LockDepMutex<FunctionFsState, FunctionFsStateLock>>,
    stats: Arc<FunctionFsStats>,
    session_id: u64,
) {
    /// Handle all of the events coming from the ADB device.
    ///
    /// adbd expects to receive events FUNCTIONFS_BIND, FUNCTIONFS_ENABLE, FUNCTION_DISABLE, and
    /// FUNCTIONFS_UNBIND in that order. If it receives these events out of order or does not
    /// receive some of the adb events, it may behave unexpectedly. In particular, please reference
    /// the `StartMonitor` function in `UsbFfsConnection` of `adb/daemon/usb.cpp`.
    ///
    /// A FUNCTIONFS_BIND event is enqueued synchronously by `create_endpoints` as soon as
    /// descriptors are written to ep0 and endpoints are established. When the driver is ready to
    /// take input it will send an `OnStatusChanged{ ONLINE }` event, which is when this module
    /// sends the FUNCTIONFS_ENABLE event to indicate that adbd should start processing data.
    ///
    /// When the driver sends an `OnStatusChanged{}` event, meaning that it's not online anymore.
    /// The module will send a FUNCTIONFS_DISABLE event to stop processing data. When the stream
    /// closes, we've unbound from the driver, and the module sends a FUNCTIONFS_UNBIND event.
    async fn handle_events(
        mut stream: fadb::UsbAdbImpl_EventStream,
        message_counter: Option<&OwnedMessageCounter>,
        state: Arc<LockDepMutex<FunctionFsState, FunctionFsStateLock>>,
        session_id: u64,
    ) {
        while let Some(Ok(fadb::UsbAdbImpl_Event::OnStatusChanged { status })) = stream.next().await
        {
            let is_online = status == fadb::StatusFlags::ONLINE;
            {
                let mut state_locked = state.lock();
                if state_locked.session_id != session_id {
                    return;
                }
                state_locked.is_online = is_online;
                state_locked.event_queue.push_back(usb_functionfs_event {
                    type_: if is_online {
                        usb_functionfs_event_type_FUNCTIONFS_ENABLE
                    } else {
                        usb_functionfs_event_type_FUNCTIONFS_DISABLE
                    } as u8,
                    ..Default::default()
                });
                state_locked.record_event(if is_online { "ENABLE" } else { "DISABLE" });
                state_locked.waiters.notify_fd_events(FdEvents::POLLIN);
                state_locked.waiters.notify_all();
            }

            // We can simply clear this after getting a response because we care about
            // reads. Allow new FIDL messages to come through and only go to sleep if
            // we have an outstanding read.
            if let Some(counter) = message_counter {
                counter.mark_handled();
            }
        }

        let old_session = {
            let mut state_locked = state.lock();
            if state_locked.session_id == session_id {
                state_locked.is_online = false;
                state_locked.has_input_output_endpoints = false;
                let old_session = state_locked.active_session.take();
                state_locked.event_queue.push_back(usb_functionfs_event {
                    type_: usb_functionfs_event_type_FUNCTIONFS_UNBIND as u8,
                    ..Default::default()
                });
                state_locked.record_event("UNBIND");
                state_locked.waiters.notify_fd_events(FdEvents::POLLIN);
                state_locked.waiters.notify_all();
                old_session
            } else {
                None
            }
        };
        if let Some(session) = old_session {
            session.close();
        }
    }

    /// Consumes a stream of instants and decrements `message_counter` after
    /// each one. As long as one of the instants written to this channel is
    /// still in the future, we want to keep the container awake.
    ///
    /// NOTE: We're reusing `message_counter` in a way that's perhaps confusing:
    /// both as the number of "in flight" requests, and to track whether the ADB
    /// session seems to be idle or not. It may be clearer to have two separate
    /// counters.
    async fn handle_idle_timeouts(
        timeouts: async_channel::Receiver<zx::MonotonicInstant>,
        message_counter: Option<&OwnedMessageCounter>,
    ) {
        timeouts
            .for_each(|timeout| async move {
                use fasync::WakeupTime;
                timeout.into_timer().await;
                if let Some(counter) = message_counter {
                    counter.mark_handled();
                }
            })
            .await
    }

    /// Handle the commands coming from the main thread.
    async fn handle_read_commands(
        proxy: &fadb::UsbAdbImpl_Proxy,
        timeouts_sender: async_channel::Sender<zx::MonotonicInstant>,
        commands: async_channel::Receiver<ReadCommand>,
        stats: &FunctionFsStats,
    ) {
        let timeouts_sender = &timeouts_sender;
        commands
            .for_each(|cmd| async move {
                // Queue up our receive future. We want to do this before we decrement the counter,
                // which potentially allows the container to suspend.
                let receive_future = proxy.receive();

                // Don't decrement the message counter immediately. Instead, we
                // keep the container awake for some amount of time to allow
                // Starnix to react to the message. Otherwise, the container
                // might go directly to sleep without doing anything.
                timeouts_sender
                    .send(zx::MonotonicInstant::after(ADB_INTERACTION_TIMEOUT))
                    .await
                    .expect("Should be able to send timeout");

                let response = match receive_future.await {
                    Err(err) => {
                        if err.is_closed() {
                            log_info!("Receive failed due to connection shutdown: {err}");
                            error!(ESHUTDOWN)
                        } else {
                            log_warn!("Failed to call UsbAdbImpl.Receive: {err}");
                            stats.ep1_read_errors.fetch_add(1, Ordering::Relaxed);
                            error!(EINVAL)
                        }
                    }
                    Ok(Err(err)) => {
                        let status = zx::Status::err_from_raw(err);
                        if matches!(
                            status,
                            zx::Status::BAD_STATE | zx::Status::CANCELED | zx::Status::PEER_CLOSED
                        ) {
                            log_info!("Receive failed due to connection shutdown: {status}");
                            error!(ESHUTDOWN)
                        } else {
                            log_warn!("Failed to receive data from adb driver: {status}");
                            stats.ep1_read_errors.fetch_add(1, Ordering::Relaxed);
                            error!(EINVAL)
                        }
                    }
                    Ok(Ok(payload)) => {
                        stats
                            .ep1_total_bytes_read
                            .fetch_add(payload.len() as u64, Ordering::Relaxed);
                        stats.ep1_read_count.fetch_add(1, Ordering::Relaxed);
                        Ok(payload)
                    }
                };

                let _ = cmd.pending.try_deliver(response);
            })
            .await;
    }

    /// Handle the commands coming from the main thread.
    async fn handle_write_commands(
        proxy: &fadb::UsbAdbImpl_Proxy,
        timeouts_sender: async_channel::Sender<zx::MonotonicInstant>,
        commands: async_channel::Receiver<WriteCommand>,
        stats: &FunctionFsStats,
    ) {
        let timeouts_sender = &timeouts_sender;
        commands
            .for_each(|cmd| async move {
                let response = match proxy.queue_tx(&cmd.data).await {
                    Err(err) => {
                        if err.is_closed() {
                            log_info!("QueueTx failed due to connection shutdown: {err}");
                            error!(ESHUTDOWN)
                        } else {
                            log_warn!("Failed to call UsbAdbImpl.QueueTx: {err}");
                            stats.ep2_write_errors.fetch_add(1, Ordering::Relaxed);
                            error!(EINVAL)
                        }
                    }
                    Ok(Err(err)) => {
                        let status = zx::Status::err_from_raw(err);
                        if matches!(
                            status,
                            zx::Status::BAD_STATE | zx::Status::CANCELED | zx::Status::PEER_CLOSED
                        ) {
                            log_info!("QueueTx failed due to connection shutdown: {status}");
                            error!(ESHUTDOWN)
                        } else {
                            log_warn!("Failed to queue data to adb driver: {status}");
                            stats.ep2_write_errors.fetch_add(1, Ordering::Relaxed);
                            error!(EINVAL)
                        }
                    }
                    Ok(Ok(_)) => {
                        stats
                            .ep2_total_bytes_written
                            .fetch_add(cmd.data.len() as u64, Ordering::Relaxed);
                        stats.ep2_write_count.fetch_add(1, Ordering::Relaxed);
                        Ok(cmd.data.len())
                    }
                };

                // Don't decrement the message counter immediately. We use the
                // ADB output as a signal that the ADB session is still
                // interactive.
                timeouts_sender
                    .send(zx::MonotonicInstant::after(ADB_INTERACTION_TIMEOUT))
                    .await
                    .expect("Should be able to send timeout");

                let _ = cmd.pending.try_deliver(response);
            })
            .await;
    }

    let (timeouts_sender, timeouts_receiver) = async_channel::unbounded();
    {
        let event_future =
            handle_events(proxy.take_event_stream(), message_counter.as_deref(), state, session_id);
        let write_commands_future =
            handle_write_commands(&proxy, timeouts_sender.clone(), write_commands.clone(), &stats);
        let read_commands_future =
            handle_read_commands(&proxy, timeouts_sender, read_commands.clone(), &stats);
        let timeout_future = handle_idle_timeouts(timeouts_receiver, message_counter.as_deref());
        let session_future = futures::future::join4(
            event_future,
            write_commands_future,
            read_commands_future,
            timeout_future,
        )
        .fuse();
        let closed_future = closed_rx.recv().fuse();
        pin_mut!(session_future, closed_future);
        futures::select_biased! {
            _ = closed_future => {}
            _ = session_future => {}
        }
    }

    drop(proxy);
    read_commands.close();
    while read_commands.try_recv().is_ok() {}
    write_commands.close();
    while write_commands.try_recv().is_ok() {}
    drop(message_counter);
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

struct SessionChannels {
    read_tx: async_channel::Sender<ReadCommand>,
    write_tx: async_channel::Sender<WriteCommand>,
    closed_tx: async_channel::Sender<Infallible>,
}

impl SessionChannels {
    fn close(self) {
        self.read_tx.close();
        self.write_tx.close();
        self.closed_tx.close();
    }
}

#[derive(Default)]
pub(crate) struct FunctionFsState {
    // Keeps track of the number of open FileObjects across FunctionFS endpoints (ep0, ep1, ep2).
    // When all FileObjects are closed, the filesystem resets to its initial state (`ffs->opened`).
    // See https://docs.kernel.org/usb/functionfs.html.
    num_open_file_objects: usize,

    // Monotonically increasing session ID to prevent stale async event streams from
    // injecting FUNCTIONFS_UNBIND/DISABLE into a newly opened control session.
    pub(crate) session_id: u64,

    // Whether the FunctionFS has input/output endpoints, which are /ep2 and /ep1
    // respectively. /ep0 is the control endpoint and is always available.
    pub(crate) has_input_output_endpoints: bool,

    // Whether the FunctionFS is currently online (host connected).
    pub(crate) is_online: bool,

    // Number of times all control endpoints have closed and reset the filesystem.
    control_resets: u64,

    // Bounded ring buffer of lifecycle events exposed via lazy Inspect.
    event_history: VecDeque<EventRecord>,
    next_event_id: usize,

    // Per-session read/write command channels and close signal for the currently active session.
    active_session: Option<SessionChannels>,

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
    pub(crate) fn set_test_active_session(&mut self) -> async_channel::Receiver<Infallible> {
        let (read_tx, _read_rx) = async_channel::unbounded();
        let (write_tx, _write_rx) = async_channel::unbounded();
        let (closed_tx, closed_rx) = async_channel::bounded(1);
        self.active_session = Some(SessionChannels { read_tx, write_tx, closed_tx });
        closed_rx
    }

    #[cfg(test)]
    pub(crate) fn has_active_session(&self) -> bool {
        self.active_session.is_some()
    }
}

#[allow(dead_code)]
pub(crate) fn teardown_session_state(
    state: &Arc<LockDepMutex<FunctionFsState, FunctionFsStateLock>>,
    session_id: u64,
) {
    let old_session = {
        let mut state_locked = state.lock();
        if state_locked.session_id != session_id {
            return;
        }
        state_locked.is_online = false;
        state_locked.has_input_output_endpoints = false;
        let old_session = state_locked.active_session.take();
        state_locked.event_queue.push_back(usb_functionfs_event {
            type_: usb_functionfs_event_type_FUNCTIONFS_UNBIND as u8,
            ..Default::default()
        });
        state_locked.record_event("UNBIND");
        state_locked.waiters.notify_fd_events(FdEvents::POLLIN);
        state_locked.waiters.notify_all();
        old_session
    };
    if let Some(session) = old_session {
        session.close();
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

struct SessionSpec {
    read_commands: async_channel::Receiver<ReadCommand>,
    write_commands: async_channel::Receiver<WriteCommand>,
    closed_rx: async_channel::Receiver<Infallible>,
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
) -> Result<
    (fadb::DeviceProxy, fadb::UsbAdbImpl_Proxy, Option<OwnedMessageCounterHandle>),
    StartAdbError,
> {
    let (adb_client, server_end) = fidl::endpoints::create_endpoints::<fadb::UsbAdbImpl_Marker>();
    let (adb_channel, message_counter) = match proxy {
        AdbProxyMode::None => (adb_client.into_channel(), None),
        AdbProxyMode::WakeContainer => {
            let (channel, message_counter) = create_proxy_for_wake_events_counter_zero(
                adb_client.into_channel(),
                "adb".to_string(),
            );
            (channel, Some(OwnedMessageCounter::new("adb", Some(message_counter))))
        }
    };

    let start_res = device_proxy
        .start_adb(server_end, None, None)
        .map(Some)
        .on_timeout(fasync::MonotonicInstant::after(ADB_CONTROL_RPC_TIMEOUT), || None)
        .await;

    let err = match start_res {
        Some(Ok(Ok(()))) => {
            let adb_proxy =
                fadb::UsbAdbImpl_Proxy::new(fidl::AsyncChannel::from_channel(adb_channel));
            return Ok((device_proxy, adb_proxy, message_counter));
        }
        Some(Ok(Err(status))) => StartAdbError::DriverError(zx::Status::err_from_raw(status)),
        Some(Err(err)) if err.is_closed() => StartAdbError::FidlClosed,
        Some(Err(err)) => StartAdbError::FidlError(err.to_string()),
        None => StartAdbError::TimedOut,
    };

    drop(adb_channel);
    drop(message_counter);
    Err(err)
}

async fn connect_to_device(
    proxy: AdbProxyMode,
) -> Result<
    (fadb::DeviceProxy, fadb::UsbAdbImpl_Proxy, Option<OwnedMessageCounterHandle>),
    StartAdbError,
> {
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
    device_proxy
        .stop_adb()
        .map(|res| match res {
            Ok(Ok(())) => {}
            Ok(Err(status)) => {
                log_warn!("Failed to stop adb driver: {}", zx::Status::err_from_raw(status));
            }
            Err(err) => {
                if !err.is_closed() {
                    log_warn!("FIDL error calling StopAdb: {err}");
                }
            }
        })
        .on_timeout(fasync::MonotonicInstant::after(ADB_CONTROL_RPC_TIMEOUT), || {
            log_warn!(
                "Timed out after {}s waiting for StopAdb",
                ADB_CONTROL_RPC_TIMEOUT.into_seconds()
            );
        })
        .await;
}

/// Waits `ADB_RECONNECT_RETRY_DELAY` before retrying, returning `false` immediately if `closed_rx`
/// closes first.
async fn wait_retry_delay(closed_rx: &async_channel::Receiver<Infallible>) -> bool {
    closed_rx
        .recv()
        .map(|_| false)
        .on_timeout(fasync::MonotonicInstant::after(ADB_RECONNECT_RETRY_DELAY), || true)
        .await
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

async fn run_adb_sessions<C, CFut, H, HFut, W, WFut, S>(
    session_wake_rx: async_channel::Receiver<()>,
    mut connect_fn: C,
    mut has_instances_fn: H,
    mut open_watcher_fn: W,
    state: Arc<LockDepMutex<FunctionFsState, FunctionFsStateLock>>,
    stats: Arc<FunctionFsStats>,
) where
    C: FnMut() -> CFut,
    CFut: Future<
        Output = Result<
            (fadb::DeviceProxy, fadb::UsbAdbImpl_Proxy, Option<OwnedMessageCounterHandle>),
            StartAdbError,
        >,
    >,
    H: FnMut() -> HFut,
    HFut: Future<Output = bool>,
    W: FnMut() -> WFut,
    WFut: Future<Output = Option<S>>,
    S: futures::Stream + Unpin,
{
    loop {
        let session = match take_pending_session(&state, &session_wake_rx) {
            Some(session) => session,
            None => {
                if session_wake_rx.recv().await.is_err() {
                    break;
                }
                continue;
            }
        };
        let SessionSpec { read_commands, write_commands, closed_rx, session_id } = session;
        let mut last_connect_err: Option<StartAdbError> = None;
        loop {
            if closed_rx.is_closed() || !is_session_active(&state, session_id) {
                break;
            }

            // Try connecting to the ADB device asynchronously.
            match connect_fn().await {
                Ok((device_proxy, adb_proxy, message_counter)) => {
                    last_connect_err = None;
                    if !closed_rx.is_closed() && is_session_active(&state, session_id) {
                        handle_adb(
                            adb_proxy,
                            message_counter,
                            read_commands.clone(),
                            write_commands.clone(),
                            closed_rx.clone(),
                            Arc::clone(&state),
                            Arc::clone(&stats),
                            session_id,
                        )
                        .await;
                    } else {
                        drop(adb_proxy);
                        drop(message_counter);
                    }

                    stop_adb_bounded(&device_proxy).await;
                }
                Err(err) => {
                    err.log_if_needed(&mut last_connect_err);
                    if !wait_retry_delay(&closed_rx).await {
                        break;
                    }
                }
            }

            if closed_rx.is_closed() || !is_session_active(&state, session_id) {
                break;
            }

            // If no ADB instances currently exist, open a watcher lazily so events are not
            // buffered while connected, and park until an instance appears.
            if !has_instances_fn().await {
                let mut watcher: Option<S> = open_watcher_fn().await;
                if let Some(w) = watcher.as_mut() {
                    let closed_fut = closed_rx.recv().fuse();
                    let watch_fut = w.next().fuse();
                    pin_mut!(closed_fut, watch_fut);
                    let stream_ended = futures::select_biased! {
                        _ = closed_fut => break,
                        item = watch_fut => item.is_none(),
                    };
                    drop(watcher);
                    if stream_ended && !wait_retry_delay(&closed_rx).await {
                        break;
                    }
                } else if !wait_retry_delay(&closed_rx).await {
                    break;
                }
            }
        }
    }
}

async fn manage_adb_sessions(
    session_wake_rx: async_channel::Receiver<()>,
    state: Arc<LockDepMutex<FunctionFsState, FunctionFsStateLock>>,
    stats: Arc<FunctionFsStats>,
) {
    run_adb_sessions(
        session_wake_rx,
        || connect_to_device(AdbProxyMode::WakeContainer),
        || async {
            match Service::open(fadb::ServiceMarker) {
                Ok(service) => service
                    .enumerate()
                    .await
                    .map(|instances| !instances.is_empty())
                    .unwrap_or(false),
                Err(_) => false,
            }
        },
        || async {
            let service = Service::open(fadb::ServiceMarker).ok()?;
            let stream = service.watch().await.ok()?;
            Some(stream.take_while(|res| futures::future::ready(res.is_ok())))
        },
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
        let (session_wake_tx, pending_session, active_session) = {
            let mut state = self.state.lock();
            state.has_input_output_endpoints = false;
            (
                state.session_wake_tx.take(),
                state.pending_session.take(),
                state.active_session.take(),
            )
        };
        if let Some(wake_tx) = session_wake_tx {
            wake_tx.close();
        }
        drop(pending_session);
        if let Some(session) = active_session {
            session.close();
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
        let (new_worker_rx, superseded_pending, old_session) = {
            let mut state = self.state.lock();

            // create_endpoints can be called multiple times as descriptors are written
            // to the control endpoint.
            if state.has_input_output_endpoints {
                return None;
            }

            state.session_id = state.session_id.wrapping_add(1);
            state.is_online = false;
            let session_id = state.session_id;

            let (read_command_sender, read_command_receiver) = async_channel::unbounded();
            let (write_command_sender, write_command_receiver) = async_channel::unbounded();
            let (closed_tx, closed_rx) = async_channel::unbounded();
            let old_session = state.active_session.replace(SessionChannels {
                read_tx: read_command_sender,
                write_tx: write_command_sender,
                closed_tx,
            });
            let superseded_pending = state.pending_session.replace(SessionSpec {
                read_commands: read_command_receiver,
                write_commands: write_command_receiver,
                closed_rx,
                session_id,
            });

            let mut new_worker_rx = None;
            let wake_res = state
                .session_wake_tx
                .get_or_insert_with(|| {
                    let (tx, rx) = async_channel::bounded(1);
                    new_worker_rx = Some(rx);
                    tx
                })
                .try_send(());
            if let Err(async_channel::TrySendError::Closed(())) = wake_res {
                log_warn!("FunctionFS ADB session worker exited unexpectedly");
            }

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
            (new_worker_rx, superseded_pending, old_session)
        };

        drop(superseded_pending);
        if let Some(session) = old_session {
            session.close();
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
        // resets to its initial state and signals the session worker to stop the active ADB
        // session.
        let (old_session, pending_session) = {
            let mut state = self.state.lock();
            state.num_open_file_objects -= 1;
            state.record_event(event);
            if state.num_open_file_objects == 0 {
                state.session_id = state.session_id.wrapping_add(1);
                let old_session = state.active_session.take();
                let pending_session = state.pending_session.take();
                state.has_input_output_endpoints = false;
                state.is_online = false;
                state.event_queue.clear();
                state.control_resets += 1;
                state.record_event("CONTROL_RESET");
                state.waiters.notify_all();
                (old_session, pending_session)
            } else {
                (None, None)
            }
        };

        drop(pending_session);
        if let Some(session) = old_session {
            session.close();
        }
    }

    fn wait_until_online<T>(
        &self,
        current_task: &CurrentTask,
        file: &FileObject,
        extract: impl Fn(&SessionChannels) -> T,
    ) -> Result<T, Errno> {
        let initial_session_id = self.state.lock().session_id;
        loop {
            let waiter = {
                let state = self.state.lock();
                if !state.has_input_output_endpoints || state.session_id != initial_session_id {
                    return error!(ESHUTDOWN);
                }
                if state.is_online {
                    return state.active_session.as_ref().map(&extract).ok_or_else(|| {
                        log_warn!(
                            "FunctionFs endpoint I/O called by task {} (pid {}), but active_session is None (ENODEV)",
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

    fn available(&self) -> usize {
        let state = self.state.lock();
        state.event_queue.len()
    }

    fn write(
        &self,
        current_task: &CurrentTask,
        file: &FileObject,
        data: Vec<u8>,
    ) -> Result<usize, Errno> {
        let write_tx = self.wait_until_online(current_task, file, |s| s.write_tx.clone())?;

        let pending = Arc::<PendingResult<usize>>::default();
        let guard = pending.event.begin_wait();
        write_tx.send_blocking(WriteCommand { data, pending: pending.clone() }).map_err(|err| {
            log_warn!(
                "FunctionFsRootDir::write (ep2 bulk IN) failed to send command for task {} (pid {}): {err}",
                current_task.command(),
                current_task.get_pid()
            );
            errno!(ESHUTDOWN)
        })?;
        drop(write_tx);

        let wait_result = current_task.block_until(guard, zx::MonotonicInstant::INFINITE);
        pending.take_or_cancel(wait_result)
    }

    fn read(&self, current_task: &CurrentTask, file: &FileObject) -> Result<Vec<u8>, Errno> {
        let read_tx = self.wait_until_online(current_task, file, |s| s.read_tx.clone())?;

        let pending = Arc::<PendingResult<Vec<u8>>>::default();
        let guard = pending.event.begin_wait();
        read_tx.send_blocking(ReadCommand { pending: pending.clone() }).map_err(|err| {
            log_warn!(
                "FunctionFsRootDir::read (ep1 bulk OUT) failed to send command for task {} (pid {}): {err}",
                current_task.command(),
                current_task.get_pid()
            );
            errno!(ESHUTDOWN)
        })?;
        drop(read_tx);

        let wait_result = current_task.block_until(guard, zx::MonotonicInstant::INFINITE);
        pending.take_or_cancel(wait_result)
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
        let rootdir = fs
            .root()
            .node
            .downcast_ops::<FunctionFsRootDir>()
            .expect("failed to downcast functionfs root dir");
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
        let bytes = data.read_all().map_err(|err| {
            log_warn!(
                "FunctionFsInputEndpoint (ep2 bulk IN) input buffer read failed for task {} (pid {}): {err}",
                current_task.command(),
                current_task.get_pid()
            );
            err
        })?;
        let rootdir = FunctionFsRootDir::from_file(file);
        rootdir.write(current_task, file, bytes)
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
        let rootdir = FunctionFsRootDir::from_file(file);
        let payload = rootdir.read(current_task, file)?;
        if payload.len() > data.available() {
            // This means the data will only be partially written, with the rest discarded.
            // Instead of attempting this, we'll instead return error to the client.
            log_warn!(
                "FunctionFsOutputFileObject (ep1 bulk OUT) buffer overflow for task {} (pid {}): payload len {} > buffer avail {}",
                current_task.command(),
                current_task.get_pid(),
                payload.len(),
                data.available()
            );
            rootdir.stats.ep1_buffer_overflow_errors.fetch_add(1, Ordering::Relaxed);
            return error!(EINVAL);
        }

        data.write(&payload).map_err(|err| {
            log_warn!(
                "FunctionFsOutputFileObject (ep1 bulk OUT) output buffer write failed for task {} (pid {}): {err}",
                current_task.command(),
                current_task.get_pid()
            );
            err
        })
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
    use diagnostics_assertions::{AnyProperty, TreeAssertion, assert_data_tree};
    use fidl::endpoints::RequestStream;
    use std::pin::pin;
    use std::task::Poll;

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

            let (proxy, mut stream) =
                fidl::endpoints::create_proxy_and_stream::<fadb::UsbAdbImpl_Marker>();
            let (read_sender, read_receiver) = async_channel::unbounded();
            let (write_sender, write_receiver) = async_channel::unbounded();

            // Simulate the BIND event and endpoints established by create_endpoints().
            {
                let mut state = rootdir.state.lock();
                state.has_input_output_endpoints = true;
                state.event_queue.push_back(usb_functionfs_event {
                    type_: usb_functionfs_event_type_FUNCTIONFS_BIND as u8,
                    ..Default::default()
                });
                state.record_event("BIND");
            }

            let (_closed_tx, closed_rx) = async_channel::unbounded();
            let adb_fut = handle_adb(
                proxy,
                None,
                read_receiver,
                write_receiver,
                closed_rx,
                Arc::clone(&rootdir.state),
                Arc::clone(&rootdir.stats),
                0,
            );

            let driver_fut = async move {
                // Transition to ONLINE.
                stream
                    .control_handle()
                    .send_on_status_changed(fadb::StatusFlags::ONLINE)
                    .expect("send ONLINE status");

                // 1. Successful Receive (4 bytes).
                let read_ok = Arc::<PendingResult<Vec<u8>>>::default();
                read_sender
                    .send(ReadCommand { pending: read_ok.clone() })
                    .await
                    .expect("send read command");
                match stream.next().await.expect("stream item").expect("fidl request") {
                    fadb::UsbAdbImpl_Request::Receive { responder } => {
                        responder.send(Ok(&[1, 2, 3, 4])).expect("send Receive Ok");
                    }
                    other => panic!("Unexpected request: {other:?}"),
                }

                // 2. Genuine driver error on Receive (ZX_ERR_IO) -> increments read_errors.
                let read_io_err = Arc::<PendingResult<Vec<u8>>>::default();
                read_sender
                    .send(ReadCommand { pending: read_io_err.clone() })
                    .await
                    .expect("send read command");
                match stream.next().await.expect("stream item").expect("fidl request") {
                    fadb::UsbAdbImpl_Request::Receive { responder } => {
                        responder
                            .send(Err(zx::Status::IO.into_raw()))
                            .expect("send Receive IO error");
                    }
                    other => panic!("Unexpected request: {other:?}"),
                }

                // 3. Expected shutdown errors on Receive -> must return ESHUTDOWN and NOT
                // increment read_errors.
                let mut read_shutdown_errs = Vec::new();
                for status in [zx::Status::BAD_STATE, zx::Status::CANCELED, zx::Status::PEER_CLOSED]
                {
                    let pending = Arc::<PendingResult<Vec<u8>>>::default();
                    read_sender
                        .send(ReadCommand { pending: pending.clone() })
                        .await
                        .expect("send read command");
                    read_shutdown_errs.push(pending);
                    match stream.next().await.expect("stream item").expect("fidl request") {
                        fadb::UsbAdbImpl_Request::Receive { responder } => {
                            responder
                                .send(Err(status.into_raw()))
                                .expect("send Receive shutdown error");
                        }
                        other => panic!("Unexpected request: {other:?}"),
                    }
                }

                // 4. Successful QueueTx (5 bytes).
                let write_ok = Arc::<PendingResult<usize>>::default();
                write_sender
                    .send(WriteCommand {
                        data: vec![10, 20, 30, 40, 50],
                        pending: write_ok.clone(),
                    })
                    .await
                    .expect("send write command");
                match stream.next().await.expect("stream item").expect("fidl request") {
                    fadb::UsbAdbImpl_Request::QueueTx { data, responder } => {
                        assert_eq!(data, vec![10, 20, 30, 40, 50]);
                        responder.send(Ok(())).expect("send QueueTx Ok");
                    }
                    other => panic!("Unexpected request: {other:?}"),
                }

                // 5. Genuine driver error on QueueTx (ZX_ERR_IO) -> increments write_errors.
                let write_io_err = Arc::<PendingResult<usize>>::default();
                write_sender
                    .send(WriteCommand { data: vec![1, 2], pending: write_io_err.clone() })
                    .await
                    .expect("send write command");
                match stream.next().await.expect("stream item").expect("fidl request") {
                    fadb::UsbAdbImpl_Request::QueueTx { responder, .. } => {
                        responder
                            .send(Err(zx::Status::IO.into_raw()))
                            .expect("send QueueTx IO error");
                    }
                    other => panic!("Unexpected request: {other:?}"),
                }

                // 6. Expected shutdown errors on QueueTx -> must return ESHUTDOWN and NOT
                // increment write_errors.
                let mut write_shutdown_errs = Vec::new();
                for status in [zx::Status::BAD_STATE, zx::Status::CANCELED, zx::Status::PEER_CLOSED]
                {
                    let pending = Arc::<PendingResult<usize>>::default();
                    write_sender
                        .send(WriteCommand { data: vec![1], pending: pending.clone() })
                        .await
                        .expect("send write command");
                    write_shutdown_errs.push(pending);
                    match stream.next().await.expect("stream item").expect("fidl request") {
                        fadb::UsbAdbImpl_Request::QueueTx { responder, .. } => {
                            responder
                                .send(Err(status.into_raw()))
                                .expect("send QueueTx shutdown error");
                        }
                        other => panic!("Unexpected request: {other:?}"),
                    }
                }

                // Transition to offline before closing the FIDL channel.
                stream
                    .control_handle()
                    .send_on_status_changed(fadb::StatusFlags::empty())
                    .expect("send offline status");

                // Drop the FIDL request stream to close the server channel.
                drop(stream);

                // 7. Closed FIDL channel on Receive and QueueTx -> must return ESHUTDOWN and NOT
                // increment error counters.
                let read_closed = Arc::<PendingResult<Vec<u8>>>::default();
                read_sender
                    .send(ReadCommand { pending: read_closed.clone() })
                    .await
                    .expect("send read command on closed channel");
                let write_closed = Arc::<PendingResult<usize>>::default();
                write_sender
                    .send(WriteCommand { data: vec![9], pending: write_closed.clone() })
                    .await
                    .expect("send write command on closed channel");

                drop(read_sender);
                drop(write_sender);

                (
                    read_ok,
                    read_io_err,
                    read_shutdown_errs,
                    write_ok,
                    write_io_err,
                    write_shutdown_errs,
                    read_closed,
                    write_closed,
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
                    read_closed,
                    write_closed,
                ),
            ) = futures::join!(adb_fut, driver_fut);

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
            let (read_sender1, read_receiver1) = async_channel::unbounded();
            let (write_sender1, write_receiver1) = async_channel::unbounded();

            // Start session 1.
            rootdir.state.lock().session_id = 1;
            rootdir.state.lock().is_online = true;

            let (_closed_tx1, closed_rx1) = async_channel::unbounded();
            let adb_fut1 = handle_adb(
                proxy1,
                None,
                read_receiver1,
                write_receiver1,
                closed_rx1,
                Arc::clone(&rootdir.state),
                Arc::clone(&rootdir.stats),
                1,
            );

            // Simulate opening session 2 while session 1's async task is still running.
            // The session ID is incremented and active state is updated.
            let (read_tx2, _read_rx2) = async_channel::unbounded();
            let (write_tx2, _write_rx2) = async_channel::unbounded();
            let (closed_tx2, closed_rx2) = async_channel::unbounded();
            {
                let mut state = rootdir.state.lock();
                state.session_id = 2;
                state.is_online = true;
                state.active_session = Some(SessionChannels {
                    read_tx: read_tx2,
                    write_tx: write_tx2,
                    closed_tx: closed_tx2,
                });
                state.event_queue.clear();
            }

            // Drop command senders and stream1 to allow adb_fut1 to complete.
            drop(read_sender1);
            drop(write_sender1);
            drop(stream1);

            // Run adb_fut1 to completion.
            adb_fut1.await;

            // Verify that the stale stream1 did NOT set is_online to false, close session 2's
            // active_session, or push UNBIND into session 2's event queue.
            let state = rootdir.state.lock();
            assert!(state.is_online, "Stale session termination must not set is_online to false");
            assert!(
                state.active_session.is_some() && !closed_rx2.is_closed(),
                "Stale session termination must not close the active session's channels"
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
            let (read_sender1, read_receiver1) = async_channel::unbounded();
            let (write_sender1, write_receiver1) = async_channel::unbounded();

            rootdir.state.lock().session_id = 1;

            let (_closed_tx1, closed_rx1) = async_channel::unbounded();
            let adb_fut1 = handle_adb(
                proxy1,
                None,
                read_receiver1,
                write_receiver1,
                closed_rx1,
                Arc::clone(&rootdir.state),
                Arc::clone(&rootdir.stats),
                1,
            );

            let driver_state = Arc::clone(&rootdir.state);
            let driver_fut = async move {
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

                drop(read_sender1);
                drop(write_sender1);
                drop(stream1);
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
            let (read_sender, read_receiver) = async_channel::unbounded();
            let (write_sender, write_receiver) = async_channel::unbounded();

            // Simulate state established by create_endpoints() for session 1.
            let (closed_tx, closed_rx) = async_channel::unbounded();
            {
                let mut state = rootdir.state.lock();
                state.session_id = 1;
                state.has_input_output_endpoints = true;
                state.active_session = Some(SessionChannels {
                    read_tx: read_sender,
                    write_tx: write_sender,
                    closed_tx,
                });
                state.event_queue.push_back(usb_functionfs_event {
                    type_: usb_functionfs_event_type_FUNCTIONFS_BIND as u8,
                    ..Default::default()
                });
                state.record_event("BIND");
            }

            // Drop the driver stream to simulate USB driver unbind (e.g. role switch to Host mode).
            drop(stream);

            handle_adb(
                proxy,
                None,
                read_receiver,
                write_receiver,
                closed_rx.clone(),
                Arc::clone(&rootdir.state),
                Arc::clone(&rootdir.stats),
                1,
            )
            .await;

            let state = rootdir.state.lock();
            assert!(!state.is_online);
            assert!(
                state.active_session.is_none() && closed_rx.is_closed(),
                "UNBIND must clear and close active_session for the active session"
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
            assert!(rootdir.state.lock().active_session.is_some());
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

        let (closed_tx, closed_rx) = async_channel::unbounded();
        let (read_tx, read_rx) = async_channel::unbounded::<ReadCommand>();
        let (write_tx, write_rx) = async_channel::unbounded::<WriteCommand>();
        {
            let mut state = rootdir.state.lock();
            state.num_open_file_objects = 1;
            state.has_input_output_endpoints = true;
            state.active_session = Some(SessionChannels { read_tx, write_tx, closed_tx });
        }

        rootdir.on_control_closed();

        let state = rootdir.state.lock();
        assert_eq!(state.num_open_file_objects, 0);
        assert!(state.active_session.is_none());
        assert!(closed_rx.is_closed());
        assert!(read_rx.is_closed());
        assert!(write_rx.is_closed());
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
    ) -> impl Future<Output = ()> + use<> {
        let worker_state = Arc::clone(&rootdir.state);
        let worker_stats = Arc::clone(&rootdir.stats);
        run_adb_sessions(
            session_wake_rx,
            move || start_adb_on_device(device_proxy.clone(), AdbProxyMode::None),
            || futures::future::ready(true),
            || futures::future::ready(Option::<futures::stream::Pending<()>>::None),
            worker_state,
            worker_stats,
        )
    }

    #[fuchsia::test]
    fn test_sequential_sessions_serialize_stop_adb_before_next_start_adb() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();

        let mut test_fut = pin!(async {
            let (_inspector, rootdir, device_proxy, mut device_stream, session_wake_rx) =
                setup_session_worker_harness();
            let session1_id = rootdir.state.lock().session_id;
            // Subsequent descriptor/string writes on an active session are a no-op.
            assert!(rootdir.prepare_session().is_none());
            assert_eq!(rootdir.state.lock().session_id, session1_id);

            let worker_fut = make_default_worker(&rootdir, device_proxy, session_wake_rx);

            let driver_fut = async move {
                // 1. Session 1 calls StartAdb and transitions online.
                let adb_stream1 = match device_stream.next().await {
                    Some(Ok(fadb::DeviceRequest::StartAdb { interface, responder, .. })) => {
                        responder.send(Ok(())).expect("send StartAdb #1 Ok");
                        interface.into_stream()
                    }
                    other => panic!("Expected StartAdb #1, got {other:?}"),
                };
                adb_stream1
                    .control_handle()
                    .send_on_status_changed(fadb::StatusFlags::ONLINE)
                    .expect("send ONLINE #1");
                while !rootdir.state.lock().is_online {
                    fasync::Task::local(async {}).await;
                }

                // 2. Close Session 1 -> StopAdb #1 arrives immediately without waiting on any timer.
                rootdir.on_control_closed();
                let stop_responder1 = match device_stream.next().await {
                    Some(Ok(fadb::DeviceRequest::StopAdb { responder })) => responder,
                    other => panic!("Expected StopAdb #1, got {other:?}"),
                };

                // 3. Open Session 2 while StopAdb #1 is still in flight in the driver.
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

                // 4. Completing StopAdb #1 immediately unblocks StartAdb #2.
                stop_responder1.send(Ok(())).expect("send StopAdb #1 Ok");
                let _adb_stream2 = match device_stream.next().await {
                    Some(Ok(fadb::DeviceRequest::StartAdb { interface, responder, .. })) => {
                        responder.send(Ok(())).expect("send StartAdb #2 Ok");
                        interface.into_stream()
                    }
                    other => panic!("Expected StartAdb #2, got {other:?}"),
                };

                // 5. Close Session 2 and drop rootdir so worker_fut exits cleanly.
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
        let mut worker_fut = pin!(make_default_worker(&rootdir, device_proxy, session_wake_rx));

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
        let mut worker_fut = pin!(make_default_worker(&rootdir, device_proxy, session_wake_rx));

        let _ = exec.run_until_stalled(&mut worker_fut);
        let _adb_stream1 = match exec.run_until_stalled(&mut device_stream.next()) {
            Poll::Ready(Some(Ok(fadb::DeviceRequest::StartAdb {
                interface, responder, ..
            }))) => {
                responder.send(Ok(())).expect("send StartAdb #1 Ok");
                interface.into_stream()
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

        // Just before ADB_CONTROL_RPC_TIMEOUT, StopAdb #1 is still hung so StartAdb #2 must wait.
        exec.set_fake_time(
            fasync::MonotonicInstant::from_nanos(0) + ADB_CONTROL_RPC_TIMEOUT
                - zx::MonotonicDuration::from_millis(100),
        );
        assert!(!exec.wake_expired_timers());
        let _ = exec.run_until_stalled(&mut worker_fut);
        assert!(exec.run_until_stalled(&mut device_stream.next()).is_pending());

        // At ADB_CONTROL_RPC_TIMEOUT, the StopAdb timeout fires and StartAdb #2 proceeds.
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(0) + ADB_CONTROL_RPC_TIMEOUT);
        assert!(exec.wake_expired_timers());
        let _ = exec.run_until_stalled(&mut worker_fut);
        match exec.run_until_stalled(&mut device_stream.next()) {
            Poll::Ready(Some(Ok(fadb::DeviceRequest::StartAdb { responder, .. }))) => {
                responder.send(Ok(())).expect("send StartAdb #2 Ok");
            }
            other => panic!("Expected StartAdb #2 after StopAdb timeout, got {other:?}"),
        }
    }

    #[fuchsia::test]
    fn test_start_adb_times_out_after_5s_and_retries() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(0));

        let (_inspector, rootdir, device_proxy, mut device_stream, session_wake_rx) =
            setup_session_worker_harness();
        let mut worker_fut = pin!(make_default_worker(&rootdir, device_proxy, session_wake_rx));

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
        let mut worker_fut = pin!(make_default_worker(&rootdir, device_proxy, session_wake_rx));

        assert!(exec.run_until_stalled(&mut worker_fut).is_pending());
        let _adb_stream1 = match exec.run_until_stalled(&mut device_stream.next()) {
            Poll::Ready(Some(Ok(fadb::DeviceRequest::StartAdb {
                interface, responder, ..
            }))) => {
                responder.send(Ok(())).expect("send StartAdb #1 Ok");
                interface.into_stream()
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
    fn test_handle_adb_early_exit_delivers_eshutdown_to_inflight_commands() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();

        let inspector = inspect::Inspector::default();
        let rootdir = FunctionFsRootDir::new(inspector.root());
        let (proxy, mut stream) =
            fidl::endpoints::create_proxy_and_stream::<fadb::UsbAdbImpl_Marker>();
        let (read_tx, read_rx) = async_channel::unbounded();
        let (write_tx, write_rx) = async_channel::unbounded();
        let (closed_tx, closed_rx) = async_channel::unbounded();

        rootdir.state.lock().session_id = 1;
        let mut adb_fut = pin!(handle_adb(
            proxy,
            None,
            read_rx,
            write_rx,
            closed_rx,
            Arc::clone(&rootdir.state),
            Arc::clone(&rootdir.stats),
            1,
        ));

        stream
            .control_handle()
            .send_on_status_changed(fadb::StatusFlags::ONLINE)
            .expect("send ONLINE");
        assert!(exec.run_until_stalled(&mut adb_fut).is_pending());

        // Queue one in-flight read and one in-flight write, holding both FIDL responders.
        let inflight_read = Arc::<PendingResult<Vec<u8>>>::default();
        read_tx.try_send(ReadCommand { pending: inflight_read.clone() }).expect("send read");
        let inflight_write = Arc::<PendingResult<usize>>::default();
        write_tx
            .try_send(WriteCommand { data: b"payload".to_vec(), pending: inflight_write.clone() })
            .expect("send write");
        assert!(exec.run_until_stalled(&mut adb_fut).is_pending());

        let mut held_receive = None;
        let mut held_queue_tx = None;
        for _ in 0..2 {
            match exec.run_until_stalled(&mut stream.next()) {
                Poll::Ready(Some(Ok(fadb::UsbAdbImpl_Request::Receive { responder }))) => {
                    held_receive = Some(responder);
                }
                Poll::Ready(Some(Ok(fadb::UsbAdbImpl_Request::QueueTx { responder, .. }))) => {
                    held_queue_tx = Some(responder);
                }
                other => panic!("Unexpected request: {other:?}"),
            }
        }
        assert!(held_receive.is_some());
        assert!(held_queue_tx.is_some());

        // Closing the session immediately exits handle_adb without waiting on any timer and
        // delivers ESHUTDOWN to both in-flight commands.
        read_tx.close();
        write_tx.close();
        closed_tx.close();
        assert!(exec.run_until_stalled(&mut adb_fut).is_ready());

        assert_eq!(inflight_read.take_or_cancel(Ok(())), error!(ESHUTDOWN));
        assert_eq!(inflight_write.take_or_cancel(Ok(())), error!(ESHUTDOWN));
        drop((held_receive, held_queue_tx));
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
    fn test_dropping_rootdir_terminates_worker_and_releases_state() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();

        let (_inspector, rootdir, device_proxy, mut device_stream, session_wake_rx) =
            setup_session_worker_harness();
        let state_weak = Arc::downgrade(&rootdir.state);
        let mut worker_fut = pin!(make_default_worker(&rootdir, device_proxy, session_wake_rx));

        assert!(exec.run_until_stalled(&mut worker_fut).is_pending());
        let _adb_stream1 = match exec.run_until_stalled(&mut device_stream.next()) {
            Poll::Ready(Some(Ok(fadb::DeviceRequest::StartAdb {
                interface, responder, ..
            }))) => {
                responder.send(Ok(())).expect("send StartAdb #1 Ok");
                interface.into_stream()
            }
            other => panic!("Expected StartAdb #1, got {other:?}"),
        };
        assert!(exec.run_until_stalled(&mut worker_fut).is_pending());

        // Dropping FunctionFsRootDir closes session_wake_tx and active_session, breaking the Arc
        // cycle so the worker calls StopAdb and terminates cleanly.
        drop(rootdir);
        assert!(exec.run_until_stalled(&mut worker_fut).is_pending());
        match exec.run_until_stalled(&mut device_stream.next()) {
            Poll::Ready(Some(Ok(fadb::DeviceRequest::StopAdb { responder }))) => {
                responder.send(Ok(())).expect("send StopAdb Ok");
            }
            other => panic!("Expected StopAdb on rootdir drop, got {other:?}"),
        }
        assert!(
            exec.run_until_stalled(&mut worker_fut).is_ready(),
            "Worker must exit cleanly when FunctionFsRootDir drops"
        );
        drop(worker_fut);
        assert!(state_weak.upgrade().is_none(), "FunctionFsState must not leak via Arc cycle");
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
    async fn test_pending_result_cancel_rejects_late_delivery() {
        let pending = PendingResult::<usize>::default();
        assert_eq!(pending.take_or_cancel(error!(ERESTARTSYS)), error!(ERESTARTSYS));
        assert!(!pending.try_deliver(Ok(42)));

        let ready = PendingResult::<usize>::default();
        assert!(ready.try_deliver(Ok(99)));
        assert!(!ready.try_deliver(Ok(100)));
        assert_eq!(ready.take_or_cancel(error!(ERESTARTSYS)), Ok(99));

        let spurious = PendingResult::<usize>::default();
        assert_eq!(spurious.take_or_cancel(Ok(())), error!(EINTR));

        // Verify `PendingResult.event` wakes a task blocked in `block_until`.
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
    async fn test_command_drop_delivers_eshutdown_and_wait_until_online_extracts_channel() {
        let pending_read = Arc::<PendingResult<Vec<u8>>>::default();
        drop(ReadCommand { pending: pending_read.clone() });
        assert_eq!(pending_read.take_or_cancel(Ok(())), error!(ESHUTDOWN));

        let pending_write = Arc::<PendingResult<usize>>::default();
        drop(WriteCommand { data: b"abc".to_vec(), pending: pending_write.clone() });
        assert_eq!(pending_write.take_or_cancel(Ok(())), error!(ESHUTDOWN));

        // Dropping an `OwnedMessageCounterHandle` zeroes any outstanding wake count on early exit.
        let counter = zx::Counter::create();
        let counter_dup =
            counter.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("duplicate wake counter");
        counter.add(3).expect("seed wake counter");
        let handle = OwnedMessageCounter::new("adb-test", Some(counter));
        assert_eq!(counter_dup.read().expect("read counter"), 3);
        drop(handle);
        assert_eq!(counter_dup.read().expect("read zeroed counter"), 0);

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
            let ep2_node =
                rootdir.lookup(fs.root(), current_task, INPUT_ENDPOINT.into()).expect("lookup ep2");
            let ep2_ops =
                ep2_node.create_file_ops(current_task, OpenFlags::WRONLY).expect("open ep2");
            let ep2 = FileObject::new_anonymous(current_task, ep2_ops, ep2_node, OpenFlags::WRONLY);

            let (read_tx, _read_rx) = async_channel::unbounded();
            let (write_tx, write_rx) = async_channel::unbounded();
            let (closed_tx, _closed_rx) = async_channel::unbounded();
            {
                let mut state = rootdir.state.lock();
                state.has_input_output_endpoints = true;
                state.is_online = true;
                state.active_session = Some(SessionChannels { read_tx, write_tx, closed_tx });
            }

            let extracted = rootdir
                .wait_until_online(current_task, &ep2, |s| s.write_tx.clone())
                .expect("wait_until_online returns write channel");
            let pending = Arc::<PendingResult<usize>>::default();
            extracted
                .try_send(WriteCommand { data: b"ok".to_vec(), pending })
                .expect("send on extracted channel");
            assert_eq!(write_rx.try_recv().expect("recv write").data, b"ok");
        })
        .await;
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

            let (read_tx, read_rx) = async_channel::unbounded();
            let (write_tx, write_rx) = async_channel::unbounded();
            let (closed_tx, _closed_rx) = async_channel::unbounded();
            {
                let mut state = rootdir.state.lock();
                state.has_input_output_endpoints = true;
                state.is_online = true;
                state.active_session = Some(SessionChannels { read_tx, write_tx, closed_tx });
            }
            drop(read_rx);
            drop(write_rx);

            assert_eq!(rootdir.read(current_task, &ep1), error!(ESHUTDOWN));
            assert_eq!(rootdir.write(current_task, &ep2, b"abc".to_vec()), error!(ESHUTDOWN));
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_dropping_handle_adb_delivers_eshutdown_to_inflight_and_queued_commands() {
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

            // Verify both write and read paths: an in-flight FIDL command and a queued-but-unpopped
            // command from `FunctionFsRootDir::{write, read}` both receive `ESHUTDOWN` when
            // `handle_adb` is dropped, confirming callers drop their cloned sender before blocking.
            for test_write in [true, false] {
                let (read_tx, read_rx) = async_channel::unbounded();
                let (write_tx, write_rx) = async_channel::unbounded();
                let (closed_tx, closed_rx) = async_channel::unbounded();
                let read_rx_observer = read_rx.clone();
                let write_rx_observer = write_rx.clone();

                let inflight_read = Arc::<PendingResult<Vec<u8>>>::default();
                let inflight_write = Arc::<PendingResult<usize>>::default();
                read_tx
                    .try_send(ReadCommand { pending: Arc::clone(&inflight_read) })
                    .expect("enqueue in-flight read");
                write_tx
                    .try_send(WriteCommand {
                        data: b"inflight".to_vec(),
                        pending: Arc::clone(&inflight_write),
                    })
                    .expect("enqueue in-flight write");

                {
                    let mut state = rootdir.state.lock();
                    state.session_id += 1;
                    state.has_input_output_endpoints = true;
                    state.is_online = true;
                    state.active_session = Some(SessionChannels { read_tx, write_tx, closed_tx });
                }

                let session_id = rootdir.state.lock().session_id;
                let state_for_worker = Arc::clone(&rootdir.state);
                let stats_for_worker = Arc::clone(&rootdir.stats);
                let (ready_tx, ready_rx) = std::sync::mpsc::channel();

                let handle = std::thread::spawn(move || {
                    let mut exec = fasync::TestExecutor::new();
                    let (proxy, mut stream) =
                        fidl::endpoints::create_proxy_and_stream::<fadb::UsbAdbImpl_Marker>();

                    let counter = zx::Counter::create();
                    let counter_dup = counter
                        .duplicate_handle(zx::Rights::SAME_RIGHTS)
                        .expect("duplicate wake counter");
                    counter.add(2).expect("seed wake counter");
                    let counter_handle = OwnedMessageCounter::new("adb-test", Some(counter));

                    let mut adb_fut = Box::pin(handle_adb(
                        proxy,
                        Some(counter_handle),
                        read_rx,
                        write_rx,
                        closed_rx,
                        Arc::clone(&state_for_worker),
                        stats_for_worker,
                        session_id,
                    ));
                    assert!(exec.run_until_stalled(&mut adb_fut).is_pending());

                    // Hold both in-flight FIDL responders open so subsequent commands stay queued.
                    let mut held_responders = Vec::new();
                    for _ in 0..2 {
                        let req = match exec.run_until_stalled(&mut stream.next()) {
                            std::task::Poll::Ready(Some(Ok(req))) => req,
                            other => panic!("expected in-flight FIDL request, got {other:?}"),
                        };
                        held_responders.push(req);
                    }
                    assert!(read_rx_observer.is_empty() && write_rx_observer.is_empty());

                    ready_tx.send(()).expect("signal caller ready");
                    if test_write {
                        while write_rx_observer.is_empty() {
                            std::thread::yield_now();
                        }
                    } else {
                        while read_rx_observer.is_empty() {
                            std::thread::yield_now();
                        }
                    }

                    // Drop state senders and cancel `handle_adb` while the caller's command is
                    // still queued.
                    {
                        let mut state = state_for_worker.lock();
                        state.active_session = None;
                    }
                    drop(adb_fut);
                    drop(read_rx_observer);
                    drop(write_rx_observer);
                    drop(held_responders);

                    assert_eq!(counter_dup.read().expect("read counter"), 0);
                });

                ready_rx.recv().expect("wait for handle_adb in-flight");
                if test_write {
                    assert_eq!(
                        rootdir.write(current_task, &ep2, b"queued".to_vec()),
                        error!(ESHUTDOWN)
                    );
                } else {
                    assert_eq!(rootdir.read(current_task, &ep1), error!(ESHUTDOWN));
                }

                handle.join().expect("worker thread joined");
                assert_eq!(inflight_read.take_or_cancel(Ok(())), error!(ESHUTDOWN));
                assert_eq!(inflight_write.take_or_cancel(Ok(())), error!(ESHUTDOWN));
            }
        })
        .await;
    }
}
