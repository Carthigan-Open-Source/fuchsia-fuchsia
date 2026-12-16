// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::security;
use crate::task::{
    CurrentTask, EventHandler, Kernel, WaitCallback, WaitCanceler, WaitQueue, Waiter,
};
use crate::vfs::OutputBuffer;
use diagnostics_data::Severity;
use diagnostics_log_encoding::{
    Argument, Header, LOG_CONTROL_BIT, MONIKER, TRACING_FORMAT_LOG_RECORD_TYPE, Value,
};
use estimate_timeline::{DefaultFetcher, TimeFetcher, TimelineEstimator};
use fidl::endpoints::SynchronousProxy as _;
use fidl_fuchsia_diagnostics as fdiagnostics;
use fuchsia_component::client::connect_to_protocol_sync;
use fuchsia_inspect::Inspector;
use futures::FutureExt as _;
use futures::future::{AbortHandle, AbortRegistration, Abortable};
use smallvec::SmallVec;
use starnix_sync::{LockDepMutex, SyslogStateLock, SyslogSubscriptionLock};
use starnix_uapi::auth::CAP_SYSLOG;
use starnix_uapi::errors::{EAGAIN, Errno, errno, error};
use starnix_uapi::syslog::SyslogAction;
use starnix_uapi::vfs::FdEvents;
use std::collections::VecDeque;
use std::io::Write;
use std::ops::ControlFlow;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::task::{Poll, Waker};
use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout, TryFromBytes};

const BUFFER_SIZE: i32 = 1_049_000;
const MAX_BACKLOG_BYTES: usize = BUFFER_SIZE as usize;
const MAX_CONSECUTIVE_READER_ERRORS: usize = 16;
const MAX_RETAINED_VMO_BUF_CAPACITY: usize = 64 * 1024;

/// Bounded timeout for synchronous Archivist FIDL operations on Linux syscall threads
/// (`open`, `lseek`, and `syslog(SYSLOG_ACTION_READ_ALL)`).
const ARCHIVIST_SYNC_TIMEOUT: zx::MonotonicDuration = zx::MonotonicDuration::from_seconds(10);

const NANOS_PER_MICROSECOND: u64 = 1_000;
const MICROS_PER_SECOND: u64 = 1_000_000;

#[cfg(test)]
type TestAccessorSender = futures::channel::mpsc::UnboundedSender<
    fidl::endpoints::ServerEnd<fdiagnostics::ArchiveAccessorMarker>,
>;

#[derive(Default)]
pub struct Syslog {
    syscall_subscription: OnceLock<LogSubscription>,
    state: Arc<LockDepMutex<TimelineEstimator<DefaultFetcher>, SyslogStateLock>>,
    #[cfg(test)]
    test_accessor_sender: starnix_sync::Mutex<Option<TestAccessorSender>>,
}

#[derive(Debug)]
pub enum SyslogAccess {
    DevKmsgRead,
    ProcKmsg(SyslogAction),
    Syscall(SyslogAction),
}

impl Syslog {
    pub fn init(&self, kernel: &Kernel) -> Result<(), anyhow::Error> {
        let state = self.state.clone();
        kernel.inspect_node.record_lazy_child("syslog", move || {
            let state = state.clone();
            async move {
                let inspector = Inspector::default();
                let state_guard = state.lock();
                inspector.root().record_uint("max_timeline_size", state_guard.max_timeline_size());
                inspector
                    .root()
                    .record_uint("timeline_overflows", state_guard.timeline_overflows());
                Ok(inspector)
            }
            .boxed()
        });

        // Use an asynchronous `SnapshotThenSubscribe` stream so container startup never blocks
        // waiting for Archivist to become ready or deliver the initial snapshot.
        let subscription = LogSubscription::new_async_snapshot_then_subscribe(kernel)?;
        self.syscall_subscription.set(subscription).expect("syslog initialized once");
        Ok(())
    }

    pub fn access(
        &self,
        current_task: &CurrentTask,
        access: SyslogAccess,
    ) -> Result<GrantedSyslog<'_>, Errno> {
        Self::validate_access(current_task, access)?;
        let syscall_subscription = self.subscription()?;
        Ok(GrantedSyslog { syscall_subscription })
    }

    /// Validates that syslog access is unrestricted, or that the `current_task` has the relevant
    /// capability, and applies the SELinux policy.
    pub fn validate_access(current_task: &CurrentTask, access: SyslogAccess) -> Result<(), Errno> {
        let (action, check_capabilities) = match access {
            SyslogAccess::ProcKmsg(SyslogAction::Open) => (SyslogAction::Open, true),
            SyslogAccess::DevKmsgRead => (SyslogAction::ReadAll, true),
            SyslogAccess::Syscall(a) => (a, true),
            // If we got here we already validated Open on /proc/kmsg.
            SyslogAccess::ProcKmsg(a) => (a, false),
        };

        // According to syslog(2) man, ReadAll (3) and SizeBuffer (10) are allowed unprivileged
        // access only if restrict_dmsg is 0.
        let action_is_privileged = !matches!(
            access,
            SyslogAccess::Syscall(SyslogAction::ReadAll | SyslogAction::SizeBuffer)
                | SyslogAccess::DevKmsgRead,
        );
        let restrict_dmesg = current_task.kernel().restrict_dmesg.load(Ordering::Relaxed);
        if check_capabilities && (action_is_privileged || restrict_dmesg) {
            security::check_task_capable(current_task, CAP_SYSLOG)?;
        }

        security::check_syslog_access(current_task, action)?;
        Ok(())
    }

    fn connect_archive_accessor(
        &self,
    ) -> Result<fdiagnostics::ArchiveAccessorSynchronousProxy, Errno> {
        #[cfg(test)]
        {
            let sender = self.test_accessor_sender.lock().clone();
            if let Some(sender) = sender {
                let (client_end, server_end) =
                    fidl::endpoints::create_endpoints::<fdiagnostics::ArchiveAccessorMarker>();
                if sender.unbounded_send(server_end).is_ok() {
                    return Ok(client_end.into_sync_proxy());
                }
                *self.test_accessor_sender.lock() = None;
            }
        }
        connect_to_protocol_sync::<fdiagnostics::ArchiveAccessorMarker>()
            .map_err(|_| errno!(ENOENT, "Failed to connect to ArchiveAccessor"))
    }

    fn subscription(&self) -> Result<&LogSubscription, Errno> {
        self.syscall_subscription.get().ok_or_else(|| errno!(ENOENT))
    }
}

pub struct GrantedSyslog<'a> {
    syscall_subscription: &'a LogSubscription,
}

impl GrantedSyslog<'_> {
    pub fn read(&self, out: &mut dyn OutputBuffer) -> Result<i32, Errno> {
        match self.syscall_subscription.try_next()? {
            Some(record) => Ok(out.write(&record.format_syslog_line())? as i32),
            None => Ok(0),
        }
    }

    /// Registers `waiter` for `events` on the kernel syslog stream, masking `POLLHUP` to match
    /// Linux `/proc/kmsg` poll semantics. Blocking readers must call [`Self::blocking_read`] so
    /// stream closure wakes them cleanly.
    pub fn wait(&self, waiter: &Waiter, events: FdEvents, handler: EventHandler) -> WaitCanceler {
        self.syscall_subscription.wait(waiter, events, handler)
    }

    /// Blocks until a syslog record is read, the Archivist stream closes (`Ok(0)`), a stream error
    /// is delivered (`Err(EIO)`), or `current_task` is interrupted.
    pub fn blocking_read(
        &self,
        current_task: &CurrentTask,
        out: &mut dyn OutputBuffer,
    ) -> Result<i32, Errno> {
        self.syscall_subscription.blocking_op(current_task, || self.read(out))
    }

    pub fn read_all(&self, kernel: &Kernel, out: &mut dyn OutputBuffer) -> Result<i32, Errno> {
        let mut buffer = BoundedQueue::<Vec<u8>>::new(out.available());
        for log_result in
            LogIterator::new(&kernel.syslog, zx::MonotonicInstant::after(ARCHIVIST_SYNC_TIMEOUT))?
        {
            buffer.push(log_result?.format_syslog_line());
        }
        let result = buffer.into_bytes();
        out.write(result.as_slice())?;
        Ok(result.len() as i32)
    }

    pub fn size_unread(&self) -> Result<i32, Errno> {
        Ok(self.syscall_subscription.available()?.try_into().unwrap_or(i32::MAX))
    }

    /// Returns ready `FdEvents` on the kernel syslog stream without consuming queued records or
    /// errors. Never reports `POLLHUP`.
    pub fn peek_events(&self) -> FdEvents {
        self.syscall_subscription.peek_events()
    }

    pub fn size_buffer(&self) -> Result<i32, Errno> {
        // For now always return a constant for this.
        Ok(BUFFER_SIZE)
    }
}

/// Structured log entry decoded from a Fuchsia diagnostics FXT record.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct SyslogRecord {
    /// Linux syslog priority level (`0..=7`).
    pub(crate) level: KmsgLevel,
    /// Monotonic timestamp in microseconds (clamped to `0` if negative after suspend adjustment).
    pub(crate) timestamp_us: u64,
    /// Formatted message body without a leading `<level>[secs.us] ` prefix or trailing `\n`.
    pub(crate) message: Vec<u8>,
}

impl SyslogRecord {
    /// Byte length of the line produced by [`Self::format_syslog_line`].
    fn syslog_line_len(&self) -> usize {
        let time_secs = self.timestamp_us / MICROS_PER_SECOND;
        let secs_digits = (time_secs.checked_ilog10().unwrap_or(0) as usize + 1).max(5);
        // "<L>[" (4) + secs (at least 5 digits) + ".UUUUUU] " (9) + message + "\n" (1)
        4 + secs_digits + 9 + self.message.len() + 1
    }

    /// Formats the record in `syslog(2)` / `/proc/kmsg` format (`<level>[secs.us] body\n`).
    fn format_syslog_line(&self) -> Vec<u8> {
        let time_secs = self.timestamp_us / MICROS_PER_SECOND;
        let time_fract = self.timestamp_us % MICROS_PER_SECOND;
        let mut buf = Vec::with_capacity(self.syslog_line_len());
        write!(buf, "<{}>[{time_secs:05}.{time_fract:06}] ", self.level as u8)
            .expect("writing to Vec<u8> cannot fail");
        buf.extend_from_slice(&self.message);
        buf.push(b'\n');
        buf
    }
}

trait ByteSized {
    fn byte_size(&self) -> usize;
}

impl ByteSized for SyslogRecord {
    fn byte_size(&self) -> usize {
        std::mem::size_of::<Self>() + self.message.len()
    }
}

impl ByteSized for Vec<u8> {
    fn byte_size(&self) -> usize {
        self.len()
    }
}

/// Bounded FIFO queue that evicts the oldest entries once total retained bytes exceed `max_bytes`.
#[derive(Debug)]
struct BoundedQueue<T> {
    max_bytes: usize,
    entries: VecDeque<T>,
    current_bytes: usize,
}

impl<T: ByteSized> BoundedQueue<T> {
    fn new(max_bytes: usize) -> Self {
        Self { max_bytes, entries: VecDeque::new(), current_bytes: 0 }
    }

    fn push(&mut self, entry: T) {
        let entry_bytes = entry.byte_size();
        while self.current_bytes.saturating_add(entry_bytes) > self.max_bytes {
            let Some(evicted) = self.entries.pop_front() else {
                break;
            };
            self.current_bytes -= evicted.byte_size();
        }
        self.current_bytes += entry_bytes;
        self.entries.push_back(entry);
    }

    fn into_entries(self) -> VecDeque<T> {
        self.entries
    }
}

impl BoundedQueue<Vec<u8>> {
    fn into_bytes(self) -> Vec<u8> {
        let mut result = Vec::with_capacity(self.current_bytes.min(self.max_bytes));
        for item in self.entries {
            let remaining = self.max_bytes.saturating_sub(result.len());
            if remaining == 0 {
                break;
            }
            result.extend_from_slice(&item[..item.len().min(remaining)]);
        }
        result
    }
}

#[derive(Debug, Default)]
struct SubscriptionState {
    /// Logs that existed when the subscription was created, drained synchronously before `live`
    /// so non-blocking readers observe them immediately.
    backlog: VecDeque<SyslogRecord>,
    /// Single-slot buffer for the next live record or terminal stream error.
    live: Option<Result<SyslogRecord, Errno>>,
    /// True once the active listener stream has terminated cleanly or after a terminal error.
    stream_closed: bool,
    /// Monotonic generation bumped on every replacement or drop to fence stale listeners.
    generation: u64,
    /// Waker for a listener task paused on backpressure while `live` is occupied.
    producer_waker: Option<Waker>,
    /// Waiters registered via `wait()` / `poll()` / `epoll()`.
    waiters: WaitQueue,
    /// Cancellation handle for the active async listener task.
    abort_handle: Option<AbortHandle>,
}

/// Detached stream resources removed from [`SubscriptionState`] to abort and drop outside
/// `SyslogSubscriptionLock`.
#[must_use]
struct DetachedSubscription {
    abort_handle: Option<AbortHandle>,
    _producer_waker: Option<Waker>,
    _backlog: VecDeque<SyslogRecord>,
    _live: Option<Result<SyslogRecord, Errno>>,
}

