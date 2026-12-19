// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! `BufferCollection` implementation (V1 & V2), handling `SetConstraints`,
//! `WaitForAllBuffersAllocated`/`WaitForBuffersAllocated`, `CheckAllBuffersAllocated`,
//! `AttachToken`, `AttachLifetimeTracking`, VMO rights attenuation, and weak VMO vending.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;

use fidl::endpoints::{RequestStream as _, Responder as _, ServerEnd};
#[allow(deprecated)]
use fidl_fuchsia_sysmem::{self as fsysmem, BufferCollectionRequest as CollReqV1};
use fidl_fuchsia_sysmem2 as fsysmem2;
use fidl_fuchsia_sysmem2_internal::{
    self as fsysmem2_internal, ServerBufferCollectionV2Request as CollReqV2,
};
use fuchsia_async as fasync;

use crate::koid_util::get_handle_koids;
use crate::logging::create_unique_name;
use crate::node::{
    CollectionServerEnd, IsAlternateOutcome, NodeCommon, NodeOwner, NodeState, RequestOutcome,
    SharedStream, TokenServerEnd, common_get_node_ref, common_is_alternate_for, emplace_orphaned,
    fail_down_from, fail_sync, handle_attach_node_tracking_v2, handle_get_buffer_collection_id_v2,
    handle_opt_in_to_constraints_oplock_v2, handle_release, handle_set_debug_client_info_v1,
    handle_set_debug_client_info_v2, handle_set_debug_timeout_log_deadline_v1,
    handle_set_debug_timeout_log_deadline_v2, handle_set_name_v1, handle_set_name_v2,
    handle_set_verbose_logging, handle_set_weak_ok_v2, handle_set_weak_v2, handle_sync,
    is_node_done, log_and_fail_down_from, log_and_fail_node, run_node_stream, token,
};
use crate::node_properties::{
    AllocationResult, ConnectionVersion, ErrorPropagationMode, NodeId, NodeProperties,
};
use crate::utils::{is_any_usage, is_none_usage_permit_allocation, is_write_usage};

/// Maximum possible VMO rights granted to any sysmem client.
///
/// Specifies each bit individually (rather than starting from `ZX_DEFAULT_VMO_RIGHTS`) so newly
/// added Zircon rights are never handed out unintentionally. Intentionally omits
/// `ZX_RIGHT_EXECUTE` and `ZX_RIGHT_SIGNAL`.
const MAX_CLIENT_VMO_RIGHTS: zx::Rights = zx::Rights::from_bits_truncate(
    // `ZX_RIGHTS_BASIC` includes `ZX_RIGHT_INSPECT` (required by Starnix when mapping VMOs).
    zx::Rights::BASIC.bits()
        // `ZX_RIGHTS_IO`:
        | zx::Rights::READ.bits()
        | zx::Rights::WRITE.bits()
        // `ZX_RIGHTS_PROPERTY` allows participants to set `ZX_PROP_NAME` for easier memory
        // metrics. Nothing prevents participants from fighting over the name, though the kernel
        // makes each set/get atomic with respect to other set/get calls. This relies on
        // `ZX_RIGHTS_PROPERTY` not implying anything that could be used as an attack vector
        // between processes sharing a VMO.
        | zx::Rights::PROPERTY.bits()
        | zx::Rights::MAP.bits(),
);

#[allow(deprecated)]
enum CollectionControlHandle {
    V1(fsysmem::BufferCollectionControlHandle),
    V2(fsysmem2_internal::ServerBufferCollectionV2ControlHandle),
}

struct PendingLifetimeTracking {
    server_end: zx::EventPair,
    buffers_remaining: u32,
}

#[allow(deprecated)]
struct PendingWaitV1 {
    _trace_scope: Option<fuchsia_trace::AsyncScope>,
    responder: fsysmem::BufferCollectionWaitForBuffersAllocatedResponder,
}

struct PendingWaitV2 {
    _trace_scope: Option<fuchsia_trace::AsyncScope>,
    responder: fsysmem2_internal::ServerBufferCollectionV2WaitForAllBuffersAllocatedResponder,
}

/// Active state of a live `BufferCollection` node.
pub struct CollectionNode {
    pub common: NodeCommon,
    control_handle: Option<CollectionControlHandle>,

    // FIDL protocol enforcement.
    is_set_constraints_seen: bool,
    wait_for_buffers_seen: bool,

    pending_wait_v1: VecDeque<PendingWaitV1>,
    pending_wait_v2: VecDeque<PendingWaitV2>,

    /// Set once `on_buffers_allocated()` runs and retained thereafter.
    logical_allocation_result: Option<AllocationResult>,

    pending_lifetime_tracking: Vec<PendingLifetimeTracking>,
}

impl CollectionNode {
    pub fn ready_for_allocation(&self, has_constraints: bool) -> bool {
        has_constraints
    }

    pub fn node_type_string(&self) -> &'static str {
        "collection"
    }

    pub fn is_v2(&self) -> bool {
        matches!(self.control_handle, Some(CollectionControlHandle::V2(_)))
    }

    pub fn connection_version(&self) -> ConnectionVersion {
        match &self.control_handle {
            Some(CollectionControlHandle::V1(_)) => ConnectionVersion::Version1,
            Some(CollectionControlHandle::V2(_)) => ConnectionVersion::Version2,
            None => ConnectionVersion::NoConnection,
        }
    }

    /// Closes the server binding (sending `epitaph` for V1, or `ZX_ERR_INTERNAL` for V2 since V2
    /// carries structured errors in method responses), drops pending responders, synchronously
    /// closes the `RequestStream` slot (so no channel references linger), and takes the serving
    /// task handle for the caller to drop outside `owner.borrow_mut()`.
    pub fn close_server_binding(&mut self, epitaph: zx::Status) -> Option<fasync::Task<()>> {
        if let Some(ch) = self.control_handle.take() {
            match ch {
                CollectionControlHandle::V1(h) => h.shutdown_with_epitaph(epitaph),
                CollectionControlHandle::V2(h) => h.shutdown_with_epitaph(zx::Status::INTERNAL),
            }
        }
        self.pending_wait_v1.clear();
        self.pending_wait_v2.clear();
        if let Some(slot) = self.common.stream_slot.take() {
            slot.close_stream();
        }
        self.common.task.take()
    }

    /// Initiates asynchronous failure on this collection channel (idempotent).
    fn fail_async_inner(&mut self, error: fsysmem2::Error) {
        let Some(ch) = self.control_handle.take() else {
            return;
        };
        let epitaph = sysmem_version::v1_copy_from_v2_error(error);
        self.common.async_failure_result = Some(epitaph);
        match ch {
            CollectionControlHandle::V1(h) => h.shutdown_with_epitaph(epitaph),
            CollectionControlHandle::V2(h) => h.shutdown_with_epitaph(zx::Status::INTERNAL),
        }
    }
}

