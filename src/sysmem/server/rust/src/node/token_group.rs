// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! `BufferCollectionTokenGroup` implementation (V1 & V2), representing a prioritized OR among
//! child token subtrees.
//!
//! Child insertion order is significant: for example, a participant can create a preferred first
//! child token and a fallback second child token; if constraint aggregation using the preferred
//! child fails, aggregation is re-attempted using the fallback child.

use std::cell::RefCell;
use std::rc::Rc;

use fidl::endpoints::{RequestStream as _, Responder as _, ServerEnd, create_endpoints};
#[allow(deprecated)]
use fidl_fuchsia_sysmem as fsysmem;
use fidl_fuchsia_sysmem2 as fsysmem2;
use fidl_fuchsia_sysmem2_internal::{
    self as fsysmem2_internal, ServerBufferCollectionTokenGroupV1Request as GroupReqV1,
    ServerBufferCollectionTokenGroupV2Request as GroupReqV2,
};
use fuchsia_async as fasync;

use crate::koid_util::get_handle_koids;
use crate::logging::create_unique_name;
use crate::node::{
    GroupServerEnd, IsAlternateOutcome, NodeCommon, NodeOwner, NodeState, RequestOutcome,
    SharedStream, TokenServerEnd, common_get_node_ref, common_is_alternate_for, emplace_orphaned,
    fail_sync, handle_attach_node_tracking_v2, handle_get_buffer_collection_id_v2,
    handle_opt_in_to_constraints_oplock_v2, handle_release, handle_set_debug_client_info_v1,
    handle_set_debug_client_info_v2, handle_set_debug_timeout_log_deadline_v1,
    handle_set_debug_timeout_log_deadline_v2, handle_set_name_v1, handle_set_name_v2,
    handle_set_verbose_logging, handle_set_weak_ok_v2, handle_set_weak_v2, handle_sync,
    is_node_done, log_and_fail_down_from, log_and_fail_node, run_node_stream, token,
};
use crate::node_properties::{ConnectionVersion, NodeId, NodeTree};

enum GroupControlHandle {
    V1(fsysmem2_internal::ServerBufferCollectionTokenGroupV1ControlHandle),
    V2(fsysmem2_internal::ServerBufferCollectionTokenGroupV2ControlHandle),
}

/// Active state of a live `BufferCollectionTokenGroup` node.
pub struct TokenGroupNode {
    pub common: NodeCommon,
    control_handle: Option<GroupControlHandle>,
    is_all_children_present: bool,
}

impl TokenGroupNode {
    pub fn ready_for_allocation(&self) -> bool {
        self.is_all_children_present
    }

    pub fn node_type_string(&self) -> &'static str {
        "group"
    }

    pub fn connection_version(&self) -> ConnectionVersion {
        match &self.control_handle {
            Some(GroupControlHandle::V1(_)) => ConnectionVersion::Version1,
            Some(GroupControlHandle::V2(_)) => ConnectionVersion::Version2,
            None => ConnectionVersion::NoConnection,
        }
    }

    /// Closes the server binding (sending `epitaph` for V1, or `ZX_ERR_INTERNAL` for V2 since V2
    /// carries structured errors in method responses), synchronously closes the `RequestStream`
    /// slot, and takes the serving task handle for the caller to drop outside `owner.borrow_mut()`.
    pub fn close_server_binding(&mut self, epitaph: zx::Status) -> Option<fasync::Task<()>> {
        if let Some(ch) = self.control_handle.take() {
            match ch {
                GroupControlHandle::V1(h) => h.shutdown_with_epitaph(epitaph),
                GroupControlHandle::V2(h) => h.shutdown_with_epitaph(zx::Status::INTERNAL),
            }
        }
        if let Some(slot) = self.common.stream_slot.take() {
            slot.close_stream();
        }
        self.common.task.take()
    }
}

