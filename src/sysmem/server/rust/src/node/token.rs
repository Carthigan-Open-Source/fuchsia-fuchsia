// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! `BufferCollectionToken` implementation serving both V1 and V2 token protocols over the
//! multiplexed `fuchsia.sysmem2.internal.CombinedBufferCollectionToken` protocol.
//!
//! Multiplexing V1 and V2 on the server keeps the V1 and V2 protocols separate from a client's
//! point of view while avoiding pointless token version conversions, since V1 and V2 tokens are
//! logically identical in all stateful aspects. (Using this approach for V1/V2 is not an implicit
//! proposal or promise to do the same for any hypothetical V3.)

use std::cell::RefCell;
use std::rc::Rc;

use fidl::endpoints::{RequestStream as _, Responder as _, ServerEnd, create_endpoints};
#[allow(deprecated)]
use fidl_fuchsia_sysmem as fsysmem;
use fidl_fuchsia_sysmem2 as fsysmem2;
use fidl_fuchsia_sysmem2_internal::{
    self as fsysmem2_internal, CombinedBufferCollectionTokenRequest as Req,
};
use fuchsia_async as fasync;

use crate::koid_util::get_handle_koids;
use crate::logging::create_unique_name;
use crate::node::{
    CollectionServerEnd, GroupServerEnd, IsAlternateOutcome, NodeCommon, NodeOwner, NodeState,
    RequestOutcome, SharedStream, TokenServerEnd, collection, common_get_node_ref,
    common_is_alternate_for, emplace_orphaned, fail_sync, handle_attach_node_tracking_v2,
    handle_get_buffer_collection_id_v2, handle_opt_in_to_constraints_oplock_v2, handle_release,
    handle_set_debug_client_info_v1, handle_set_debug_client_info_v2,
    handle_set_debug_timeout_log_deadline_v1, handle_set_debug_timeout_log_deadline_v2,
    handle_set_name_v1, handle_set_name_v2, handle_set_verbose_logging, handle_set_weak_ok_v2,
    handle_set_weak_v2, handle_sync, is_node_done, log_and_fail_down_from, log_and_fail_node,
    run_node_stream, token_group,
};
use crate::node_properties::{ClientDebugInfo, ConnectionVersion, ErrorPropagationMode, NodeId};

/// Active state of a live `BufferCollectionToken` node.
pub struct TokenNode {
    pub common: NodeCommon,
    control_handle: Option<fsysmem2_internal::CombinedBufferCollectionTokenControlHandle>,
    last_seen_version: ConnectionVersion,
    /// Set at most once during `LogicalBufferCollection::bind_shared_collection`, currying the
    /// `BufferCollection` `ServerEnd` past any remaining inbound messages already queued on this
    /// token channel before starting to serve the `BufferCollection`.
    ///
    /// Zircon channel FIFO ordering guarantees that once `BindSharedCollection` drops the token's
    /// client end, `stream.next().await` drains all previously queued messages (such as
    /// `Duplicate()` and `SetDebugClientInfo()`) before observing `PEER_CLOSED`. Without this
    /// drain, a pipelined `BufferCollection::SetConstraints()` could run before queued
    /// `Duplicate()` calls exist in the tree and trigger initial buffer allocation prematurely.
    buffer_collection_request: Option<CollectionServerEnd>,
    /// Applied to `NodeProperties::client_debug_info` when converting `Token` -> `Collection`, so
    /// the `Allocator`'s debug info deterministically takes priority over any queued
    /// `SetDebugClientInfo()` on the token.
    queued_allocator_client_debug_info: Option<ClientDebugInfo>,
}

impl TokenNode {
    pub fn ready_for_allocation(&self) -> bool {
        false
    }

