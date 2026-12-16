// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! `fuchsia.io/Node.OnRepresentation` helpers layered directly over
//! `vx_fidl_async_client` event-wait primitives and generated `NodeAsyncProxy`.

use fidl_fuchsia_io::{
    NODE_ON_REPRESENTATION_EVENT_INLINE_BYTES, NODE_ON_REPRESENTATION_ORDINAL, NodeAsyncProxy,
    Representation,
};
use vx_fidl_async_client::{
    AlignedBuf, PortWait, ReplyLen, wait_for_event_into, wait_for_event_on_port_into,
};
use vx_zx::sys::ZxTime;
use vx_zx::{Channel, HandleInfo, Port, Status, Stream};

/// Out-of-line headroom for `Node.OnRepresentation` (`32 + 352 = 384` bytes).
const ON_REPR_OOL_BYTES: usize = 352;

/// Stack buffer capacity for `Node.OnRepresentation` (`384` bytes, 8-byte aligned).
const ON_REPR_BUF_BYTES: usize = NODE_ON_REPRESENTATION_EVENT_INLINE_BYTES + ON_REPR_OOL_BYTES;

/// Maximum handles accepted in `Node.OnRepresentation` (`observer`, `stream`, future fields).
const ON_REPR_MAX_HANDLES: usize = 8;

#[curry::verified]
fn extract_file_stream(
    msg: &[u8],
    hslice: &mut [HandleInfo],
    out_stream: &mut Stream,
) -> Result<(), Status> {
    *out_stream = Stream::invalid();
    match NodeAsyncProxy::decode_on_representation_event(msg, hslice)? {
        Representation::File(file_info) => {
            *out_stream = file_info.stream.unwrap_or(Stream::invalid());
            Ok(())
        }
        _ => Err(Status::WRONG_TYPE),
    }
}

/// Wait until `deadline` via `zx_object_wait_one` for a `Node.OnRepresentation`
/// event describing a file, writing its optional [`Stream`] (or
/// [`Stream::invalid()`] when absent) into `out_stream`.
#[curry::verified]
pub fn await_file_representation(
    chan: &Channel,
    deadline: ZxTime,
    out_stream: &mut Stream,
) -> Result<(), Status> {
    let mut buf = AlignedBuf::<ON_REPR_BUF_BYTES>::uninit();
    let slice = buf.as_zeroed_mut();
    let mut handles = [const { HandleInfo::invalid() }; ON_REPR_MAX_HANDLES];
    let mut len = ReplyLen::ZERO;
    wait_for_event_into(
        chan,
        NODE_ON_REPRESENTATION_ORDINAL,
        deadline,
        slice,
        &mut handles,
        &mut len,
    )?;
    let msg = slice.get(..len.byte_len()).ok_or(Status::INVALID_ARGS)?;
    let hslice = handles.get_mut(..len.handle_len()).ok_or(Status::INVALID_ARGS)?;
    extract_file_stream(msg, hslice, out_stream)
}

/// Wait on a dedicated [`Port`] (`key`, `deadline`) for a
/// `Node.OnRepresentation` event describing a file, canceling the port wait on
/// timeout or error and writing the optional [`Stream`] into `out_stream`.
#[curry::verified]
pub fn await_file_representation_on_port(
    chan: &Channel,
    port: &Port,
    key: u64,
    deadline: ZxTime,
    out_stream: &mut Stream,
) -> Result<(), Status> {
    let mut buf = AlignedBuf::<ON_REPR_BUF_BYTES>::uninit();
    let slice = buf.as_zeroed_mut();
    let mut handles = [const { HandleInfo::invalid() }; ON_REPR_MAX_HANDLES];
    let mut len = ReplyLen::ZERO;
    let wait = PortWait::new(port, key, deadline);
    wait_for_event_on_port_into(
        chan,
        &wait,
        NODE_ON_REPRESENTATION_ORDINAL,
        slice,
        &mut handles,
        &mut len,
    )?;
    let msg = slice.get(..len.byte_len()).ok_or(Status::INVALID_ARGS)?;
    let hslice = handles.get_mut(..len.handle_len()).ok_or(Status::INVALID_ARGS)?;
    extract_file_stream(msg, hslice, out_stream)
}
