// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::security;
use crate::task::dynamic_thread_spawner::SpawnRequestBuilder;
use crate::task::{
    CurrentTask, EventHandler, Kernel, ThreadLockupDetector, WaitCallback, WaitCanceler, WaitQueue,
    Waiter,
};
use crate::vfs::OutputBuffer;
use diagnostics_data::Severity;
use diagnostics_log_encoding::{
    Argument, FXT_HEADER_SIZE, Header, LOG_CONTROL_BIT, MONIKER, TRACING_FORMAT_LOG_RECORD_TYPE,
    Value,
};
use estimate_timeline::{DefaultFetcher, TimeFetcher, TimelineEstimator};
use fidl_fuchsia_diagnostics as fdiagnostics;
use fuchsia_component::client::connect_to_protocol_sync;
use fuchsia_inspect::Inspector;
use futures::FutureExt;
use smallvec::SmallVec;
use starnix_sync::{LockDepMutex, SyslogStateLock, SyslogSubscriptionLock};
use starnix_uapi::auth::CAP_SYSLOG;
use starnix_uapi::errors::{EAGAIN, Errno, errno, error};
use starnix_uapi::syslog::SyslogAction;
use starnix_uapi::vfs::FdEvents;
use std::cmp;
use std::collections::VecDeque;
use std::io::Write;
use std::sync::atomic::Ordering;
use std::sync::{Arc, OnceLock, mpsc};
use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout, TryFromBytes};

const BUFFER_SIZE: i32 = 1_049_000;

const NANOS_PER_MICROSECOND: u64 = 1_000;
const MICROS_PER_SECOND: u64 = 1_000_000;

#[cfg(test)]
type TestAccessorSender = futures::channel::mpsc::UnboundedSender<
    fidl::endpoints::ServerEnd<fdiagnostics::ArchiveAccessorMarker>,
>;

#[derive(Default)]
pub struct Syslog {
    syscall_subscription: OnceLock<LockDepMutex<LogSubscription, SyslogSubscriptionLock>>,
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

        let subscription = LogSubscription::snapshot_then_subscribe(kernel)?;
        self.syscall_subscription.set(subscription.into()).expect("syslog inititialized once");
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

    pub fn snapshot_then_subscribe(kernel: &Kernel) -> Result<LogSubscription, Errno> {
        LogSubscription::snapshot_then_subscribe(kernel)
    }

    pub fn subscribe(kernel: &Kernel) -> Result<LogSubscription, Errno> {
        LogSubscription::subscribe(kernel)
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

    fn subscription(
        &self,
    ) -> Result<&LockDepMutex<LogSubscription, SyslogSubscriptionLock>, Errno> {
        self.syscall_subscription.get().ok_or_else(|| errno!(ENOENT))
    }
}

pub struct GrantedSyslog<'a> {
    syscall_subscription: &'a LockDepMutex<LogSubscription, SyslogSubscriptionLock>,
}