    pub fn node_type_string(&self) -> &'static str {
        "token"
    }

    pub fn connection_version(&self) -> ConnectionVersion {
        if self.control_handle.is_none() {
            return ConnectionVersion::NoConnection;
        }
        self.last_seen_version
    }

    /// Closes the server binding (sending `epitaph` if the last seen message was V1, else
    /// `ZX_ERR_INTERNAL` since V2 carries structured errors in method responses), synchronously
    /// closes the `RequestStream` slot, and takes the serving task handle for the caller to drop
    /// outside `owner.borrow_mut()`.
    ///
    /// Returns `(server_koid, task)`: any token `server_koid` to untrack from `Sysmem` (safe even
    /// after the channel closes because Zircon koids are never reused during the lifetime of the
    /// running system) and the serving `Task` to drop.
    pub fn close_server_binding(
        &mut self,
        epitaph: zx::Status,
    ) -> (Option<zx::Koid>, Option<fasync::Task<()>>) {
        if let Some(ch) = self.control_handle.take() {
            let status = if self.last_seen_version == ConnectionVersion::Version1 {
                epitaph
            } else {
                zx::Status::INTERNAL
            };
            ch.shutdown_with_epitaph(status);
        }
        if let Some(slot) = self.common.stream_slot.take() {
            slot.close_stream();
        }
        (self.common.server_koid, self.common.task.take())
    }

    /// Stores the `BufferCollection` server end supplied by `Allocator::BindSharedCollection`.
    ///
    /// Returns `true` on success, or `false` after initiating `fail_async(BAD_STATE)` if the token
    /// was already `Close()`/`Release()`d or already had a `buffer_collection_request`.
    pub fn set_buffer_collection_request(
        &mut self,
        buffer_collection_request: CollectionServerEnd,
    ) -> bool {
        if self.common.is_done || self.buffer_collection_request.is_some() {
            // `BindSharedCollection` arrives via the `Allocator` channel, so the token channel may
            // not have seen any message yet; in that case, use the `Allocator` request's version
            // (implied by the collection server end) to choose the token's epitaph.
            let version_if_none_seen = match &buffer_collection_request {
                CollectionServerEnd::V1(_) => ConnectionVersion::Version1,
                CollectionServerEnd::V2(_) => ConnectionVersion::Version2,
            };
            self.fail_async(
                zx::Status::BAD_STATE,
                "BufferCollectionToken::SetBufferCollectionRequest() attempted \
                 when already is_done_ || buffer_collection_request_",
                version_if_none_seen,
            );
            return false;
        }
        debug_assert!(self.buffer_collection_request.is_none());
        self.buffer_collection_request = Some(buffer_collection_request);
        true
    }

    fn take_buffer_collection_request(&mut self) -> Option<CollectionServerEnd> {
        self.buffer_collection_request.take()
    }

    pub fn queue_allocator_client_debug_info(&mut self, debug_info: ClientDebugInfo) {
        debug_assert!(self.queued_allocator_client_debug_info.is_none());
        self.queued_allocator_client_debug_info = Some(debug_info);
    }

    pub fn take_queued_allocator_client_debug_info(&mut self) -> Option<ClientDebugInfo> {
        self.queued_allocator_client_debug_info.take()
    }

    /// Initiates asynchronous failure on this token channel (idempotent).
    ///
    /// Calling `shutdown_with_epitaph` wakes the token's serving task, which will observe stream
    /// EOF, drop the stream, and run `handle_token_closed` with `status` (stored in
    /// `async_failure_result`).
    ///
    /// Like `close_server_binding`, V1 clients receive `status` in the epitaph while V2 clients
    /// receive `ZX_ERR_INTERNAL` (V2 reports structured errors via method responses rather than
    /// epitaphs). Unlike `close_server_binding` (which only checks `last_seen_version`), if this
    /// token channel has not seen any message yet (`ConnectionVersion::NoConnection`), `fail_async`
    /// falls back to `version_if_none_seen`.
    ///
    /// # Panics
    ///
    /// Panics if `version_if_none_seen` is `ConnectionVersion::NoConnection`.
    pub fn fail_async(
        &mut self,
        status: zx::Status,
        msg: &str,
        version_if_none_seen: ConnectionVersion,
    ) {
        assert_ne!(
            version_if_none_seen,
            ConnectionVersion::NoConnection,
            "fail_async requires a concrete fallback version (Version1 or Version2)"
        );
        log::warn!("[BufferCollectionToken] {msg}");
        let Some(ch) = self.control_handle.take() else {
            return;
        };
        self.common.async_failure_result = Some(status);
        let version = match self.last_seen_version {
            ConnectionVersion::NoConnection => version_if_none_seen,
            seen => seen,
        };
        let epitaph =
            if version == ConnectionVersion::Version1 { status } else { zx::Status::INTERNAL };
        ch.shutdown_with_epitaph(epitaph);
    }
}

/// Emplaces a new `TokenNode` at `node_id` and spawns its `CombinedBufferCollectionToken` serving
/// task.
pub fn create_token<O: NodeOwner>(
    owner: &Rc<RefCell<O>>,
    node_id: NodeId,
    server_end: TokenServerEnd,
) {
    fuchsia_trace::duration!(c"gfx", c"BufferCollectionToken::BufferCollectionToken");
    let combined_server_end = server_end.into_combined();
    let koids_res =
        get_handle_koids(combined_server_end.channel().as_handle_ref(), zx::ObjectType::CHANNEL);

    let (server_koid, create_err) = match koids_res {
        Ok(k) => (Some(k.this_end), None),
        Err(status) => (None, Some(status)),
    };

    let (shared_stream, control_handle) = if create_err.is_none() {
        let stream = combined_server_end.into_stream();
        let ch = stream.control_handle();
        (Some(SharedStream::new(stream)), Some(ch))
    } else {
        (None, None)
    };

    let was_unfound = {
        let mut o = owner.borrow_mut();
        let inspect_node = o.inspect_node().create_child(create_unique_name("token-"));
        let mut common = NodeCommon::new(inspect_node, server_koid);
        common.stream_slot = shared_stream.as_ref().map(SharedStream::as_slot);
        let was_unfound = if let Some(sk) = server_koid {
            let unfound = o.track_token_koid(sk, owner, node_id);
            common.was_unfound_node = unfound;
            unfound
        } else {
            false
        };
        let token = TokenNode {
            common,
            control_handle,
            last_seen_version: ConnectionVersion::NoConnection,
            buffer_collection_request: None,
            queued_allocator_client_debug_info: None,
        };
        let old = o.tree_mut().set_node_state(node_id, NodeState::Token(token));
        debug_assert!(matches!(old, NodeState::Unbound));
        was_unfound
    };

    if let Some(status) = create_err {
        log_and_fail_node(
            owner,
            node_id,
            fsysmem2::Error::Unspecified,
            &format!("token.status() failed - create_status: {status}"),
        );
        return;
    }

    if was_unfound {
        let sk_raw = server_koid.map(|k| k.raw_koid()).unwrap_or(0);
        owner.borrow().log_client_error(
            Some(node_id),
            &format!(
                "BufferCollectionToken.Duplicate() received for creating token with server koid \
                 {sk_raw} after BindSharedCollection() previously received attempting to use same \
                 token. Client sequence should be Duplicate(), Sync(), BindSharedCollection(). \
                 Missing Sync()?"
            ),
        );
    }

    let shared_stream = shared_stream.expect("stream created when create_err is None");
    let owner_clone = Rc::clone(owner);
    let task = owner.borrow().spawn_local_task(serve_token(owner_clone, node_id, shared_stream));
    if let Some(props) = owner.borrow_mut().tree_mut().get_mut(node_id) {
        if let Some(token) = props.node_state_mut().as_token_mut() {
            token.common.task = Some(task);
        }
    }
}

