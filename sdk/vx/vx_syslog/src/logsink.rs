// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! `fuchsia.logger/LogSink` connection and `OnInit` decoding helpers over
//! `PA_LOG_SINK` or `/svc/fuchsia.logger.LogSink`.
//!
//! Backed by generated `fidl_fuchsia_logger::LogSinkAsyncProxy` and
//! `vx_fidl_async_client::{read_event_into, wait_for_event_into}` (avoiding
//! `zx_channel_call`; [`try_read_on_init_into`] is non-blocking and
//! [`wait_on_init_into`] waits via `zx_object_wait_one` up to `deadline`),
//! `#![forbid(unsafe_code)]`, and zero handle leaks on every success or error path.
#![forbid(unsafe_code)]

use fidl_fuchsia_logger::{
    LOG_SINK_ON_INIT_EVENT_INLINE_BYTES, LOG_SINK_ON_INIT_ORDINAL, LOG_SINK_PROTOCOL_NAME,
    LogSinkAsyncProxy,
};
use vx_component_client::IncomingSvc;
use vx_fidl_async_client::{
    AlignedBuf, AsyncProxy, ReplyLen, read_event_into, wait_for_event_into,
};
use vx_runtime::{HandleInfo as StartupHandleInfo, HandleType, take_startup_handle};
use vx_syslog_encoding::{Interest, normalize_severity};
use vx_zx::sys::ZxTime;
use vx_zx::{Channel, Handle, HandleInfo, Iob, Status};

/// Maximum `OnInit` message byte buffer size (`32 + 224 = 256` bytes, 8-byte
/// aligned, matching `vx_fidl::server::UNKNOWN_DRAIN_BYTES`; canonical
/// `OnInit { buffer, interest }` is `72` bytes).
///
/// `fuchsia.logger/LogSink` is an open protocol, so this intentionally caps the
/// stack buffer for `#![no_std]` callers; if a future server sends an `OnInit`
/// larger than 256 bytes or emits an unexpected event ahead of `OnInit`,
/// [`wait_on_init_into`] fails cleanly (see
/// `vx_fidl_async_client::validate_event_header`).
const ON_INIT_MAX_MSG_BYTES: usize = LOG_SINK_ON_INIT_EVENT_INLINE_BYTES + 224;

/// Maximum handles accepted when reading `LogSink.OnInit`.
const ON_INIT_MAX_HANDLES: usize = 4;

/// Take `PA_LOG_SINK` from startup handles if present.
#[curry::verified]
fn connect_log_sink_from_startup() -> Option<Channel> {
    let raw = take_startup_handle(StartupHandleInfo::new(HandleType::LogSink, 0))?;
    let handle = Handle::try_from(raw).ok()?;
    Some(Channel::from(handle))
}

/// Connect via `PA_LOG_SINK` if present, otherwise open `fuchsia.logger.LogSink`
/// on borrowed `svc` without consuming `/svc`.
#[curry::verified]
pub(crate) fn connect_log_sink_at(svc: &IncomingSvc) -> Result<Channel, Status> {
    if let Some(chan) = connect_log_sink_from_startup() {
        return Ok(chan);
    }
    svc.open_service(LOG_SINK_PROTOCOL_NAME)
}

#[curry::verified]
fn decode_on_init_into(
    buf: &[u8],
    handles: &mut [HandleInfo],
    len: ReplyLen,
    out_iob: &mut Option<Iob>,
    out_interest: &mut Interest,
) -> Result<(), Status> {
    let (Some(msg), Some(hslice)) =
        (buf.get(..len.byte_len()), handles.get_mut(..len.handle_len()))
    else {
        return Err(Status::INVALID_ARGS);
    };
    let decoded = LogSinkAsyncProxy::decode_on_init_event(msg, hslice)?;
    let min_severity = decoded.interest.and_then(|i| i.min_severity).map(normalize_severity);
    *out_iob = decoded.buffer;
    *out_interest = Interest { min_severity };
    Ok(())
}

#[inline(always)]
fn read_and_decode_on_init<F>(
    out_iob: &mut Option<Iob>,
    out_interest: &mut Interest,
    read: F,
) -> Result<bool, Status>
where
    F: FnOnce(&mut [u8], &mut [HandleInfo], &mut ReplyLen) -> Result<bool, Status>,
{
    let mut msg_buf = AlignedBuf::<ON_INIT_MAX_MSG_BYTES>::uninit();
    let buf = msg_buf.as_zeroed_mut();
    let mut handles = [const { HandleInfo::invalid() }; ON_INIT_MAX_HANDLES];
    let mut len = ReplyLen::ZERO;
    if !read(buf, &mut handles, &mut len)? {
        return Ok(false);
    }
    decode_on_init_into(buf, &mut handles, len, out_iob, out_interest)?;
    Ok(true)
}

/// Non-blocking poll for the `LogSink.OnInit` event on `chan` (propagating
/// RFC-0053 epitaphs verbatim and closing any stray or unconsumed handles via
/// RAII).
///
/// Returns `Ok(true)` and populates `out_iob` and `out_interest` when an
/// `OnInit` event was decoded, `Ok(false)` when no message is queued yet
/// (`Status::SHOULD_WAIT`), or `Err(status)` on channel or protocol error.
#[curry::verified]
pub(crate) fn try_read_on_init_into(
    chan: &Channel,
    out_iob: &mut Option<Iob>,
    out_interest: &mut Interest,
) -> Result<bool, Status> {
    read_and_decode_on_init(out_iob, out_interest, |buf, handles, len| {
        read_event_into(chan, LOG_SINK_ON_INIT_ORDINAL, buf, handles, len)
    })
}

/// Wait until `deadline` for the `LogSink.OnInit` event (propagating RFC-0053
/// epitaphs verbatim and closing any stray or unconsumed handles via RAII),
/// writing `(buffer, interest)` into `out_iob` and `out_interest`.
#[curry::verified]
pub(crate) fn wait_on_init_into(
    proxy: &LogSinkAsyncProxy,
    deadline: ZxTime,
    out_iob: &mut Option<Iob>,
    out_interest: &mut Interest,
) -> Result<(), Status> {
    let _ = read_and_decode_on_init(out_iob, out_interest, |buf, handles, len| {
        wait_for_event_into(
            proxy.as_channel(),
            LOG_SINK_ON_INIT_ORDINAL,
            deadline,
            buf,
            handles,
            len,
        )?;
        Ok(true)
    })?;
    Ok(())
}
