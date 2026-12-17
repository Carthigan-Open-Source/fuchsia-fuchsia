// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Owned [`SyslogClient`] combining a `fuchsia.logger/LogSink` connection with
//! a [`ZxLogger`] over the mediated `Iob` returned by `LogSink.OnInit`.
#![forbid(unsafe_code)]

use core::mem::ManuallyDrop;

use fidl_fuchsia_logger::LogSinkAsyncProxy;
use vx_component_client::IncomingSvc;
use vx_fidl_async_client::{AlignedBuf, AsyncProxy};
use vx_syslog_encoding::{Interest, Severity};
use vx_zx::sys::ZxTime;
use vx_zx::{Channel, Iob, Status, clock_get_boot};

use crate::logger::{
    BasicLogRecord, Logger, ZxLogger, encode_basic_log_record, finish_emit_basic_log_record,
};
use crate::logsink;
use crate::transport::IobTransport;

/// Compact stack buffer size (`256` bytes) used by [`SyslogClient::log_now`].
const COMPACT_STACK_RECORD_BYTES: usize = 256;

/// Owned component structured logging client holding the [`ZxLogger`]
/// (`IobTransport` -> `zx_iob_writev`) and, on the blocking connection path,
/// the live [`LogSinkAsyncProxy`] so Archivist keeps tracking the active
/// connection.
///
/// On the non-blocking path ([`Self::start_connect_at`] +
/// [`Self::handle_log_sink_event`]), the caller's reactor owns the `LogSink`
/// channel instead (this struct keeps only the `Iob`-backed [`ZxLogger`]).
///
/// `#[curry::opaque]` wraps both `#[owned]` fields and wires [`Drop`] directly
/// to a non-inlined teardown path.
#[curry::opaque]
#[repr(C, align(8))]
pub struct SyslogClient {
    #[owned]
    _sink: LogSinkAsyncProxy,
    #[owned]
    logger: ZxLogger,
}

const _: () = assert!(core::mem::size_of::<SyslogClient>() == 40);
const _: () = assert!(core::mem::align_of::<SyslogClient>() == 8);
const _: () = assert!(core::mem::offset_of!(SyslogClient, _sink) == 0);
const _: () = assert!(core::mem::offset_of!(SyslogClient, logger) == 8);
const _: () = assert!(core::mem::size_of::<Option<SyslogClient>>() == 48);
const _: () = assert!(core::mem::align_of::<Option<SyslogClient>>() == 8);

impl Default for SyslogClient {
    #[inline(always)]
    fn default() -> Self {
        Self::empty()
    }
}

impl SyslogClient {
    /// Number of reactor channel slots needed for the `LogSink` channel
    /// returned by [`Self::start_connect_at`].
    pub const SLOTS: usize = 1;

    /// Construct an empty disconnected [`SyslogClient`] (both `LogSink` channel
    /// and `Iob` handles set to `ZX_HANDLE_INVALID`; dropping is a no-op).
    #[curry::verified]
    pub fn empty() -> Self {
        Self {
            _sink: ManuallyDrop::new(LogSinkAsyncProxy::default()),
            logger: ManuallyDrop::new(ZxLogger::default()),
        }
    }

    /// Initialize `self` to the empty disconnected state in place, closing any
    /// previously connected `LogSink` channel and `Iob` handle via [`Drop`].
    #[curry::verified]
    pub fn init_empty(&mut self) {
        *self = Self::empty();
    }

    /// Return `true` iff this [`SyslogClient`] holds a live `Iob` transport
    /// (installed by either [`Self::connect_in_place`] or
    /// [`Self::handle_log_sink_event`]).
    #[curry::verified]
    pub fn is_connected(&self) -> bool {
        !self.logger.transport.iob().is_invalid()
    }

    /// Clear an `Option<SyslogClient>` slot to `None` (closing any prior
    /// connected client via [`Drop`]).
    #[curry::verified]
    pub fn init_empty_slot(out: &mut Option<Self>) {
        *out = None;
    }

    /// Return `true` iff `slot` currently holds a connected [`SyslogClient`].
    #[curry::verified]
    pub fn is_connected_slot(slot: &Option<Self>) -> bool {
        match slot.as_ref() {
            Some(client) => client.is_connected(),
            None => false,
        }
    }

    #[curry::verified]
    fn install_connection(
        &mut self,
        sink: LogSinkAsyncProxy,
        iob: Option<Iob>,
        interest: Interest,
    ) -> Result<(), Status> {
        let iob = iob.ok_or(Status::NOT_FOUND)?;
        let old_sink = core::mem::replace(&mut *self._sink, sink);
        drop(old_sink);
        let old_logger = core::mem::replace(
            &mut *self.logger,
            Logger::with_interest(IobTransport::from_iob(iob), interest, 0, 0),
        );
        drop(old_logger);
        Ok(())
    }

    /// Open `PA_LOG_SINK` or `/svc/fuchsia.logger.LogSink` on borrowed `svc`
    /// without blocking for `LogSink.OnInit`, clearing any previous connection
    /// only when the open succeeds.
    ///
    /// Register the returned [`Channel`] on a `ServiceReactor` (reserving
    /// [`Self::SLOTS`] slot) and forward readable events to
    /// [`Self::handle_log_sink_event`]. Keep the channel open while running so
    /// Archivist continues tracking the connection.
    #[curry::verified]
    pub fn start_connect_at(&mut self, svc: &IncomingSvc) -> Result<Channel, Status> {
        let chan = logsink::connect_log_sink_at(svc)?;
        self.init_empty();
        Ok(chan)
    }

