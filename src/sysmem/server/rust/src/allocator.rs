// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! `fuchsia.sysmem.Allocator` (V1) and `fuchsia.sysmem2.Allocator` (V2) server implementations.
//!
//! Each live channel has a 1:1 serving task holding optional per-connection [`ClientDebugInfo`],
//! delegating collection creation/binding/lookup to [`LogicalBufferCollection`].

use std::cell::RefCell;
use std::rc::Rc;

use fidl::endpoints::{Responder as _, ServerEnd, create_endpoints};
#[allow(deprecated)]
use fidl_fuchsia_sysmem as fsysmem;
use fidl_fuchsia_sysmem2 as fsysmem2;
use futures::StreamExt as _;

use crate::logical_buffer_collection::{LogicalBufferCollection, SysmemHost, VmoKoidEntry};
use crate::node::CollectionServerEnd;
use crate::node_properties::ClientDebugInfo;

/// Spawns a local serving task for a V1 `fuchsia.sysmem.Allocator` connection on `host`'s scope.
#[allow(deprecated)]
pub fn spawn_allocator_v1(
    host: Rc<RefCell<dyn SysmemHost>>,
    stream: fsysmem::AllocatorRequestStream,
) {
    let host_for_task = Rc::clone(&host);
    host.borrow().scope().spawn_local(async move {
        serve_allocator_v1(host_for_task, stream).await;
    });
}

/// Spawns a local serving task for a V2 `fuchsia.sysmem2.Allocator` connection on `host`'s scope,
/// optionally seeded with `client_debug_info` (when upgraded via `ConnectToSysmem2Allocator`).
pub fn spawn_allocator_v2(
    host: Rc<RefCell<dyn SysmemHost>>,
    stream: fsysmem2::AllocatorRequestStream,
    client_debug_info: Option<ClientDebugInfo>,
) {
    let host_for_task = Rc::clone(&host);
    host.borrow().scope().spawn_local(async move {
        serve_allocator_v2(host_for_task, stream, client_debug_info, None).await;
    });
}

/// Serves a V1 `fuchsia.sysmem.Allocator` connection from its `ServerEnd` on `host`'s scope.
#[allow(deprecated)]
pub fn create_owned_v1(
    host: Rc<RefCell<dyn SysmemHost>>,
    server_end: ServerEnd<fsysmem::AllocatorMarker>,
) {
    spawn_allocator_v1(host, server_end.into_stream());
}

/// Serves a V2 `fuchsia.sysmem2.Allocator` connection from its `ServerEnd` on `host`'s scope,
/// optionally seeded with `client_debug_info`.
pub fn create_owned_v2(
    host: Rc<RefCell<dyn SysmemHost>>,
    server_end: ServerEnd<fsysmem2::AllocatorMarker>,
    client_debug_info: Option<ClientDebugInfo>,
) {
    spawn_allocator_v2(host, server_end.into_stream(), client_debug_info);
}

