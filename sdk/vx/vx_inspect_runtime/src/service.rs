// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Open-protocol `fuchsia.inspect/Tree` and `TreeNameIterator` server helpers
//! backed by generated `fidl_fuchsia_inspect` bindings and
//! `vx_fidl::server::try_dispatch_channel_msg_with_buf`.
#![forbid(unsafe_code)]

use fidl_fuchsia_inspect::{
    Buffer, TREE_NAME_ITERATOR_GET_NEXT_REQUEST_INLINE_BYTES,
    TREE_NAME_ITERATOR_GET_NEXT_RESPONSE_INLINE_BYTES, TreeContent, TreeMarker,
    TreeNameIteratorMarker, TreeNameIteratorRequest, TreeRequest,
};
use vx_fidl::server::try_dispatch_channel_msg_with_buf;
use vx_fidl::{AlignedBuf, FidlProtocol};
use vx_inspect::{INSPECT_VMO_SIZE, READONLY_VMO_RIGHTS, create_frozen_vmo_from_buffer};
use vx_zx::{AsHandleRef, Channel, HandleRef, Status, Vmo};

/// 8-byte-aligned scratch buffer capacity for incoming `Tree` requests, sized
/// to fit any valid `Tree` request including maximum-length `OpenChild` and
/// `OpenBlobChild` names (`TreeMarker::MAX_MSG_BYTES`).
const TREE_RX_BUF_BYTES: usize = TreeMarker::MAX_MSG_BYTES;

#[curry::verified]
fn handle_iter_request(
    served_get_next: &mut bool,
    req: TreeNameIteratorRequest<'_>,
    _control: (),
) -> Result<(), Status> {
    match req {
        TreeNameIteratorRequest::GetNext { responder, .. } => {
            let mut tx_buf =
                AlignedBuf::<TREE_NAME_ITERATOR_GET_NEXT_RESPONSE_INLINE_BYTES>::uninit();
            responder.send(&[], tx_buf.as_zeroed_mut())?;
            *served_get_next = true;
            Ok(())
        }
    }
}

/// Handle one queued message on a `fuchsia.inspect/TreeNameIterator` server
/// handle, returning `Ok(true)` when `GetNext` was answered with an empty
/// vector or `Ok(false)` on `SHOULD_WAIT` or an accepted unknown flexible call.
#[curry::verified]
pub(crate) fn serve_empty_tree_name_iterator_once_ref(
    iter_server: HandleRef<'_>,
) -> Result<bool, Status> {
    let mut rx_buf = AlignedBuf::<TREE_NAME_ITERATOR_GET_NEXT_REQUEST_INLINE_BYTES>::uninit();
    let mut served_get_next = false;
    let _ = try_dispatch_channel_msg_with_buf::<TreeNameIteratorMarker, _, _>(
        iter_server,
        rx_buf.as_uninit_bytes_mut(),
        &mut served_get_next,
        &mut handle_iter_request,
    )?;
    Ok(served_get_next)
}

/// Handle one queued `TreeNameIterator.GetNext` call on `iter_server`, replying
/// with an empty `vector<TreeName>` (`Ok(true)`) or `Ok(false)` on `SHOULD_WAIT`
/// (or an accepted unknown flexible request).
#[curry::verified]
pub fn serve_empty_tree_name_iterator_once(iter_server: &Channel) -> Result<bool, Status> {
    serve_empty_tree_name_iterator_once_ref(iter_server.as_handle_ref())
}

#[curry::verified]
fn dispatch_decoded_tree_other(
    req: TreeRequest<'_>,
    defer: bool,
) -> Result<Option<Channel>, Status> {
    match req {
        TreeRequest::ListChildNames { tree_iterator, .. }
        | TreeRequest::ListBlobChildNames { tree_iterator, .. } => {
            let iter_chan = tree_iterator.into_channel();
            match serve_empty_tree_name_iterator_once(&iter_chan) {
                Ok(false) if defer => Ok(Some(iter_chan)),
                Ok(_) | Err(_) => Ok(None),
            }
        }
        TreeRequest::OpenChild { .. } => Ok(None),
        TreeRequest::OpenBlobChild { responder, .. } => {
            responder.send_err(Status::NOT_FOUND)?;
            Ok(None)
        }
        TreeRequest::GetContent { .. } => Err(Status::INVALID_ARGS),
    }
}

struct LiveTreeState<'a> {
    vmo: &'a Vmo,
    vmo_size: u64,
    defer: bool,
    deferred: Option<Channel>,
}

