// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Generic zero-heap structured [`Logger`] writing FXT records over a
//! [`LogTransport`], plus the concrete [`ZxLogger`] alias.
#![forbid(unsafe_code)]

use vx_fidl_async_client::AlignedBuf;
use vx_syslog_encoding::{
    DEFAULT_SEVERITY, Interest, RecordEncoder, Severity, effective_min_severity, normalize_severity,
};
use vx_zx::{Iob, Status};

use crate::transport::{IobTransport, LogTransport};

/// Production [`Logger`] backed by [`IobTransport`] (`vx_zx::Iob::write` / `zx_iob_writev`).
pub type ZxLogger = Logger<IobTransport>;

/// Default bounded stack buffer size (`512` bytes) used by [`Logger`] when
/// encoding a structured log record (zero heap allocation).
const DEFAULT_STACK_RECORD_BYTES: usize = 512;

/// Single-threaded, zero-heap structured logger writing FXT records to a
/// [`LogTransport`] (typically an [`IobTransport`] backed by `vx_zx::Iob`).
///
/// # Channel Lifetime
///
/// Callers should retain their `LogSinkAsyncProxy` alongside [`Logger`] for
/// the lifetime of the component so Archivist keeps tracking the active
/// `LogSink` connection.
#[curry::opaque(generic)]
#[repr(C)]
pub struct Logger<T: LogTransport> {
    pub(crate) transport: T,
    min_severity: Severity,
    pid: u64,
    tid: u64,
    dropped: u64,
}

const _: () = assert!(core::mem::size_of::<ZxLogger>() == 32);
const _: () = assert!(core::mem::align_of::<ZxLogger>() == 8);
const _: () = assert!(core::mem::offset_of!(ZxLogger, transport) == 0);
const _: () = assert!(core::mem::offset_of!(ZxLogger, min_severity) == 4);
const _: () = assert!(core::mem::offset_of!(ZxLogger, pid) == 8);
const _: () = assert!(core::mem::offset_of!(ZxLogger, tid) == 16);
const _: () = assert!(core::mem::offset_of!(ZxLogger, dropped) == 24);
const _: () = assert!(core::mem::size_of::<Option<ZxLogger>>() == 40);

impl Default for ZxLogger {
    #[inline(always)]
    fn default() -> Self {
        Logger::new(IobTransport::from_iob(Iob::invalid()), 0, 0)
    }
}

impl<T: LogTransport> Logger<T> {
    /// Construct a [`Logger`] with default minimum severity (`INFO`) and zero
    /// dropped events.
    #[inline(always)]
    pub const fn new(transport: T, pid: u64, tid: u64) -> Self {
        Self { transport, min_severity: DEFAULT_SEVERITY, pid, tid, dropped: 0 }
    }

    /// Construct a [`Logger`] honoring the [`Interest`] delivered by
    /// `LogSink.OnInit`.
    #[inline(always)]
    pub const fn with_interest(transport: T, interest: Interest, pid: u64, tid: u64) -> Self {
        Self { transport, min_severity: effective_min_severity(interest), pid, tid, dropped: 0 }
    }

    /// Return the current minimum severity filter.
    #[inline(always)]
    pub const fn min_severity(&self) -> Severity {
        self.min_severity
    }

    /// Update the minimum severity filter (normalized via [`normalize_severity`]).
    #[inline(always)]
    pub fn set_min_severity(&mut self, severity: Severity) {
        self.min_severity = normalize_severity(severity);
    }

    /// Return the number of unacknowledged dropped log records.
    #[inline(always)]
    pub const fn dropped_count(&self) -> u64 {
        self.dropped
    }

    /// Return `true` iff a record at `severity` passes the current filter.
    #[inline(always)]
    pub const fn enabled(&self, severity: Severity) -> bool {
        severity.into_raw() >= self.min_severity.into_raw()
    }

    /// Borrow the underlying transport.
    #[inline(always)]
    pub const fn transport(&self) -> &T {
        &self.transport
    }

    /// Mutably borrow the underlying transport.
    #[inline(always)]
    pub fn transport_mut(&mut self) -> &mut T {
        &mut self.transport
    }

    /// Consume the logger and return the underlying transport.
    #[inline(always)]
    pub fn into_transport(self) -> T {
        self.transport
    }