pub fn on_buffers_allocated(tree: &mut NodeTree, node_id: NodeId) {
    if let Some(props) = tree.get_mut(node_id) {
        props.set_buffers_logically_allocated();
    }
}

/// Emplaces a new `TokenGroupNode` at `node_id` and spawns its V1 or V2 serving task.
#[allow(deprecated)]
pub fn create_token_group<O: NodeOwner>(
    owner: &Rc<RefCell<O>>,
    node_id: NodeId,
    server_end: GroupServerEnd,
) {
    fuchsia_trace::duration!(c"gfx", c"BufferCollectionTokenGroup::BufferCollectionTokenGroup");

    let koids_res = match &server_end {
        GroupServerEnd::V1(s) => {
            get_handle_koids(s.channel().as_handle_ref(), zx::ObjectType::CHANNEL)
        }
        GroupServerEnd::V2(s) => {
            get_handle_koids(s.channel().as_handle_ref(), zx::ObjectType::CHANNEL)
        }
    };
    let (server_koid, create_err) = match koids_res {
        Ok(k) => (Some(k.this_end), None),
        Err(status) => (None, Some(status)),
    };

    enum GroupStream {
        V1(SharedStream<fsysmem2_internal::ServerBufferCollectionTokenGroupV1RequestStream>),
        V2(SharedStream<fsysmem2_internal::ServerBufferCollectionTokenGroupV2RequestStream>),
    }

    let (stream, stream_slot, control_handle) =
        if create_err.is_none() {
            // Bind via the wire-identical internal protocols to bypass Rust FIDL's strict
            // `zx::Rights` unknown-bit validation, so raw `uint32` rights attenuation masks
            // (including `0xFFFFFFFF` and `0xFFFFFFFF & ~ZX_RIGHT_WRITE`) are accepted.
            match server_end {
                GroupServerEnd::V1(s) => {
                    let st = ServerEnd::<
                    fsysmem2_internal::ServerBufferCollectionTokenGroupV1Marker,
                >::new(s.into_channel())
                .into_stream();
                    let ch = GroupControlHandle::V1(st.control_handle());
                    let shared = SharedStream::new(st);
                    let slot = shared.as_slot();
                    (Some(GroupStream::V1(shared)), Some(slot), Some(ch))
                }
                GroupServerEnd::V2(s) => {
                    let st = ServerEnd::<
                    fsysmem2_internal::ServerBufferCollectionTokenGroupV2Marker,
                >::new(s.into_channel())
                .into_stream();
                    let ch = GroupControlHandle::V2(st.control_handle());
                    let shared = SharedStream::new(st);
                    let slot = shared.as_slot();
                    (Some(GroupStream::V2(shared)), Some(slot), Some(ch))
                }
            }
        } else {
            (None, None, None)
        };

    {
        let mut o = owner.borrow_mut();
        let inspect_node = o.inspect_node().create_child(create_unique_name("group-"));
        let mut common = NodeCommon::new(inspect_node, server_koid);
        common.stream_slot = stream_slot;
        let group = TokenGroupNode { common, control_handle, is_all_children_present: false };
        let old = o.tree_mut().set_node_state(node_id, NodeState::TokenGroup(group));
        debug_assert!(matches!(old, NodeState::Unbound));
    }

    if let Some(status) = create_err {
        log_and_fail_node(
            owner,
            node_id,
            fsysmem2::Error::Unspecified,
            &format!("get_handle_koids() failed - status: {status}"),
        );
        return;
    }

    if let Some(sk) = server_koid {
        owner.borrow().log_client_info(
            Some(node_id),
            &format!("CreateBufferCollectionTokenGroup() - server_koid: {}", sk.raw_koid()),
        );
    }

    let owner_clone = Rc::clone(owner);
    let task = match stream.expect("stream created when create_err is None") {
        GroupStream::V1(st) => {
            owner.borrow().spawn_local_task(serve_group_v1(owner_clone, node_id, st))
        }
        GroupStream::V2(st) => {
            owner.borrow().spawn_local_task(serve_group_v2(owner_clone, node_id, st))
        }
    };
    if let Some(props) = owner.borrow_mut().tree_mut().get_mut(node_id) {
        if let Some(g) = props.node_state_mut().as_token_group_mut() {
            g.common.task = Some(task);
        }
    }
}