impl DetachedSubscription {
    /// Aborts the detached listener task and drops all detached resources.
    fn abort_and_drop(self) {
        if let Some(handle) = self.abort_handle {
            handle.abort();
        }
    }
}

impl SubscriptionState {
    /// Sets `generation` to `next_generation` to fence any in-flight listener and detaches active
    /// stream resources so the caller can abort and drop them outside `SyslogSubscriptionLock`.
    fn detach(&mut self, next_generation: u64) -> DetachedSubscription {
        self.generation = next_generation;
        DetachedSubscription {
            abort_handle: self.abort_handle.take(),
            _producer_waker: self.producer_waker.take(),
            _backlog: std::mem::take(&mut self.backlog),
            _live: self.live.take(),
        }
    }
}

struct PreparedStream {
    channel: zx::Channel,
    backlog: VecDeque<SyslogRecord>,
}

/// Archivist log stream opened outside FD locks and ready to activate on a [`LogSubscription`].
///
/// Dropping a `PreparedSubscription` before activation closes its `BatchIterator` channel without
/// spawning or aborting a listener task.
struct PreparedSubscription(Option<PreparedStream>);

impl PreparedSubscription {
    fn closed() -> Self {
        Self(None)
    }

    fn with_stream(channel: zx::Channel, backlog: VecDeque<SyslogRecord>) -> Self {
        Self(Some(PreparedStream { channel, backlog }))
    }

    fn into_activation(
        self,
    ) -> (VecDeque<SyslogRecord>, Option<AbortHandle>, Option<(zx::Channel, AbortRegistration)>)
    {
        match self.0 {
            Some(PreparedStream { channel, backlog }) => {
                let (abort_handle, abort_registration) = AbortHandle::new_pair();
                (backlog, Some(abort_handle), Some((channel, abort_registration)))
            }
            None => (VecDeque::new(), None, None),
        }
    }

    /// Opens a live `Subscribe` stream with a finite `WaitForReady` deadline.
    ///
    /// Degrades to a closed empty subscription when the optional `ArchiveAccessor` capability is
    /// unrouted; returns `ENOENT` if connecting to `/svc` fails or `EIO` on readiness timeout or
    /// unexpected stream closure.
    fn subscribe(kernel: &Kernel) -> Result<Self, Errno> {
        let accessor = kernel.syslog.connect_archive_accessor()?;
        let channel = open_subscribe_iterator_on(
            &accessor,
            zx::MonotonicInstant::after(ARCHIVIST_SYNC_TIMEOUT),
        )?;
        Ok(channel.map_or_else(Self::closed, |channel| Self::with_stream(channel, VecDeque::new())))
    }

    /// Anchors a live `Subscribe` stream and synchronously drains the current Archivist `Snapshot`
    /// into a bounded backlog so non-blocking readers observe existing logs immediately.
    ///
    /// Records emitted between `Subscribe` readiness and `Snapshot` completion may be delivered
    /// twice rather than dropped. Degrades to a closed empty subscription when optional
    /// `ArchiveAccessor` is unrouted; returns `ENOENT` on `/svc` connection failure or `EIO` on
    /// readiness timeout or terminal snapshot failures (closing the live `Subscribe` stream before
    /// returning).
    fn snapshot_then_subscribe(kernel: &Kernel) -> Result<Self, Errno> {
        let deadline = zx::MonotonicInstant::after(ARCHIVIST_SYNC_TIMEOUT);
        let accessor = kernel.syslog.connect_archive_accessor()?;
        let Some(channel) = open_subscribe_iterator_on(&accessor, deadline)? else {
            return Ok(Self::closed());
        };
        let snapshot_iter = LogIterator::new_on(&kernel.syslog, &accessor, deadline)?;
        let mut backlog = BoundedQueue::new(MAX_BACKLOG_BYTES);
        for item in snapshot_iter {
            backlog.push(item?);
        }
        Ok(Self::with_stream(channel, backlog.into_entries()))
    }
}

/// Live Archivist log stream shared by readers and poll/epoll waiters.
///
/// Dropping a `LogSubscription` immediately aborts its background async listener task and closes
/// the underlying `BatchIterator` channel.
#[derive(Debug)]
pub(crate) struct LogSubscription {
    state: Arc<LockDepMutex<SubscriptionState, SyslogSubscriptionLock>>,
    next_generation: AtomicU64,
}

impl Drop for LogSubscription {
    fn drop(&mut self) {
        let detached = {
            let mut guard = self.state.lock();
            let next_generation = guard.generation.wrapping_add(1);
            guard.detach(next_generation)
        };
        detached.abort_and_drop();
    }
}

impl LogSubscription {
    /// Registers `waiter` for `events`, masking `POLLHUP` so `/proc/kmsg` and `/dev/kmsg` poll
    /// loops (such as Android `logd`) do not spin when optional `ArchiveAccessor` is unavailable.
    ///
    /// Blocking readers must use [`Self::blocking_op`] to wake on stream closure.
    pub(crate) fn wait(
        &self,
        waiter: &Waiter,
        events: FdEvents,
        handler: EventHandler,
    ) -> WaitCanceler {
        let masked_events = events & !FdEvents::POLLHUP;
        if masked_events.is_empty() {
            return WaitCanceler::new_noop();
        }
        let handler = match handler {
            EventHandler::Enqueue { key, queue, sought_events } => EventHandler::Enqueue {
                key,
                queue,
                sought_events: sought_events & !FdEvents::POLLHUP,
            },
            other => other,
        };
        self.state.lock().waiters.wait_async_fd_events(waiter, masked_events, handler)
    }

    #[cfg(test)]
    pub(crate) fn waiter_count(&self) -> usize {
        self.state.lock().waiters.len()
    }

    /// Retries `op` until it returns a result other than `EAGAIN`, waiting internally on
    /// `POLLIN | POLLHUP` so blocking reads wake cleanly on stream closure even though
    /// [`Self::wait`] masks `POLLHUP` from `poll`/`epoll`.
    pub(crate) fn blocking_op<T>(
        &self,
        current_task: &CurrentTask,
        mut op: impl FnMut() -> Result<T, Errno>,
    ) -> Result<T, Errno> {
        match op() {
            Err(errno) if errno == EAGAIN => {}
            result => return result,
        }
        let waiter = Waiter::new();
        loop {
            let canceler = self.state.lock().waiters.wait_async_fd_events(
                &waiter,
                FdEvents::POLLIN | FdEvents::POLLHUP,
                WaitCallback::none(),
            );
            match op() {
                Err(errno) if errno == EAGAIN => {}
                result => {
                    canceler.cancel();
                    return result;
                }
            }
            let wait_res = waiter.wait(current_task);
            canceler.cancel();
            wait_res?;
        }
    }

    fn available(&self) -> Result<usize, Errno> {
        let guard = self.state.lock();
        if let Some(record) = guard.backlog.front() {
            return Ok(record.syslog_line_len());
        }
        match &guard.live {
            Some(Ok(record)) => Ok(record.syslog_line_len()),
            Some(Err(err)) => Err(err.clone()),
            None => Ok(0),
        }
    }

    /// Returns currently ready `FdEvents` without consuming queued records or errors.
    ///
    /// Never reports `POLLHUP` to match Linux `/proc/kmsg` and `/dev/kmsg` poll semantics.
    pub(crate) fn peek_events(&self) -> FdEvents {
        let guard = self.state.lock();
        if guard.live.is_some() || !guard.backlog.is_empty() {
            FdEvents::POLLIN
        } else {
            FdEvents::empty()
        }
    }

    #[cfg(test)]
    fn subscribe(kernel: &Kernel) -> Result<Self, Errno> {
        Ok(Self::from_prepared(kernel, PreparedSubscription::subscribe(kernel)?))
    }

    pub(crate) fn new_snapshot_then_subscribe(kernel: &Kernel) -> Result<Self, Errno> {
        Ok(Self::from_prepared(kernel, PreparedSubscription::snapshot_then_subscribe(kernel)?))
    }

    pub(crate) fn new_async_snapshot_then_subscribe(kernel: &Kernel) -> Result<Self, Errno> {
        let accessor = kernel.syslog.connect_archive_accessor()?;
        let channel =
            open_batch_iterator_on(&accessor, fdiagnostics::StreamMode::SnapshotThenSubscribe)?;
        Ok(Self::from_prepared(kernel, PreparedSubscription::with_stream(channel, VecDeque::new())))
    }

    /// Creates a [`LogSubscription`] from `prepared`, starting its async listener when a live
    /// channel is present.
    fn from_prepared(kernel: &Kernel, prepared: PreparedSubscription) -> Self {
        let (backlog, abort_handle, spawn) = prepared.into_activation();
        let generation = 0;
        let state = Arc::new(LockDepMutex::new(SubscriptionState {
            backlog,
            stream_closed: abort_handle.is_none(),
            generation,
            abort_handle,
            ..SubscriptionState::default()
        }));
        if let Some((channel, registration)) = spawn {
            Self::spawn_listener(kernel, channel, state.clone(), generation, registration);
        }
        Self { state, next_generation: AtomicU64::new(1) }
    }

    /// Replaces the active stream with a new live subscription starting from the current point.
    pub(crate) fn replace_subscribe(&self, kernel: &Kernel) -> Result<(), Errno> {
        let generation = self.next_generation.fetch_add(1, Ordering::Relaxed);
        let prepared = PreparedSubscription::subscribe(kernel)?;
        self.replace(kernel, generation, prepared);
        Ok(())
    }

    /// Replaces the active stream with a new snapshot-then-subscribe stream starting from the
    /// beginning of the available log buffer.
    pub(crate) fn replace_snapshot_then_subscribe(&self, kernel: &Kernel) -> Result<(), Errno> {
        let generation = self.next_generation.fetch_add(1, Ordering::Relaxed);
        let prepared = PreparedSubscription::snapshot_then_subscribe(kernel)?;
        self.replace(kernel, generation, prepared);
        Ok(())
    }

    /// Replaces the active stream while preserving registered waiters, discarding any previously
    /// queued backlog, live record, or error, cancelling the superseded listener, and immediately
    /// waking preserved waiters when the replacement has buffered backlog (`POLLIN`) or is a
    /// closed empty stream (internal `POLLHUP`).
    ///
    /// If a newer generation has already been installed, drops `prepared` without disturbing the
    /// active stream.
    fn replace(&self, kernel: &Kernel, generation: u64, prepared: PreparedSubscription) {
        let (detached, spawn) = {
            let mut guard = self.state.lock();
            if generation <= guard.generation {
                // Drop `guard` before returning so stale `prepared` closes outside the lock.
                drop(guard);
                return;
            }
            let (backlog, abort_handle, spawn) = prepared.into_activation();
            let detached = guard.detach(generation);
            guard.backlog = backlog;
            guard.abort_handle = abort_handle;
            guard.stream_closed = spawn.is_none();
            if !guard.backlog.is_empty() {
                guard.waiters.notify_fd_events(FdEvents::POLLIN);
            } else if guard.stream_closed {
                guard.waiters.notify_fd_events(FdEvents::POLLHUP);
            }
            (detached, spawn)
        };
        detached.abort_and_drop();
        if let Some((channel, registration)) = spawn {
            Self::spawn_listener(kernel, channel, self.state.clone(), generation, registration);
        }
    }

    async fn run_subscription_listener(
        iterator: fdiagnostics::BatchIteratorProxy,
        mut decoder: LogBatchDecoder,
        state: Arc<LockDepMutex<SubscriptionState, SyslogSubscriptionLock>>,
        generation: u64,
    ) {
        while let Some(log) = decoder.next_async(&iterator).await {
            let is_terminal = decoder.is_closed();
            let mut pending = Some(log);
            let pushed = futures::future::poll_fn(|cx| {
                let mut guard = state.lock();
                if guard.generation != generation {
                    return Poll::Ready(false);
                }
                if guard.live.is_some() {
                    guard.producer_waker = Some(cx.waker().clone());
                    return Poll::Pending;
                }
                guard.live = pending.take();
                if is_terminal {
                    guard.stream_closed = true;
                    guard.abort_handle = None;
                }
                guard.waiters.notify_fd_events(FdEvents::POLLIN);
                Poll::Ready(true)
            })
            .await;
            if !pushed || is_terminal {
                return;
            }
        }
        let mut guard = state.lock();
        if guard.generation == generation {
            guard.stream_closed = true;
            guard.waiters.notify_fd_events(FdEvents::POLLHUP);
            guard.abort_handle = None;
        }
    }

    fn spawn_listener(
        kernel: &Kernel,
        channel: zx::Channel,
        state: Arc<LockDepMutex<SubscriptionState, SyslogSubscriptionLock>>,
        generation: u64,
        abort_registration: AbortRegistration,
    ) {
        let timeline_state = kernel.syslog.state.clone();
        kernel.kthreads.spawn_future(
            move || async move {
                let listener = async move {
                    let iterator = fdiagnostics::BatchIteratorProxy::new(
                        fidl::AsyncChannel::from_channel(channel),
                    );
                    let decoder =
                        LogBatchDecoder::new(timeline_state, BatchErrorPolicy::Subscription);
                    Self::run_subscription_listener(iterator, decoder, state, generation).await;
                };
                let _ = Abortable::new(listener, abort_registration).await;
            },
            "syslog-listener",
        );
    }