impl GrantedSyslog<'_> {
    pub fn read(&self, out: &mut dyn OutputBuffer) -> Result<i32, Errno> {
        let mut subscription = self.syscall_subscription.lock();
        if let Some(record) = subscription.try_next()? {
            let log = record.format_syslog_line();
            let size_to_write = cmp::min(log.len(), out.available() as usize);
            out.write(&log[..size_to_write])?;
            return Ok(size_to_write as i32);
        }
        Ok(0)
    }

    pub fn wait(&self, waiter: &Waiter, events: FdEvents, handler: EventHandler) -> WaitCanceler {
        self.syscall_subscription.lock().wait(waiter, events, handler)
    }

    pub fn blocking_read(
        &self,
        current_task: &CurrentTask,
        out: &mut dyn OutputBuffer,
    ) -> Result<i32, Errno> {
        let mut write_log = |record: SyslogRecord| {
            let log = record.format_syslog_line();
            let size_to_write = cmp::min(log.len(), out.available() as usize);
            out.write(&log[..size_to_write])?;
            Ok(size_to_write as i32)
        };
        match self.syscall_subscription.lock().try_next() {
            Err(errno) if errno == EAGAIN => {}
            Err(errno) => return Err(errno),
            Ok(Some(log)) => return write_log(log),
            Ok(None) => return Ok(0),
        }
        let waiter = Waiter::new();
        loop {
            let mut subscription = self.syscall_subscription.lock();
            subscription.wait(&waiter, FdEvents::POLLIN | FdEvents::POLLHUP, WaitCallback::none());
            match subscription.try_next() {
                Err(errno) if errno == EAGAIN => {}
                Err(errno) => return Err(errno),
                Ok(Some(log)) => return write_log(log),
                Ok(None) => return Ok(0),
            }
            // Drop the subscription lock to avoid holding a lock while waiting.
            std::mem::drop(subscription);
            waiter.wait(current_task)?;
        }
    }

    pub fn read_all(&self, kernel: &Kernel, out: &mut dyn OutputBuffer) -> Result<i32, Errno> {
        let mut subscription = LogSubscription::snapshot(kernel)?;
        let mut buffer = ResultBuffer::new(out.available());
        while let Some(log_result) = subscription.next() {
            buffer.push(log_result?.format_syslog_line());
        }
        let result: Vec<u8> = buffer.into();
        out.write(result.as_slice())?;
        Ok(result.len() as i32)
    }

    pub fn size_unread(&self) -> Result<i32, Errno> {
        let mut subscription = self.syscall_subscription.lock();
        Ok(subscription.available()?.try_into().unwrap_or(i32::MAX))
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
    pub(crate) fn format_syslog_line(&self) -> Vec<u8> {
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

#[derive(Debug)]
pub struct LogSubscription {
    pending: Option<SyslogRecord>,
    receiver: mpsc::Receiver<Result<SyslogRecord, Errno>>,
    waiters: Arc<WaitQueue>,
}

impl LogSubscription {
    pub fn wait(&self, waiter: &Waiter, events: FdEvents, handler: EventHandler) -> WaitCanceler {
        self.waiters.wait_async_fd_events(waiter, events, handler)
    }

    pub fn available(&mut self) -> Result<usize, Errno> {
        if let Some(record) = &self.pending {
            return Ok(record.syslog_line_len());
        }
        match self.try_next() {
            Err(err) if err == EAGAIN => Ok(0),
            Err(err) => Err(err),
            Ok(Some(record)) => {
                let size = record.syslog_line_len();
                self.pending.replace(record);
                return Ok(size);
            }
            Ok(None) => Ok(0),
        }
    }

    fn snapshot(kernel: &Kernel) -> Result<LogIterator, Errno> {
        LogIterator::new(&kernel.syslog, fdiagnostics::StreamMode::Snapshot)
    }

    fn subscribe(kernel: &Kernel) -> Result<Self, Errno> {
        Self::new_listening(kernel, fdiagnostics::StreamMode::Subscribe)
    }

    fn snapshot_then_subscribe(kernel: &Kernel) -> Result<Self, Errno> {
        Self::new_listening(kernel, fdiagnostics::StreamMode::SnapshotThenSubscribe)
    }

    fn new_listening(kernel: &Kernel, mode: fdiagnostics::StreamMode) -> Result<Self, Errno> {
        let iterator = LogIterator::new(&kernel.syslog, mode)?;
        let (snd, receiver) = mpsc::sync_channel(1);
        let waiters = Arc::new(WaitQueue::default());
        let waiters_clone = waiters.clone();
        let closure = move |_: &CurrentTask| {
            scopeguard::defer! {
                waiters_clone.notify_fd_events(FdEvents::POLLHUP);
            };
            for log in iterator {
                let send_result = {
                    let _waiting_guard = ThreadLockupDetector::pause_tracking();
                    snd.send(log)
                };
                if send_result.is_err() {
                    break;
                };
                waiters_clone.notify_fd_events(FdEvents::POLLIN);
            }
        };
        let req = SpawnRequestBuilder::new()
            .with_debug_name("syslog-listener")
            .with_sync_closure(closure)
            .build();
        kernel.kthreads.spawner().spawn_from_request(req);

        Ok(Self { receiver, waiters, pending: Default::default() })
    }

    pub(crate) fn try_next(&mut self) -> Result<Option<SyslogRecord>, Errno> {
        if let Some(value) = self.pending.take() {
            return Ok(Some(value));
        }
        match self.receiver.try_recv() {
            // We got the next log.
            Ok(Ok(log)) => Ok(Some(log)),
            // An error happened attempting to get the next log.
            Ok(Err(err)) => Err(err),
            // The channel was closed and there's no more messages in the queue.
            Err(mpsc::TryRecvError::Disconnected) => Ok(None),
            // No messages available but the channel hasn't closed.
            Err(mpsc::TryRecvError::Empty) => error!(EAGAIN),
        }
    }
}

struct LogIterator {
    iterator: fdiagnostics::BatchIteratorSynchronousProxy,
    pending_formatted_contents: VecDeque<fdiagnostics::FormattedContent>,
    vmo_buf: Vec<u8>,
    vmo_offset: usize,
    vmo_len: usize,
    state: Arc<LockDepMutex<TimelineEstimator<DefaultFetcher>, SyslogStateLock>>,
    tags: std::collections::HashMap<u64, String>,
}

impl LogIterator {
    fn new(syslog: &Syslog, mode: fdiagnostics::StreamMode) -> Result<Self, Errno> {
        let accessor = syslog.connect_archive_accessor()?;
        let is_subscribe = matches!(mode, fdiagnostics::StreamMode::Subscribe);
        let stream_parameters = fdiagnostics::StreamParameters {
            stream_mode: Some(mode),
            data_type: Some(fdiagnostics::DataType::Logs),
            format: Some(fdiagnostics::Format::Fxt),
            client_selector_configuration: Some(
                fdiagnostics::ClientSelectorConfiguration::SelectAll(true),
            ),
            ..fdiagnostics::StreamParameters::default()
        };
        let (client_end, server_end) =
            fidl::endpoints::create_endpoints::<fdiagnostics::BatchIteratorMarker>();
        accessor.stream_diagnostics(&stream_parameters, server_end).map_err(|err| {
            errno!(EIO, format!("ArchiveAccessor/StreamDiagnostics failed: {err}"))
        })?;
        let iterator = fdiagnostics::BatchIteratorSynchronousProxy::new(client_end.into_channel());
        if is_subscribe {
            let () = iterator.wait_for_ready(zx::MonotonicInstant::INFINITE).map_err(|err| {
                errno!(EIO, format!("Failed to wait for BatchIterator being ready: {err}"))
            })?;
        }
        Ok(Self {
            iterator,
            pending_formatted_contents: VecDeque::new(),
            vmo_buf: Vec::new(),
            vmo_offset: 0,
            vmo_len: 0,
            state: syslog.state.clone(),
            tags: std::collections::HashMap::new(),
        })
    }

    fn get_next(&mut self) -> Result<Option<SyslogRecord>, Errno> {
        loop {
            // Process remaining FXT records in the current VMO buffer.
            while self.vmo_offset < self.vmo_len {
                let current_slice = &self.vmo_buf[self.vmo_offset..self.vmo_len];
                if current_slice.len() < FXT_HEADER_SIZE {
                    self.vmo_offset = self.vmo_len;
                    break;
                }

                let (header, after_header) =
                    Header::read_from_prefix(current_slice).map_err(|_| {
                        self.vmo_offset = self.vmo_len;
                        errno!(EIO, "Invalid FXT header")
                    })?;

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
                    .map_err(|_| errno!(EIO, "Invalid FXT timestamp"))?;
                let timestamp = zx::BootInstant::from_nanos(timestamp_raw);

                let arguments_buffer = &record_bytes[16..];

                if is_manifest {
                    let mut moniker_str = None;
                    let mut args_slice = arguments_buffer;
                    while !args_slice.is_empty() {
                        let (arg, rem) =
                            diagnostics_log_encoding::parse::parse_argument(args_slice)
                                .map_err(|_| errno!(EIO, "Error parsing FXT argument"))?;
                        args_slice = rem;
                        if arg.name() == MONIKER {
                            if let Value::Text(t) = arg.value() {
                                moniker_str = Some(t.into_owned());
                            }
                        }
                    }
                    if let Some(m) = moniker_str {
                        let comp_name = moniker_to_component_name(&m);
                        self.tags.insert(actual_tag, comp_name);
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
                    return Ok(Some(record));
                }
            }

            // Need more data from pending VMO batch contents.
            if let Some(formatted_content) = self.pending_formatted_contents.pop_front() {
                match formatted_content {
                    fdiagnostics::FormattedContent::Fxt(data) => {
                        let content_size = data
                            .get_content_size()
                            .map_err(|a| errno!(EIO, format!("Error {a} getting VMO size")))?
                            as usize;
                        if self.vmo_buf.len() < content_size {
                            self.vmo_buf.resize(content_size, 0);
                        }
                        data.read(&mut self.vmo_buf[..content_size], 0).map_err(|err| {
                            errno!(EIO, format!("failed to read logs vmo: {err}"))
                        })?;
                        self.vmo_offset = 0;
                        self.vmo_len = content_size;
                        continue;
                    }
                    format => {
                        unreachable!("we only request and expect FXT format. Got: {format:?}")
                    }
                }
            }

            // Fetch next batch from BatchIterator.
            let next_batch = {
                let _waiting_guard = ThreadLockupDetector::pause_tracking();
                self.iterator
                    .get_next(zx::MonotonicInstant::INFINITE)
                    .map_err(|_| errno!(ENOENT))?
                    .map_err(|_| errno!(ENOENT))?
            };
            if next_batch.is_empty() {
                return Ok(None);
            }
            self.pending_formatted_contents = VecDeque::from(next_batch);
        }
    }
}

impl Iterator for LogIterator {
    type Item = Result<SyslogRecord, Errno>;

    fn next(&mut self) -> Option<Result<SyslogRecord, Errno>> {
        self.get_next().transpose()
    }
}

struct ResultBuffer {
    max_size: usize,
    buffer: VecDeque<Vec<u8>>,
    current_size: usize,
}

impl ResultBuffer {
    fn new(max_size: usize) -> Self {
        Self { max_size, buffer: VecDeque::default(), current_size: 0 }
    }

    fn push(&mut self, data: Vec<u8>) {
        while !self.buffer.is_empty() && self.current_size + data.len() > self.max_size {
            let old = self.buffer.pop_front().unwrap();
            self.current_size -= old.len();
        }
        self.current_size += data.len();
        self.buffer.push_back(data);
    }
}

impl Into<Vec<u8>> for ResultBuffer {
    fn into(self) -> Vec<u8> {
        let mut result = Vec::with_capacity(self.current_size);
        for mut item in self.buffer {
            result.append(&mut item);
        }
        // If we still exceed the size (for example, a single message of size N in a buffer of
        // size M when N>M), we trim the output.
        result.truncate(self.max_size);
        result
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
        stream_handlers: VecDeque<(fdiagnostics::StreamMode, StreamHandler)>,
    }

    fn records_to_batches(records: Vec<MockFxtRecord>) -> Vec<MockSnapshotBatch> {
        records
            .chunks(fdiagnostics::MAXIMUM_ENTRIES_PER_BATCH as usize)
            .map(|chunk| MockSnapshotBatch::Records(chunk.to_vec()))
            .collect()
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
}

#[cfg(test)]
mod tests {
    use super::test_support::{
        MockArchiveAccessor, MockFxtRecord, MockSnapshotBatch, encode_fxt_record,
    };
    use super::*;
    use crate::testing::spawn_kernel_and_run;
    use crate::vfs::buffers::VecOutputBuffer;
    use diagnostics_log_encoding::Record;
    use futures::StreamExt as _;

    #[test]
    fn test_result_buffer() {
        let mut buffer = ResultBuffer::new(100);
        buffer.push(vec![0; 200]);
        let result: Vec<u8> = buffer.into();
        assert_eq!(result.len(), 100);

        let mut buffer = ResultBuffer::new(100);
        buffer.push(Vec::from_iter(0..20));
        buffer.push(Vec::from_iter(20..50));
        let result: Vec<u8> = buffer.into();
        assert_eq!(result.len(), 50);
        for i in 0..50u8 {
            assert_eq!(result[i as usize], i);
        }

        let mut buffer = ResultBuffer::new(100);
        buffer.push(Vec::from_iter(0..20));
        buffer.push(Vec::from_iter(20..150));
        let result: Vec<u8> = buffer.into();
        assert_eq!(result.len(), 100);
        for i in 0..100u8 {
            assert_eq!(result[i as usize], i + 20u8);
        }

        let mut buffer = ResultBuffer::new(100);
        buffer.push(Vec::from_iter(0..20));
        buffer.push(Vec::from_iter(20..150));
        buffer.push(Vec::from_iter(150..210));
        let result: Vec<u8> = buffer.into();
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
    async fn test_mock_archive_accessor_serves_snapshot_and_intercepts() {
        spawn_kernel_and_run(async |current_task| {
            let mock = MockArchiveAccessor::install(
                &current_task.kernel().syslog,
                vec![MockFxtRecord::plain("snap_1")],
            );
            current_task.kernel().syslog.init(current_task.kernel()).expect("Syslog::init");
            let granted = current_task
                .kernel()
                .syslog
                .access(&current_task, SyslogAccess::Syscall(SyslogAction::ReadAll))
                .expect("ReadAll access");

            let mut out = VecOutputBuffer::new(4096);
            assert!(granted.read_all(current_task.kernel(), &mut out).expect("read_all") > 0);
            assert!(String::from_utf8_lossy(out.data()).contains("snap_1\n"));

            mock.intercept_next_stream(fdiagnostics::StreamMode::Snapshot, |server_end| {
                async move {
                    let mut stream = server_end.into_stream();
                    if let Some(Ok(fdiagnostics::BatchIteratorRequest::GetNext { responder })) =
                        stream.next().await
                    {
                        let _ = responder
                            .send(Ok(vec![MockFxtRecord::plain("intercepted").encode_fxt_vmo()]));
                    }
                    if let Some(Ok(fdiagnostics::BatchIteratorRequest::GetNext { responder })) =
                        stream.next().await
                    {
                        let _ = responder.send(Ok(Vec::new()));
                    }
                }
                .boxed()
            });
            let mut intercepted_out = VecOutputBuffer::new(4096);
            assert!(
                granted.read_all(current_task.kernel(), &mut intercepted_out).expect("intercepted")
                    > 0
            );
            assert!(String::from_utf8_lossy(intercepted_out.data()).contains("intercepted\n"));

            let _err_mock = MockArchiveAccessor::install_batches(
                &current_task.kernel().syslog,
                vec![MockSnapshotBatch::ReaderError(fdiagnostics::ReaderError::Io)],
            );
            assert!(
                granted.read_all(current_task.kernel(), &mut VecOutputBuffer::new(4096)).is_err()
            );
        })
        .await;
    }
}