async fn serve_group_v1<O: NodeOwner>(
    owner: Rc<RefCell<O>>,
    node_id: NodeId,
    stream: SharedStream<fsysmem2_internal::ServerBufferCollectionTokenGroupV1RequestStream>,
) {
    let Some(failure_override) = run_node_stream(
        &owner,
        node_id,
        &stream,
        "BufferCollectionTokenGroup V1",
        handle_group_request_v1,
        |state| state.as_token_group().map(|g| g.common.async_failure_result),
    )
    .await
    else {
        return;
    };
    finish_group_stream(&owner, node_id, failure_override);
}

async fn serve_group_v2<O: NodeOwner>(
    owner: Rc<RefCell<O>>,
    node_id: NodeId,
    stream: SharedStream<fsysmem2_internal::ServerBufferCollectionTokenGroupV2RequestStream>,
) {
    let Some(failure_override) = run_node_stream(
        &owner,
        node_id,
        &stream,
        "BufferCollectionTokenGroup V2",
        handle_group_request_v2,
        |state| state.as_token_group().map(|g| g.common.async_failure_result),
    )
    .await
    else {
        return;
    };
    finish_group_stream(&owner, node_id, failure_override);
}

fn finish_group_stream<O: NodeOwner>(
    owner: &Rc<RefCell<O>>,
    node_id: NodeId,
    failure_override: Option<zx::Status>,
) {
    let status = {
        let mut o = owner.borrow_mut();
        let Some(props) = o.tree_mut().get_mut(node_id) else {
            return;
        };
        let Some(group) = props.node_state_mut().as_token_group_mut() else {
            return;
        };
        group.control_handle = None;
        group.common.stream_slot = None;
        failure_override.or(group.common.async_failure_result).unwrap_or(zx::Status::PEER_CLOSED)
    };
    handle_group_closed(owner, node_id, status);
}