async fn serve_token<O: NodeOwner>(
    owner: Rc<RefCell<O>>,
    node_id: NodeId,
    stream: SharedStream<fsysmem2_internal::CombinedBufferCollectionTokenRequestStream>,
) {
    // By Zircon channel FIFO semantics, `run_node_stream` drains all messages queued before
    // `PEER_CLOSED` and clears `stream` BEFORE returning so the kernel channel handle is closed
    // immediately and `control_handle` holds no lingering channel reference. Untracking
    // `server_koid` afterward is still safe because Zircon koids are never reused during the
    // lifetime of the running system.
    let Some(failure_override) = run_node_stream(
        &owner,
        node_id,
        &stream,
        "CombinedBufferCollectionToken",
        handle_token_request,
        |state| state.as_token().map(|t| t.common.async_failure_result),
    )
    .await
    else {
        return;
    };

    // Check if the node is still an active `TokenNode` in the tree. If `fail_down_from` already
    // removed it, do not run the close handler.
    let status = {
        let mut o = owner.borrow_mut();
        let Some(props) = o.tree_mut().get_mut(node_id) else {
            return;
        };
        let Some(token) = props.node_state_mut().as_token_mut() else {
            return;
        };
        token.control_handle = None;
        token.common.stream_slot = None;
        failure_override.or(token.common.async_failure_result).unwrap_or(zx::Status::PEER_CLOSED)
    };

    handle_token_closed(&owner, node_id, status);
}