    /// Returns the next buffered or live log record, `Ok(None)` at clean EOF, `Err(EAGAIN)` when
    /// no record is immediately available, or a queued stream error such as `EIO`.
    pub(crate) fn try_next(&self) -> Result<Option<SyslogRecord>, Errno> {
        self.try_next_with(|| ()).map(|opt| opt.map(|(record, ())| record))
    }

    /// Like [`Self::try_next`], but runs `on_record` while holding `SyslogSubscriptionLock` as the
    /// record is dequeued so callers can assign strictly monotonic per-FD sequence numbers without
    /// holding the lock across formatting or user memory writes.
    pub(crate) fn try_next_with<T>(
        &self,
        on_record: impl FnOnce() -> T,
    ) -> Result<Option<(SyslogRecord, T)>, Errno> {
        let (result, producer_waker) = {
            let mut guard = self.state.lock();
            if let Some(record) = guard.backlog.pop_front() {
                if guard.backlog.is_empty() {
                    // Release the one-shot snapshot buffer's backing allocation once drained so
                    // long-lived streaming FDs do not retain peak snapshot capacity.
                    guard.backlog = VecDeque::new();
                }
                (Ok(Some((record, on_record()))), None)
            } else if let Some(item) = guard.live.take() {
                (item.map(|record| Some((record, on_record()))), guard.producer_waker.take())
            } else if guard.stream_closed {
                (Ok(None), None)
            } else {
                (error!(EAGAIN), None)
            }
        };
        if let Some(waker) = producer_waker {
            waker.wake();
        }
        result
    }
}

fn open_batch_iterator_on(
    accessor: &fdiagnostics::ArchiveAccessorSynchronousProxy,
    stream_mode: fdiagnostics::StreamMode,
) -> Result<zx::Channel, Errno> {
    let stream_parameters = fdiagnostics::StreamParameters {
        stream_mode: Some(stream_mode),
        data_type: Some(fdiagnostics::DataType::Logs),
        format: Some(fdiagnostics::Format::Fxt),
        client_selector_configuration: Some(fdiagnostics::ClientSelectorConfiguration::SelectAll(
            true,
        )),
        ..fdiagnostics::StreamParameters::default()
    };
    let (client_end, server_end) =
        fidl::endpoints::create_endpoints::<fdiagnostics::BatchIteratorMarker>();
    accessor
        .stream_diagnostics(&stream_parameters, server_end)
        .map_err(|err| errno!(EIO, format!("ArchiveAccessor/StreamDiagnostics failed: {err}")))?;
    Ok(client_end.into_channel())
}

/// Opens a live `Subscribe` iterator and waits up to `deadline` for `WaitForReady`.
///
/// Returns `Ok(None)` when optional `ArchiveAccessor` is unrouted (`BatchIterator` closes before
/// `WaitForReady` and `accessor` itself is peer-closed). Returns `EIO` on `StreamDiagnostics`
/// failures, `WaitForReady` timeouts or FIDL errors, or unexpected `BatchIterator` closure while
/// `accessor` remains open.
fn open_subscribe_iterator_on(
    accessor: &fdiagnostics::ArchiveAccessorSynchronousProxy,
    deadline: zx::MonotonicInstant,
) -> Result<Option<zx::Channel>, Errno> {
    let channel = open_batch_iterator_on(accessor, fdiagnostics::StreamMode::Subscribe)?;
    let iterator = fdiagnostics::BatchIteratorSynchronousProxy::new(channel);
    // Runs on the caller's synchronous Linux syscall thread (`open` or `lseek`), so enforce a
    // finite deadline rather than `INFINITE`.
    match iterator.wait_for_ready(deadline) {
        Ok(()) => Ok(Some(iterator.into_channel())),
        Err(fidl::Error::ClientChannelClosed { epitaph: fidl::Epitaph::PeerClosed, .. }) => {
            // Confirm the optional `ArchiveAccessor` itself closed before degrading to an empty
            // closed stream so unexpected `BatchIterator` drops still surface as `EIO`.
            if accessor.is_closed() == Ok(true) {
                return Ok(None);
            }
            error!(EIO, "BatchIterator closed before WaitForReady")
        }
        Err(err) => error!(EIO, format!("Failed to wait for BatchIterator being ready: {err}")),
    }
}

#[derive(Clone, Copy)]
enum BatchErrorPolicy {
    Snapshot,
    Subscription,
}

struct LogBatchDecoder {
    pending_formatted_contents: VecDeque<fdiagnostics::FormattedContent>,
    vmo_buf: Vec<u8>,
    vmo_offset: usize,
    vmo_len: usize,
    state: Arc<LockDepMutex<TimelineEstimator<DefaultFetcher>, SyslogStateLock>>,
    tags: std::collections::HashMap<u64, String>,
    policy: BatchErrorPolicy,
    closed: bool,
    consecutive_reader_errors: usize,
}

impl LogBatchDecoder {
    fn new(
        state: Arc<LockDepMutex<TimelineEstimator<DefaultFetcher>, SyslogStateLock>>,
        policy: BatchErrorPolicy,
    ) -> Self {
        Self {
            pending_formatted_contents: VecDeque::new(),
            vmo_buf: Vec::new(),
            vmo_offset: 0,
            vmo_len: 0,
            state,
            tags: std::collections::HashMap::new(),
            policy,
            closed: false,
            consecutive_reader_errors: 0,
        }
    }

    fn is_closed(&self) -> bool {
        self.closed
    }

    fn close(&mut self) {
        self.closed = true;
        self.pending_formatted_contents.clear();
        self.vmo_buf = Vec::new();
        self.vmo_offset = 0;
        self.vmo_len = 0;
    }

    fn push_batch(&mut self, batch: Vec<fdiagnostics::FormattedContent>) {
        if !self.closed {
            self.pending_formatted_contents.extend(batch);
        }
    }

    /// Releases oversized scratch buffers once no unread bytes or pending VMOs remain so
    /// long-lived listeners do not retain peak-sized allocations while parked on backpressure.
    fn release_oversized_vmo_buf(&mut self) {
        if self.vmo_offset >= self.vmo_len
            && self.pending_formatted_contents.is_empty()
            && self.vmo_buf.capacity() > MAX_RETAINED_VMO_BUF_CAPACITY
        {
            self.vmo_buf = Vec::new();
            self.vmo_offset = 0;
            self.vmo_len = 0;
        }
    }

    fn handle_batch_result(
        &mut self,
        result: Result<
            Result<Vec<fdiagnostics::FormattedContent>, fdiagnostics::ReaderError>,
            fidl::Error,
        >,
    ) -> ControlFlow<Option<Errno>> {
        if self.closed {
            return ControlFlow::Break(None);
        }
        match result {
            Ok(Ok(batch)) if batch.is_empty() => {
                self.close();
                ControlFlow::Break(None)
            }
            Ok(Ok(batch)) => {
                self.consecutive_reader_errors = 0;
                self.push_batch(batch);
                ControlFlow::Continue(())
            }
            // Per `fuchsia.diagnostics/BatchIterator.GetNext`, `ReaderError` drops only the failed
            // batch while subsequent calls continue yielding remaining batches. Bound consecutive
            // retries so a misbehaving server cannot spin indefinitely.
            Ok(Err(err)) => {
                self.consecutive_reader_errors += 1;
                if self.consecutive_reader_errors >= MAX_CONSECUTIVE_READER_ERRORS {
                    self.close();
                    ControlFlow::Break(Some(errno!(
                        EIO,
                        format!("BatchIterator GetNext failed with ReaderError: {err:?}")
                    )))
                } else {
                    ControlFlow::Continue(())
                }
            }
            // Subscription streams end cleanly when Archivist closes the channel without an error
            // epitaph; snapshot streams require an empty batch for clean EOF.
            Err(fidl::Error::ClientChannelClosed {
                epitaph: fidl::Epitaph::PeerClosed | fidl::Epitaph::Explicit(Ok(())),
                ..
            }) if matches!(self.policy, BatchErrorPolicy::Subscription) => {
                self.close();
                ControlFlow::Break(None)
            }
            Err(err) => {
                self.close();
                ControlFlow::Break(Some(errno!(
                    EIO,
                    format!("BatchIterator GetNext failed: {err}")
                )))
            }
        }
    }

    fn next_record(&mut self) -> Option<SyslogRecord> {
        if self.closed {
            return None;
        }
        loop {
            // Process remaining FXT records in the current VMO buffer.
            while self.vmo_offset < self.vmo_len {
                let current_slice = &self.vmo_buf[self.vmo_offset..self.vmo_len];
                let Ok((header, after_header)) = Header::read_from_prefix(current_slice) else {
                    self.vmo_offset = self.vmo_len;
                    break;
                };

                let record_size_words = header.size_words() as usize;
                let record_len = record_size_words * 8;
                if record_len < 16 || current_slice.len() < record_len {
                    self.vmo_offset = self.vmo_len;
                    break;
                }

                let (record_bytes, _) = current_slice.split_at(record_len);
                self.vmo_offset += record_len;

                if header.raw_type() != TRACING_FORMAT_LOG_RECORD_TYPE {
                    continue;
                }

                let tag = header.tag();
                let is_manifest = (tag & LOG_CONTROL_BIT) != 0;
                let actual_tag = (tag & !LOG_CONTROL_BIT) as u64;

                let (timestamp_raw, _) = i64::read_from_prefix(after_header)
                    .expect("record_len >= 16 guarantees 8-byte timestamp");
                let timestamp = zx::BootInstant::from_nanos(timestamp_raw);

                let arguments_buffer = &record_bytes[16..];

                if is_manifest {
                    let mut moniker = None;
                    let mut args_slice = arguments_buffer;
                    while !args_slice.is_empty() {
                        let Ok((arg, rem)) =
                            diagnostics_log_encoding::parse::parse_argument(args_slice)
                        else {
                            moniker = None;
                            break;
                        };
                        args_slice = rem;
                        if let Argument::Other { name, value: Value::Text(t) } = arg
                            && name == MONIKER
                        {
                            moniker = Some(t);
                        }
                    }
                    if let Some(m) = moniker {
                        self.tags.insert(actual_tag, moniker_to_component_name(&m));
                    }
                    continue;
                }

                let component_name =
                    self.tags.get(&actual_tag).map(|s| s.as_str()).unwrap_or("unknown");

                if let Some(record) = parse_fxt_record(
                    header,
                    timestamp,
                    component_name,
                    arguments_buffer,
                    &self.state,
                ) {
                    self.release_oversized_vmo_buf();
                    return Some(record);
                }
            }

            // Need more data from pending VMO batch contents.
            let Some(formatted_content) = self.pending_formatted_contents.pop_front() else {
                self.release_oversized_vmo_buf();
                return None;
            };
            if let fdiagnostics::FormattedContent::Fxt(data) = formatted_content {
                let Ok(content_size) = data.get_content_size().map(|size| size as usize) else {
                    continue;
                };
                if self.vmo_buf.len() < content_size {
                    self.vmo_buf.resize(content_size, 0);
                }
                if data.read(&mut self.vmo_buf[..content_size], 0).is_err() {
                    continue;
                }
                self.vmo_offset = 0;
                self.vmo_len = content_size;
            }
        }
    }

    async fn next_async(
        &mut self,
        iterator: &fdiagnostics::BatchIteratorProxy,
    ) -> Option<Result<SyslogRecord, Errno>> {
        if self.is_closed() {
            return None;
        }
        loop {
            if let Some(record) = self.next_record() {
                return Some(Ok(record));
            }
            let result = iterator.get_next().await;
            if let ControlFlow::Break(err) = self.handle_batch_result(result) {
                return err.map(Err);
            }
        }
    }
}

/// Synchronous `StreamMode::Snapshot` iterator enforcing a finite overall deadline.
struct LogIterator {
    iterator: fdiagnostics::BatchIteratorSynchronousProxy,
    decoder: LogBatchDecoder,
    deadline: zx::MonotonicInstant,
}

impl LogIterator {
    fn new(syslog: &Syslog, deadline: zx::MonotonicInstant) -> Result<Self, Errno> {
        let accessor = syslog.connect_archive_accessor()?;
        Self::new_on(syslog, &accessor, deadline)
    }

    fn new_on(
        syslog: &Syslog,
        accessor: &fdiagnostics::ArchiveAccessorSynchronousProxy,
        deadline: zx::MonotonicInstant,
    ) -> Result<Self, Errno> {
        let channel = open_batch_iterator_on(accessor, fdiagnostics::StreamMode::Snapshot)?;
        Ok(Self {
            iterator: fdiagnostics::BatchIteratorSynchronousProxy::new(channel),
            decoder: LogBatchDecoder::new(syslog.state.clone(), BatchErrorPolicy::Snapshot),
            deadline,
        })
    }
}

impl Iterator for LogIterator {
    type Item = Result<SyslogRecord, Errno>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.decoder.is_closed() {
            return None;
        }
        loop {
            if let Some(record) = self.decoder.next_record() {
                return Some(Ok(record));
            }
            if zx::MonotonicInstant::get() >= self.deadline {
                self.decoder.close();
                return Some(error!(EIO, "BatchIterator GetNext timed out"));
            }
            let result = self.iterator.get_next(self.deadline);
            if let ControlFlow::Break(err) = self.decoder.handle_batch_result(result) {
                return err.map(Err);
            }
        }
    }
}

#[derive(Debug, Eq, PartialEq, Copy, Clone, KnownLayout, TryFromBytes, Immutable, IntoBytes)]
#[repr(u8)]
pub enum KmsgLevel {
    Emergency = 0,
    Alert = 1,
    Critical = 2,
    Error = 3,
    Warning = 4,
    Notice = 5,
    Info = 6,
    Debug = 7,
}