#[allow(deprecated)]
fn handle_group_request_v1<O: NodeOwner>(
    owner: &Rc<RefCell<O>>,
    node_id: NodeId,
    req: GroupReqV1,
) -> RequestOutcome {
    match req {
        GroupReqV1::Sync { responder } => {
            let mut o = owner.borrow_mut();
            handle_sync(&mut *o, node_id, ConnectionVersion::Version1, responder, |r| r.send())
        }
        GroupReqV1::Close { control_handle } => {
            let mut o = owner.borrow_mut();
            if !is_group_ready(&*o, node_id) {
                return fail_sync(
                    &mut *o,
                    node_id,
                    ConnectionVersion::Version1,
                    &control_handle,
                    zx::Status::BAD_STATE,
                    "Close() before AllChildrenPresent()",
                );
            }
            handle_release(&mut *o, node_id, ConnectionVersion::Version1, &control_handle)
        }
        GroupReqV1::GetNodeRef { responder } => {
            let mut o = owner.borrow_mut();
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
        GroupReqV1::IsAlternateFor { node_ref, responder } => {
            let mut o = owner.borrow_mut();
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
        GroupReqV1::SetName { priority, name, control_handle } => {
            handle_set_name_v1(&mut *owner.borrow_mut(), node_id, priority, name, &control_handle)
        }
        GroupReqV1::SetDebugClientInfo { name, id, control_handle } => {
            handle_set_debug_client_info_v1(
                &mut *owner.borrow_mut(),
                node_id,
                name,
                id,
                &control_handle,
            )
        }
        GroupReqV1::SetDebugTimeoutLogDeadline { deadline, control_handle } => {
            handle_set_debug_timeout_log_deadline_v1(
                &mut *owner.borrow_mut(),
                node_id,
                deadline,
                &control_handle,
            )
        }
        GroupReqV1::SetVerboseLogging { control_handle } => handle_set_verbose_logging(
            &mut *owner.borrow_mut(),
            node_id,
            ConnectionVersion::Version1,
            &control_handle,
        ),
        GroupReqV1::CreateChild { payload, control_handle } => {
            let (child_id, token_request) = {
                let mut o = owner.borrow_mut();
                let Some(token_request) = payload.token_request else {
                    return fail_sync(
                        &mut *o,
                        node_id,
                        ConnectionVersion::Version1,
                        &control_handle,
                        zx::Status::INVALID_ARGS,
                        "CreateChild() requires token_request set",
                    );
                };
                match common_create_child_stage1(
                    &mut *o,
                    node_id,
                    ConnectionVersion::Version1,
                    &control_handle,
                    payload.rights_attenuation_mask,
                ) {
                    Ok(id) => (id, token_request),
                    Err(outcome) => return outcome,
                }
            };
            let server_end = ServerEnd::<fsysmem::BufferCollectionTokenMarker>::new(token_request);
            token::create_token(owner, child_id, TokenServerEnd::V1(server_end));
            RequestOutcome::Continue
        }
        GroupReqV1::CreateChildrenSync { rights_attenuation_masks, responder } => {
            let children_to_create = {
                let mut o = owner.borrow_mut();
                if is_node_done(&*o, node_id) {
                    return fail_sync(
                        &mut *o,
                        node_id,
                        ConnectionVersion::Version1,
                        responder.control_handle(),
                        zx::Status::BAD_STATE,
                        "CreateChildrenSync() after Close()",
                    );
                }
                if is_group_ready(&*o, node_id) {
                    return fail_sync(
                        &mut *o,
                        node_id,
                        ConnectionVersion::Version1,
                        responder.control_handle(),
                        zx::Status::BAD_STATE,
                        "CreateChildrenSync() after AllChildrenPresent()",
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
                            "CreateChildrenSync() rights_attenuation_mask 0 not permitted",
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
                token::create_token(owner, child_id, TokenServerEnd::V1(server_end));
                new_tokens.push(client_ch);
            }
            let _ = responder.send(new_tokens);
            RequestOutcome::Continue
        }
        GroupReqV1::AllChildrenPresent { control_handle } => {
            common_all_children_present(owner, node_id, ConnectionVersion::Version1, control_handle)
        }
    }
}

fn handle_group_request_v2<O: NodeOwner>(
    owner: &Rc<RefCell<O>>,
    node_id: NodeId,
    req: GroupReqV2,
) -> RequestOutcome {
    match req {
        GroupReqV2::Sync { responder } => {
            let mut o = owner.borrow_mut();
            handle_sync(&mut *o, node_id, ConnectionVersion::Version2, responder, |r| r.send())
        }
        GroupReqV2::Release { control_handle } => {
            let mut o = owner.borrow_mut();
            if !is_group_ready(&*o, node_id) {
                return fail_sync(
                    &mut *o,
                    node_id,
                    ConnectionVersion::Version2,
                    &control_handle,
                    zx::Status::BAD_STATE,
                    "Release() before AllChildrenPresent()",
                );
            }
            handle_release(&mut *o, node_id, ConnectionVersion::Version2, &control_handle)
        }
        GroupReqV2::GetNodeRef { responder } => {
            let mut o = owner.borrow_mut();
            match common_get_node_ref(
                &mut *o,
                node_id,
                ConnectionVersion::Version2,
                responder.control_handle(),
            ) {
                Ok(ev) => {
                    let _ = responder.send(fsysmem2::NodeGetNodeRefResponse {
                        node_ref: Some(ev),
                        ..Default::default()
                    });
                    RequestOutcome::Continue
                }
                Err(outcome) => outcome,
            }
        }
        GroupReqV2::IsAlternateFor { payload, responder } => {
            let mut o = owner.borrow_mut();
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
                    let resp = fsysmem2::NodeIsAlternateForResponse {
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
        GroupReqV2::GetBufferCollectionId { responder } => {
            let mut o = owner.borrow_mut();
            match handle_get_buffer_collection_id_v2(&mut *o, node_id, responder.control_handle()) {
                Ok(id) => {
                    let resp = fsysmem2::NodeGetBufferCollectionIdResponse {
                        buffer_collection_id: Some(id),
                        ..Default::default()
                    };
                    let _ = responder.send(&resp);
                    RequestOutcome::Continue
                }
                Err(outcome) => outcome,
            }
        }
        GroupReqV2::SetWeak { control_handle } => {
            let (outcome, hit_zero) =
                handle_set_weak_v2(&mut *owner.borrow_mut(), node_id, &control_handle);
            if hit_zero {
                O::on_strong_node_count_zero(owner);
            }
            outcome
        }
        GroupReqV2::SetWeakOk { payload, control_handle } => handle_set_weak_ok_v2(
            &mut *owner.borrow_mut(),
            node_id,
            payload.for_child_nodes_also,
            &control_handle,
        ),
        GroupReqV2::SetName { payload, control_handle } => handle_set_name_v2(
            &mut *owner.borrow_mut(),
            node_id,
            payload.priority,
            payload.name,
            &control_handle,
        ),
        GroupReqV2::SetDebugClientInfo { payload, control_handle } => {
            handle_set_debug_client_info_v2(
                &mut *owner.borrow_mut(),
                node_id,
                payload.name,
                payload.id,
                &control_handle,
            )
        }
        GroupReqV2::SetDebugTimeoutLogDeadline { payload, control_handle } => {
            handle_set_debug_timeout_log_deadline_v2(
                &mut *owner.borrow_mut(),
                node_id,
                payload.deadline,
                &control_handle,
            )
        }
        GroupReqV2::SetVerboseLogging { control_handle } => handle_set_verbose_logging(
            &mut *owner.borrow_mut(),
            node_id,
            ConnectionVersion::Version2,
            &control_handle,
        ),
        GroupReqV2::AttachNodeTracking { payload, control_handle } => {
            handle_attach_node_tracking_v2(
                &mut *owner.borrow_mut(),
                node_id,
                payload.server_end,
                &control_handle,
            )
        }
        GroupReqV2::OptInToConstraintsOplock { payload, control_handle } => {
            handle_opt_in_to_constraints_oplock_v2(
                &mut *owner.borrow_mut(),
                node_id,
                payload.server_end,
                &control_handle,
            )
        }
        GroupReqV2::CreateChild { payload, control_handle } => {
            let (child_id, token_request) = {
                let mut o = owner.borrow_mut();
                let Some(token_request) = payload.token_request else {
                    return fail_sync(
                        &mut *o,
                        node_id,
                        ConnectionVersion::Version2,
                        &control_handle,
                        zx::Status::INVALID_ARGS,
                        "CreateChild() requires token_request set",
                    );
                };
                // In contrast to `CreateChildrenSync()` and `BufferCollectionToken::Duplicate()`,
                // `rights_attenuation_mask` is optional on `CreateChild()` (defaulting to
                // `ZX_RIGHT_SAME_RIGHTS`), because a `BufferCollectionTokenGroup` is rarely the
                // place to impose a rights attenuation mask and clients should not be forced to
                // fill out a field that would almost always be `ZX_RIGHT_SAME_RIGHTS` anyway.
                match common_create_child_stage1(
                    &mut *o,
                    node_id,
                    ConnectionVersion::Version2,
                    &control_handle,
                    payload.rights_attenuation_mask,
                ) {
                    Ok(id) => (id, token_request),
                    Err(outcome) => return outcome,
                }
            };
            token::create_token(owner, child_id, TokenServerEnd::V2(token_request));
            RequestOutcome::Continue
        }
        GroupReqV2::CreateChildrenSync { payload, responder } => {
            let children_to_create = {
                let mut o = owner.borrow_mut();
                if is_node_done(&*o, node_id) {
                    return fail_sync(
                        &mut *o,
                        node_id,
                        ConnectionVersion::Version2,
                        responder.control_handle(),
                        zx::Status::BAD_STATE,
                        "CreateChildrenSync() after Close()",
                    );
                }
                if is_group_ready(&*o, node_id) {
                    return fail_sync(
                        &mut *o,
                        node_id,
                        ConnectionVersion::Version2,
                        responder.control_handle(),
                        zx::Status::BAD_STATE,
                        "CreateChildrenSync() after AllChildrenPresent()",
                    );
                }
                let Some(masks) = payload.rights_attenuation_masks else {
                    // The vector length of `rights_attenuation_masks` determines how many
                    // children are created, so this field is required even when the client passes
                    // `ZX_RIGHT_SAME_RIGHTS` for each element (e.g., when attenuating rights
                    // separately via `Duplicate()` / `DuplicateSync()`).
                    return fail_sync(
                        &mut *o,
                        node_id,
                        ConnectionVersion::Version2,
                        responder.control_handle(),
                        zx::Status::BAD_STATE,
                        "CreateChildrenSync() requires rights_attenuation_masks set",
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
                            "CreateChildrenSync() rights_attenuation_mask 0 not permitted",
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
                token::create_token(owner, child_id, TokenServerEnd::V2(server_end));
                new_tokens.push(client_end);
            }
            let _ = responder.send(
                fsysmem2_internal::ServerBufferCollectionTokenGroupV2CreateChildrenSyncResponse {
                    tokens: Some(new_tokens),
                    ..Default::default()
                },
            );
            RequestOutcome::Continue
        }
        GroupReqV2::AllChildrenPresent { control_handle } => {
            common_all_children_present(owner, node_id, ConnectionVersion::Version2, control_handle)
        }
        GroupReqV2::_UnknownMethod { ordinal, control_handle, .. } => fail_sync(
            &mut *owner.borrow_mut(),
            node_id,
            ConnectionVersion::Version2,
            &control_handle,
            zx::Status::NOT_SUPPORTED,
            &format!("token group unknown method - ordinal: {ordinal:#x}"),
        ),
    }
}

fn is_group_ready<O: NodeOwner>(owner: &O, node_id: NodeId) -> bool {
    owner
        .tree()
        .get(node_id)
        .and_then(|p| p.node_state().as_token_group())
        .is_some_and(|g| g.is_all_children_present)
}

fn common_create_child_stage1<O: NodeOwner>(
    owner: &mut O,
    node_id: NodeId,
    version: ConnectionVersion,
    control_handle: &impl fidl::endpoints::ControlHandle,
    input_rights_attenuation_mask: Option<u32>,
) -> Result<NodeId, RequestOutcome> {
    if is_node_done(owner, node_id) {
        return Err(fail_sync(
            owner,
            node_id,
            version,
            control_handle,
            zx::Status::BAD_STATE,
            "CreateChild() after Close()",
        ));
    }
    if is_group_ready(owner, node_id) {
        return Err(fail_sync(
            owner,
            node_id,
            version,
            control_handle,
            zx::Status::BAD_STATE,
            "CreateChild() after AllChildrenPresent()",
        ));
    }
    let rights_attenuation_mask =
        input_rights_attenuation_mask.unwrap_or(zx::Rights::SAME_RIGHTS.bits());
    if rights_attenuation_mask == 0 {
        return Err(fail_sync(
            owner,
            node_id,
            version,
            control_handle,
            zx::Status::INVALID_ARGS,
            "CreateChild() rights_attenuation_mask 0 not permitted",
        ));
    }
    let child_id = owner.tree_mut().new_child(node_id);
    owner
        .tree_mut()
        .get_mut(child_id)
        .expect("child exists")
        .attenuate_rights(rights_attenuation_mask);
    Ok(child_id)
}

fn common_all_children_present<O: NodeOwner>(
    owner: &Rc<RefCell<O>>,
    node_id: NodeId,
    version: ConnectionVersion,
    control_handle: impl fidl::endpoints::ControlHandle,
) -> RequestOutcome {
    {
        let mut o = owner.borrow_mut();
        if is_node_done(&*o, node_id) {
            return fail_sync(
                &mut *o,
                node_id,
                version,
                &control_handle,
                zx::Status::BAD_STATE,
                "AllChildrenPresent() after Close()",
            );
        }
        if is_group_ready(&*o, node_id) {
            return fail_sync(
                &mut *o,
                node_id,
                version,
                &control_handle,
                zx::Status::BAD_STATE,
                "AllChildrenPresent() after AllChildrenPresent()",
            );
        }
        let child_count = o.tree().get(node_id).map(|p| p.child_count()).unwrap_or(0);
        if child_count < 1 {
            // If this restriction creates a hassle, a non-default per-group bool could allow zero
            // children when a client opts in. For now, a client can add a child that sets empty
            // constraints if it turns out after creating a group that no children are needed.
            return fail_sync(
                &mut *o,
                node_id,
                version,
                &control_handle,
                zx::Status::BAD_STATE,
                "AllChildrenPresent() without any children",
            );
        }
        if let Some(props) = o.tree_mut().get_mut(node_id) {
            if let Some(g) = props.node_state_mut().as_token_group_mut() {
                g.is_all_children_present = true;
            }
        }
    }
    // Drop `control_handle` before `on_dependency_ready` so if initial allocation synchronously
    // fails the tree, `close_server_binding` drops the last server-side channel reference before
    // `AttachNodeTracking` eventpairs close.
    drop(control_handle);
    O::on_dependency_ready(owner);
    RequestOutcome::Continue
}

fn handle_group_closed<O: NodeOwner>(owner: &Rc<RefCell<O>>, node_id: NodeId, status: zx::Status) {
    let _keep_alive = Rc::clone(owner);

    let is_done = {
        let o = owner.borrow();
        let Some(props) = o.tree().get(node_id) else {
            return;
        };
        let Some(group) = props.node_state().as_token_group() else {
            return;
        };
        group.common.is_done
    };

    if !(status == zx::Status::PEER_CLOSED && is_done) {
        // A group seeing anything other than clean `Close()`/`Release()` (`is_done == true`) fails
        // its failure domain (possibly the entire `LogicalBufferCollection` if not isolated by
        // `AttachToken()` or `SetDispensable()`). If a participant needs to close its
        // `BufferCollectionTokenGroup` channel without triggering failure domain failure, it should
        // call `Close()`/`Release()` (after `AllChildrenPresent()`) before closing the channel.
        let (tree_to_fail, msg) = {
            let o = owner.borrow();
            let props = o.tree().get(node_id).expect("node exists");
            let info = &props.client_debug_info;
            let tree_to_fail = o.tree().find_tree_to_fail(node_id);
            let is_root = o.tree().root() == Some(tree_to_fail);
            let msg = if is_root {
                format!(
                    "Group failure causing LogicalBufferCollection failure - status: {status} \
                     client: {}:{}",
                    info.name, info.id
                )
            } else {
                format!(
                    "Group failure causing failure domain sub-tree failure - status: {status} \
                     client: {}:{}",
                    info.name, info.id
                )
            };
            (tree_to_fail, msg)
        };
        log_and_fail_down_from(owner, tree_to_fail, fsysmem2::Error::Unspecified, &msg);
        return;
    }

    // Clean `Close()`/`Release()` after `AllChildrenPresent()`: replace with `OrphanedNode`
    // (preserving `LogicalNodeType::Group` on `NodeProperties`) and run `on_dependency_ready` in
    // case zero connected clients remain.
    emplace_orphaned(owner, node_id);
    O::on_dependency_ready(owner);
}