#[allow(deprecated)]
fn handle_token_request<O: NodeOwner>(
    owner: &Rc<RefCell<O>>,
    node_id: NodeId,
    req: fsysmem2_internal::CombinedBufferCollectionTokenRequest,
) -> RequestOutcome {
    match req {
        // ---- V1 Node methods ----
        Req::SyncV1 { responder } => {
            let mut o = owner.borrow_mut();
            set_last_seen_version(&mut *o, node_id, ConnectionVersion::Version1);
            handle_sync(&mut *o, node_id, ConnectionVersion::Version1, responder, |r| r.send())
        }
        Req::CloseV1 { control_handle } => {
            let mut o = owner.borrow_mut();
            set_last_seen_version(&mut *o, node_id, ConnectionVersion::Version1);
            handle_token_release(&mut *o, node_id, ConnectionVersion::Version1, &control_handle)
        }
        Req::SetNameV1 { priority, name, control_handle } => {
            let mut o = owner.borrow_mut();
            set_last_seen_version(&mut *o, node_id, ConnectionVersion::Version1);
            handle_set_name_v1(&mut *o, node_id, priority, name, &control_handle)
        }
        Req::SetDebugClientInfoV1 { name, id, control_handle } => {
            let mut o = owner.borrow_mut();
            set_last_seen_version(&mut *o, node_id, ConnectionVersion::Version1);
            handle_set_debug_client_info_v1(&mut *o, node_id, name, id, &control_handle)
        }
        Req::SetDebugTimeoutLogDeadlineV1 { deadline, control_handle } => {
            let mut o = owner.borrow_mut();
            set_last_seen_version(&mut *o, node_id, ConnectionVersion::Version1);
            handle_set_debug_timeout_log_deadline_v1(&mut *o, node_id, deadline, &control_handle)
        }
        Req::SetVerboseLoggingV1 { control_handle } => {
            let mut o = owner.borrow_mut();
            set_last_seen_version(&mut *o, node_id, ConnectionVersion::Version1);
            handle_set_verbose_logging(
                &mut *o,
                node_id,
                ConnectionVersion::Version1,
                &control_handle,
            )
        }
        Req::GetNodeRefV1 { responder } => {
            let mut o = owner.borrow_mut();
            set_last_seen_version(&mut *o, node_id, ConnectionVersion::Version1);
            match common_get_node_ref(
                &mut *o,
                node_id,
                ConnectionVersion::Version1,
                responder.control_handle(),
            ) {
                Ok(ev) => {
                    let _ = responder.send(ev);
                    RequestOutcome::Continue
                }
                Err(outcome) => outcome,
            }
        }
        Req::IsAlternateForV1 { node_ref, responder } => {
            let mut o = owner.borrow_mut();
            set_last_seen_version(&mut *o, node_id, ConnectionVersion::Version1);
            match common_is_alternate_for(
                &mut *o,
                node_id,
                node_ref,
                ConnectionVersion::Version1,
                responder.control_handle(),
            ) {
                IsAlternateOutcome::Ok(is_alt) => {
                    let _ = responder.send(Ok(is_alt));
                    RequestOutcome::Continue
                }
                IsAlternateOutcome::InvalidArgs => {
                    let _ = responder.send(Err(zx::Status::INVALID_ARGS.into_raw()));
                    RequestOutcome::Continue
                }
                IsAlternateOutcome::NotFound => {
                    let _ = responder.send(Err(zx::Status::NOT_FOUND.into_raw()));
                    RequestOutcome::Continue
                }
                IsAlternateOutcome::FailedSync(s) => RequestOutcome::FailedSync(s),
            }
        }

        // ---- V1 Token methods ----
        Req::DuplicateSyncV1 { rights_attenuation_masks, responder } => {
            fuchsia_trace::duration!(
                c"gfx",
                c"BufferCollectionToken::CombinedTokenServer::DuplicateSyncV1"
            );
            let children_to_create = {
                let mut o = owner.borrow_mut();
                set_last_seen_version(&mut *o, node_id, ConnectionVersion::Version1);
                if is_node_done(&*o, node_id) {
                    return fail_sync(
                        &mut *o,
                        node_id,
                        ConnectionVersion::Version1,
                        responder.control_handle(),
                        zx::Status::BAD_STATE,
                        "BufferCollectionToken::DuplicateSync() attempted when is_done_",
                    );
                }
                for &mask in &rights_attenuation_masks {
                    if mask == 0 {
                        return fail_sync(
                            &mut *o,
                            node_id,
                            ConnectionVersion::Version1,
                            responder.control_handle(),
                            zx::Status::INVALID_ARGS,
                            "DuplicateSync() rights_attenuation_mask 0 not permitted",
                        );
                    }
                }
                let mut created = Vec::with_capacity(rights_attenuation_masks.len());
                for mask in rights_attenuation_masks {
                    let (client_end, server_end) =
                        create_endpoints::<fsysmem::BufferCollectionTokenMarker>();
                    let child_id = o.tree_mut().new_child(node_id);
                    o.tree_mut().get_mut(child_id).expect("child exists").attenuate_rights(mask);
                    created.push((child_id, server_end, client_end.into_channel()));
                }
                created
            };

            let mut new_tokens = Vec::with_capacity(children_to_create.len());
            for (child_id, server_end, client_ch) in children_to_create {
                create_token(owner, child_id, TokenServerEnd::V1(server_end));
                new_tokens.push(client_ch);
            }
            let _ = responder.send(new_tokens);
            RequestOutcome::Continue
        }
        Req::DuplicateV1 { rights_attenuation_mask, token_request, control_handle } => {
            fuchsia_trace::duration!(c"gfx", c"BufferCollectionToken::DuplicateV1");
            let child_id = {
                let mut o = owner.borrow_mut();
                set_last_seen_version(&mut *o, node_id, ConnectionVersion::Version1);
                match common_duplicate_stage1(
                    &mut *o,
                    node_id,
                    rights_attenuation_mask,
                    ConnectionVersion::Version1,
                    &control_handle,
                ) {
                    Ok(id) => id,
                    Err(outcome) => return outcome,
                }
            };
            let server_end = ServerEnd::<fsysmem::BufferCollectionTokenMarker>::new(token_request);
            create_token(owner, child_id, TokenServerEnd::V1(server_end));
            RequestOutcome::Continue
        }
        Req::SetDispensableV1 { control_handle } => {
            let mut o = owner.borrow_mut();
            set_last_seen_version(&mut *o, node_id, ConnectionVersion::Version1);
            handle_set_dispensable(&mut *o, node_id, ConnectionVersion::Version1, &control_handle)
        }
        Req::CreateBufferCollectionTokenGroupV1 { group_request, control_handle } => {
            fuchsia_trace::duration!(
                c"gfx",
                c"BufferCollectionTokenGroup::CreateBufferCollectionTokenGroupV1"
            );
            let child_id = {
                let mut o = owner.borrow_mut();
                set_last_seen_version(&mut *o, node_id, ConnectionVersion::Version1);
                match common_create_group_stage1(
                    &mut *o,
                    node_id,
                    ConnectionVersion::Version1,
                    &control_handle,
                ) {
                    Ok(id) => id,
                    Err(outcome) => return outcome,
                }
            };
            let server_end =
                ServerEnd::<fsysmem::BufferCollectionTokenGroupMarker>::new(group_request);
            token_group::create_token_group(owner, child_id, GroupServerEnd::V1(server_end));
            RequestOutcome::Continue
        }

        // ---- V2 Node methods ----
        Req::SyncV2 { responder } => {
            let mut o = owner.borrow_mut();
            set_last_seen_version(&mut *o, node_id, ConnectionVersion::Version2);
            handle_sync(&mut *o, node_id, ConnectionVersion::Version2, responder, |r| r.send())
        }
        Req::ReleaseV2 { control_handle } => {
            let mut o = owner.borrow_mut();
            set_last_seen_version(&mut *o, node_id, ConnectionVersion::Version2);
            handle_token_release(&mut *o, node_id, ConnectionVersion::Version2, &control_handle)
        }
        Req::SetNameV2 { payload, control_handle } => {
            let mut o = owner.borrow_mut();
            set_last_seen_version(&mut *o, node_id, ConnectionVersion::Version2);
            handle_set_name_v2(&mut *o, node_id, payload.priority, payload.name, &control_handle)
        }
        Req::SetDebugClientInfoV2 { payload, control_handle } => {
            let mut o = owner.borrow_mut();
            set_last_seen_version(&mut *o, node_id, ConnectionVersion::Version2);
            handle_set_debug_client_info_v2(
                &mut *o,
                node_id,
                payload.name,
                payload.id,
                &control_handle,
            )
        }
        Req::SetDebugTimeoutLogDeadlineV2 { payload, control_handle } => {
            let mut o = owner.borrow_mut();
            set_last_seen_version(&mut *o, node_id, ConnectionVersion::Version2);
            handle_set_debug_timeout_log_deadline_v2(
                &mut *o,
                node_id,
                payload.deadline,
                &control_handle,
            )
        }
        Req::SetVerboseLoggingV2 { control_handle } => {
            let mut o = owner.borrow_mut();
            set_last_seen_version(&mut *o, node_id, ConnectionVersion::Version2);
            handle_set_verbose_logging(
                &mut *o,
                node_id,
                ConnectionVersion::Version2,
                &control_handle,
            )
        }
        Req::GetNodeRefV2 { responder } => {
            let mut o = owner.borrow_mut();
            set_last_seen_version(&mut *o, node_id, ConnectionVersion::Version2);
            match common_get_node_ref(
                &mut *o,
                node_id,
                ConnectionVersion::Version2,
                responder.control_handle(),
            ) {
                Ok(ev) => {
                    let _ = responder.send(
                        fsysmem2_internal::CombinedBufferCollectionTokenGetNodeRefV2Response {
                            node_ref: Some(ev),
                            ..Default::default()
                        },
                    );
                    RequestOutcome::Continue
                }
                Err(outcome) => outcome,
            }
        }
        Req::IsAlternateForV2 { payload, responder } => {
            let mut o = owner.borrow_mut();
            set_last_seen_version(&mut *o, node_id, ConnectionVersion::Version2);
            let Some(node_ref) = payload.node_ref else {
                return fail_sync(
                    &mut *o,
                    node_id,
                    ConnectionVersion::Version2,
                    responder.control_handle(),
                    zx::Status::BAD_STATE,
                    "IsAlternateFor() requires node_ref set",
                );
            };
            match common_is_alternate_for(
                &mut *o,
                node_id,
                node_ref,
                ConnectionVersion::Version2,
                responder.control_handle(),
            ) {
                IsAlternateOutcome::Ok(is_alt) => {
                    let resp =
                        fsysmem2_internal::CombinedBufferCollectionTokenIsAlternateForV2Response {
                            is_alternate: Some(is_alt),
                            ..Default::default()
                        };
                    let _ = responder.send(Ok(&resp));
                    RequestOutcome::Continue
                }
                IsAlternateOutcome::InvalidArgs => {
                    let _ = responder.send(Err(fsysmem2::Error::ProtocolDeviation));
                    RequestOutcome::Continue
                }
                IsAlternateOutcome::NotFound => {
                    let _ = responder.send(Err(fsysmem2::Error::NotFound));
                    RequestOutcome::Continue
                }
                IsAlternateOutcome::FailedSync(s) => RequestOutcome::FailedSync(s),
            }
        }
        Req::GetBufferCollectionIdV2 { responder } => {
            let mut o = owner.borrow_mut();
            set_last_seen_version(&mut *o, node_id, ConnectionVersion::Version2);
            match handle_get_buffer_collection_id_v2(&mut *o, node_id, responder.control_handle()) {
                Ok(id) => {
                    let resp =
                        fsysmem2_internal::CombinedBufferCollectionTokenGetBufferCollectionIdV2Response {
                            buffer_collection_id: Some(id),
                            ..Default::default()
                        };
                    let _ = responder.send(&resp);
                    RequestOutcome::Continue
                }
                Err(outcome) => outcome,
            }
        }
        Req::SetWeakV2 { control_handle } => {
            let (outcome, hit_zero) = {
                let mut o = owner.borrow_mut();
                set_last_seen_version(&mut *o, node_id, ConnectionVersion::Version2);
                handle_set_weak_v2(&mut *o, node_id, &control_handle)
            };
            if hit_zero {
                O::on_strong_node_count_zero(owner);
            }
            outcome
        }
        Req::SetWeakOkV2 { payload, control_handle } => {
            let mut o = owner.borrow_mut();
            set_last_seen_version(&mut *o, node_id, ConnectionVersion::Version2);
            handle_set_weak_ok_v2(&mut *o, node_id, payload.for_child_nodes_also, &control_handle)
        }
        Req::AttachNodeTrackingV2 { payload, control_handle } => {
            let mut o = owner.borrow_mut();
            set_last_seen_version(&mut *o, node_id, ConnectionVersion::Version2);
            handle_attach_node_tracking_v2(&mut *o, node_id, payload.server_end, &control_handle)
        }
        Req::OptInToConstraintsOplockV2 { payload, control_handle } => {
            let mut o = owner.borrow_mut();
            set_last_seen_version(&mut *o, node_id, ConnectionVersion::Version2);
            handle_opt_in_to_constraints_oplock_v2(
                &mut *o,
                node_id,
                payload.server_end,
                &control_handle,
            )
        }

        // ---- V2 Token methods ----
        Req::DuplicateSyncV2 { payload, responder } => {
            fuchsia_trace::duration!(
                c"gfx",
                c"BufferCollectionToken::CombinedTokenServer::DuplicateSyncV2"
            );
            let children_to_create = {
                let mut o = owner.borrow_mut();
                set_last_seen_version(&mut *o, node_id, ConnectionVersion::Version2);
                if is_node_done(&*o, node_id) {
                    return fail_sync(
                        &mut *o,
                        node_id,
                        ConnectionVersion::Version2,
                        responder.control_handle(),
                        zx::Status::BAD_STATE,
                        "DuplicateSync() attempted when is_done_",
                    );
                }
                let Some(masks) = payload.rights_attenuation_masks else {
                    return fail_sync(
                        &mut *o,
                        node_id,
                        ConnectionVersion::Version2,
                        responder.control_handle(),
                        zx::Status::BAD_STATE,
                        "DuplicateSync() requires rights_attenuation_masks set",
                    );
                };
                for &mask in &masks {
                    if mask == 0 {
                        return fail_sync(
                            &mut *o,
                            node_id,
                            ConnectionVersion::Version2,
                            responder.control_handle(),
                            zx::Status::INVALID_ARGS,
                            "DuplicateSync() rights_attenuation_mask 0 not permitted",
                        );
                    }
                }
                let mut created = Vec::with_capacity(masks.len());
                for mask in masks {
                    let (client_end, server_end) =
                        create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
                    let child_id = o.tree_mut().new_child(node_id);
                    o.tree_mut().get_mut(child_id).expect("child exists").attenuate_rights(mask);
                    created.push((child_id, server_end, client_end));
                }
                created
            };

            let mut new_tokens = Vec::with_capacity(children_to_create.len());
            for (child_id, server_end, client_end) in children_to_create {
                create_token(owner, child_id, TokenServerEnd::V2(server_end));
                new_tokens.push(client_end);
            }
            let _ = responder.send(
                fsysmem2_internal::CombinedBufferCollectionTokenDuplicateSyncV2Response {
                    tokens: Some(new_tokens),
                    ..Default::default()
                },
            );
            RequestOutcome::Continue
        }
        Req::DuplicateV2 { payload, control_handle } => {
            fuchsia_trace::duration!(c"gfx", c"BufferCollectionToken::DuplicateV2");
            let (child_id, token_request) = {
                let mut o = owner.borrow_mut();
                set_last_seen_version(&mut *o, node_id, ConnectionVersion::Version2);
                let Some(mask) = payload.rights_attenuation_mask else {
                    return fail_sync(
                        &mut *o,
                        node_id,
                        ConnectionVersion::Version2,
                        &control_handle,
                        zx::Status::BAD_STATE,
                        "Duplicate() requires rights_attenuation_mask set",
                    );
                };
                let Some(token_request) = payload.token_request else {
                    return fail_sync(
                        &mut *o,
                        node_id,
                        ConnectionVersion::Version2,
                        &control_handle,
                        zx::Status::BAD_STATE,
                        "Duplicate() requires token_request set",
                    );
                };
                match common_duplicate_stage1(
                    &mut *o,
                    node_id,
                    mask,
                    ConnectionVersion::Version2,
                    &control_handle,
                ) {
                    Ok(id) => (id, token_request),
                    Err(outcome) => return outcome,
                }
            };
            create_token(owner, child_id, TokenServerEnd::V2(token_request));
            RequestOutcome::Continue
        }
        Req::SetDispensableV2 { control_handle } => {
            let mut o = owner.borrow_mut();
            set_last_seen_version(&mut *o, node_id, ConnectionVersion::Version2);
            handle_set_dispensable(&mut *o, node_id, ConnectionVersion::Version2, &control_handle)
        }
        Req::CreateBufferCollectionTokenGroupV2 { payload, control_handle } => {
            fuchsia_trace::duration!(
                c"gfx",
                c"BufferCollectionTokenGroup::CreateBufferCollectionTokenGroupV2"
            );
            let (child_id, group_request) = {
                let mut o = owner.borrow_mut();
                set_last_seen_version(&mut *o, node_id, ConnectionVersion::Version2);
                let Some(group_request) = payload.group_request else {
                    return fail_sync(
                        &mut *o,
                        node_id,
                        ConnectionVersion::Version2,
                        &control_handle,
                        zx::Status::BAD_STATE,
                        "CreateBufferCollectionTokenGroup() requires group_request set",
                    );
                };
                match common_create_group_stage1(
                    &mut *o,
                    node_id,
                    ConnectionVersion::Version2,
                    &control_handle,
                ) {
                    Ok(id) => (id, group_request),
                    Err(outcome) => return outcome,
                }
            };
            token_group::create_token_group(owner, child_id, GroupServerEnd::V2(group_request));
            RequestOutcome::Continue
        }
        Req::AttachSpeculativeOplockV2 { payload, control_handle } => {
            let mut o = owner.borrow_mut();
            set_last_seen_version(&mut *o, node_id, ConnectionVersion::Version2);
            if is_node_done(&*o, node_id) {
                return fail_sync(
                    &mut *o,
                    node_id,
                    ConnectionVersion::Version2,
                    &control_handle,
                    zx::Status::BAD_STATE,
                    "AttachSpeculativeOplock after Release",
                );
            }
            let Some(oplock_request) = payload.oplock_request else {
                return fail_sync(
                    &mut *o,
                    node_id,
                    ConnectionVersion::Version2,
                    &control_handle,
                    zx::Status::INVALID_ARGS,
                    "AttachSpeculativeOplock requires oplock_request set",
                );
            };
            o.attach_speculative_oplock(node_id, oplock_request);
            RequestOutcome::Continue
        }
        Req::_UnknownMethod { ordinal, control_handle, .. } => {
            let mut o = owner.borrow_mut();
            let last_version = o
                .tree()
                .get(node_id)
                .and_then(|p| p.node_state().as_token())
                .map(|t| t.last_seen_version)
                .unwrap_or(ConnectionVersion::NoConnection);
            fail_sync(
                &mut *o,
                node_id,
                last_version,
                &control_handle,
                zx::Status::NOT_SUPPORTED,
                &format!("token unknown method - ordinal: {ordinal:#x}"),
            )
        }
    }
}