impl KmsgLevel {
    fn from_raw(value: u8) -> Option<KmsgLevel> {
        zerocopy::try_transmute!(value).ok()
    }
}

/// Given a string starting with <[0-9]*>, returns the level interpreted from the lower 3 bits.
/// The next 8 is the facility, which we ignore atm.
/// If the string doesn't start with a valid level, we return None.
/// The slice returned is the rest of the message after the closing '>'.
///
/// Reference: https://www.kernel.org/doc/Documentation/ABI/testing/dev-kmsg
pub(crate) fn extract_level(msg: &[u8]) -> Option<(KmsgLevel, &[u8])> {
    let mut bytes_iter = msg.iter();
    let Some(c) = bytes_iter.next() else {
        return None;
    };
    if *c != b'<' {
        return None;
    }
    let Some(end) = bytes_iter.enumerate().find(|(_, c)| **c == b'>').map(|(i, _)| i + 1) else {
        return None;
    };
    std::str::from_utf8(&msg[1..end])
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .map(|level| (level & 0x07) as u8)
        .and_then(KmsgLevel::from_raw)
        .map(|level| (level, &msg[end + 1..]))
}

fn moniker_to_component_name(moniker_str: &str) -> String {
    match diagnostics_data::ExtendedMoniker::parse_str(moniker_str) {
        Ok(diagnostics_data::ExtendedMoniker::ComponentInstance(moniker)) => {
            if moniker.is_root() {
                "<root>".to_string()
            } else if let Some(leaf) = moniker.leaf() {
                leaf.as_ref().to_string()
            } else {
                "unknown".to_string()
            }
        }
        Ok(diagnostics_data::ExtendedMoniker::ComponentManager) => "klog".to_string(),
        Err(_) => "unknown".to_string(),
    }
}