#[allow(deprecated)]
async fn serve_allocator_v1(
    host: Rc<RefCell<dyn SysmemHost>>,
    mut stream: fsysmem::AllocatorRequestStream,
) {
    let mut client_debug_info: Option<ClientDebugInfo> = None;
    let allocator_id = host.borrow().oplock_registry().borrow_mut().next_allocator_id();

    while let Some(req_result) = stream.next().await {
        let Ok(req) = req_result else {
            break;
        };
        match req {
            fsysmem::AllocatorRequest::AllocateNonSharedCollection {
                collection_request,
                control_handle: _,
            } => {
                fuchsia_trace::duration!(c"gfx", c"Allocator::AllocateNonSharedCollection");
                // `AllocateNonSharedCollection` skips past the token stage because the client is
                // the sole participant (typically a temporary or test client; real clients are
                // encouraged to use `AllocateSharedCollection` so they can share the
                // `LogicalBufferCollection` with other participants). Implement this degenerate
                // case in terms of the normal shared-collection flow via a local token pair: the
                // server end goes to `create_v1_with_allocator_id`, and the client end goes to
                // `bind_shared_collection`, which resolves the token via koids as usual.
                let (token_client, token_server) =
                    create_endpoints::<fsysmem::BufferCollectionTokenMarker>();
                LogicalBufferCollection::create_v1_with_allocator_id(
                    Rc::clone(&host),
                    token_server,
                    client_debug_info.as_ref(),
                    allocator_id,
                );
                LogicalBufferCollection::bind_shared_collection(
                    &host,
                    token_client.into_channel(),
                    CollectionServerEnd::V1(collection_request),
                    client_debug_info.as_ref(),
                );
            }
            fsysmem::AllocatorRequest::AllocateSharedCollection {
                token_request,
                control_handle: _,
            } => {
                fuchsia_trace::duration!(c"gfx", c"Allocator::AllocateSharedCollection");
                // `LogicalBufferCollection` is self-owned / owned by all the channels (and VMO
                // waits) it serves: no channel is served directly by `LogicalBufferCollection`;
                // instead, each node's serving task holds a reference to it. Initially only the
                // first `BufferCollectionToken` channel exists, and allocating the
                // `LogicalBufferCollection` here associates all future `BufferCollectionToken` and
                // `BufferCollection` bindings to the same `LogicalBufferCollection`.
                LogicalBufferCollection::create_v1_with_allocator_id(
                    Rc::clone(&host),
                    token_request,
                    client_debug_info.as_ref(),
                    allocator_id,
                );
            }
            fsysmem::AllocatorRequest::BindSharedCollection {
                token,
                buffer_collection_request,
                control_handle: _,
            } => {
                fuchsia_trace::duration!(c"gfx", c"Allocator::BindSharedCollection");
                // `BindSharedCollection` refers to a supposed-to-be-pre-existing
                // `LogicalBufferCollection`, but the only association passed in is the client end
                // of a `BufferCollectionToken` channel, so `LogicalBufferCollection` looks up the
                // target token in `SysmemHost`'s server-koid table.
                LogicalBufferCollection::bind_shared_collection(
                    &host,
                    token.into_channel(),
                    CollectionServerEnd::V1(buffer_collection_request),
                    client_debug_info.as_ref(),
                );
            }
            fsysmem::AllocatorRequest::ValidateBufferCollectionToken {
                token_server_koid,
                responder,
            } => {
                let is_known = LogicalBufferCollection::validate_buffer_collection_token(
                    &host,
                    zx::Koid::from_raw(token_server_koid),
                );
                let _ = responder.send(is_known);
            }
            fsysmem::AllocatorRequest::SetDebugClientInfo { name, id, control_handle: _ } => {
                client_debug_info = Some(ClientDebugInfo { name, id });
            }
            fsysmem::AllocatorRequest::ConnectToSysmem2Allocator {
                allocator_request,
                control_handle: _,
            } => {
                let host_for_task = Rc::clone(&host);
                let debug_info = client_debug_info.clone();
                host.borrow().scope().spawn_local(async move {
                    serve_allocator_v2(
                        host_for_task,
                        allocator_request.into_stream(),
                        debug_info,
                        Some(allocator_id),
                    )
                    .await;
                });
            }
        }
    }
}