fn set_last_seen_version<O: NodeOwner>(owner: &mut O, node_id: NodeId, version: ConnectionVersion) {
    if let Some(props) = owner.tree_mut().get_mut(node_id) {
        if let Some(token) = props.node_state_mut().as_token_mut() {
            token.last_seen_version = version;
        }
    }
}

fn handle_token_release<O: NodeOwner>(
    owner: &mut O,
    node_id: NodeId,
    version: ConnectionVersion,
    control_handle: &impl fidl::endpoints::ControlHandle,
) -> RequestOutcome {
    // Token has one extra error check beyond `handle_release`: catches the protocol violation
    // where `Close()`/`Release()` was queued on the token channel before `BindSharedCollection`
    // ran (which already attached `buffer_collection_request`).
    let has_bc_req = owner
        .tree()
        .get(node_id)
        .and_then(|p| p.node_state().as_token())
        .is_some_and(|t| t.buffer_collection_request.is_some());
    if has_bc_req {
        return fail_sync(
            owner,
            node_id,
            version,
            control_handle,
            zx::Status::BAD_STATE,
            "BufferCollectionToken::Close()/Release() when buffer_collection_request_",
        );
    }
    handle_release(owner, node_id, version, control_handle)
}

fn common_duplicate_stage1<O: NodeOwner>(
    owner: &mut O,
    node_id: NodeId,
    mut rights_attenuation_mask: u32,
    version: ConnectionVersion,
    control_handle: &impl fidl::endpoints::ControlHandle,
) -> Result<NodeId, RequestOutcome> {
    if is_node_done(owner, node_id) {
        return Err(fail_sync(
            owner,
            node_id,
            version,
            control_handle,
            zx::Status::BAD_STATE,
            "BufferCollectionToken::Duplicate() attempted when is_done_",
        ));
    }
    let child_id = owner.tree_mut().new_child(node_id);
    // `Duplicate()` alone retains a deprecated legacy allowance treating `0` as `SAME_RIGHTS`
    // (whereas newer methods `DuplicateSync()`, `CreateChild()`, `CreateChildrenSync()`, and
    // `AttachToken()` reject `0`).
    if rights_attenuation_mask == 0 {
        owner.log_client_error(
            Some(node_id),
            "rights_attenuation_mask of 0 is DEPRECATED - use ZX_RIGHT_SAME_RIGHTS instead.",
        );
        rights_attenuation_mask = zx::Rights::SAME_RIGHTS.bits();
    }
    owner
        .tree_mut()
        .get_mut(child_id)
        .expect("child exists")
        .attenuate_rights(rights_attenuation_mask);
    Ok(child_id)
}