/// Converts `TokenNode` at `node_id` into a live `CollectionNode`, applying any queued allocator
/// debug info after all previously queued token messages have been processed.
#[allow(deprecated)]
pub fn bind_shared_collection_internal<O: NodeOwner>(
    owner: &Rc<RefCell<O>>,
    node_id: NodeId,
    server_end: CollectionServerEnd,
) {
    fuchsia_trace::duration!(c"gfx", c"BufferCollection::BufferCollection");
    let _keep_alive = Rc::clone(owner);

    let koids_res = match &server_end {
        CollectionServerEnd::V1(s) => {
            get_handle_koids(s.channel().as_handle_ref(), zx::ObjectType::CHANNEL)
        }
        CollectionServerEnd::V2(s) => {
            get_handle_koids(s.channel().as_handle_ref(), zx::ObjectType::CHANNEL)
        }
    };
    let (server_koid, create_err) = match koids_res {
        Ok(k) => (Some(k.this_end), None),
        Err(status) => (None, Some(status)),
    };

    enum CollectionStream {
        V1(SharedStream<fsysmem::BufferCollectionRequestStream>),
        V2(SharedStream<fsysmem2_internal::ServerBufferCollectionV2RequestStream>),
    }

    let (stream, stream_slot, control_handle) = if create_err.is_none() {
        match server_end {
            CollectionServerEnd::V1(s) => {
                let st = s.into_stream();
                let ch = CollectionControlHandle::V1(st.control_handle());
                let shared = SharedStream::new(st);
                let slot = shared.as_slot();
                (Some(CollectionStream::V1(shared)), Some(slot), Some(ch))
            }
            CollectionServerEnd::V2(s) => {
                // Bind via the wire-identical internal protocol to bypass Rust FIDL's strict
                // `zx::Rights` unknown-bit validation, so raw `uint32` rights attenuation masks
                // (including `0xFFFFFFFF` and `0xFFFFFFFF & ~ZX_RIGHT_WRITE`) are accepted per
                // `fuchsia.sysmem2` documentation.
                let st = ServerEnd::<fsysmem2_internal::ServerBufferCollectionV2Marker>::new(
                    s.into_channel(),
                )
                .into_stream();
                let ch = CollectionControlHandle::V2(st.control_handle());
                let shared = SharedStream::new(st);
                let slot = shared.as_slot();
                (Some(CollectionStream::V2(shared)), Some(slot), Some(ch))
            }
        }
    } else {
        (None, None, None)
    };

    let old_token_state = {
        let mut o = owner.borrow_mut();
        // Apply queued allocator debug info deterministically after all token messages have been
        // drained so it takes priority over the token's debug info. This is desirable because the
        // allocator debug info identifies the participant that called `BindSharedCollection` -
        // typically the current owner of the `BufferCollection` and the client sending
        // `SetConstraints`. If no allocator debug info was queued, the collection inherits
        // whatever debug info was already set on the token.
        let queued_debug_info = o
            .tree_mut()
            .get_mut(node_id)
            .and_then(|p| p.node_state_mut().as_token_mut())
            .and_then(|t| t.take_queued_allocator_client_debug_info());
        if let Some(info) = queued_debug_info {
            if let Some(props) = o.tree_mut().get_mut(node_id) {
                props.client_debug_info = info;
            }
        }

        let inspect_node = o.inspect_node().create_child(create_unique_name("collection-"));
        let mut common = NodeCommon::new(inspect_node, server_koid);
        common.stream_slot = stream_slot;
        let collection = CollectionNode {
            common,
            control_handle,
            is_set_constraints_seen: false,
            wait_for_buffers_seen: false,
            pending_wait_v1: VecDeque::new(),
            pending_wait_v2: VecDeque::new(),
            logical_allocation_result: None,
            pending_lifetime_tracking: Vec::new(),
        };
        let old = o.tree_mut().set_node_state(node_id, NodeState::Collection(collection));
        if let NodeState::Token(ref t) = old {
            if let Some(sk) = t.common.server_koid {
                // Safe even though the token channel is already closed: Zircon koids are never
                // reused during the lifetime of the running system.
                o.untrack_token_koid(sk);
            }
        }
        old
    };
    // Drop the old `TokenNode` (and its task handle) outside `owner.borrow_mut()`.
    drop(old_token_state);

    if let Some(status) = create_err {
        log_and_fail_node(
            owner,
            node_id,
            fsysmem2::Error::Unspecified,
            &format!("collection.create_status() failed - create_status: {status}"),
        );
        return;
    }

    let owner_clone = Rc::clone(owner);
    let task = match stream.expect("stream created when create_err is None") {
        CollectionStream::V1(st) => {
            owner.borrow().spawn_local_task(serve_collection_v1(owner_clone, node_id, st))
        }
        CollectionStream::V2(st) => {
            owner.borrow().spawn_local_task(serve_collection_v2(owner_clone, node_id, st))
        }
    };
    if let Some(props) = owner.borrow_mut().tree_mut().get_mut(node_id) {
        if let Some(c) = props.node_state_mut().as_collection_mut() {
            c.common.task = Some(task);
        }
    }
}

/// Delivers `allocation_result` to the `CollectionNode` at `node_id`, completing any queued
/// `WaitForAllBuffersAllocated`/`WaitForBuffersAllocated` calls and flushing pending lifetime
/// tracking eventpairs.
pub fn on_buffers_allocated<O: NodeOwner>(
    owner: &mut O,
    node_id: NodeId,
    allocation_result: AllocationResult,
) {
    fuchsia_trace::duration!(c"gfx", c"BufferCollection::OnBuffersAllocated");
    {
        let props = owner.tree_mut().get_mut(node_id).expect("node must exist");
        props.set_buffers_logically_allocated();
        let coll = props.node_state_mut().as_collection_mut().expect("node must be collection");
        debug_assert!(coll.logical_allocation_result.is_none());
        coll.logical_allocation_result = Some(allocation_result);
    }
    // Any pending waits are completed here or fail via `fail_async_collection`, which defers
    // teardown via `shutdown_with_epitaph` rather than mutating `NodeTree` mid-broadcast. It is
    // therefore safe for this method to proceed to `maybe_flush_pending_lifetime_tracking` even
    // if `fail_async_collection` was triggered above.
    maybe_complete_wait_for_buffers_allocated(owner, node_id);
    maybe_flush_pending_lifetime_tracking(owner, node_id);
}

#[allow(deprecated)]
async fn serve_collection_v1<O: NodeOwner>(
    owner: Rc<RefCell<O>>,
    node_id: NodeId,
    stream: SharedStream<fsysmem::BufferCollectionRequestStream>,
) {
    let Some(failure_override) = run_node_stream(
        &owner,
        node_id,
        &stream,
        "BufferCollection V1",
        handle_collection_request_v1,
        |state| state.as_collection().map(|c| c.common.async_failure_result),
    )
    .await
    else {
        return;
    };
    finish_collection_stream(&owner, node_id, failure_override);
}

async fn serve_collection_v2<O: NodeOwner>(
    owner: Rc<RefCell<O>>,
    node_id: NodeId,
    stream: SharedStream<fsysmem2_internal::ServerBufferCollectionV2RequestStream>,
) {
    let Some(failure_override) = run_node_stream(
        &owner,
        node_id,
        &stream,
        "BufferCollection V2",
        handle_collection_request_v2,
        |state| state.as_collection().map(|c| c.common.async_failure_result),
    )
    .await
    else {
        return;
    };
    finish_collection_stream(&owner, node_id, failure_override);
}