#[curry::verified]
fn handle_live_tree_request(
    state: &mut LiveTreeState<'_>,
    req: TreeRequest<'_>,
    _control: (),
) -> Result<(), Status> {
    match req {
        TreeRequest::GetContent { responder, .. } => {
            let ro_vmo = state.vmo.duplicate(READONLY_VMO_RIGHTS)?;
            responder
                .send(TreeContent { buffer: Some(Buffer { vmo: ro_vmo, size: state.vmo_size }) })
        }
        other => {
            state.deferred = dispatch_decoded_tree_other(other, state.defer)?;
            Ok(())
        }
    }
}

#[curry::verified]
fn handle_snapshot_tree_request(
    inspect_buf: &mut &[u8],
    req: TreeRequest<'_>,
    _control: (),
) -> Result<(), Status> {
    match req {
        TreeRequest::GetContent { responder, .. } => {
            let frozen = create_frozen_vmo_from_buffer(inspect_buf)?;
            responder.send(TreeContent {
                buffer: Some(Buffer { vmo: frozen, size: INSPECT_VMO_SIZE as u64 }),
            })
        }
        other => {
            let _ = dispatch_decoded_tree_other(other, false)?;
            Ok(())
        }
    }
}

/// Handle one incoming request on a `fuchsia.inspect/Tree` server channel backed
/// by a live generation-locked [`Vmo`]:
/// - `Tree.GetContent`: duplicates `vmo` with read-only permissions and sends
///   the `TreeContent` reply.
/// - `Tree.ListChildNames` / `Tree.ListBlobChildNames`: replies empty to a
///   queued `GetNext` and closes the iterator.
/// - `Tree.OpenChild`: closes the child server end (no lazy children).
/// - `Tree.OpenBlobChild`: replies `Status::NOT_FOUND` (no lazy blob children).
/// - Unknown flexible calls (including oversized headers): handled per RFC-0138
///   by `try_dispatch_channel_msg_with_buf`; unknown strict calls return
///   `Err(Status::NOT_SUPPORTED)` so the caller closes the channel.
#[curry::verified]
pub fn serve_tree_once(tree_server: &Channel, vmo: &Vmo, vmo_size: u64) -> Result<bool, Status> {
    let mut rx_buf = AlignedBuf::<TREE_RX_BUF_BYTES>::uninit();
    let mut state = LiveTreeState { vmo, vmo_size, defer: false, deferred: None };
    try_dispatch_channel_msg_with_buf::<TreeMarker, _, _>(
        tree_server.as_handle_ref(),
        rx_buf.as_uninit_bytes_mut(),
        &mut state,
        &mut handle_live_tree_request,
    )
}

#[curry::verified]
pub(crate) fn serve_tree_once_or_defer_ref(
    tree_server: HandleRef<'_>,
    vmo: &Vmo,
    vmo_size: u64,
) -> Result<Option<Channel>, Status> {
    let mut rx_buf = AlignedBuf::<TREE_RX_BUF_BYTES>::uninit();
    let mut state = LiveTreeState { vmo, vmo_size, defer: true, deferred: None };
    let _ = try_dispatch_channel_msg_with_buf::<TreeMarker, _, _>(
        tree_server,
        rx_buf.as_uninit_bytes_mut(),
        &mut state,
        &mut handle_live_tree_request,
    )?;
    Ok(state.deferred)
}

/// Handle one incoming request on a `fuchsia.inspect/Tree` server channel backed
/// by a live generation-locked [`Vmo`], returning `Ok(Some(iter_chan))` when a
/// `ListChildNames` or `ListBlobChildNames` iterator had no pipelined `GetNext`
/// ready (`Status::SHOULD_WAIT`) so the caller can park and await it on a `Port`.
///
/// Returns `Ok(None)` on `Status::SHOULD_WAIT` or when the request was handled
/// inline, and `Err(err)` on fatal channel or protocol errors.
#[curry::verified]
pub fn serve_tree_once_or_defer(
    tree_server: &Channel,
    vmo: &Vmo,
    vmo_size: u64,
) -> Result<Option<Channel>, Status> {
    serve_tree_once_or_defer_ref(tree_server.as_handle_ref(), vmo, vmo_size)
}

/// Handle one incoming request on a `fuchsia.inspect/Tree` server channel by
/// minting a fresh immutable `VMO_FROZEN` snapshot from `inspect_buf` on each
/// `Tree.GetContent` (matching upstream `TreeServerSendPreference::Frozen` /
/// `DeepCopy`, with zero torn-read window).
#[curry::verified]
pub fn serve_tree_snapshot_once(
    tree_server: &Channel,
    mut inspect_buf: &[u8],
) -> Result<bool, Status> {
    let mut rx_buf = AlignedBuf::<TREE_RX_BUF_BYTES>::uninit();
    try_dispatch_channel_msg_with_buf::<TreeMarker, _, _>(
        tree_server.as_handle_ref(),
        rx_buf.as_uninit_bytes_mut(),
        &mut inspect_buf,
        &mut handle_snapshot_tree_request,
    )
}