fn parse_fxt_record<'a, T: TimeFetcher>(
    header: Header,
    timestamp: zx::BootInstant,
    component_name: &str,
    arguments_buffer: &'a [u8],
    state: &Arc<LockDepMutex<TimelineEstimator<T>, SyslogStateLock>>,
) -> Option<SyslogRecord> {
    let mut tags = SmallVec::<[std::borrow::Cow<'a, str>; 4]>::new();
    let mut other_args = SmallVec::<[(std::borrow::Cow<'a, str>, Value<'a>); 4]>::new();
    let mut message: Option<std::borrow::Cow<'a, str>> = None;
    let mut pid: Option<u64> = None;

    let mut args_slice = arguments_buffer;
    while !args_slice.is_empty() {
        let Ok((arg, rem)) = diagnostics_log_encoding::parse::parse_argument(args_slice) else {
            return None;
        };
        args_slice = rem;
        match arg {
            Argument::Tag(t) => {
                // TODO(b/299533466): remove this.
                if t.contains("fxlogcat") {
                    return None;
                }
                tags.push(t);
            }
            Argument::Message(m) => {
                message = Some(m);
            }
            Argument::Pid(p) => {
                pid = Some(p.raw_koid());
            }
            Argument::Other { name, value } => {
                other_args.push((name, value));
            }
            _ => {}
        }
    }

    let (level, msg_slice) = match message.as_deref().and_then(|msg| extract_level(msg.as_bytes()))
    {
        Some((lvl, rem)) => (lvl, rem),
        None => {
            let raw_sev = header.severity();
            let sev = Severity::from(raw_sev);
            let lvl = match sev {
                Severity::Trace | Severity::Debug => KmsgLevel::Debug,
                Severity::Info => KmsgLevel::Info,
                Severity::Warn => KmsgLevel::Warning,
                Severity::Error => KmsgLevel::Error,
                Severity::Fatal => KmsgLevel::Critical,
            };
            (lvl, message.as_deref().map(|m| m.as_bytes()).unwrap_or(b""))
        }
    };

    // TODO(https://fxbug.dev/433724019): this isn't correct strictly speaking, but will be in most
    // cases. We unapply the *current* offset and in the case where suspension happened between
    // when the log message was generated and when Starnix is forwarding the log message, this will
    // be different from the *actual* offset prior to suspension.
    let time = state.lock().boot_time_to_monotonic_time(timestamp);
    let time_nanos = time.into_nanos().max(0) as u64;
    let timestamp_us = time_nanos / NANOS_PER_MICROSECOND;

    let is_kmsg = tags.iter().any(|t| t.as_ref() == "kmsg");
    let mut body = if is_kmsg {
        // Userspace writes to `/dev/kmsg` are re-emitted with the `kmsg` tag; omit the Starnix
        // moniker/pid/tags prefix so `/dev/kmsg` writes round-trip cleanly.
        Vec::with_capacity(msg_slice.len())
    } else {
        let mut body = Vec::with_capacity(component_name.len() + msg_slice.len() + 32);
        body.extend_from_slice(component_name.as_bytes());
        match pid {
            Some(p) => write!(body, "[{p}]: ").expect("writing to Vec<u8> cannot fail"),
            None => body.extend_from_slice(b": "),
        }
        for (i, tag) in tags.iter().enumerate() {
            if i != 0 {
                body.push(b',');
            }
            body.extend_from_slice(tag.as_bytes());
        }
        if !tags.is_empty() {
            body.extend_from_slice(b": ");
        }
        body
    };

    body.extend_from_slice(msg_slice);

    for (name, value) in other_args {
        match value {
            Value::SignedInt(v) => write!(body, " {name}={v}"),
            Value::UnsignedInt(v) => write!(body, " {name}={v}"),
            Value::Floating(v) => write!(body, " {name}={v}"),
            Value::Text(v) => write!(body, " {name}={v}"),
            Value::Boolean(v) => write!(body, " {name}={v}"),
        }
        .expect("writing to Vec<u8> cannot fail");
    }

    Some(SyslogRecord { level, timestamp_us, message: body })
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use diagnostics_log_encoding::Record;
    use diagnostics_log_encoding::encode::{Encoder, EncoderOpts, ResizableBuffer};
    use fidl::endpoints::{ControlHandle as _, RequestStream as _};
    use futures::StreamExt as _;
    use futures::channel::mpsc as futures_mpsc;
    use futures::future::BoxFuture;
    use std::io::Cursor;

    type StreamHandler = Box<
        dyn FnOnce(
                fidl::endpoints::ServerEnd<fdiagnostics::BatchIteratorMarker>,
            ) -> BoxFuture<'static, ()>
            + Send,
    >;

    pub(crate) fn encode_fxt_record(record: Record<'_>) -> Vec<u8> {
        let mut encoder =
            Encoder::new(Cursor::new(ResizableBuffer::default()), EncoderOpts::default());
        encoder.write_record(record).expect("encode FXT record");
        encoder.take().into_inner().into_inner()
    }

    pub(crate) fn fxt_bytes_to_content(bytes: &[u8]) -> fdiagnostics::FormattedContent {
        let vmo = zx::Vmo::create(bytes.len() as u64).expect("create FXT VMO");
        vmo.set_content_size(&(bytes.len() as u64)).expect("set FXT VMO content size");
        vmo.write(bytes, 0).expect("write FXT VMO");
        fdiagnostics::FormattedContent::Fxt(vmo)
    }

    #[derive(Clone, Debug)]
    pub(crate) struct MockFxtRecord {
        pub severity: Severity,
        pub kmsg: bool,
        pub message: String,
    }

    impl MockFxtRecord {
        pub(crate) fn plain(message: impl Into<String>) -> Self {
            Self { severity: Severity::Info, kmsg: false, message: message.into() }
        }

        pub(crate) fn kmsg(severity: Severity, message: impl Into<String>) -> Self {
            Self { severity, kmsg: true, message: message.into() }
        }

        pub(crate) fn encode_fxt_vmo(&self) -> fdiagnostics::FormattedContent {
            let mut arguments = Vec::new();
            if self.kmsg {
                arguments.push(Argument::tag("kmsg"));
            }
            arguments.push(Argument::message(&self.message));
            let bytes = encode_fxt_record(Record {
                timestamp: zx::BootInstant::from_nanos(0),
                severity: self.severity as u8,
                arguments,
            });
            fxt_bytes_to_content(&bytes)
        }
    }

    #[derive(Clone, Debug)]
    pub(crate) enum MockSnapshotBatch {
        Records(Vec<MockFxtRecord>),
        ReaderError(fdiagnostics::ReaderError),
    }

    impl MockSnapshotBatch {
        fn into_response(
            self,
        ) -> Result<Vec<fdiagnostics::FormattedContent>, fdiagnostics::ReaderError> {
            match self {
                Self::Records(records) => {
                    assert!(
                        records.len() <= fdiagnostics::MAXIMUM_ENTRIES_PER_BATCH as usize,
                        "MockSnapshotBatch exceeds MAXIMUM_ENTRIES_PER_BATCH"
                    );
                    Ok(records.iter().map(MockFxtRecord::encode_fxt_vmo).collect())
                }
                Self::ReaderError(err) => Err(err),
            }
        }
    }

    #[derive(Default)]
    struct MockArchiveState {
        snapshot_batches: Vec<MockSnapshotBatch>,
        live_senders: Vec<futures_mpsc::UnboundedSender<MockFxtRecord>>,
        closed: bool,
        stream_modes: Vec<fdiagnostics::StreamMode>,
        stream_handlers: VecDeque<(fdiagnostics::StreamMode, StreamHandler)>,
    }

    impl MockArchiveState {
        fn push_live(&mut self, record: MockFxtRecord) {
            self.live_senders.retain(|tx| tx.unbounded_send(record.clone()).is_ok());
        }
    }

    fn records_to_batches(records: Vec<MockFxtRecord>) -> Vec<MockSnapshotBatch> {
        records
            .chunks(fdiagnostics::MAXIMUM_ENTRIES_PER_BATCH as usize)
            .map(|chunk| MockSnapshotBatch::Records(chunk.to_vec()))
            .collect()
    }

    pub(crate) async fn handle_wait_for_ready(
        batch_stream: &mut fdiagnostics::BatchIteratorRequestStream,
    ) -> bool {
        let Some(Ok(fdiagnostics::BatchIteratorRequest::WaitForReady { responder })) =
            batch_stream.next().await
        else {
            return false;
        };
        let _ = responder.send();
        true
    }

    async fn serve_snapshot_batches(
        batch_stream: &mut fdiagnostics::BatchIteratorRequestStream,
        batches: Vec<MockSnapshotBatch>,
    ) {
        let mut pending = VecDeque::from(batches);
        while let Some(Ok(req)) = batch_stream.next().await {
            match req {
                fdiagnostics::BatchIteratorRequest::WaitForReady { responder } => {
                    let _ = responder.send();
                }
                fdiagnostics::BatchIteratorRequest::GetNext { responder } => {
                    match pending.pop_front() {
                        Some(batch) => {
                            let _ = responder.send(batch.into_response());
                        }
                        None => {
                            let _ = responder.send(Ok(Vec::new()));
                            return;
                        }
                    }
                }
                fdiagnostics::BatchIteratorRequest::_UnknownMethod { .. } => {}
            }
        }
    }

    async fn serve_live_batches(
        batch_stream: &mut fdiagnostics::BatchIteratorRequestStream,
        mut pending: VecDeque<MockSnapshotBatch>,
        mut live_rx: futures_mpsc::UnboundedReceiver<MockFxtRecord>,
    ) {
        let control_handle = batch_stream.control_handle();
        let mut on_closed = std::pin::pin!(control_handle.on_closed());
        while let Some(Ok(req)) = batch_stream.next().await {
            match req {
                fdiagnostics::BatchIteratorRequest::WaitForReady { responder } => {
                    let _ = responder.send();
                }
                fdiagnostics::BatchIteratorRequest::GetNext { responder } => {
                    if let Some(batch) = pending.pop_front() {
                        let _ = responder.send(batch.into_response());
                        continue;
                    }
                    match futures::future::select(live_rx.next(), on_closed.as_mut()).await {
                        futures::future::Either::Left((Some(record), _)) => {
                            let _ = responder.send(Ok(vec![record.encode_fxt_vmo()]));
                        }
                        _ => return,
                    }
                }
                fdiagnostics::BatchIteratorRequest::_UnknownMethod { .. } => {}
            }
        }
    }

    async fn serve_default_stream(
        state: &Arc<starnix_sync::Mutex<MockArchiveState>>,
        mode: fdiagnostics::StreamMode,
        result_stream: fidl::endpoints::ServerEnd<fdiagnostics::BatchIteratorMarker>,
    ) {
        let mut batch_stream = result_stream.into_stream();
        match mode {
            fdiagnostics::StreamMode::Snapshot => {
                let batches = state.lock().snapshot_batches.clone();
                serve_snapshot_batches(&mut batch_stream, batches).await;
            }
            fdiagnostics::StreamMode::Subscribe
            | fdiagnostics::StreamMode::SnapshotThenSubscribe => {
                let (batches, live_rx) = {
                    let mut guard = state.lock();
                    let (tx, live_rx) = futures_mpsc::unbounded();
                    if !guard.closed {
                        guard.live_senders.push(tx);
                    }
                    let batches = if mode == fdiagnostics::StreamMode::SnapshotThenSubscribe {
                        guard.snapshot_batches.clone()
                    } else {
                        Vec::new()
                    };
                    (batches, live_rx)
                };
                serve_live_batches(&mut batch_stream, VecDeque::from(batches), live_rx).await;
            }
        }
    }

    pub(crate) struct MockArchiveAccessor {
        state: Arc<starnix_sync::Mutex<MockArchiveState>>,
        shutdown: Option<futures::channel::oneshot::Sender<()>>,
        server_thread: Option<std::thread::JoinHandle<()>>,
    }

    impl MockArchiveAccessor {
        pub(crate) fn install(syslog: &Syslog, snapshot: Vec<MockFxtRecord>) -> Self {
            Self::install_batches(syslog, records_to_batches(snapshot))
        }

        pub(crate) fn install_batches(
            syslog: &Syslog,
            snapshot_batches: Vec<MockSnapshotBatch>,
        ) -> Self {
            let state = Arc::new(starnix_sync::Mutex::new(MockArchiveState {
                snapshot_batches,
                ..MockArchiveState::default()
            }));
            let (conn_tx, conn_rx) = futures_mpsc::unbounded::<
                fidl::endpoints::ServerEnd<fdiagnostics::ArchiveAccessorMarker>,
            >();
            let (shutdown_tx, shutdown_rx) = futures::channel::oneshot::channel::<()>();
            let state_for_thread = state.clone();
            let server_thread = std::thread::spawn(move || {
                let mut exec = fuchsia_async::LocalExecutor::default();
                let serve = conn_rx.for_each_concurrent(None, |server_end| {
                    let state = state_for_thread.clone();
                    async move {
                        server_end
                            .into_stream()
                            .for_each_concurrent(None, |req| {
                                let state = state.clone();
                                async move {
                                    let Ok(
                                        fdiagnostics::ArchiveAccessorRequest::StreamDiagnostics {
                                            stream_parameters,
                                            result_stream,
                                            ..
                                        },
                                    ) = req
                                    else {
                                        return;
                                    };
                                    let mode = stream_parameters.stream_mode.expect("stream_mode");
                                    let intercepted = {
                                        let mut guard = state.lock();
                                        guard.stream_modes.push(mode);
                                        guard
                                            .stream_handlers
                                            .iter()
                                            .position(|(expected_mode, _)| *expected_mode == mode)
                                            .and_then(|idx| guard.stream_handlers.remove(idx))
                                            .map(|(_, handler)| handler)
                                    };
                                    if let Some(handler) = intercepted {
                                        handler(result_stream).await;
                                    } else {
                                        serve_default_stream(&state, mode, result_stream).await;
                                    }
                                }
                            })
                            .await;
                    }
                });
                exec.run_singlethreaded(async move {
                    let _ = futures::future::select(Box::pin(serve), shutdown_rx).await;
                });
            });
            *syslog.test_accessor_sender.lock() = Some(conn_tx);
            Self { state, shutdown: Some(shutdown_tx), server_thread: Some(server_thread) }
        }

        pub(crate) fn push_live(&self, record: MockFxtRecord) {
            self.state.lock().push_live(record);
        }

        pub(crate) fn live_pusher(&self) -> impl Fn(MockFxtRecord) + Clone + Send + 'static {
            let state = self.state.clone();
            move |record: MockFxtRecord| {
                state.lock().push_live(record);
            }
        }

        pub(crate) fn close_live(&self) {
            let mut guard = self.state.lock();
            guard.closed = true;
            guard.live_senders.clear();
        }

        pub(crate) fn stream_modes(&self) -> Vec<fdiagnostics::StreamMode> {
            self.state.lock().stream_modes.clone()
        }

        /// Intercepts the next `StreamDiagnostics` request for `mode` with a custom handler.
        pub(crate) fn intercept_next_stream(
            &self,
            mode: fdiagnostics::StreamMode,
            handler: impl FnOnce(
                fidl::endpoints::ServerEnd<fdiagnostics::BatchIteratorMarker>,
            ) -> BoxFuture<'static, ()>
            + Send
            + 'static,
        ) {
            self.state.lock().stream_handlers.push_back((mode, Box::new(handler)));
        }
    }

    impl Drop for MockArchiveAccessor {
        fn drop(&mut self) {
            {
                let mut guard = self.state.lock();
                guard.closed = true;
                guard.live_senders.clear();
                guard.stream_handlers.clear();
            }
            if let Some(shutdown) = self.shutdown.take() {
                let _ = shutdown.send(());
            }
            if let Some(thread) = self.server_thread.take() {
                let _ = thread.join();
            }
        }
    }

    pub(crate) fn wait_for_condition(
        timeout: std::time::Duration,
        mut condition: impl FnMut() -> bool,
    ) {
        let deadline = std::time::Instant::now() + timeout;
        while !condition() {
            assert!(std::time::Instant::now() < deadline, "timed out waiting for test condition");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{
        MockArchiveAccessor, MockFxtRecord, MockSnapshotBatch, encode_fxt_record,
        fxt_bytes_to_content, handle_wait_for_ready, wait_for_condition,
    };
    use super::*;
    use crate::task::ReadyItemKey;
    use crate::task::dynamic_thread_spawner::SpawnRequestBuilder;
    use crate::testing::spawn_kernel_and_run;
    use crate::vfs::buffers::VecOutputBuffer;
    use diagnostics_log_encoding::Record;
    use fidl::endpoints::{ControlHandle as _, RequestStream as _};
    use futures::StreamExt as _;

    #[test]
    fn test_bounded_queue_into_bytes() {
        let mut buffer = BoundedQueue::<Vec<u8>>::new(100);
        buffer.push(vec![0; 200]);
        let result = buffer.into_bytes();
        assert_eq!(result.len(), 100);

        let mut buffer = BoundedQueue::<Vec<u8>>::new(100);
        buffer.push(Vec::from_iter(0..20));
        buffer.push(Vec::from_iter(20..50));
        let result = buffer.into_bytes();
        assert_eq!(result.len(), 50);
        for i in 0..50u8 {
            assert_eq!(result[i as usize], i);
        }

        let mut buffer = BoundedQueue::<Vec<u8>>::new(100);
        buffer.push(Vec::from_iter(0..20));
        buffer.push(Vec::from_iter(20..150));
        let result = buffer.into_bytes();
        assert_eq!(result.len(), 100);
        for i in 0..100u8 {
            assert_eq!(result[i as usize], i + 20u8);
        }

        let mut buffer = BoundedQueue::<Vec<u8>>::new(100);
        buffer.push(Vec::from_iter(0..20));
        buffer.push(Vec::from_iter(20..150));
        buffer.push(Vec::from_iter(150..210));
        let result = buffer.into_bytes();
        assert_eq!(result.len(), 60);
        for i in 0..60u8 {
            assert_eq!(result[i as usize], i + 150u8);
        }
    }

    #[test]
    fn test_extract_level() {
        for level in 0..8 {
            let msg = format!("<{level}> some message");
            let result = extract_level(msg.as_bytes()).map(|(x, i)| (x as u8, i));
            assert_eq!(Some((level, " some message".as_bytes())), result);
        }
    }

    #[test]
    fn parse_message_accepts_levels_greater_than_7() {
        assert_eq!(
            Some((KmsgLevel::Warning, " message".as_bytes())),
            extract_level("<100> message".as_bytes())
        );
    }

    #[test]
    fn parse_message_defaults_when_non_numbers() {
        assert_eq!(None, extract_level("<a> some message".as_bytes()));
    }

    #[test]
    fn parse_message_defaults_when_invalid_level_syntax() {
        assert_eq!(None, extract_level("<1 some message".as_bytes()));
    }

    #[test]
    fn parse_message_defaults_when_no_level() {
        assert_eq!(None, extract_level("some message".as_bytes()));
    }

    #[test]
    fn test_moniker_to_component_name() {
        assert_eq!(moniker_to_component_name("core/network/netstack"), "netstack");
        assert_eq!(moniker_to_component_name("bootstrap/archivist"), "archivist");
        assert_eq!(moniker_to_component_name("/"), "<root>");
        assert_eq!(moniker_to_component_name("."), "<root>");
        assert_eq!(moniker_to_component_name("<component_manager>"), "klog");
    }

    #[test]
    fn test_parse_fxt_record_non_kmsg_and_negative_timestamp() {
        struct FixedFetcher {
            boot_nanos: i64,
            mono_nanos: i64,
        }

        impl TimeFetcher for FixedFetcher {
            fn get_monotonic(&self) -> zx::MonotonicInstant {
                zx::MonotonicInstant::from_nanos(self.mono_nanos)
            }

            fn get_boot(&self) -> zx::BootInstant {
                zx::BootInstant::from_nanos(self.boot_nanos)
            }
        }

        let parse_record =
            |component: &str,
             state: &Arc<LockDepMutex<TimelineEstimator<FixedFetcher>, SyslogStateLock>>,
             record: Record<'_>|
             -> SyslogRecord {
                let bytes = encode_fxt_record(record);
                let (header, after_header) =
                    Header::read_from_prefix(&bytes).expect("valid FXT header");
                let (timestamp_raw, _) =
                    i64::read_from_prefix(after_header).expect("valid FXT timestamp");
                parse_fxt_record(
                    header,
                    zx::BootInstant::from_nanos(timestamp_raw),
                    component,
                    &bytes[16..],
                    state,
                )
                .expect("record not filtered")
            };

        let zero_offset_state = Arc::new(LockDepMutex::new(TimelineEstimator::new(FixedFetcher {
            boot_nanos: 10_000_000_000,
            mono_nanos: 10_000_000_000,
        })));

        // Non-kmsg record preserves component name, pid, comma-separated tags, and payload keys.
        let parsed_net = parse_record(
            "netstack",
            &zero_offset_state,
            Record {
                timestamp: zx::BootInstant::from_nanos(2_958_000_000),
                severity: Severity::Info as u8,
                arguments: vec![
                    Argument::pid(zx::Koid::from_raw(42)),
                    Argument::tag("net"),
                    Argument::tag("dhcp"),
                    Argument::message("up"),
                    Argument::new("iface", "eth0"),
                ],
            },
        );
        assert_eq!(
            parsed_net,
            SyslogRecord {
                level: KmsgLevel::Info,
                timestamp_us: 2_958_000,
                message: b"netstack[42]: net,dhcp: up iface=eth0".to_vec(),
            }
        );
        assert_eq!(
            parsed_net.format_syslog_line(),
            b"<6>[00002.958000] netstack[42]: net,dhcp: up iface=eth0\n"
        );

        // Post-suspend negative monotonic timestamp clamps to 0 us; `kmsg`-tagged records omit
        // synthetic component/PID/tag prefixes (including extra task-info tags before `"kmsg"`).
        let suspend_offset_state =
            Arc::new(LockDepMutex::new(TimelineEstimator::new(FixedFetcher {
                boot_nanos: 10_000_000_000,
                mono_nanos: 1_000_000_000,
            })));
        let parsed_neg = parse_record(
            "klog",
            &suspend_offset_state,
            Record {
                timestamp: zx::BootInstant::from_nanos(2_234_000_000),
                severity: Severity::Error as u8,
                arguments: vec![
                    Argument::pid(zx::Koid::from_raw(99)),
                    Argument::tag("1:1[init]"),
                    Argument::tag("kmsg"),
                    Argument::message("early error"),
                ],
            },
        );
        assert_eq!(
            parsed_neg,
            SyslogRecord {
                level: KmsgLevel::Error,
                timestamp_us: 0,
                message: b"early error".to_vec(),
            }
        );
        assert_eq!(parsed_neg.format_syslog_line(), b"<3>[00000.000000] early error\n");

        // Embedded `<N>` prefixes on `kmsg` records (emitted by `DevKmsg::write` for
        // Emergency/Alert/Critical/Notice) override the FXT severity and are stripped from body.
        let parsed_embedded = parse_record(
            "klog",
            &zero_offset_state,
            Record {
                timestamp: zx::BootInstant::from_nanos(2_958_000_000),
                severity: Severity::Info as u8,
                arguments: vec![
                    Argument::pid(zx::Koid::from_raw(99)),
                    Argument::tag("1:1[init]"),
                    Argument::tag("kmsg"),
                    Argument::message("<5>notice msg"),
                ],
            },
        );
        assert_eq!(
            parsed_embedded,
            SyslogRecord {
                level: KmsgLevel::Notice,
                timestamp_us: 2_958_000,
                message: b"notice msg".to_vec(),
            }
        );
        assert_eq!(parsed_embedded.format_syslog_line(), b"<5>[00002.958000] notice msg\n");
    }

    #[test]
    fn test_syslog_record_format_and_len() {
        for (level, timestamp_us, message, expected) in [
            (KmsgLevel::Emergency, 0, b"".as_slice(), b"<0>[00000.000000] \n".as_slice()),
            (KmsgLevel::Notice, 10, b"hi", b"<5>[00000.000010] hi\n"),
            (KmsgLevel::Info, 99_999_999_999, b"five", b"<6>[99999.999999] five\n"),
            (KmsgLevel::Warning, 100_000_000_000, b"six", b"<4>[100000.000000] six\n"),
            (KmsgLevel::Debug, 12_345_678_901_234, b"long", b"<7>[12345678.901234] long\n"),
        ] {
            let record = SyslogRecord { level, timestamp_us, message: message.to_vec() };
            let formatted = record.format_syslog_line();
            assert_eq!(formatted, expected);
            assert_eq!(record.syslog_line_len(), formatted.len());
        }
    }

    #[::fuchsia::test]
    async fn test_connect_archive_accessor_clears_dropped_mock() {
        spawn_kernel_and_run(async |current_task| {
            let mock = MockArchiveAccessor::install(&current_task.kernel().syslog, Vec::new());
            assert!(current_task.kernel().syslog.test_accessor_sender.lock().is_some());
            drop(mock);
            let _ = current_task.kernel().syslog.connect_archive_accessor();
            assert!(current_task.kernel().syslog.test_accessor_sender.lock().is_none());
        })
        .await;
    }

    #[::fuchsia::test]
    fn test_log_batch_decoder_handle_batch_result_policies() {
        let new_decoder = |policy| {
            LogBatchDecoder::new(Arc::new(LockDepMutex::new(TimelineEstimator::default())), policy)
        };
        let both_policies = [BatchErrorPolicy::Snapshot, BatchErrorPolicy::Subscription];

        // Empty batch marks closed, clears queued contents, and yields clean EOF under both
        // policies. Subsequent batches or errors are ignored once closed.
        for policy in both_policies {
            let mut dec = new_decoder(policy);
            dec.push_batch(vec![MockFxtRecord::plain("queued").encode_fxt_vmo()]);
            assert_eq!(dec.handle_batch_result(Ok(Ok(Vec::new()))), ControlFlow::Break(None));
            assert!(dec.is_closed());
            assert_eq!(dec.next_record(), None);
            assert_eq!(
                dec.handle_batch_result(Ok(Ok(vec![
                    MockFxtRecord::plain("late").encode_fxt_vmo()
                ]))),
                ControlFlow::Break(None)
            );
            assert_eq!(dec.next_record(), None);
        }

        // Consecutive `ReaderError`s retry up to `MAX_CONSECUTIVE_READER_ERRORS` then fail `EIO`.
        // A non-empty batch resets the consecutive error counter.
        for policy in both_policies {
            let mut dec = new_decoder(policy);
            for _ in 0..MAX_CONSECUTIVE_READER_ERRORS - 1 {
                assert_eq!(
                    dec.handle_batch_result(Ok(Err(fdiagnostics::ReaderError::Io))),
                    ControlFlow::Continue(())
                );
                assert!(!dec.is_closed());
            }
            assert_eq!(
                dec.handle_batch_result(Ok(Ok(vec![MockFxtRecord::plain("ok").encode_fxt_vmo()]))),
                ControlFlow::Continue(())
            );
            assert!(!dec.is_closed());
            assert!(dec.next_record().is_some());
            for _ in 0..MAX_CONSECUTIVE_READER_ERRORS - 1 {
                assert_eq!(
                    dec.handle_batch_result(Ok(Err(fdiagnostics::ReaderError::Io))),
                    ControlFlow::Continue(())
                );
                assert!(!dec.is_closed());
            }
            assert_eq!(
                dec.handle_batch_result(Ok(Err(fdiagnostics::ReaderError::Io))),
                ControlFlow::Break(Some(errno!(EIO)))
            );
            assert!(dec.is_closed());
        }

        // Clean channel close (`PeerClosed` and `Explicit(Ok(()))`) is EOF on Subscription, `EIO`
        // on Snapshot.
        for epitaph in [fidl::Epitaph::PeerClosed, fidl::Epitaph::Explicit(Ok(()))] {
            let err =
                || fidl::Error::ClientChannelClosed { protocol_name: "BatchIterator", epitaph };
            let mut sub_dec = new_decoder(BatchErrorPolicy::Subscription);
            assert_eq!(sub_dec.handle_batch_result(Err(err())), ControlFlow::Break(None));
            assert!(sub_dec.is_closed());

            let mut snap_dec = new_decoder(BatchErrorPolicy::Snapshot);
            assert_eq!(
                snap_dec.handle_batch_result(Err(err())),
                ControlFlow::Break(Some(errno!(EIO)))
            );
            assert!(snap_dec.is_closed());
        }

        // Explicit error epitaphs and non-closed FIDL transport errors report `EIO` under both.
        for policy in both_policies {
            let epitaph_err = fidl::Error::ClientChannelClosed {
                protocol_name: "BatchIterator",
                epitaph: fidl::Epitaph::Explicit(Err(zx::Status::INVALID_ARGS)),
            };
            let mut dec = new_decoder(policy);
            assert_eq!(
                dec.handle_batch_result(Err(epitaph_err)),
                ControlFlow::Break(Some(errno!(EIO)))
            );
            assert!(dec.is_closed());

            let mut dec = new_decoder(policy);
            assert_eq!(
                dec.handle_batch_result(Err(fidl::Error::InvalidHeader)),
                ControlFlow::Break(Some(errno!(EIO)))
            );
            assert!(dec.is_closed());
        }
    }

    #[::fuchsia::test]
    fn test_log_batch_decoder_skips_bad_contents() {
        let state = Arc::new(LockDepMutex::new(TimelineEstimator::default()));
        let mut decoder = LogBatchDecoder::new(state, BatchErrorPolicy::Subscription);

        // Non-FXT content, VMO handles without READ/GET_PROPERTY rights, truncated/non-log FXT
        // framing, and malformed manifest/log arguments are skipped without losing valid records.
        let non_fxt = fdiagnostics::FormattedContent::Cbor(zx::Vmo::create(0).expect("cbor vmo"));
        let raw_vmo = zx::Vmo::create(16).expect("raw vmo");
        raw_vmo.set_content_size(&16).expect("content size");
        let no_prop_vmo = raw_vmo.duplicate_handle(zx::Rights::NONE).expect("no prop vmo");
        let no_read_vmo = raw_vmo.duplicate_handle(zx::Rights::GET_PROPERTY).expect("no read vmo");
        let valid_fxt = encode_fxt_record(Record {
            timestamp: zx::BootInstant::from_nanos(0),
            severity: Severity::Info as u8,
            arguments: vec![Argument::message("valid")],
        });
        let mut malformed_fxt = valid_fxt.clone();
        malformed_fxt[16..].fill(0xff);

        let mut short_len_header = Header(0);
        short_len_header.set_type(TRACING_FORMAT_LOG_RECORD_TYPE);
        short_len_header.set_size_words(1);
        let truncated_fxt = &valid_fxt[..valid_fxt.len() - 8];

        let mut non_log_header = Header(0);
        non_log_header.set_type(0);
        non_log_header.set_size_words(2);
        let non_log_then_valid = [non_log_header.as_bytes(), &[0u8; 8], &valid_fxt].concat();

        // Include a valid `MONIKER` argument before malformed trailing bytes so manifest parsing
        // discards the partial moniker instead of caching it for tag 7.
        let moniker_record = encode_fxt_record(Record {
            timestamp: zx::BootInstant::from_nanos(0),
            severity: Severity::Info as u8,
            arguments: vec![Argument::other(MONIKER, "bad_comp")],
        });
        let bad_manifest_args = [&moniker_record[16..], &[0xffu8; 8]].concat();
        let mut bad_manifest_header = Header(0);
        bad_manifest_header.set_type(TRACING_FORMAT_LOG_RECORD_TYPE);
        bad_manifest_header.set_size_words(((16 + bad_manifest_args.len()) / 8) as u16);
        bad_manifest_header.set_tag(LOG_CONTROL_BIT | 7);
        let mut tagged_valid_fxt = valid_fxt.clone();
        let mut tagged_header = Header::read_from_prefix(&tagged_valid_fxt).unwrap().0;
        tagged_header.set_tag(7);
        tagged_valid_fxt[..8].copy_from_slice(tagged_header.as_bytes());
        let bad_manifest_then_valid =
            [bad_manifest_header.as_bytes(), &[0u8; 8], &bad_manifest_args, &tagged_valid_fxt]
                .concat();

        decoder.push_batch(vec![
            non_fxt,
            fdiagnostics::FormattedContent::Fxt(no_prop_vmo),
            fdiagnostics::FormattedContent::Fxt(no_read_vmo),
            fxt_bytes_to_content(&[0u8; 4]),
            fxt_bytes_to_content(&malformed_fxt),
            fxt_bytes_to_content(short_len_header.as_bytes()),
            fxt_bytes_to_content(truncated_fxt),
            fxt_bytes_to_content(&non_log_then_valid),
            fxt_bytes_to_content(&bad_manifest_then_valid),
        ]);
        assert!(decoder.next_record().expect("record after non-log").message.ends_with(b"valid"));
        let after_bad_manifest = decoder.next_record().expect("record after bad manifest");
        assert!(after_bad_manifest.message.ends_with(b"valid"));
        assert!(
            after_bad_manifest.message.starts_with(b"unknown"),
            "expected unknown component name, got {:?}",
            String::from_utf8_lossy(&after_bad_manifest.message)
        );
        assert_eq!(decoder.next_record(), None);
    }

    #[::fuchsia::test]
    fn test_log_batch_decoder_releases_oversized_vmo_buf() {
        let state = Arc::new(LockDepMutex::new(TimelineEstimator::default()));
        let mut decoder = LogBatchDecoder::new(state, BatchErrorPolicy::Subscription);

        // Buffers at or below `MAX_RETAINED_VMO_BUF_CAPACITY` are retained for reuse.
        decoder.push_batch(vec![MockFxtRecord::plain("small").encode_fxt_vmo()]);
        assert!(decoder.next_record().expect("small record").message.ends_with(b"small"));
        assert!(decoder.vmo_buf.capacity() > 0);
        assert!(decoder.vmo_buf.capacity() <= MAX_RETAINED_VMO_BUF_CAPACITY);

        // Oversized (> 64 KiB) VMO scratch buffers are released immediately when the final record
        // in the batch is returned rather than staying pinned while blocked on backpressure.
        let chunk = encode_fxt_record(Record {
            timestamp: zx::BootInstant::from_nanos(0),
            severity: Severity::Info as u8,
            arguments: vec![Argument::message(&"x".repeat(4000))],
        });
        let count = (MAX_RETAINED_VMO_BUF_CAPACITY / chunk.len()) + 1;
        let oversized_vmo = chunk.repeat(count);
        assert!(oversized_vmo.len() > MAX_RETAINED_VMO_BUF_CAPACITY);

        decoder.push_batch(vec![fxt_bytes_to_content(&oversized_vmo)]);
        for _ in 0..count - 1 {
            assert!(decoder.next_record().is_some());
            assert!(decoder.vmo_buf.capacity() > MAX_RETAINED_VMO_BUF_CAPACITY);
        }
        assert!(decoder.next_record().is_some());
        assert_eq!(decoder.vmo_buf.capacity(), 0);
        assert_eq!(decoder.next_record(), None);
    }

    #[::fuchsia::test]
    async fn test_log_iterator_and_subscription_skip_reader_error() {
        spawn_kernel_and_run(async |current_task| {
            let mock = MockArchiveAccessor::install_batches(
                &current_task.kernel().syslog,
                vec![
                    MockSnapshotBatch::Records(vec![MockFxtRecord::plain("snap_1")]),
                    MockSnapshotBatch::ReaderError(fdiagnostics::ReaderError::Io),
                    MockSnapshotBatch::Records(vec![MockFxtRecord::plain("snap_2")]),
                ],
            );

            current_task.kernel().syslog.init(current_task.kernel()).expect("Syslog::init");
            let granted = current_task
                .kernel()
                .syslog
                .access(&current_task, SyslogAccess::Syscall(SyslogAction::ReadAll))
                .expect("ReadAll access");
            let mut out = VecOutputBuffer::new(4096);
            assert!(granted.read_all(current_task.kernel(), &mut out).expect("read_all") > 0);
            let output = String::from_utf8_lossy(out.data());
            assert!(output.contains("snap_1\n"), "missing snap_1 in {output:?}");
            assert!(output.contains("snap_2\n"), "missing snap_2 in {output:?}");

            for expected in ["snap_1\n", "snap_2\n"] {
                let mut line_out = VecOutputBuffer::new(4096);
                assert!(
                    granted.blocking_read(&current_task, &mut line_out).expect("blocking_read") > 0
                );
                let line = String::from_utf8_lossy(line_out.data());
                assert!(line.ends_with(expected), "expected {expected:?} suffix in {line:?}");
            }

            // Premature channel closure (both immediate and mid-stream without the terminating
            // empty batch) fails `SYSLOG_ACTION_READ_ALL` with `EIO` and leaves `out` empty.
            mock.intercept_next_stream(fdiagnostics::StreamMode::Snapshot, |server_end| {
                async move {
                    drop(server_end);
                }
                .boxed()
            });
            let mut closed_out = VecOutputBuffer::new(4096);
            assert_eq!(granted.read_all(current_task.kernel(), &mut closed_out), error!(EIO));
            assert!(closed_out.data().is_empty());

            mock.intercept_next_stream(fdiagnostics::StreamMode::Snapshot, |server_end| {
                async move {
                    let mut stream = server_end.into_stream();
                    if let Some(Ok(fdiagnostics::BatchIteratorRequest::GetNext { responder })) =
                        stream.next().await
                    {
                        let _ = responder
                            .send(Ok(vec![MockFxtRecord::plain("snap_1").encode_fxt_vmo()]));
                    }
                    // Wait for the client's next `GetNext` (or close) before dropping so the first
                    // batch has been consumed when the channel closes without an empty batch.
                    let _ = stream.next().await;
                }
                .boxed()
            });
            let mut truncated_out = VecOutputBuffer::new(4096);
            assert_eq!(granted.read_all(current_task.kernel(), &mut truncated_out), error!(EIO));
            assert!(truncated_out.data().is_empty());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_log_subscription_clean_close_returns_eof() {
        spawn_kernel_and_run(async |current_task| {
            let mock =
                MockArchiveAccessor::install_batches(&current_task.kernel().syslog, Vec::new());

            let sub = LogSubscription::subscribe(current_task.kernel())
                .expect("LogSubscription::subscribe");
            let in_waiter = Waiter::new();
            let _in_canceler = sub.wait(&in_waiter, FdEvents::POLLIN, EventHandler::None);
            let hup_waiter = Waiter::new();
            let _hup_canceler = sub.wait(&hup_waiter, FdEvents::POLLHUP, EventHandler::None);
            // `POLLHUP`-only wait must short-circuit without inserting an unreachable waiter.
            assert_eq!(sub.waiter_count(), 1);

            mock.push_live(MockFxtRecord::plain("live_before_close"));
            assert_eq!(
                in_waiter.wait_until(
                    &current_task,
                    zx::MonotonicInstant::after(zx::MonotonicDuration::from_seconds(5))
                ),
                Ok(())
            );
            assert_eq!(sub.peek_events(), FdEvents::POLLIN);
            let record = sub.try_next().expect("live ok").expect("live record");
            assert!(record.message.ends_with(b"live_before_close"));
            assert_eq!(sub.try_next(), error!(EAGAIN));

            // Arm a `POLLIN | POLLHUP` waiter right before closing the stream so we verify an
            // active `sub.wait` registration does not wake on clean close.
            let close_waiter = Waiter::new();
            let _close_canceler =
                sub.wait(&close_waiter, FdEvents::POLLIN | FdEvents::POLLHUP, EventHandler::None);
            mock.close_live();
            assert_eq!(sub.blocking_op(&current_task, || sub.try_next()), Ok(None));
            assert_eq!(sub.peek_events(), FdEvents::empty());
            assert_eq!(
                close_waiter.wait_until(&current_task, zx::MonotonicInstant::ZERO),
                error!(ETIMEDOUT)
            );
            assert_eq!(
                hup_waiter.wait_until(&current_task, zx::MonotonicInstant::ZERO),
                error!(ETIMEDOUT)
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_log_subscription_error_epitaph_returns_single_shot_eio() {
        spawn_kernel_and_run(async |current_task| {
            let mock =
                MockArchiveAccessor::install_batches(&current_task.kernel().syslog, Vec::new());
            let (release_tx, release_rx) = futures::channel::oneshot::channel::<()>();
            mock.intercept_next_stream(
                fdiagnostics::StreamMode::SnapshotThenSubscribe,
                |server_end| {
                    async move {
                        let _ = release_rx.await;
                        server_end
                            .into_stream()
                            .control_handle()
                            .shutdown_with_epitaph(zx::Status::INVALID_ARGS);
                    }
                    .boxed()
                },
            );

            let sub = LogSubscription::new_async_snapshot_then_subscribe(current_task.kernel())
                .expect("new_async_snapshot_then_subscribe");
            let ready_queue = Arc::new(LockDepMutex::new(VecDeque::new()));
            let in_waiter = Waiter::new();
            let _in_canceler = sub.wait(
                &in_waiter,
                FdEvents::POLLIN | FdEvents::POLLHUP,
                EventHandler::Enqueue {
                    key: ReadyItemKey::Usize(0),
                    queue: ready_queue.clone(),
                    sought_events: FdEvents::POLLIN | FdEvents::POLLHUP,
                },
            );
            let hup_waiter = Waiter::new();
            let _hup_canceler = sub.wait(&hup_waiter, FdEvents::POLLHUP, EventHandler::None);
            let _ = release_tx.send(());

            assert_eq!(
                in_waiter.wait_until(
                    &current_task,
                    zx::MonotonicInstant::after(zx::MonotonicDuration::from_seconds(5))
                ),
                Ok(())
            );
            let ready_items = std::mem::take(&mut *ready_queue.lock());
            assert_eq!(ready_items.len(), 1);
            assert_eq!(ready_items[0].events, FdEvents::POLLIN);
            assert_eq!(sub.peek_events(), FdEvents::POLLIN);
            assert_eq!(sub.available(), error!(EIO));
            assert_eq!(sub.available(), error!(EIO));
            assert_eq!(sub.try_next(), error!(EIO));
            assert_eq!(sub.blocking_op(&current_task, || sub.try_next()), Ok(None));
            assert_eq!(sub.peek_events(), FdEvents::empty());
            assert_eq!(
                hup_waiter.wait_until(&current_task, zx::MonotonicInstant::ZERO),
                error!(ETIMEDOUT)
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_dropped_subscription_cancels_listener() {
        spawn_kernel_and_run(async |current_task| {
            let mock = MockArchiveAccessor::install(&current_task.kernel().syslog, Vec::new());
            let (get_next_tx, get_next_rx) = std::sync::mpsc::channel();
            let (closed_tx, closed_rx) = std::sync::mpsc::channel();
            mock.intercept_next_stream(fdiagnostics::StreamMode::Subscribe, move |server_end| {
                async move {
                    let mut batch_stream = server_end.into_stream();
                    if !handle_wait_for_ready(&mut batch_stream).await {
                        return;
                    }
                    if let Some(Ok(fdiagnostics::BatchIteratorRequest::GetNext { responder })) =
                        batch_stream.next().await
                    {
                        let _ = get_next_tx.send(());
                        let _ = batch_stream.control_handle().on_closed().await;
                        drop(responder);
                        let _ = closed_tx.send(());
                    }
                }
                .boxed()
            });

            let sub = LogSubscription::subscribe(current_task.kernel())
                .expect("LogSubscription::subscribe");
            get_next_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("listener must issue live GetNext");
            drop(sub);
            closed_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("dropping LogSubscription must close BatchIterator channel");

            // Dropping while parked on backpressure (an unread `live` record with another decoded
            // record waiting) must also immediately close the `BatchIterator` channel.
            let (bp_release_tx, bp_release_rx) = futures::channel::oneshot::channel::<()>();
            let (bp_closed_tx, bp_closed_rx) = std::sync::mpsc::channel();
            mock.intercept_next_stream(
                fdiagnostics::StreamMode::SnapshotThenSubscribe,
                move |server_end| {
                    async move {
                        let mut batch_stream = server_end.into_stream();
                        if let Some(Ok(fdiagnostics::BatchIteratorRequest::GetNext { responder })) =
                            batch_stream.next().await
                        {
                            let _ = bp_release_rx.await;
                            let _ = responder.send(Ok(vec![
                                MockFxtRecord::plain("bp_first").encode_fxt_vmo(),
                                MockFxtRecord::plain("bp_second").encode_fxt_vmo(),
                            ]));
                            let _ = batch_stream.control_handle().on_closed().await;
                            let _ = bp_closed_tx.send(());
                        }
                    }
                    .boxed()
                },
            );
            let bp_sub = LogSubscription::new_async_snapshot_then_subscribe(current_task.kernel())
                .expect("new_async_snapshot_then_subscribe");
            let bp_waiter = Waiter::new();
            let _bp_canceler = bp_sub.wait(&bp_waiter, FdEvents::POLLIN, EventHandler::None);
            let _ = bp_release_tx.send(());
            assert_eq!(
                bp_waiter.wait_until(
                    &current_task,
                    zx::MonotonicInstant::after(zx::MonotonicDuration::from_seconds(5))
                ),
                Ok(())
            );
            wait_for_condition(std::time::Duration::from_secs(5), || {
                bp_sub.state.lock().producer_waker.is_some()
            });
            drop(bp_sub);
            bp_closed_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("dropping backpressured LogSubscription must close BatchIterator channel");
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_granted_syslog_blocking_read_closure_and_epitaph() {
        fn run_blocking_read(
            kernel: &Kernel,
            sub: &Arc<LogSubscription>,
            trigger: impl FnOnce(),
        ) -> Result<i32, Errno> {
            let reader_sub = Arc::clone(sub);
            let (join, req) = SpawnRequestBuilder::new()
                .with_sync_closure(move |worker_task: &CurrentTask| {
                    let granted = GrantedSyslog { syscall_subscription: &reader_sub };
                    let mut out = VecOutputBuffer::new(256);
                    granted.blocking_read(worker_task, &mut out)
                })
                .build_with_sync_result();
            kernel.kthreads.spawner().spawn_from_request(req);
            wait_for_condition(std::time::Duration::from_secs(5), || {
                !sub.state.lock().waiters.is_empty()
            });
            trigger();
            let res = join().expect("reader thread");
            assert!(sub.state.lock().waiters.is_empty());
            res
        }

        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let mock = MockArchiveAccessor::install(&kernel.syslog, Vec::new());

            let close_sub =
                Arc::new(LogSubscription::subscribe(kernel).expect("LogSubscription::subscribe"));
            assert_eq!(run_blocking_read(kernel, &close_sub, || mock.close_live()), Ok(0));

            let (release_tx, release_rx) = futures::channel::oneshot::channel::<()>();
            mock.intercept_next_stream(
                fdiagnostics::StreamMode::SnapshotThenSubscribe,
                |server_end| {
                    async move {
                        let _ = release_rx.await;
                        server_end
                            .into_stream()
                            .control_handle()
                            .shutdown_with_epitaph(zx::Status::INVALID_ARGS);
                    }
                    .boxed()
                },
            );
            let err_sub = Arc::new(
                LogSubscription::new_async_snapshot_then_subscribe(kernel)
                    .expect("new_async_snapshot_then_subscribe"),
            );
            assert_eq!(
                run_blocking_read(kernel, &err_sub, move || {
                    let _ = release_tx.send(());
                }),
                error!(EIO)
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_syslog_init_does_not_block_on_archivist() {
        spawn_kernel_and_run(async |current_task| {
            let mock = MockArchiveAccessor::install(&current_task.kernel().syslog, Vec::new());
            let (release_tx, release_rx) = futures::channel::oneshot::channel::<()>();
            mock.intercept_next_stream(
                fdiagnostics::StreamMode::SnapshotThenSubscribe,
                move |server_end| {
                    async move {
                        let mut batch_stream = server_end.into_stream();
                        let Some(Ok(fdiagnostics::BatchIteratorRequest::GetNext { responder })) =
                            batch_stream.next().await
                        else {
                            return;
                        };
                        let _ = release_rx.await;
                        let _ = responder
                            .send(Ok(vec![MockFxtRecord::plain("pre_init_boot").encode_fxt_vmo()]));
                        let _ = batch_stream.next().await;
                    }
                    .boxed()
                },
            );

            current_task.kernel().syslog.init(current_task.kernel()).expect("Syslog::init");
            release_tx.send(()).expect("signal init returned");

            let granted = current_task
                .kernel()
                .syslog
                .access(&current_task, SyslogAccess::ProcKmsg(SyslogAction::Open))
                .expect("ProcKmsg access");
            let mut init_out = VecOutputBuffer::new(256);
            assert!(
                granted.blocking_read(&current_task, &mut init_out).expect("blocking_read") > 0
            );
            assert!(
                init_out.data().windows(b"pre_init_boot\n".len()).any(|w| w == b"pre_init_boot\n"),
                "expected pre_init_boot in {:?}",
                String::from_utf8_lossy(init_out.data())
            );
            assert_eq!(mock.stream_modes(), vec![fdiagnostics::StreamMode::SnapshotThenSubscribe]);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_archivist_sync_operations_enforce_deadlines() {
        spawn_kernel_and_run(async |current_task| {
            let mock = MockArchiveAccessor::install(&current_task.kernel().syslog, Vec::new());
            let stall_stream = |server_end: fidl::endpoints::ServerEnd<
                fdiagnostics::BatchIteratorMarker,
            >| {
                async move {
                    let chan = server_end.into_channel();
                    let _ = fuchsia_async::OnSignals::new(&chan, zx::Signals::CHANNEL_PEER_CLOSED)
                        .await;
                }
                .boxed()
            };
            mock.intercept_next_stream(fdiagnostics::StreamMode::Subscribe, stall_stream);
            mock.intercept_next_stream(fdiagnostics::StreamMode::Snapshot, stall_stream);

            let short_timeout = zx::MonotonicDuration::from_millis(20);
            let accessor = current_task
                .kernel()
                .syslog
                .connect_archive_accessor()
                .expect("connect mock accessor");
            assert_eq!(
                open_subscribe_iterator_on(&accessor, zx::MonotonicInstant::after(short_timeout))
                    .err(),
                Some(errno!(EIO))
            );
            assert_matches::assert_matches!(
                open_subscribe_iterator_on(
                    &accessor,
                    zx::MonotonicInstant::after(zx::MonotonicDuration::from_seconds(5))
                ),
                Ok(Some(_))
            );

            let mut snap_timeout_iter = LogIterator::new(
                &current_task.kernel().syslog,
                zx::MonotonicInstant::after(short_timeout),
            )
            .expect("create stalled snapshot iterator");
            assert_eq!(snap_timeout_iter.next(), Some(Err(errno!(EIO))));
            assert_eq!(snap_timeout_iter.next(), None);

            let mut expired_iter = LogIterator::new(
                &current_task.kernel().syslog,
                zx::MonotonicInstant::INFINITE_PAST,
            )
            .expect("create expired snapshot iterator");
            assert_eq!(expired_iter.next(), Some(Err(errno!(EIO))));
            assert_eq!(expired_iter.next(), None);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_log_subscription_replace_discards_stale_and_closed_state() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let mock = MockArchiveAccessor::install(&kernel.syslog, Vec::new());
            let (stale_closed_tx, stale_closed_rx) = std::sync::mpsc::channel();
            mock.intercept_next_stream(
                fdiagnostics::StreamMode::SnapshotThenSubscribe,
                move |server_end| {
                    async move {
                        let mut batch_stream = server_end.into_stream();
                        if let Some(Ok(fdiagnostics::BatchIteratorRequest::GetNext { responder })) =
                            batch_stream.next().await
                        {
                            let _ = responder.send(Ok(vec![
                                MockFxtRecord::kmsg(Severity::Info, "stale_queued")
                                    .encode_fxt_vmo(),
                                MockFxtRecord::kmsg(Severity::Info, "stale_backpressured")
                                    .encode_fxt_vmo(),
                            ]));
                        }
                        let _ = batch_stream.control_handle().on_closed().await;
                        let _ = stale_closed_tx.send(());
                    }
                    .boxed()
                },
            );
            let sub =
                LogSubscription::new_async_snapshot_then_subscribe(kernel).expect("subscribe");

            // Wait until the first record is buffered and the listener is parked on backpressure,
            // then register a waiter to verify it stays attached across `replace_subscribe`.
            wait_for_condition(std::time::Duration::from_secs(5), || {
                sub.state.lock().producer_waker.is_some()
            });
            let waiter = Waiter::new();
            let _canceler = sub.wait(&waiter, FdEvents::POLLIN, EventHandler::None);

            // Replacing discards the stale queued record, cancels and closes the backpressured
            // listener, and keeps the registered waiter attached.
            sub.replace_subscribe(kernel).expect("replace_subscribe");
            stale_closed_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("superseded BatchIterator must close");
            assert!(sub.state.lock().live.is_none());
            assert!(!sub.state.lock().stream_closed);
            assert_eq!(sub.try_next(), error!(EAGAIN));

            mock.push_live(MockFxtRecord::kmsg(Severity::Info, "fresh_after_backpressure"));
            assert_eq!(
                waiter.wait_until(
                    &current_task,
                    zx::MonotonicInstant::after(zx::MonotonicDuration::from_seconds(5))
                ),
                Ok(())
            );
            let rec = sub.try_next().expect("try_next").expect("fresh record");
            assert!(rec.message.ends_with(b"fresh_after_backpressure"));

            // Trigger a terminal `EIO` via an error epitaph on a replacement stream, wait for the
            // listener to exit, then replace again and verify `EIO` and `stream_closed` clear.
            mock.intercept_next_stream(fdiagnostics::StreamMode::Subscribe, |server_end| {
                async move {
                    let mut batch_stream = server_end.into_stream();
                    if handle_wait_for_ready(&mut batch_stream).await {
                        batch_stream
                            .control_handle()
                            .shutdown_with_epitaph(zx::Status::INVALID_ARGS);
                    }
                }
                .boxed()
            });
            sub.replace_subscribe(kernel).expect("replace with failing stream");
            wait_for_condition(std::time::Duration::from_secs(5), || {
                let guard = sub.state.lock();
                guard.stream_closed && guard.abort_handle.is_none()
            });
            assert_eq!(sub.available(), error!(EIO));

            let waiter2 = Waiter::new();
            let _canceler2 = sub.wait(&waiter2, FdEvents::POLLIN, EventHandler::None);
            sub.replace_subscribe(kernel).expect("replace after terminal error");
            {
                let guard = sub.state.lock();
                assert!(guard.live.is_none());
                assert!(!guard.stream_closed);
            }
            mock.push_live(MockFxtRecord::kmsg(Severity::Info, "fresh_after_error"));
            assert_eq!(
                waiter2.wait_until(
                    &current_task,
                    zx::MonotonicInstant::after(zx::MonotonicDuration::from_seconds(5))
                ),
                Ok(())
            );
            let rec = sub.try_next().expect("try_next").expect("fresh record after error");
            assert!(rec.message.ends_with(b"fresh_after_error"));
        })
        .await;
    }

    #[::fuchsia::test]
    fn test_log_backlog_evicts_oldest_records() {
        let mk = |msg: &[u8]| SyslogRecord {
            level: KmsgLevel::Info,
            timestamp_us: 0,
            message: msg.to_vec(),
        };
        let empty_cost = mk(b"").byte_size();
        assert!(empty_cost > 0);
        let mut empty_backlog = BoundedQueue::new(empty_cost * 2);
        empty_backlog.push(mk(b""));
        empty_backlog.push(mk(b""));
        empty_backlog.push(mk(b""));
        assert_eq!(empty_backlog.into_entries().len(), 2);

        let r1 = mk(b"aaaa");
        let r2 = mk(b"bbbb");
        let r3 = mk(b"cccc");
        let mut backlog = BoundedQueue::new(r1.byte_size() + r2.byte_size());
        backlog.push(r1);
        backlog.push(r2.clone());
        backlog.push(r3.clone());
        assert_eq!(backlog.into_entries(), VecDeque::from([r2, r3]));
    }

    #[::fuchsia::test]
    async fn test_snapshot_then_subscribe_delivers_seam_live_record() {
        spawn_kernel_and_run(async |current_task| {
            let mock = MockArchiveAccessor::install(&current_task.kernel().syslog, Vec::new());

            // Emit a live record directly inside `Snapshot::GetNext` (after `Subscribe::WaitForReady`
            // has already registered the default live sender) to verify seam delivery without loss.
            let push_live = mock.live_pusher();
            mock.intercept_next_stream(fdiagnostics::StreamMode::Snapshot, move |server_end| {
                async move {
                    let mut batch_stream = server_end.into_stream();
                    if let Some(Ok(fdiagnostics::BatchIteratorRequest::GetNext { responder })) =
                        batch_stream.next().await
                    {
                        push_live(MockFxtRecord::kmsg(Severity::Info, "seam_live"));
                        let _ = responder.send(Ok(vec![
                            MockFxtRecord::kmsg(Severity::Info, "snap_1").encode_fxt_vmo(),
                            MockFxtRecord::kmsg(Severity::Info, "snap_2").encode_fxt_vmo(),
                        ]));
                    }
                    if let Some(Ok(fdiagnostics::BatchIteratorRequest::GetNext { responder })) =
                        batch_stream.next().await
                    {
                        let _ = responder.send(Ok(Vec::new()));
                    }
                }
                .boxed()
            });

            let prepared = PreparedSubscription::snapshot_then_subscribe(current_task.kernel())
                .expect("snapshot_then_subscribe");
            let sub = LogSubscription::from_prepared(current_task.kernel(), prepared);

            assert_eq!(
                mock.stream_modes(),
                vec![fdiagnostics::StreamMode::Subscribe, fdiagnostics::StreamMode::Snapshot]
            );
            assert!(sub.available().expect("available backlog") > 0);
            assert_eq!(sub.try_next().expect("snap_1 ok").expect("snap_1").message, b"snap_1");
            assert_eq!(sub.try_next().expect("snap_2 ok").expect("snap_2").message, b"snap_2");

            let waiter = Waiter::new();
            let _canceler = sub.wait(&waiter, FdEvents::POLLIN, EventHandler::None);
            if sub.peek_events().is_empty() {
                assert_eq!(
                    waiter.wait_until(
                        &current_task,
                        zx::MonotonicInstant::after(zx::MonotonicDuration::from_seconds(5))
                    ),
                    Ok(())
                );
            }
            assert_eq!(
                sub.try_next().expect("seam_live ok").expect("seam_live").message,
                b"seam_live"
            );
            assert_eq!(sub.try_next(), error!(EAGAIN));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_prepared_subscription_degrades_when_accessor_closed() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let (conn_tx, mut conn_rx) = futures::channel::mpsc::unbounded::<
                fidl::endpoints::ServerEnd<fdiagnostics::ArchiveAccessorMarker>,
            >();
            *kernel.syslog.test_accessor_sender.lock() = Some(conn_tx);
            let server_thread = std::thread::spawn(move || {
                let mut exec = fuchsia_async::LocalExecutor::default();
                exec.run_singlethreaded(async move {
                    // Drop the `ArchiveAccessor` `ServerEnd` immediately so `is_closed()` is true.
                    while let Some(server_end) = conn_rx.next().await {
                        drop(server_end);
                    }
                });
            });

            let snap_sub = LogSubscription::from_prepared(
                kernel,
                PreparedSubscription::snapshot_then_subscribe(kernel)
                    .expect("snapshot_then_subscribe degrades cleanly"),
            );
            assert_eq!(snap_sub.try_next(), Ok(None));
            assert_eq!(snap_sub.peek_events(), FdEvents::empty());

            let live_sub = LogSubscription::from_prepared(
                kernel,
                PreparedSubscription::subscribe(kernel).expect("subscribe degrades cleanly"),
            );
            assert_eq!(live_sub.try_next(), Ok(None));
            assert_eq!(live_sub.peek_events(), FdEvents::empty());

            *kernel.syslog.test_accessor_sender.lock() = None;
            server_thread.join().expect("join mock accessor thread");
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_snapshot_then_subscribe_propagates_terminal_errors() {
        spawn_kernel_and_run(async |current_task| {
            let mock = MockArchiveAccessor::install(&current_task.kernel().syslog, Vec::new());

            // Terminal snapshot error propagates `EIO` and closes the live `Subscribe` channel.
            let (closed_tx, closed_rx) = std::sync::mpsc::channel();
            mock.intercept_next_stream(fdiagnostics::StreamMode::Subscribe, move |server_end| {
                async move {
                    let mut batch_stream = server_end.into_stream();
                    if handle_wait_for_ready(&mut batch_stream).await {
                        let _ = batch_stream.control_handle().on_closed().await;
                        let _ = closed_tx.send(());
                    }
                }
                .boxed()
            });
            mock.intercept_next_stream(fdiagnostics::StreamMode::Snapshot, |server_end| {
                async move {
                    drop(server_end);
                }
                .boxed()
            });

            assert_eq!(
                PreparedSubscription::snapshot_then_subscribe(current_task.kernel()).err(),
                Some(errno!(EIO))
            );
            closed_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("failed snapshot must close live Subscribe channel");

            // Dropping `BatchIterator` before `WaitForReady` while `ArchiveAccessor` remains open
            // also returns `EIO`.
            mock.intercept_next_stream(fdiagnostics::StreamMode::Subscribe, |server_end| {
                async move {
                    drop(server_end);
                }
                .boxed()
            });
            assert_eq!(
                PreparedSubscription::subscribe(current_task.kernel()).err(),
                Some(errno!(EIO))
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_replace_wakes_preserved_waiters() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let _empty_mock = MockArchiveAccessor::install(&kernel.syslog, Vec::new());
            let sub = Arc::new(LogSubscription::subscribe(kernel).expect("subscribe"));

            // Replacing with a non-empty snapshot synchronously wakes an armed `POLLIN` waiter.
            let in_waiter = Waiter::new();
            let _in_canceler = sub.wait(&in_waiter, FdEvents::POLLIN, EventHandler::None);
            let _snap_mock = MockArchiveAccessor::install(
                &kernel.syslog,
                vec![MockFxtRecord::kmsg(Severity::Info, "snap_wake")],
            );
            let snap_prepared =
                PreparedSubscription::snapshot_then_subscribe(kernel).expect("snapshot");
            let generation = sub.next_generation.fetch_add(1, Ordering::Relaxed);
            sub.replace(kernel, generation, snap_prepared);
            assert_eq!(in_waiter.wait_until(&current_task, zx::MonotonicInstant::ZERO), Ok(()));
            assert_eq!(sub.try_next().expect("snap ok").expect("snap").message, b"snap_wake");
            assert_eq!(sub.try_next(), error!(EAGAIN));

            // Keep `_snap_mock` alive so `sub`'s listener stays open and the worker reliably parks
            // inside `blocking_op`; replacing with a closed empty stream wakes it with EOF while
            // suppressing `POLLHUP` on `wait_async`.
            let poll_waiter = Waiter::new();
            let _poll_canceler =
                sub.wait(&poll_waiter, FdEvents::POLLIN | FdEvents::POLLHUP, EventHandler::None);
            let base_waiters = sub.waiter_count();
            let sub_for_read = sub.clone();
            let (read_join, req) = SpawnRequestBuilder::new()
                .with_sync_closure(move |worker_task: &CurrentTask| {
                    sub_for_read.blocking_op(worker_task, || sub_for_read.try_next())
                })
                .build_with_sync_result();
            kernel.kthreads.spawner().spawn_from_request(req);
            wait_for_condition(std::time::Duration::from_secs(5), || {
                sub.waiter_count() > base_waiters
            });

            let generation = sub.next_generation.fetch_add(1, Ordering::Relaxed);
            sub.replace(kernel, generation, PreparedSubscription::closed());
            assert_eq!(read_join().expect("read worker"), Ok(None));
            assert_eq!(sub.waiter_count(), base_waiters);
            assert_eq!(sub.peek_events(), FdEvents::empty());
            assert_eq!(
                poll_waiter.wait_until(&current_task, zx::MonotonicInstant::ZERO),
                error!(ETIMEDOUT)
            );
        })
        .await;
    }
}