fn finish_collection_stream<O: NodeOwner>(
    owner: &Rc<RefCell<O>>,
    node_id: NodeId,
    failure_override: Option<zx::Status>,
) {
    let status = {
        let mut o = owner.borrow_mut();
        let Some(props) = o.tree_mut().get_mut(node_id) else {
            return;
        };
        let Some(coll) = props.node_state_mut().as_collection_mut() else {
            return;
        };
        coll.control_handle = None;
        coll.common.stream_slot = None;
        failure_override.or(coll.common.async_failure_result).unwrap_or(zx::Status::PEER_CLOSED)
    };
    handle_collection_closed(owner, node_id, status);
}

#[allow(deprecated)]
fn handle_collection_request_v1<O: NodeOwner>(
    owner: &Rc<RefCell<O>>,
    node_id: NodeId,
    req: CollReqV1,
) -> RequestOutcome {
    match req {
        CollReqV1::Sync { responder } => {
            let mut o = owner.borrow_mut();
            handle_sync(&mut *o, node_id, ConnectionVersion::Version1, responder, |r| r.send())
        }
        CollReqV1::Close { control_handle } => handle_release(
            &mut *owner.borrow_mut(),
            node_id,
            ConnectionVersion::Version1,
            &control_handle,
        ),
        CollReqV1::GetNodeRef { responder } => {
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
        CollReqV1::IsAlternateFor { node_ref, responder } => {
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
        CollReqV1::SetName { priority, name, control_handle } => {
            handle_set_name_v1(&mut *owner.borrow_mut(), node_id, priority, name, &control_handle)
        }
        CollReqV1::SetDebugClientInfo { name, id, control_handle } => {
            handle_set_debug_client_info_v1(
                &mut *owner.borrow_mut(),
                node_id,
                name,
                id,
                &control_handle,
            )
        }
        CollReqV1::SetDebugTimeoutLogDeadline { deadline, control_handle } => {
            handle_set_debug_timeout_log_deadline_v1(
                &mut *owner.borrow_mut(),
                node_id,
                deadline,
                &control_handle,
            )
        }
        CollReqV1::SetVerboseLogging { control_handle } => handle_set_verbose_logging(
            &mut *owner.borrow_mut(),
            node_id,
            ConnectionVersion::Version1,
            &control_handle,
        ),
        CollReqV1::SetConstraints { has_constraints, constraints, control_handle } => {
            fuchsia_trace::duration!(c"gfx", c"BufferCollection::V1::SetConstraints");
            {
                let mut o = owner.borrow_mut();
                if let Err(outcome) = common_set_constraints_stage1(
                    &mut *o,
                    node_id,
                    ConnectionVersion::Version1,
                    &control_handle,
                ) {
                    return outcome;
                }
                let v1_opt = if has_constraints { Some(&constraints) } else { None };
                let v2_constraints =
                    match sysmem_version::v2_copy_from_v1_buffer_collection_constraints(v1_opt) {
                        Ok(c) => c,
                        Err(_) => {
                            return fail_sync_collection(
                                &mut *o,
                                node_id,
                                ConnectionVersion::Version1,
                                &control_handle,
                                fsysmem2::Error::ProtocolDeviation,
                                "V2CopyFromV1BufferCollectionConstraints() failed",
                            );
                        }
                    };
                o.tree_mut()
                    .get_mut(node_id)
                    .expect("node exists")
                    .set_buffer_collection_constraints(v2_constraints);
                if o.is_verbose_logging() {
                    o.log_client_info(Some(node_id), "BufferCollection::V1::SetConstraints()");
                    o.log_constraints(node_id);
                }
            }
            drop(control_handle);
            // `LogicalBufferCollection` will inspect constraints when ready, possibly during this
            // call if this was the last participant. Allocation failure may synchronously fail and
            // remove `node_id` from `NodeTree` (which is why this runs outside
            // `owner.borrow_mut()`, and why `run_node_stream` re-checks `tree.get(node_id)` on
            // `RequestOutcome::Continue`).
            O::on_dependency_ready(owner);
            RequestOutcome::Continue
        }
        CollReqV1::WaitForBuffersAllocated { responder } => {
            fuchsia_trace::duration!(c"gfx", c"BufferCollection::V1::WaitForBuffersAllocated");
            let mut o = owner.borrow_mut();
            let trace_scope = match common_wait_stage1(
                &mut *o,
                node_id,
                ConnectionVersion::Version1,
                false,
                responder.control_handle(),
            ) {
                Ok(scope) => scope,
                Err(outcome) => return outcome,
            };
            o.tree_mut()
                .get_mut(node_id)
                .expect("node exists")
                .node_state_mut()
                .as_collection_mut()
                .expect("collection")
                .pending_wait_v1
                .push_back(PendingWaitV1 { _trace_scope: trace_scope, responder });
            // Allocation is a one-shot (once done, remains done) and may already be complete, in
            // which case this immediately replies to the pending wait.
            maybe_complete_wait_for_buffers_allocated(&mut *o, node_id);
            RequestOutcome::Continue
        }
        CollReqV1::CheckBuffersAllocated { responder } => {
            let mut o = owner.borrow_mut();
            match common_check_stage1(
                &mut *o,
                node_id,
                ConnectionVersion::Version1,
                responder.control_handle(),
            ) {
                Ok(None) => {
                    let _ = responder.send(zx::sys::ZX_OK);
                    RequestOutcome::Continue
                }
                Ok(Some(err)) => {
                    let _ = responder.send(sysmem_version::v1_copy_from_v2_error(err).into_raw());
                    RequestOutcome::Continue
                }
                Err(outcome) => outcome,
            }
        }
        CollReqV1::AttachToken { rights_attenuation_mask, token_request, control_handle } => {
            fuchsia_trace::duration!(c"gfx", c"BufferCollection::V1::AttachToken");
            let child_id = {
                let mut o = owner.borrow_mut();
                match common_attach_token_stage1(
                    &mut *o,
                    node_id,
                    ConnectionVersion::Version1,
                    rights_attenuation_mask,
                    &control_handle,
                ) {
                    Ok(id) => id,
                    Err(outcome) => return outcome,
                }
            };
            token::create_token(owner, child_id, TokenServerEnd::V1(token_request));
            RequestOutcome::Continue
        }
        CollReqV1::AttachLifetimeTracking { server_end, buffers_remaining, control_handle } => {
            common_attach_lifetime_tracking(
                &mut *owner.borrow_mut(),
                node_id,
                ConnectionVersion::Version1,
                server_end,
                buffers_remaining,
                &control_handle,
            )
        }
    }
}

fn handle_collection_request_v2<O: NodeOwner>(
    owner: &Rc<RefCell<O>>,
    node_id: NodeId,
    req: CollReqV2,
) -> RequestOutcome {
    match req {
        CollReqV2::Sync { responder } => {
            let mut o = owner.borrow_mut();
            handle_sync(&mut *o, node_id, ConnectionVersion::Version2, responder, |r| r.send())
        }
        CollReqV2::Release { control_handle } => handle_release(
            &mut *owner.borrow_mut(),
            node_id,
            ConnectionVersion::Version2,
            &control_handle,
        ),
        CollReqV2::GetNodeRef { responder } => {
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
        CollReqV2::IsAlternateFor { payload, responder } => {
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
        CollReqV2::GetBufferCollectionId { responder } => {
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
        CollReqV2::SetName { payload, control_handle } => handle_set_name_v2(
            &mut *owner.borrow_mut(),
            node_id,
            payload.priority,
            payload.name,
            &control_handle,
        ),
        CollReqV2::SetDebugClientInfo { payload, control_handle } => {
            handle_set_debug_client_info_v2(
                &mut *owner.borrow_mut(),
                node_id,
                payload.name,
                payload.id,
                &control_handle,
            )
        }
        CollReqV2::SetDebugTimeoutLogDeadline { payload, control_handle } => {
            handle_set_debug_timeout_log_deadline_v2(
                &mut *owner.borrow_mut(),
                node_id,
                payload.deadline,
                &control_handle,
            )
        }
        CollReqV2::SetVerboseLogging { control_handle } => handle_set_verbose_logging(
            &mut *owner.borrow_mut(),
            node_id,
            ConnectionVersion::Version2,
            &control_handle,
        ),
        CollReqV2::SetWeak { control_handle } => {
            let (outcome, hit_zero) =
                handle_set_weak_v2(&mut *owner.borrow_mut(), node_id, &control_handle);
            if hit_zero {
                O::on_strong_node_count_zero(owner);
            }
            outcome
        }
        CollReqV2::SetWeakOk { payload, control_handle } => {
            let mut o = owner.borrow_mut();
            let wait_seen = o
                .tree()
                .get(node_id)
                .and_then(|p| p.node_state().as_collection())
                .is_some_and(|c| c.wait_for_buffers_seen);
            if wait_seen {
                return fail_sync_collection(
                    &mut *o,
                    node_id,
                    ConnectionVersion::Version2,
                    &control_handle,
                    fsysmem2::Error::ProtocolDeviation,
                    "SetWeakOk() after WaitForAllBuffersAllocated()",
                );
            }
            handle_set_weak_ok_v2(&mut *o, node_id, payload.for_child_nodes_also, &control_handle)
        }
        CollReqV2::AttachNodeTracking { payload, control_handle } => {
            handle_attach_node_tracking_v2(
                &mut *owner.borrow_mut(),
                node_id,
                payload.server_end,
                &control_handle,
            )
        }
        CollReqV2::OptInToConstraintsOplock { payload, control_handle } => {
            handle_opt_in_to_constraints_oplock_v2(
                &mut *owner.borrow_mut(),
                node_id,
                payload.server_end,
                &control_handle,
            )
        }
        CollReqV2::SetConstraints { payload, control_handle } => {
            fuchsia_trace::duration!(c"gfx", c"BufferCollection::V2::SetConstraints");
            {
                let mut o = owner.borrow_mut();
                if let Err(outcome) = common_set_constraints_stage1(
                    &mut *o,
                    node_id,
                    ConnectionVersion::Version2,
                    &control_handle,
                ) {
                    return outcome;
                }
                if let Some(must_match_vmo) = payload.must_match_vmo {
                    // Convert `must_match_vmo` to `SingleBufferSettings` immediately (without
                    // requiring clients to know every field of `SingleBufferSettings`) and drop
                    // the VMO handle right after, avoiding both holding the VMO open longer than
                    // necessary and delaying conversion errors.
                    let settings = resolve_must_match_vmo(&*o, node_id, must_match_vmo);
                    let Some(settings) = settings else {
                        return fail_sync_collection(
                            &mut *o,
                            node_id,
                            ConnectionVersion::Version2,
                            &control_handle,
                            fsysmem2::Error::ProtocolDeviation,
                            "protocol violation involving must_match_vmo (see above)",
                        );
                    };
                    o.tree_mut()
                        .get_mut(node_id)
                        .expect("node exists")
                        .set_must_match_settings(settings);
                }
                // Normalize absent constraints to an empty table (semantically equivalent).
                let local_constraints = payload.constraints.unwrap_or_default();
                o.tree_mut()
                    .get_mut(node_id)
                    .expect("node exists")
                    .set_buffer_collection_constraints(local_constraints);
                if o.is_verbose_logging() {
                    o.log_client_info(Some(node_id), "BufferCollection::V2::SetConstraints()");
                    o.log_constraints(node_id);
                }
            }
            drop(control_handle);
            // `LogicalBufferCollection` will inspect constraints when ready, possibly during this
            // call if this was the last participant. Allocation failure may synchronously fail and
            // remove `node_id` from `NodeTree` (which is why this runs outside
            // `owner.borrow_mut()`, and why `run_node_stream` re-checks `tree.get(node_id)` on
            // `RequestOutcome::Continue`).
            O::on_dependency_ready(owner);
            RequestOutcome::Continue
        }
        CollReqV2::WaitForAllBuffersAllocated { responder } => {
            fuchsia_trace::duration!(c"gfx", c"BufferCollection::V2::WaitForAllBuffersAllocated");
            let mut o = owner.borrow_mut();
            let trace_scope = match common_wait_stage1(
                &mut *o,
                node_id,
                ConnectionVersion::Version2,
                true,
                responder.control_handle(),
            ) {
                Ok(scope) => scope,
                Err(outcome) => return outcome,
            };
            o.tree_mut()
                .get_mut(node_id)
                .expect("node exists")
                .node_state_mut()
                .as_collection_mut()
                .expect("collection")
                .pending_wait_v2
                .push_back(PendingWaitV2 { _trace_scope: trace_scope, responder });
            // Allocation is a one-shot (once done, remains done) and may already be complete, in
            // which case this immediately replies to the pending wait.
            maybe_complete_wait_for_buffers_allocated(&mut *o, node_id);
            RequestOutcome::Continue
        }
        CollReqV2::CheckAllBuffersAllocated { responder } => {
            let mut o = owner.borrow_mut();
            match common_check_stage1(
                &mut *o,
                node_id,
                ConnectionVersion::Version2,
                responder.control_handle(),
            ) {
                Ok(None) => {
                    let _ = responder.send(Ok(()));
                    RequestOutcome::Continue
                }
                Ok(Some(err)) => {
                    let _ = responder.send(Err(err));
                    RequestOutcome::Continue
                }
                Err(outcome) => outcome,
            }
        }
        CollReqV2::AttachToken { payload, control_handle } => {
            fuchsia_trace::duration!(c"gfx", c"BufferCollection::V2::AttachToken");
            let (child_id, token_request) = {
                let mut o = owner.borrow_mut();
                let Some(mask) = payload.rights_attenuation_mask else {
                    return fail_sync_collection(
                        &mut *o,
                        node_id,
                        ConnectionVersion::Version2,
                        &control_handle,
                        fsysmem2::Error::ProtocolDeviation,
                        "V2::AttachToken() requires rights_attenuation_mask set",
                    );
                };
                let Some(token_request) = payload.token_request else {
                    return fail_sync_collection(
                        &mut *o,
                        node_id,
                        ConnectionVersion::Version2,
                        &control_handle,
                        fsysmem2::Error::ProtocolDeviation,
                        "V2::AttachToken() requires token_request set",
                    );
                };
                match common_attach_token_stage1(
                    &mut *o,
                    node_id,
                    ConnectionVersion::Version2,
                    mask,
                    &control_handle,
                ) {
                    Ok(id) => (id, token_request),
                    Err(outcome) => return outcome,
                }
            };
            token::create_token(owner, child_id, TokenServerEnd::V2(token_request));
            RequestOutcome::Continue
        }
        CollReqV2::AttachLifetimeTracking { payload, control_handle } => {
            let mut o = owner.borrow_mut();
            let Some(server_end) = payload.server_end else {
                return fail_sync_collection(
                    &mut *o,
                    node_id,
                    ConnectionVersion::Version2,
                    &control_handle,
                    fsysmem2::Error::ProtocolDeviation,
                    "AttachLifetimeTracking() requires server_end set",
                );
            };
            let Some(buffers_remaining) = payload.buffers_remaining else {
                return fail_sync_collection(
                    &mut *o,
                    node_id,
                    ConnectionVersion::Version2,
                    &control_handle,
                    fsysmem2::Error::ProtocolDeviation,
                    "AttachLifetimeTracking() requires buffers_remaining set",
                );
            };
            common_attach_lifetime_tracking(
                &mut *o,
                node_id,
                ConnectionVersion::Version2,
                server_end,
                buffers_remaining,
                &control_handle,
            )
        }
        CollReqV2::AttachCachedSubtree { payload, control_handle } => {
            fuchsia_trace::duration!(c"gfx", c"BufferCollection::AttachCachedSubtree");
            let oplock = {
                let mut o = owner.borrow_mut();
                if is_node_done(&*o, node_id) {
                    return fail_sync_collection(
                        &mut *o,
                        node_id,
                        ConnectionVersion::Version2,
                        &control_handle,
                        fsysmem2::Error::ProtocolDeviation,
                        "BufferCollection::AttachCachedSubtree() attempted when is_done_",
                    );
                }
                let is_set_constraints_seen = o
                    .tree()
                    .get(node_id)
                    .and_then(|p| p.node_state().as_collection())
                    .is_some_and(|c| c.is_set_constraints_seen);
                if is_set_constraints_seen {
                    return fail_sync_collection(
                        &mut *o,
                        node_id,
                        ConnectionVersion::Version2,
                        &control_handle,
                        fsysmem2::Error::ProtocolDeviation,
                        "BufferCollection::AttachCachedSubtree() after SetConstraints()",
                    );
                }
                let Some(oplock) = payload.oplock else {
                    return fail_sync_collection(
                        &mut *o,
                        node_id,
                        ConnectionVersion::Version2,
                        &control_handle,
                        fsysmem2::Error::ProtocolDeviation,
                        "AttachCachedSubtree() requires oplock set",
                    );
                };
                oplock
            };
            // Drop `control_handle` before `attach_cached_subtree` so synchronous failure inside
            // `fail_down_from` closes the `BufferCollection` server channel strictly before
            // `AttachNodeTracking` eventpairs assert `ZX_EVENTPAIR_PEER_CLOSED`.
            drop(control_handle);
            O::attach_cached_subtree(owner, node_id, oplock);
            RequestOutcome::Continue
        }
        CollReqV2::_UnknownMethod { ordinal, control_handle, .. } => fail_sync_collection(
            &mut *owner.borrow_mut(),
            node_id,
            ConnectionVersion::Version2,
            &control_handle,
            fsysmem2::Error::ProtocolDeviation,
            &format!("BufferCollection unknown method - ordinal: {ordinal:#x}"),
        ),
    }
}

/// Fails a collection synchronously inside a FIDL request handler that has a completer / control
/// handle; must be used instead of `fail_async_collection` in request handlers.
fn fail_sync_collection<O: NodeOwner>(
    owner: &mut O,
    node_id: NodeId,
    version: ConnectionVersion,
    control_handle: &impl fidl::endpoints::ControlHandle,
    error: fsysmem2::Error,
    msg: &str,
) -> RequestOutcome {
    let status = sysmem_version::v1_copy_from_v2_error(error);
    fail_sync(owner, node_id, version, control_handle, status, msg)
}

/// Initiates asynchronous failure on a collection via `shutdown_with_epitaph`, deferring tree
/// removal to the serving task's close handler so callers like `on_buffers_allocated` can safely
/// continue without mutating `NodeTree` mid-broadcast.
fn fail_async_collection<O: NodeOwner>(
    owner: &mut O,
    node_id: NodeId,
    error: fsysmem2::Error,
    msg: &str,
) {
    owner.log_client_error(Some(node_id), msg);
    if let Some(props) = owner.tree_mut().get_mut(node_id) {
        if let Some(coll) = props.node_state_mut().as_collection_mut() {
            coll.fail_async_inner(error);
        }
    }
}

fn common_set_constraints_stage1<O: NodeOwner>(
    owner: &mut O,
    node_id: NodeId,
    version: ConnectionVersion,
    control_handle: &impl fidl::endpoints::ControlHandle,
) -> Result<(), RequestOutcome> {
    let already_seen = owner
        .tree()
        .get(node_id)
        .and_then(|p| p.node_state().as_collection())
        .is_some_and(|c| c.is_set_constraints_seen);
    if already_seen {
        return Err(fail_sync_collection(
            owner,
            node_id,
            version,
            control_handle,
            fsysmem2::Error::ProtocolDeviation,
            "2nd SetConstraints() causes failure.",
        ));
    }
    if let Some(props) = owner.tree_mut().get_mut(node_id) {
        if let Some(coll) = props.node_state_mut().as_collection_mut() {
            coll.is_set_constraints_seen = true;
        }
    }
    if is_node_done(owner, node_id) {
        return Err(fail_sync_collection(
            owner,
            node_id,
            version,
            control_handle,
            fsysmem2::Error::ProtocolDeviation,
            "SetConstraints() when already is_done_",
        ));
    }
    debug_assert!(!owner.tree().get(node_id).expect("node exists").has_constraints());
    Ok(())
}

fn resolve_must_match_vmo<O: NodeOwner>(
    owner: &O,
    node_id: NodeId,
    must_match_vmo: zx::Vmo,
) -> Option<fsysmem2::SingleBufferSettings> {
    let Ok(info) = must_match_vmo.basic_info() else {
        // No rights are required for `ZX_INFO_HANDLE_BASIC`, so this should not happen.
        owner
            .log_client_error(Some(node_id), "must_match_vmo.get_info failed - protocol deviation");
        return None;
    };
    // Likely redundant with FIDL decoding; checked defensively.
    if info.object_type != zx::ObjectType::VMO {
        owner.log_client_error(
            Some(node_id),
            "must_match_vmo requires VMO handle - protocol deviation",
        );
        return None;
    }
    // `must_match_vmo` MUST stay alive across `find_must_match_settings`: holding the VMO handle
    // guarantees sysmem has not untracked the buffer yet (if sysmem-provided) and that the source
    // collection has finished populating its `SingleBufferSettings`. Because `owner.borrow_mut()`
    // is held by the caller, `find_must_match_settings` must handle a `must_match_vmo` from the
    // same collection without re-borrowing `owner`.
    let result = owner.find_must_match_settings(info.koid);
    if result.is_none() {
        // Clients must pass a sysmem-provided VMO here; if a client needs to check first, see
        // `Allocator.GetVmoInfo`.
        owner.log_client_error(Some(node_id), "not a sysmem-provided VMO - protocol deviation");
    }
    // `must_match_vmo` drops here immediately after settings have been cloned.
    result
}

fn common_wait_stage1<O: NodeOwner>(
    owner: &mut O,
    node_id: NodeId,
    version: ConnectionVersion,
    enforce_set_constraints_before_wait: bool,
    control_handle: &impl fidl::endpoints::ControlHandle,
) -> Result<Option<fuchsia_trace::AsyncScope>, RequestOutcome> {
    if is_node_done(owner, node_id) {
        return Err(fail_sync_collection(
            owner,
            node_id,
            version,
            control_handle,
            fsysmem2::Error::ProtocolDeviation,
            "BufferCollection::WaitForAllBuffersAllocated() when already is_done_",
        ));
    }
    let is_set_constraints_seen = owner
        .tree()
        .get(node_id)
        .and_then(|p| p.node_state().as_collection())
        .is_some_and(|c| c.is_set_constraints_seen);
    if !is_set_constraints_seen {
        if enforce_set_constraints_before_wait {
            // Enforced for sysmem2, but not for sysmem(1) due to a legacy missing check in
            // sysmem1.
            owner.log_client_error(
                Some(node_id),
                "#############################################################################################",
            );
            return Err(fail_sync_collection(
                owner,
                node_id,
                version,
                control_handle,
                fsysmem2::Error::ProtocolDeviation,
                "WaitForAllBuffersAllocated before SetConstraints not permitted (in sysmem2)",
            ));
        } else {
            // TODO(https://fxbug.dev/301844809): The referenced bug tracks the known client(s)
            // that trigger this log output. Currently this logs at INFO to avoid noisy test runs.
            owner.log_client_info(
                Some(node_id),
                "#############################################################################################",
            );
            owner.log_client_info(
                Some(node_id),
                "WaitForAllBuffersAllocated before SetConstraints not permitted in sysmem2; please fix client.",
            );
            owner.log_client_info(
                Some(node_id),
                "WaitForAllBuffersAllocated before SetConstraints - allowing because this channel is sysmem(1)",
            );
            owner.log_client_info(
                Some(node_id),
                "#############################################################################################",
            );
        }
    }
    let (is_weak, is_weak_ok) = {
        let props = owner.tree().get(node_id).expect("node exists");
        (props.is_weak(), props.is_weak_ok())
    };
    if !is_weak_ok && is_weak {
        // If this failure happens, the client should make sure to also pay attention to
        // `close_weak_asap` `ZX_EVENTPAIR_PEER_CLOSED`, in addition to sending `SetWeakOk()`.
        return Err(fail_sync_collection(
            owner,
            node_id,
            version,
            control_handle,
            fsysmem2::Error::ProtocolDeviation,
            "weak BufferCollection needs SetWeakOk before WaitForAllBuffersAllocated",
        ));
    }
    if let Some(props) = owner.tree_mut().get_mut(node_id) {
        if let Some(coll) = props.node_state_mut().as_collection_mut() {
            coll.wait_for_buffers_seen = true;
        }
    }
    let trace_scope = fuchsia_trace::async_enter!(
        fuchsia_trace::Id::new(),
        c"gfx",
        c"BufferCollection::WaitForAllBuffersAllocated async"
    );
    Ok(trace_scope)
}

fn common_check_stage1<O: NodeOwner>(
    owner: &mut O,
    node_id: NodeId,
    version: ConnectionVersion,
    control_handle: &impl fidl::endpoints::ControlHandle,
) -> Result<Option<fsysmem2::Error>, RequestOutcome> {
    if is_node_done(owner, node_id) {
        return Err(fail_sync_collection(
            owner,
            node_id,
            version,
            control_handle,
            fsysmem2::Error::ProtocolDeviation,
            "BufferCollection::CheckBuffersAllocated() when already is_done_",
        ));
    }
    let res = owner
        .tree()
        .get(node_id)
        .and_then(|p| p.node_state().as_collection())
        .and_then(|c| c.logical_allocation_result.as_ref());
    match res {
        None => Ok(Some(fsysmem2::Error::Pending)),
        Some(AllocationResult::Ok(_)) => Ok(None),
        Some(AllocationResult::Err(err)) => Ok(Some(*err)),
    }
}

fn common_attach_token_stage1<O: NodeOwner>(
    owner: &mut O,
    node_id: NodeId,
    version: ConnectionVersion,
    rights_attenuation_mask: u32,
    control_handle: &impl fidl::endpoints::ControlHandle,
) -> Result<NodeId, RequestOutcome> {
    if is_node_done(owner, node_id) {
        return Err(fail_sync_collection(
            owner,
            node_id,
            version,
            control_handle,
            fsysmem2::Error::ProtocolDeviation,
            "BufferCollection::AttachToken() attempted when is_done_",
        ));
    }
    if rights_attenuation_mask == 0 {
        return Err(fail_sync_collection(
            owner,
            node_id,
            version,
            control_handle,
            fsysmem2::Error::ProtocolDeviation,
            "rights_attenuation_mask of 0 is forbidden",
        ));
    }
    // Rejecting `AttachToken` on a weak collection guarantees the child created by `new_child`
    // below starts strong (not weak); any later `SetWeak` on a descendant is rejected by a
    // separate check. If weak `AttachToken` is needed in a real scenario, please reach out.
    if owner.tree().get(node_id).is_some_and(|p| p.is_weak()) {
        return Err(fail_sync_collection(
            owner,
            node_id,
            version,
            control_handle,
            fsysmem2::Error::ProtocolDeviation,
            "AttachToken on weak collection not (yet?) supported",
        ));
    }
    if owner
        .tree()
        .get(node_id)
        .and_then(|p| p.node_state().as_collection())
        .is_some_and(|c| matches!(c.logical_allocation_result, Some(AllocationResult::Err(_))))
    {
        return Err(fail_sync_collection(
            owner,
            node_id,
            version,
            control_handle,
            fsysmem2::Error::ProtocolDeviation,
            "AttachToken on failed collection not permitted",
        ));
    }

    let child_id = owner.tree_mut().new_child(node_id);
    {
        let child = owner.tree_mut().get_mut(child_id).expect("child exists");
        // `AttachToken()` subtrees are isolated (`DoNotPropagate`) and must not inherit
        // speculative oplocks from their parent.
        child.clear_speculative_oplocks();
        // These defaults can be overridden by `Allocator.SetDebugClientInfo()` called before
        // `BindSharedCollection()`, and otherwise help clarify where the attached token /
        // `BufferCollection` channel came from.
        if !child.client_debug_info.name.is_empty() {
            child.client_debug_info.name =
                format!("{} then AttachToken()", child.client_debug_info.name);
        } else {
            child.client_debug_info.name = "from AttachToken()".to_string();
        }
        child.attenuate_rights(rights_attenuation_mask);
        // All `AttachToken()` tokens start with `ErrorPropagationMode::DoNotPropagate`.
        child.error_propagation_mode = ErrorPropagationMode::DoNotPropagate;
    }
    Ok(child_id)
}

fn common_attach_lifetime_tracking<O: NodeOwner>(
    owner: &mut O,
    node_id: NodeId,
    version: ConnectionVersion,
    server_end: zx::EventPair,
    buffers_remaining: u32,
    control_handle: &impl fidl::endpoints::ControlHandle,
) -> RequestOutcome {
    fuchsia_trace::duration!(c"gfx", c"BufferCollection::AttachLifetimeTracking");
    if is_node_done(owner, node_id) {
        return fail_sync_collection(
            owner,
            node_id,
            version,
            control_handle,
            fsysmem2::Error::ProtocolDeviation,
            "BufferCollection::AttachLifetimeTracking() attempted when is_done_",
        );
    }
    if let Some(props) = owner.tree_mut().get_mut(node_id) {
        if let Some(coll) = props.node_state_mut().as_collection_mut() {
            coll.pending_lifetime_tracking
                .push(PendingLifetimeTracking { server_end, buffers_remaining });
        }
    }
    maybe_flush_pending_lifetime_tracking(owner, node_id);
    RequestOutcome::Continue
}

/// Computes the usage-based rights attenuation mask for `props`.
///
/// Assumes read and map are required by all participants with any usage; only `ZX_RIGHT_WRITE` is
/// gated by `is_write_usage`.
fn get_usage_based_rights_attenuation(props: &NodeProperties) -> u32 {
    let constraints =
        props.buffer_collection_constraints().expect("constraints must be set before sending VMOs");
    let mut result = u32::MAX;
    if constraints.usage.as_ref().is_none_or(|u| !is_write_usage(u)) {
        result &= !zx::Rights::WRITE.bits();
    }
    result
}

/// Computes the effective client VMO rights for `props`:
/// `MAX_CLIENT_VMO_RIGHTS & usage_rights & rights_attenuation_mask`.
fn get_client_vmo_rights(props: &NodeProperties) -> zx::Rights {
    let bits = MAX_CLIENT_VMO_RIGHTS.bits()
        & get_usage_based_rights_attenuation(props)
        & props.rights_attenuation_mask;
    zx::Rights::from_bits_truncate(bits)
}

fn clone_result_for_sending_v2<O: NodeOwner>(
    owner: &mut O,
    node_id: NodeId,
    info_rc: &Rc<RefCell<fsysmem2::BufferCollectionInfo>>,
) -> Result<fsysmem2::BufferCollectionInfo, ()> {
    fuchsia_trace::duration!(c"gfx", c"BufferCollection::CloneResultForSendingV2");
    let (client_rights, is_usage, is_weak, debug_info) = {
        let props = owner.tree().get(node_id).expect("node exists");
        let constraints =
            props.buffer_collection_constraints().expect("constraints must exist for collection");
        // Provide VMOs if there is any real usage or `IsNoneUsagePermitAllocation`.
        let is_usage = constraints
            .usage
            .as_ref()
            .is_some_and(|u| is_any_usage(u) || is_none_usage_permit_allocation(u));
        let is_weak = props.is_weak();
        let client_rights = get_client_vmo_rights(props);
        let debug_info = (is_weak && is_usage && !client_rights.is_empty())
            .then(|| props.client_debug_info.clone());
        (client_rights, is_usage, is_weak, debug_info)
    };

    // By passing empty rights when `!is_usage || is_weak`, `v2_clone_buffer_collection_info` skips
    // duplicating strong VMO handles (weak VMOs are populated per buffer below).
    let vmo_rights_mask = if !is_usage || is_weak { zx::Rights::empty() } else { client_rights };

    let mut v2_b = {
        let info = info_rc.borrow();
        #[cfg(debug_assertions)]
        if !is_weak {
            if let Some(buffers) = &info.buffers {
                for buf in buffers {
                    debug_assert!(
                        buf.vmo.as_ref().is_some_and(|v| !v.is_invalid()),
                        "non-weak collection must hold valid strong VMOs"
                    );
                }
            }
        }
        match sysmem_version::v2_clone_buffer_collection_info(&info, vmo_rights_mask) {
            Ok(b) => b,
            Err(status) => {
                fail_async_collection(
                    owner,
                    node_id,
                    fsysmem2::Error::Unspecified,
                    &format!(
                        "CloneResultForSendingV2() V2CloneBufferCollectionInfo() failed - status: {status}"
                    ),
                );
                return Err(());
            }
        }
    };

    if is_weak {
        for (buffer_index, vmo_buffer) in v2_b.buffers.as_mut().into_iter().flatten().enumerate() {
            let buffer_index_u32 = u32::try_from(buffer_index).expect("buffer index fits u32");
            if let Some(ref info) = debug_info {
                // If zero strong VMO handles remain, `create_weak_vmo` returns `Ok(None)`
                // (expected success with no VMO handle, not an error).
                match owner.create_weak_vmo(buffer_index_u32, info) {
                    Ok(Some(vmo)) => {
                        // Attenuate rights in-place (`vmo` is freshly created and owned by value)
                        // rather than duplicating + dropping both `vmo` and `close_weak_asap`.
                        match vmo
                            .basic_info()
                            .and_then(|bi| vmo.replace_handle(bi.rights & client_rights))
                        {
                            Ok(attenuated) => vmo_buffer.vmo = Some(attenuated),
                            Err(_) => {
                                fail_async_collection(
                                    owner,
                                    node_id,
                                    fsysmem2::Error::Unspecified,
                                    "replace_handle on weak VMO failed",
                                );
                                return Err(());
                            }
                        }
                    }
                    Ok(None) => vmo_buffer.vmo = None,
                    Err(_) => {
                        fail_async_collection(
                            owner,
                            node_id,
                            fsysmem2::Error::Unspecified,
                            "CreateWeakVmo() failed",
                        );
                        return Err(());
                    }
                }
            } else {
                debug_assert!(vmo_buffer.vmo.is_none());
            }

            // If zero strong VMO handles remain, `dup_close_weak_asap_client_end` similarly
            // returns `Ok(None)` (expected success with no eventpair).
            match owner.dup_close_weak_asap_client_end(buffer_index_u32) {
                Ok(maybe_ep) => vmo_buffer.close_weak_asap = maybe_ep,
                Err(_) => {
                    fail_async_collection(
                        owner,
                        node_id,
                        fsysmem2::Error::Unspecified,
                        "DupCloseWeakAsapClientEnd() failed",
                    );
                    return Err(());
                }
            }
            // Whenever a weak VMO handle is provided, `close_weak_asap` must also be provided so
            // the client knows when to close its weak VMO handle promptly.
            debug_assert!(vmo_buffer.vmo.is_none() || vmo_buffer.close_weak_asap.is_some());
        }
    }

    Ok(v2_b)
}

#[allow(deprecated)]
fn clone_result_for_sending_v1<O: NodeOwner>(
    owner: &mut O,
    node_id: NodeId,
    info_rc: &Rc<RefCell<fsysmem2::BufferCollectionInfo>>,
) -> Result<fsysmem::BufferCollectionInfo2, ()> {
    let disallow_v1_weak = {
        let props = owner.tree().get(node_id).expect("node exists");
        props.is_weak() && !props.is_weak_ok_from_parent()
    };
    if disallow_v1_weak {
        // Setting `SetWeakOk(for_child_nodes_also: true)` on a V2 token and then binding *that
        // same node* as a V1 `BufferCollection` is disallowed. Only a strict *ancestor* V2 node
        // propagates `is_weak_ok_from_parent = true`, because that ancestor V2 client monitors
        // `close_weak_asap` and instructs the V1 descendant to close its VMOs. (To avoid this,
        // migrate to sysmem2 - a V1 token `ClientEnd` can be used directly as a V2 token.)
        fail_async_collection(
            owner,
            node_id,
            fsysmem2::Error::ProtocolDeviation,
            "sysmem v1 can't do weak unless for_child_nodes_also=true from _ancestor_ v2 node",
        );
        return Err(());
    }
    let v2 = clone_result_for_sending_v2(owner, node_id, info_rc)?;
    match sysmem_version::v1_move_from_v2_buffer_collection_info(v2) {
        Ok(v1) => Ok(v1),
        Err(_) => {
            fail_async_collection(
                owner,
                node_id,
                fsysmem2::Error::ProtocolDeviation,
                "CloneResultForSendingV1() V1MoveFromV2BufferCollectionInfo() failed",
            );
            Err(())
        }
    }
}

#[allow(deprecated)]
fn maybe_complete_wait_for_buffers_allocated<O: NodeOwner>(owner: &mut O, node_id: NodeId) {
    let Some(alloc_result) = owner
        .tree()
        .get(node_id)
        .and_then(|p| p.node_state().as_collection())
        .and_then(|c| c.logical_allocation_result.clone())
    else {
        return;
    };

    // Complete V1 pending waits.
    loop {
        let next = owner
            .tree_mut()
            .get_mut(node_id)
            .and_then(|p| p.node_state_mut().as_collection_mut())
            .and_then(|c| c.pending_wait_v1.pop_front());
        let Some(PendingWaitV1 { _trace_scope, responder }) = next else {
            break;
        };

        let (v1_status, v1_info) = match &alloc_result {
            AllocationResult::Err(err) => (
                sysmem_version::v1_copy_from_v2_error(*err).into_raw(),
                sysmem_version::default_v1_buffer_collection_info(),
            ),
            AllocationResult::Ok(info_rc) => {
                let Ok(v1) = clone_result_for_sending_v1(owner, node_id, info_rc) else {
                    // `fail_async_collection` already called.
                    return;
                };
                (zx::sys::ZX_OK, v1)
            }
        };
        drop(_trace_scope);

        if let Err(err) = responder.send(v1_status, v1_info) {
            fail_async_collection(
                owner,
                node_id,
                fsysmem2::Error::Unspecified,
                &format!(
                    "fuchsia_sysmem_BufferCollectionWaitForBuffersAllocated_reply failed - status: {err:?}"
                ),
            );
            return;
        }
    }

    // Complete V2 pending waits.
    loop {
        let next = owner
            .tree_mut()
            .get_mut(node_id)
            .and_then(|p| p.node_state_mut().as_collection_mut())
            .and_then(|c| c.pending_wait_v2.pop_front());
        let Some(PendingWaitV2 { _trace_scope, responder }) = next else {
            break;
        };

        let reply = match &alloc_result {
            AllocationResult::Err(err) => Err(*err),
            AllocationResult::Ok(info_rc) => {
                let Ok(v2) = clone_result_for_sending_v2(owner, node_id, info_rc) else {
                    // `fail_async_collection` already called.
                    return;
                };
                Ok(fsysmem2_internal::ServerBufferCollectionV2WaitForAllBuffersAllocatedResponse {
                    buffer_collection_info: Some(v2),
                    ..Default::default()
                })
            }
        };
        drop(_trace_scope);

        if let Err(err) = responder.send(reply) {
            fail_async_collection(
                owner,
                node_id,
                fsysmem2::Error::Unspecified,
                &format!(
                    "fuchsia_sysmem2::BufferCollectionWaitForAllBuffersAllocated reply failed - status: {err:?}"
                ),
            );
            return;
        }
    }
}

fn maybe_flush_pending_lifetime_tracking<O: NodeOwner>(owner: &mut O, node_id: NodeId) {
    let (failed, pending) = {
        let Some(props) = owner.tree_mut().get_mut(node_id) else {
            return;
        };
        if !props.buffers_logically_allocated() {
            return;
        }
        let Some(coll) = props.node_state_mut().as_collection_mut() else {
            return;
        };
        let failed = matches!(coll.logical_allocation_result, Some(AllocationResult::Err(_)));
        let pending = std::mem::take(&mut coll.pending_lifetime_tracking);
        (failed, pending)
    };
    if failed {
        // Close pending eventpairs immediately when logical allocation fails, regardless of how
        // many buffers remain in the overall `LogicalBufferCollection` (consistent between root
        // and `AttachToken()` subtrees).
        drop(pending);
        return;
    }
    for item in pending {
        owner.attach_lifetime_tracking(item.server_end, item.buffers_remaining);
    }
}

fn handle_collection_closed<O: NodeOwner>(
    owner: &Rc<RefCell<O>>,
    node_id: NodeId,
    status: zx::Status,
) {
    let _keep_alive = Rc::clone(owner);

    let (is_done, is_oplock_invalidated) = {
        let o = owner.borrow();
        let Some(props) = o.tree().get(node_id) else {
            return;
        };
        let Some(coll) = props.node_state().as_collection() else {
            return;
        };
        (
            coll.common.is_done,
            matches!(
                coll.logical_allocation_result,
                Some(AllocationResult::Err(fsysmem2::Error::OplockInvalidated))
            ),
        )
    };

    if !(status == zx::Status::PEER_CLOSED && (is_done || is_oplock_invalidated)) {
        // A collection seeing anything other than clean `Close()`/`Release()` (`is_done == true`)
        // or closure after `OplockInvalidated` (`is_oplock_invalidated == true`) implies failure of
        // its failure domain. The ability to detect unexpected closure is a main
        // reason sysmem uses a channel for `BufferCollection` instead of an eventpair; if a
        // participant finds itself with an extra `BufferCollection` it does not need, it should
        // send `Close()`/`Release()` before closing the channel to avoid triggering this failure.
        let (tree_to_fail, maybe_subtree_msg) = {
            let o = owner.borrow();
            let tree_to_fail = o.tree().find_tree_to_fail(node_id);
            let is_root = o.tree().root() == Some(tree_to_fail);
            let msg = (!is_root).then(|| {
                let info = &o.tree().get(node_id).expect("node exists").client_debug_info;
                format!(
                    "BufferCollection failure causing sub-tree failure (SetDispensable() or \
                     AttachToken() was used) - status: {status} client: {}:{}",
                    info.name, info.id
                )
            });
            (tree_to_fail, msg)
        };
        if let Some(msg) = maybe_subtree_msg {
            log_and_fail_down_from(owner, tree_to_fail, fsysmem2::Error::Unspecified, &msg);
        } else {
            // `LogicalBufferCollection` intentionally treats any un-isolated participant failure
            // (not isolated via `SetDispensable()` or `AttachToken()`) as a collection failure,
            // because a `LogicalBufferCollection` can hold a lot of RAM and block creating a
            // replacement collection.
            //
            // Initiators commonly close their `BufferCollection` channel without sending
            // `Release()`/`Close()` first to tear down the collection; this is acceptable (and not
            // logged as an error) because it exercises participant teardown paths and gets VMO
            // handles closed ASAP so pre-reserved `MemoryAllocator` pool space is reclaimed
            // promptly. We also do not complain when a non-initiator closes first, since separate
            // channels can be observed out of order.
            fail_down_from(owner, tree_to_fail, fsysmem2::Error::Unspecified);
        }
        return;
    }

    // Clean `Close()`/`Release()`: retain `NodeProperties` (including any constraints and
    // children) by replacing `CollectionNode` with `OrphanedNode`.
    emplace_orphaned(owner, node_id);
    O::on_dependency_ready(owner);
}