fn common_create_group_stage1<O: NodeOwner>(
    owner: &mut O,
    node_id: NodeId,
    version: ConnectionVersion,
    control_handle: &impl fidl::endpoints::ControlHandle,
) -> Result<NodeId, RequestOutcome> {
    if is_node_done(owner, node_id) {
        return Err(fail_sync(
            owner,
            node_id,
            version,
            control_handle,
            zx::Status::BAD_STATE,
            "BufferCollectionToken::CreateBufferCollectionTokenGroup() attempted when is_done_",
        ));
    }
    Ok(owner.tree_mut().new_child(node_id))
}

fn handle_set_dispensable<O: NodeOwner>(
    owner: &mut O,
    node_id: NodeId,
    version: ConnectionVersion,
    control_handle: &impl fidl::endpoints::ControlHandle,
) -> RequestOutcome {
    if is_node_done(owner, node_id) {
        return fail_sync(
            owner,
            node_id,
            version,
            control_handle,
            zx::Status::BAD_STATE,
            "BufferCollectionToken::SetDispensable() attempted when is_done_",
        );
    }
    if let Some(props) = owner.tree_mut().get_mut(node_id) {
        // Relies on `ErrorPropagationMode` variant ordering
        // (`Propagate < PropagateBeforeAllocation < DoNotPropagate`) so `SetDispensable()` never
        // downgrades an already-`DoNotPropagate` (`AttachToken()`) node.
        if props.error_propagation_mode < ErrorPropagationMode::PropagateBeforeAllocation {
            props.error_propagation_mode = ErrorPropagationMode::PropagateBeforeAllocation;
        }
    }
    RequestOutcome::Continue
}