async fn serve_allocator_v2(
    host: Rc<RefCell<dyn SysmemHost>>,
    mut stream: fsysmem2::AllocatorRequestStream,
    mut client_debug_info: Option<ClientDebugInfo>,
    inherited_allocator_id: Option<u64>,
) {
    let allocator_id = inherited_allocator_id
        .unwrap_or_else(|| host.borrow().oplock_registry().borrow_mut().next_allocator_id());
    while let Some(req_result) = stream.next().await {
        let Ok(req) = req_result else {
            break;
        };
        match req {
            fsysmem2::AllocatorRequest::AllocateNonSharedCollection { payload, control_handle } => {
                fuchsia_trace::duration!(c"gfx", c"Allocator::AllocateNonSharedCollection");
                let Some(collection_request) = payload.collection_request else {
                    log::error!(
                        "[allocator] AllocateNonSharedCollection requires collection_request set"
                    );
                    control_handle.shutdown_with_epitaph(zx::Status::INTERNAL);
                    break;
                };
                // Skip past the token stage for single-participant callers by creating a local
                // token pair and delegating to `create_v2_with_allocator_id` +
                // `bind_shared_collection` (resolved via server koid).
                let (token_client, token_server) =
                    create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
                LogicalBufferCollection::create_v2_with_allocator_id(
                    Rc::clone(&host),
                    token_server,
                    client_debug_info.as_ref(),
                    allocator_id,
                );
                LogicalBufferCollection::bind_shared_collection(
                    &host,
                    token_client.into_channel(),
                    CollectionServerEnd::V2(collection_request),
                    client_debug_info.as_ref(),
                );
            }
            fsysmem2::AllocatorRequest::AllocateSharedCollection { payload, control_handle } => {
                fuchsia_trace::duration!(c"gfx", c"Allocator::AllocateSharedCollection");
                let Some(token_request) = payload.token_request else {
                    log::error!("[allocator] AllocateSharedCollection requires token_request set");
                    control_handle.shutdown_with_epitaph(zx::Status::INTERNAL);
                    break;
                };
                // `LogicalBufferCollection` is self-owned via the node channels (and VMO waits) it
                // serves; allocate it now with the initial `BufferCollectionToken` channel so all
                // future token and collection bindings associate with the same collection.
                LogicalBufferCollection::create_v2_with_allocator_id(
                    Rc::clone(&host),
                    token_request,
                    client_debug_info.as_ref(),
                    allocator_id,
                );
            }
            fsysmem2::AllocatorRequest::BindSharedCollection { payload, control_handle } => {
                fuchsia_trace::duration!(c"gfx", c"Allocator::BindSharedCollection");
                let Some(token) = payload.token else {
                    log::error!("[allocator] BindSharedCollection requires token set");
                    control_handle.shutdown_with_epitaph(zx::Status::INTERNAL);
                    break;
                };
                let Some(buffer_collection_request) = payload.buffer_collection_request else {
                    log::error!(
                        "[allocator] BindSharedCollection requires buffer_collection_request set"
                    );
                    control_handle.shutdown_with_epitaph(zx::Status::INTERNAL);
                    break;
                };
                // The client passes only the client end of a `BufferCollectionToken` channel;
                // `bind_shared_collection` finds the pre-existing `LogicalBufferCollection` by
                // looking up the peer server koid in `SysmemHost`.
                LogicalBufferCollection::bind_shared_collection(
                    &host,
                    token.into_channel(),
                    CollectionServerEnd::V2(buffer_collection_request),
                    client_debug_info.as_ref(),
                );
            }
            fsysmem2::AllocatorRequest::ValidateBufferCollectionToken { payload, responder } => {
                let Some(token_server_koid) = payload.token_server_koid else {
                    log::error!(
                        "[allocator] ValidateBufferCollectionToken requires token_server_koid set"
                    );
                    responder.control_handle().shutdown_with_epitaph(zx::Status::INTERNAL);
                    break;
                };
                let is_known = LogicalBufferCollection::validate_buffer_collection_token(
                    &host,
                    zx::Koid::from_raw(token_server_koid),
                );
                let _ = responder.send(&fsysmem2::AllocatorValidateBufferCollectionTokenResponse {
                    is_known: Some(is_known),
                    ..Default::default()
                });
            }
            fsysmem2::AllocatorRequest::SetDebugClientInfo { payload, control_handle } => {
                let Some(name) = payload.name else {
                    log::error!("[allocator] SetDebugClientInfo requires name set");
                    control_handle.shutdown_with_epitaph(zx::Status::INTERNAL);
                    break;
                };
                client_debug_info = Some(ClientDebugInfo { name, id: payload.id.unwrap_or(0) });
            }
            fsysmem2::AllocatorRequest::GetVmoInfo { payload, responder } => {
                let response = handle_get_vmo_info(&host, client_debug_info.as_ref(), payload);
                let _ = responder.send(response);
            }
            fsysmem2::AllocatorRequest::_UnknownMethod { ordinal, control_handle, .. } => {
                log::error!("[allocator] Allocator unknown method - ordinal: {ordinal:#x}");
                control_handle.shutdown_with_epitaph(zx::Status::INTERNAL);
                break;
            }
        }
    }
}

fn find_logical_buffer_by_vmo(
    host: &Rc<RefCell<dyn SysmemHost>>,
    vmo: &zx::Vmo,
) -> Result<(VmoKoidEntry, zx::Rights), fsysmem2::Error> {
    if vmo.is_invalid() {
        log::error!("[allocator] GetVmoInfo requires vmo handle (!is_valid)");
        return Err(fsysmem2::Error::ProtocolDeviation);
    }
    let basic_info = match vmo.basic_info() {
        Ok(info) => info,
        Err(zx::Status::ACCESS_DENIED) => {
            log::error!("[allocator] GetVmoInfo couldn't vmo.get_info to get koid (ACCESS_DENIED)");
            return Err(fsysmem2::Error::HandleAccessDenied);
        }
        Err(_) => {
            log::error!("[allocator] GetVmoInfo couldn't vmo.get_info to get koid");
            return Err(fsysmem2::Error::Unspecified);
        }
    };
    if basic_info.object_type != zx::ObjectType::VMO {
        log::error!("[allocator] GetVmoInfo requires VMO handle");
        return Err(fsysmem2::Error::ProtocolDeviation);
    }
    let Some(entry) = host.borrow().find_vmo_koid(basic_info.koid) else {
        // Intentionally silent: clients may call `GetVmoInfo` just to probe whether an arbitrary
        // VMO came from sysmem.
        return Err(fsysmem2::Error::NotFound);
    };
    Ok((entry, basic_info.rights))
}