    #[inline(always)]
    fn encode_record_into<F>(
        &self,
        buf: &mut [u8],
        severity: Severity,
        timestamp_nanos: i64,
        tag: Option<&str>,
        msg: &str,
        write_extra: F,
    ) -> Result<usize, Status>
    where
        F: FnOnce(&mut RecordEncoder<'_>) -> Result<(), Status>,
    {
        let mut enc = RecordEncoder::begin(buf, severity, timestamp_nanos)?;
        enc.pid(self.pid)?;
        enc.tid(self.tid)?;
        enc.dropped(self.dropped)?;
        if let Some(t) = tag {
            enc.tag(t)?;
        }
        enc.message(msg)?;
        write_extra(&mut enc)?;
        Ok(enc.finish()?.len())
    }

    #[inline(always)]
    fn write_encoded_result(
        &mut self,
        buf: &[u8],
        encode_res: Result<usize, Status>,
    ) -> Result<bool, Status> {
        let prev_dropped = self.dropped;
        let len = match encode_res {
            Ok(n) => n,
            Err(err) => {
                self.dropped = prev_dropped.saturating_add(1);
                return Err(err);
            }
        };
        let Some(packet) = buf.get(..len) else {
            self.dropped = prev_dropped.saturating_add(1);
            return Err(Status::BUFFER_TOO_SMALL);
        };
        match self.transport.write_record(packet) {
            Ok(()) => {
                self.dropped = 0;
                Ok(true)
            }
            Err(err) => {
                self.dropped = prev_dropped.saturating_add(1);
                Err(err)
            }
        }
    }

    /// Encode a structured log record into caller-provided 8-byte-aligned `buf`
    /// and emit it through [`LogTransport::write_record`].
    ///
    /// Records below [`Self::min_severity`] are skipped silently (`Ok(false)`).
    /// Any encoding or transport failure increments [`Self::dropped_count`]
    /// (which is reported via `"num_dropped"` on the next successful record).
    #[inline(always)]
    pub fn emit_with_buf<F>(
        &mut self,
        buf: &mut [u8],
        severity: Severity,
        timestamp_nanos: i64,
        tag: Option<&str>,
        msg: &str,
        write_extra: F,
    ) -> Result<bool, Status>
    where
        F: FnOnce(&mut RecordEncoder<'_>) -> Result<(), Status>,
    {
        if !self.enabled(severity) {
            return Ok(false);
        }
        let encode_res =
            self.encode_record_into(buf, severity, timestamp_nanos, tag, msg, write_extra);
        self.write_encoded_result(buf, encode_res)
    }

    /// Encode a structured log record into a bounded stack buffer (`512` bytes,
    /// zero heap) and emit it through [`LogTransport::write_record`].
    #[inline(always)]
    pub fn emit_with<F>(
        &mut self,
        severity: Severity,
        timestamp_nanos: i64,
        tag: Option<&str>,
        msg: &str,
        write_extra: F,
    ) -> Result<bool, Status>
    where
        F: FnOnce(&mut RecordEncoder<'_>) -> Result<(), Status>,
    {
        if !self.enabled(severity) {
            return Ok(false);
        }
        let mut stack = AlignedBuf::<DEFAULT_STACK_RECORD_BYTES>::uninit();
        self.emit_with_buf(stack.as_zeroed_mut(), severity, timestamp_nanos, tag, msg, write_extra)
    }

    /// Emit a structured log record with an optional tag and message.
    #[inline(always)]
    pub fn log(
        &mut self,
        severity: Severity,
        timestamp_nanos: i64,
        tag: Option<&str>,
        msg: &str,
    ) -> Result<bool, Status> {
        self.emit_with(severity, timestamp_nanos, tag, msg, |_| Ok(()))
    }
}

pub(crate) struct BasicLogRecord<'a> {
    pub(crate) severity: Severity,
    pub(crate) timestamp_nanos: i64,
    pub(crate) tag: Option<&'a str>,
    pub(crate) msg: &'a str,
}

#[curry::verified]
fn write_basic_record_body(
    enc: &mut RecordEncoder<'_>,
    rec: &BasicLogRecord<'_>,
) -> Result<(), Status> {
    if let Some(t) = rec.tag {
        enc.tag(t)?;
    }
    enc.message(rec.msg)
}

#[curry::verified]
pub(crate) fn encode_basic_log_record(
    logger: &ZxLogger,
    buf: &mut [u8],
    rec: &BasicLogRecord<'_>,
) -> Result<usize, Status> {
    let mut enc = RecordEncoder::begin(buf, rec.severity, rec.timestamp_nanos)?;
    enc.pid(logger.pid)?;
    enc.tid(logger.tid)?;
    enc.dropped(logger.dropped)?;
    write_basic_record_body(&mut enc, rec)?;
    Ok(enc.finish()?.len())
}

#[inline(always)]
pub(crate) fn finish_emit_basic_log_record(
    logger: &mut ZxLogger,
    buf: &[u8],
    encode_res: Result<usize, Status>,
) -> Result<bool, Status> {
    logger.write_encoded_result(buf, encode_res)
}