/// Handles channel close / error on `TokenNode`.
///
/// * If `status == PEER_CLOSED` and `buffer_collection_request` was queued by
///   `BindSharedCollection`: converts the token into a `BufferCollection` now that all queued
///   token messages have been drained.
/// * If `status == PEER_CLOSED` and `is_done`: transitions to `OrphanedNode` and calls
///   `on_dependency_ready`.
/// * Otherwise: fails the node's failure domain via `find_tree_to_fail` + `fail_down_from`.
fn handle_token_closed<O: NodeOwner>(owner: &Rc<RefCell<O>>, node_id: NodeId, status: zx::Status) {
    let _keep_alive = Rc::clone(owner);

    let (is_done, bc_request) = {
        let mut o = owner.borrow_mut();
        let Some(props) = o.tree_mut().get_mut(node_id) else {
            return;
        };
        let Some(token) = props.node_state_mut().as_token_mut() else {
            return;
        };
        (token.common.is_done, token.take_buffer_collection_request())
    };

    if !(status == zx::Status::PEER_CLOSED && (is_done || bc_request.is_some())) {
        // A token seeing anything other than clean `Close()`/`Release()` (`is_done == true`) or
        // `BindSharedCollection` (`bc_request.is_some()`) fails its failure domain. The ability to
        // detect unexpected closure of a token is a main reason sysmem uses a channel for
        // `BufferCollectionToken` instead of an eventpair; if a participant finds itself with an
        // extra token it does not need, it should send `Close()`/`Release()` before dropping the
        // channel to avoid triggering this failure.
        let (tree_to_fail, msg) = {
            let o = owner.borrow();
            o.log_client_error(Some(node_id), &format!("token failure - status: {status}"));
            let props = o.tree().get(node_id).expect("node exists");
            let info = &props.client_debug_info;
            let tree_to_fail = o.tree().find_tree_to_fail(node_id);
            let is_root = o.tree().root() == Some(tree_to_fail);
            let msg = if is_root {
                format!(
                    "Token failure causing LogicalBufferCollection failure - status: {status} \
                     client: {}:{}",
                    info.name, info.id
                )
            } else {
                format!(
                    "Token failure causing AttachToken() sub-tree failure - status: {status} \
                     client: {}:{}",
                    info.name, info.id
                )
            };
            (tree_to_fail, msg)
        };
        log_and_fail_down_from(owner, tree_to_fail, fsysmem2::Error::Unspecified, &msg);
        return;
    }

    // Token enforces that `is_done` and `bc_request` are never both set.
    debug_assert!(!(is_done && bc_request.is_some()));

    if let Some(collection_request) = bc_request {
        // Convert `TokenNode` -> `CollectionNode` now that all previously queued token messages
        // have been processed.
        collection::bind_shared_collection_internal(owner, node_id, collection_request);
    } else {
        debug_assert!(is_done);
        debug_assert!(
            !owner.borrow().tree().get(node_id).expect("node exists").buffers_logically_allocated()
        );
        emplace_orphaned(owner, node_id);
        O::on_dependency_ready(owner);
    }
}