fn handle_get_vmo_info(
    host: &Rc<RefCell<dyn SysmemHost>>,
    client_debug_info: Option<&ClientDebugInfo>,
    request: fsysmem2::AllocatorGetVmoInfoRequest,
) -> Result<fsysmem2::AllocatorGetVmoInfoResponse, fsysmem2::Error> {
    let Some(vmo) = request.vmo else {
        log::error!("[allocator] GetVmoInfo requires vmo handle (!has_value)");
        return Err(fsysmem2::Error::ProtocolDeviation);
    };

    let (entry, vmo_rights) = find_logical_buffer_by_vmo(host, &vmo)?;
    let Some(lbc) = entry.collection.upgrade() else {
        return Err(fsysmem2::Error::NotFound);
    };

    let mut response = fsysmem2::AllocatorGetVmoInfoResponse {
        buffer_collection_id: Some(entry.buffer_collection_id),
        buffer_index: Some(u64::from(entry.buffer_index)),
        ..Default::default()
    };

    let need_weak = request.need_weak.unwrap_or(false);
    if need_weak {
        let debug_info = client_debug_info.cloned().unwrap_or_default();
        // Intentionally do not try to convey a translated `zx::Status`, as there's little the
        // client can do to fix any reason why `create_weak_vmo_for_buffer` can fail, nor any
        // reason for the client to react differently per `zx::Status` value.
        // `create_weak_vmo_for_buffer` already logged.
        let maybe_weak_vmo = lbc
            .borrow_mut()
            .create_weak_vmo_for_buffer(entry.buffer_index, &debug_info)
            .map_err(|_| fsysmem2::Error::Unspecified)?;
        let Some(weak_vmo) = maybe_weak_vmo else {
            return Err(fsysmem2::Error::NoMoreStrongVmoHandles);
        };
        let weak_info = weak_vmo.basic_info().map_err(|_| {
            log::error!("[allocator] GetVmoInfo couldn't weak_vmo.get_info to get rights");
            fsysmem2::Error::Unspecified
        })?;
        // Intersect with the caller-supplied `vmo`'s rights in-place (`weak_vmo` is freshly
        // created and owned by value) so `GetVmoInfo(need_weak: true)` cannot amplify handle
        // rights beyond what the caller already holds.
        let attenuated = weak_vmo.replace_handle(weak_info.rights & vmo_rights).map_err(|s| {
            log::error!("[allocator] GetVmoInfo replace_handle weak_vmo failed: {s}");
            fsysmem2::Error::Unspecified
        })?;
        response.weak_vmo = Some(attenuated);
    }

    if entry.is_weak || need_weak {
        let maybe_ep = lbc
            .borrow_mut()
            .dup_close_weak_asap_for_buffer(entry.buffer_index)
            .map_err(|_| fsysmem2::Error::Unspecified)?;
        response.close_weak_asap = maybe_ep;
    }

    if request.need_single_buffer_settings.unwrap_or(false) {
        response.single_buffer_settings = lbc.borrow().single_buffer_settings().cloned();
    }

    if let Some(constraints) = request.constraints_to_check {
        let ok = lbc.borrow_mut().check_constraints_against_existing_settings(constraints)?;
        response.constraints_ok = Some(ok);
    }

    if let Some(other_vmo) = request.vmo_settings_to_check {
        let (other_entry, _) = find_logical_buffer_by_vmo(host, &other_vmo)?;
        let Some(other_lbc) = other_entry.collection.upgrade() else {
            return Err(fsysmem2::Error::NotFound);
        };

        // Clone settings sequentially rather than holding two borrows simultaneously so comparing
        // a VMO against itself (or another buffer in the same collection) never double-borrows.
        // Clients typically call `GetVmoInfo` up to once per buffer and cache the result, so
        // cloning here isn't likely to be a problem.
        let (mut this_settings, this_is_wc) = {
            let lbc_ref = lbc.borrow();
            let settings =
                lbc_ref.single_buffer_settings().cloned().ok_or(fsysmem2::Error::Unspecified)?;
            (settings, lbc_ref.is_write_combining())
        };
        let (mut other_settings, other_is_wc) = {
            let other_ref = other_lbc.borrow();
            let settings =
                other_ref.single_buffer_settings().cloned().ok_or(fsysmem2::Error::Unspecified)?;
            (settings, other_ref.is_write_combining())
        };

        // Ignoring size can be useful for video decoder input buffers where input buffer sizes may
        // vary when buffers are from separate `BufferCollection`s, while other buffer properties
        // don't vary.
        if request.vmo_settings_to_check_ignore_size.unwrap_or(false) {
            if let Some(bs) = this_settings.buffer_settings.as_mut() {
                bs.size_bytes = None;
                bs.raw_vmo_size = None;
            }
            if let Some(bs) = other_settings.buffer_settings.as_mut() {
                bs.size_bytes = None;
                bs.raw_vmo_size = None;
            }
        }
        // Also require matching `is_write_combining` so a client that validated
        // `constraints_to_check` (with `usage.cpu != 0`) on a `Cached` `Ram`-domain VMO cannot
        // match a `WriteCombining` VMO with identical `SingleBufferSettings`.
        response.vmo_settings_match =
            Some(this_is_wc == other_is_wc && other_settings == this_settings);
    }

    Ok(response)
}