    /// Process one readable notification on a `LogSink` channel returned by
    /// [`Self::start_connect_at`].
    ///
    /// Returns `Ok(true)` when `LogSink.OnInit` was decoded and installed,
    /// `Ok(false)` when no message is queued yet (`Status::SHOULD_WAIT`), or
    /// `Err(status)` on channel error, protocol error, missing `buffer` handle,
    /// or an unexpected event after the `Iob` transport is already installed.
    #[curry::verified]
    pub fn handle_log_sink_event(&mut self, chan: &Channel) -> Result<bool, Status> {
        if self.is_connected() {
            return Err(Status::BAD_STATE);
        }
        let mut iob = None;
        let mut interest = Interest::EMPTY;
        if !logsink::try_read_on_init_into(chan, &mut iob, &mut interest)? {
            return Ok(false);
        }
        self.install_connection(LogSinkAsyncProxy::default(), iob, interest)?;
        Ok(true)
    }

    /// Connect to `PA_LOG_SINK` or `/svc/fuchsia.logger.LogSink` on borrowed
    /// `svc`, wait up to `deadline` for `LogSink.OnInit`, and store the
    /// connected handles in `self` (closing any previous connection).
    #[curry::verified]
    pub fn connect_in_place(&mut self, svc: &IncomingSvc, deadline: ZxTime) -> Result<(), Status> {
        let proxy = LogSinkAsyncProxy::from_channel(logsink::connect_log_sink_at(svc)?);
        let mut iob = None;
        let mut interest = Interest::EMPTY;
        logsink::wait_on_init_into(&proxy, deadline, &mut iob, &mut interest)?;
        self.install_connection(proxy, iob, interest)
    }

    /// Connect to `PA_LOG_SINK` or `/svc/fuchsia.logger.LogSink` on borrowed
    /// `svc`, wait up to `deadline` for `LogSink.OnInit`, and write the
    /// initialized [`SyslogClient`] into `out`.
    #[curry::verified]
    pub fn connect_at_into(
        svc: &IncomingSvc,
        deadline: ZxTime,
        out: &mut Option<Self>,
    ) -> Result<(), Status> {
        let mut client = Self::empty();
        client.connect_in_place(svc, deadline)?;
        *out = Some(client);
        Ok(())
    }

    /// Connect to `PA_LOG_SINK` or `/svc/fuchsia.logger.LogSink` on borrowed
    /// `svc` and wait up to `deadline` for `LogSink.OnInit`.
    #[inline(always)]
    pub fn connect_at(svc: &IncomingSvc, deadline: ZxTime) -> Result<Self, Status> {
        let mut out = Self::empty();
        out.connect_in_place(svc, deadline)?;
        Ok(out)
    }

    /// Borrow the underlying [`ZxLogger`].
    #[curry::verified]
    pub fn logger(&self) -> &ZxLogger {
        &*self.logger
    }

    /// Mutably borrow the underlying [`ZxLogger`].
    #[curry::verified]
    pub fn logger_mut(&mut self) -> &mut ZxLogger {
        &mut *self.logger
    }

    /// Return the active minimum severity filter of this client.
    #[curry::verified]
    pub fn min_severity(&self) -> Severity {
        self.logger.min_severity()
    }

    /// Update the active minimum severity filter of this client.
    #[curry::verified]
    pub fn set_min_severity(&mut self, severity: Severity) {
        self.logger.set_min_severity(severity);
    }

    /// Return the number of unacknowledged dropped log records.
    #[curry::verified]
    pub fn dropped_count(&self) -> u64 {
        self.logger.dropped_count()
    }

    /// Emit one structured log record stamped with `vx_zx::clock_get_boot()`
    /// using caller-provided 8-byte-aligned scratch buffer `buf`.
    ///
    /// Returns `Ok(false)` silently when the client is disconnected (empty) or
    /// `severity` is below the active minimum severity filter.
    #[curry::verified]
    pub fn log_now_with_buf(
        &mut self,
        buf: &mut [u8],
        severity: Severity,
        tag: &str,
        msg: &str,
    ) -> Result<bool, Status> {
        if !self.is_connected() || !self.logger.enabled(severity) {
            return Ok(false);
        }
        let ts = clock_get_boot();
        let rec = BasicLogRecord {
            severity,
            timestamp_nanos: ts,
            tag: if tag.is_empty() { None } else { Some(tag) },
            msg,
        };
        let encode_res = encode_basic_log_record(&self.logger, buf, &rec);
        finish_emit_basic_log_record(&mut self.logger, buf, encode_res)
    }

    /// Emit one structured log record stamped with `vx_zx::clock_get_boot()`
    /// directly over `zx_iob_writev` using a compact 256-byte stack buffer.
    #[inline(always)]
    pub fn log_now(&mut self, severity: Severity, tag: &str, msg: &str) -> Result<bool, Status> {
        let mut stack = AlignedBuf::<COMPACT_STACK_RECORD_BYTES>::uninit();
        self.log_now_with_buf(stack.as_zeroed_mut(), severity, tag, msg)
    }
}
