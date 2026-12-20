// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Protocol-serving node state machine (`Token`, `Collection`, `TokenGroup`, `Orphaned`) and
//! shared `Node` FIDL request handlers.
//!
//! Things that change when transmuting from `BufferCollectionToken` -> `BufferCollection`, or
//! from any live node -> `OrphanedNode`, live in [`NodeState`]. Things that persist across
//! transmutations live in [`crate::node_properties::NodeProperties`].

pub mod collection;
pub mod orphaned;
#[cfg(test)]
mod tests;
pub mod token;
pub mod token_group;

use std::cell::RefCell;
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::task::Poll;

use fidl::endpoints::{ClientEnd, ServerEnd};
#[allow(deprecated)]
use fidl_fuchsia_sysmem as fsysmem;
use fidl_fuchsia_sysmem2 as fsysmem2;
use fidl_fuchsia_sysmem2_internal as fsysmem2_internal;
use fuchsia_async as fasync;
use fuchsia_inspect as inspect;

use crate::koid_util::get_handle_koids;
use crate::node::collection::CollectionNode;
use crate::node::orphaned::OrphanedNode;
use crate::node::token::TokenNode;
use crate::node::token_group::TokenGroupNode;
use crate::node_properties::{
    AllocationResult, ClientDebugInfo, ConnectionVersion, NodeId, NodeTree,
};

/// Upper bound on accumulated `client_debug_info.name` length when appending `" (was ...)"`.
const MAX_DEBUG_NAME_SIZE: usize = 4 * 1024;

/// Versioned server endpoint for creating a `BufferCollectionToken`.
///
/// Both V1 and V2 tokens are served via `CombinedBufferCollectionToken`, so the channel is
/// converted into a combined endpoint at bind time.
#[allow(deprecated)]
pub enum TokenServerEnd {
    V1(ServerEnd<fsysmem::BufferCollectionTokenMarker>),
    V2(ServerEnd<fsysmem2::BufferCollectionTokenMarker>),
}

#[allow(deprecated)]
impl TokenServerEnd {
    pub fn into_combined(
        self,
    ) -> ServerEnd<fsysmem2_internal::CombinedBufferCollectionTokenMarker> {
        let ch = match self {
            Self::V1(s) => s.into_channel(),
            Self::V2(s) => s.into_channel(),
        };
        ServerEnd::new(ch)
    }
}

/// Versioned server endpoint for creating a `BufferCollection`.
#[allow(deprecated)]
pub enum CollectionServerEnd {
    V1(ServerEnd<fsysmem::BufferCollectionMarker>),
    V2(ServerEnd<fsysmem2::BufferCollectionMarker>),
}

/// Versioned server endpoint for creating a `BufferCollectionTokenGroup`.
#[allow(deprecated)]
pub enum GroupServerEnd {
    V1(ServerEnd<fsysmem::BufferCollectionTokenGroupMarker>),
    V2(ServerEnd<fsysmem2::BufferCollectionTokenGroupMarker>),
}

/// Type-erased handle allowing `close_server_binding` (in `fail_down_from`) to synchronously drop
/// a node's FIDL `RequestStream` before `fasync::Task` cancellation runs on a later executor tick.
///
/// Dropping a `fasync::Task` (`abort_and_detach`) schedules dropping its future asynchronously,
/// which would otherwise keep the `RequestStream`'s `Arc<ServeInner>` channel handle alive past
/// `drop(removed_props)` (`AttachNodeTracking` `ZX_EVENTPAIR_PEER_CLOSED`). Clearing the shared
/// stream slot synchronously guarantees FIDL channels assert `ZX_CHANNEL_PEER_CLOSED` strictly
/// before `AttachNodeTracking` eventpairs assert `ZX_EVENTPAIR_PEER_CLOSED`.
pub(crate) trait StreamSlot {
    fn close_stream(&self);
}

impl<S> StreamSlot for RefCell<Option<S>> {
    fn close_stream(&self) {
        *self.borrow_mut() = None;
    }
}

/// Shared, synchronously closable wrapper around a FIDL `RequestStream`.
pub(crate) struct SharedStream<S>(Rc<RefCell<Option<S>>>);

impl<S: 'static> SharedStream<S> {
    pub(crate) fn new(stream: S) -> Self {
        Self(Rc::new(RefCell::new(Some(stream))))
    }

    pub(crate) fn as_slot(&self) -> Rc<dyn StreamSlot> {
        Rc::clone(&self.0) as Rc<dyn StreamSlot>
    }

    pub(crate) fn clear(&self) {
        *self.0.borrow_mut() = None;
    }
}

impl<S> Clone for SharedStream<S> {
    fn clone(&self) -> Self {
        Self(Rc::clone(&self.0))
    }
}

impl<S: futures::Stream + Unpin> SharedStream<S> {
    pub(crate) async fn next(&self) -> Option<S::Item> {
        futures::future::poll_fn(|cx| match self.0.borrow_mut().as_mut() {
            Some(stream) => Pin::new(stream).poll_next(cx),
            None => Poll::Ready(None),
        })
        .await
    }
}

/// Runs the common FIDL request-stream loop for a live `TokenNode`, `TokenGroupNode`, or
/// `CollectionNode`.
///
/// Drains inbound requests until EOF, `RequestOutcome::FailedSync`, `common.async_failure_result`,
/// synchronous node removal/transmutation, or a FIDL decode error. Always clears `stream`
/// synchronously before returning so the underlying channel handle is closed before running any
/// close/conversion handler.
///
/// Returns `None` if the node was already synchronously removed or replaced in `NodeTree`, or
/// `Some(failure_override)` if the caller should proceed to its stream-finish / close handler.
pub(crate) async fn run_node_stream<O, S, Req>(
    owner: &Rc<RefCell<O>>,
    node_id: NodeId,
    stream: &SharedStream<S>,
    protocol_label: &'static str,
    mut handle_req: impl FnMut(&Rc<RefCell<O>>, NodeId, Req) -> RequestOutcome,
    active_async_failure: impl Fn(&NodeState) -> Option<Option<zx::Status>>,
) -> Option<Option<zx::Status>>
where
    O: NodeOwner,
    S: futures::Stream<Item = Result<Req, fidl::Error>> + Unpin + 'static,
{
    let mut failure_override: Option<zx::Status> = None;

    while let Some(req_result) = stream.next().await {
        match req_result {
            Ok(req) => match handle_req(owner, node_id, req) {
                RequestOutcome::FailedSync(status) => {
                    failure_override = Some(status);
                    break;
                }
                RequestOutcome::Continue => {
                    let stop_status = {
                        let o = owner.borrow();
                        match o
                            .tree()
                            .get(node_id)
                            .and_then(|p| active_async_failure(p.node_state()))
                        {
                            None => {
                                stream.clear();
                                return None;
                            }
                            Some(async_err) => async_err,
                        }
                    };
                    if let Some(status) = stop_status {
                        failure_override = Some(status);
                        break;
                    }
                }
            },
            Err(err) => {
                owner.borrow().log_client_error(
                    Some(node_id),
                    &format!("{protocol_label} FIDL error: {err:?}"),
                );
                let status = match err {
                    fidl::Error::UnknownOrdinal { .. } => zx::Status::NOT_SUPPORTED,
                    _ => zx::Status::INVALID_ARGS,
                };
                failure_override = Some(status);
                break;
            }
        }
    }

    stream.clear();
    Some(failure_override)
}

/// Common per-connection state shared across `TokenNode`, `CollectionNode`, and `TokenGroupNode`.
pub struct NodeCommon {
    /// Becomes true on the first `Close()`/`Release()`. Allows clean channel close without
    /// failing the node's failure domain, while making any subsequent FIDL request on the channel
    /// a protocol violation.
    pub is_done: bool,
    /// If `fail_sync`, `fail_async`, or `fail_async_collection` triggered shutdown, records the
    /// real failure status to report when the stream finishes (instead of `PEER_CLOSED`).
    pub async_failure_result: Option<zx::Status>,
    pub server_koid: Option<zx::Koid>,
    /// True if this node's server koid was previously queried in `BindSharedCollection` before
    /// the token arrived (typically a missing `Sync()`), so we log debug info once it arrives.
    pub was_unfound_node: bool,
    pub inspect_node: inspect::Node,
    pub debug_id_property: Option<inspect::UintProperty>,
    pub debug_name_property: Option<inspect::StringProperty>,
    /// Synchronously closable handle to the active `RequestStream` so `close_server_binding()`
    /// drops the server channel endpoint immediately during `fail_down_from`, before
    /// `lifetime_server_ends` (`AttachNodeTracking`) are dropped.
    pub(crate) stream_slot: Option<Rc<dyn StreamSlot>>,
    /// Serving task handle cancelled when the node fails or is replaced.
    pub task: Option<fasync::Task<()>>,
}

impl NodeCommon {
    pub fn new(inspect_node: inspect::Node, server_koid: Option<zx::Koid>) -> Self {
        if let Some(koid) = server_koid {
            inspect_node.record_uint("channel_koid", koid.raw_koid());
        }
        Self {
            is_done: false,
            async_failure_result: None,
            server_koid,
            was_unfound_node: false,
            inspect_node,
            debug_id_property: None,
            debug_name_property: None,
            stream_slot: None,
            task: None,
        }
    }
}

/// Active protocol-serving state of a node in [`NodeTree`].
pub enum NodeState {
    /// Transient state immediately after `NodeTree::new_root` / `new_child` before emplacement.
    Unbound,
    Token(TokenNode),
    Collection(CollectionNode),
    TokenGroup(TokenGroupNode),
    Orphaned(OrphanedNode),
}

impl NodeState {
    /// Returns whether this node is ready for buffer allocation.
    ///
    /// Not all nodes that are `ready_for_allocation` have `buffer_collection_constraints`: in
    /// particular, `Orphaned` is always ready for allocation, with or without constraints.
    pub fn ready_for_allocation(&self, has_constraints: bool) -> bool {
        match self {
            Self::Token(t) => t.ready_for_allocation(),
            Self::Collection(c) => c.ready_for_allocation(has_constraints),
            Self::TokenGroup(g) => g.ready_for_allocation(),
            Self::Orphaned(o) => o.ready_for_allocation(),
            Self::Unbound => false,
        }
    }

    /// Constant per active node variant: `true` for live client-connected node types (`Token`,
    /// `Collection`, `TokenGroup`), `false` for `Orphaned` / `Unbound`.
    pub fn is_connected_type(&self) -> bool {
        match self {
            Self::Token(_) | Self::Collection(_) | Self::TokenGroup(_) => true,
            Self::Orphaned(_) | Self::Unbound => false,
        }
    }

    pub fn node_type_string(&self) -> &'static str {
        match self {
            Self::Token(t) => t.node_type_string(),
            Self::Collection(c) => c.node_type_string(),
            Self::TokenGroup(g) => g.node_type_string(),
            Self::Orphaned(o) => o.node_type_string(),
            Self::Unbound => "unbound",
        }
    }

    pub fn connection_version(&self) -> ConnectionVersion {
        match self {
            Self::Token(t) => t.connection_version(),
            Self::Collection(c) => c.connection_version(),
            Self::TokenGroup(g) => g.connection_version(),
            Self::Orphaned(o) => o.connection_version(),
            Self::Unbound => ConnectionVersion::NoConnection,
        }
    }

    pub fn common(&self) -> Option<&NodeCommon> {
        match self {
            Self::Token(t) => Some(&t.common),
            Self::Collection(c) => Some(&c.common),
            Self::TokenGroup(g) => Some(&g.common),
            Self::Orphaned(_) | Self::Unbound => None,
        }
    }

    pub fn common_mut(&mut self) -> Option<&mut NodeCommon> {
        match self {
            Self::Token(t) => Some(&mut t.common),
            Self::Collection(c) => Some(&mut c.common),
            Self::TokenGroup(g) => Some(&mut g.common),
            Self::Orphaned(_) | Self::Unbound => None,
        }
    }

    // Consider whether to use the `NodeState` variant accessors below or
    // `NodeProperties::is_token()` / `is_token_group()` / `is_collection()` instead. A clean
    // `Close()`/`Release()` + channel close replaces the live `NodeState` with `Orphaned`, yet
    // `NodeProperties` still needs to be treated as a token, collection, or group for logical
    // tree and allocation semantics. These accessors inspect the current protocol-serving state
    // (for example, whether a client connection is still open), not the logical node type.

    pub fn as_token(&self) -> Option<&TokenNode> {
        match self {
            Self::Token(t) => Some(t),
            _ => None,
        }
    }

    pub fn as_token_mut(&mut self) -> Option<&mut TokenNode> {
        match self {
            Self::Token(t) => Some(t),
            _ => None,
        }
    }

    pub fn as_collection(&self) -> Option<&CollectionNode> {
        match self {
            Self::Collection(c) => Some(c),
            _ => None,
        }
    }

    pub fn as_collection_mut(&mut self) -> Option<&mut CollectionNode> {
        match self {
            Self::Collection(c) => Some(c),
            _ => None,
        }
    }

    pub fn as_token_group(&self) -> Option<&TokenGroupNode> {
        match self {
            Self::TokenGroup(g) => Some(g),
            _ => None,
        }
    }

    pub fn as_token_group_mut(&mut self) -> Option<&mut TokenGroupNode> {
        match self {
            Self::TokenGroup(g) => Some(g),
            _ => None,
        }
    }

    #[cfg(test)]
    pub fn is_orphaned(&self) -> bool {
        matches!(self, Self::Orphaned(_))
    }

    /// Closes the server binding (sending the version-appropriate epitaph) and extracts the
    /// serving task handle for the caller to drop outside `owner.borrow_mut()`.
    ///
    /// Precondition: the node must have 0 children (`child_count() == 0`).
    ///
    /// Epitaph rule: for sysmem(1), `error` is translated to a `zx::Status` epitaph; for sysmem2,
    /// the epitaph is always `ZX_ERR_INTERNAL` because structured errors are carried in method
    /// responses. In both cases the channel is closed.
    ///
    /// Returns `(koid_to_untrack, task_to_drop)`: any token `server_koid` that the caller must
    /// untrack from `Sysmem`, and any serving `fasync::Task` to drop after releasing
    /// `owner.borrow_mut()`.
    pub fn fail(&mut self, error: fsysmem2::Error) -> (Option<zx::Koid>, Option<fasync::Task<()>>) {
        let epitaph = sysmem_version::v1_copy_from_v2_error(error);
        match self {
            Self::Token(t) => t.close_server_binding(epitaph),
            Self::Collection(c) => (None, c.close_server_binding(epitaph)),
            Self::TokenGroup(g) => (None, g.close_server_binding(epitaph)),
            Self::Orphaned(_) | Self::Unbound => (None, None),
        }
    }
}

/// Interface between protocol-serving node handlers and their owning `LogicalBufferCollection`.
///
/// Implemented by `LogicalBufferCollection` in production and by lightweight fakes in unit tests.
pub trait NodeOwner: Sized + 'static {
    fn tree(&self) -> &NodeTree;
    fn tree_mut(&mut self) -> &mut NodeTree;

    fn buffer_collection_id(&self) -> u64;
    fn is_verbose_logging(&self) -> bool;

    fn set_name(&mut self, priority: u32, name: String);
    fn set_debug_timeout_log_deadline(&mut self, deadline: zx::MonotonicInstant);
    fn set_verbose_logging(&mut self);

    fn inspect_node(&self) -> &inspect::Node;

    /// Called after a node transitions into a state that could trigger or complete allocation
    /// (e.g., `SetConstraints`, `AllChildrenPresent`, clean close to `OrphanedNode`).
    fn on_dependency_ready(owner: &Rc<RefCell<Self>>);

    /// Called when `strong_node_count` transitions to `0`.
    fn on_strong_node_count_zero(owner: &Rc<RefCell<Self>>);

    /// Called after `fail_down_from` removes the root node so the collection can release cached
    /// strong VMO handles (`allocation_result_info`).
    fn on_root_failed(&mut self);

    /// Attaches a buffer lifetime tracking eventpair once logical allocation has succeeded.
    fn attach_lifetime_tracking(&mut self, server_end: zx::EventPair, buffers_remaining: u32);

    /// Resolves `SetConstraintsRequest.must_match_vmo` by VMO koid into the settings of the
    /// collection that created that VMO.
    ///
    /// Borrow invariant: invoked while `owner.borrow_mut()` is held on the calling
    /// `LogicalBufferCollection`. Implementations must handle a `must_match_vmo` belonging to the
    /// *same* collection (e.g., via `AttachToken`) without re-borrowing `self`'s `RefCell`.
    fn find_must_match_settings(
        &self,
        vmo_koid: zx::Koid,
    ) -> Option<fsysmem2::SingleBufferSettings>;

    /// Creates a weak child VMO for `buffer_index` (or `Ok(None)` if zero strong VMOs remain).
    fn create_weak_vmo(
        &mut self,
        buffer_index: u32,
        client_debug_info: &ClientDebugInfo,
    ) -> Result<Option<zx::Vmo>, zx::Status>;

    /// Duplicates the `close_weak_asap` client end for `buffer_index` (or `Ok(None)` if zero
    /// strong VMOs remain).
    fn dup_close_weak_asap_client_end(
        &mut self,
        buffer_index: u32,
    ) -> Result<Option<zx::EventPair>, zx::Status>;

    /// Registers a live token channel's server koid with the host `Sysmem`. Returns `true` if the
    /// koid was previously recorded in the unfound-token list (missing `Sync()`).
    fn track_token_koid(
        &mut self,
        server_koid: zx::Koid,
        owner: &Rc<RefCell<Self>>,
        node_id: NodeId,
    ) -> bool;

    /// Unregisters a token channel's server koid from the host `Sysmem` (idempotent).
    ///
    /// Because Zircon koids are never reused during the lifetime of a running system, untracking
    /// a token's `server_koid` after its channel handle has already closed cannot race or collide
    /// with any newly created token.
    fn untrack_token_koid(&mut self, server_koid: zx::Koid);

    /// Spawns a local task on the host's `fuchsia_async::Scope`, returning a cancel-on-drop
    /// [`fasync::Task`].
    fn spawn_local_task(&self, fut: impl Future<Output = ()> + 'static) -> fasync::Task<()>;

    fn log_client_info(&self, node_id: Option<NodeId>, msg: &str);
    fn log_client_error(&self, node_id: Option<NodeId>, msg: &str);
    fn log_constraints(&self, node_id: NodeId);

    /// Attaches a speculative constraints oplock to token `node_id`.
    fn attach_speculative_oplock(
        &mut self,
        node_id: NodeId,
        oplock_request: ServerEnd<fsysmem2::ConstraintsOplockMarker>,
    );

    /// Opts `node_id` into any speculative constraints oplocks active on it or its ancestors.
    fn opt_in_to_constraints_oplock(&mut self, node_id: NodeId, server_end: zx::EventPair);

    /// Attaches a previously established cached constraints subtree (`ConstraintsOplock`) onto
    /// `node_id` on this collection.
    ///
    /// Precondition: callers MUST NOT hold `owner.borrow_mut()` when calling this method.
    fn attach_cached_subtree(
        owner: &Rc<RefCell<Self>>,
        node_id: NodeId,
        oplock: ClientEnd<fsysmem2::ConstraintsOplockMarker>,
    );
}

/// Outcome returned by a single FIDL request handler inside a node's stream loop.
pub enum RequestOutcome {
    /// Continue reading from the stream (unless the node was synchronously removed/failed by
    /// `on_dependency_ready` / `fail_async` / `fail_async_collection`, which the loop checks
    /// right after).
    Continue,
    /// `fail_sync` already wrote the version-appropriate epitaph and logged the error; the stream
    /// loop must drop the stream immediately and report `status` to the node's failure handler.
    FailedSync(zx::Status),
}

/// Closes a FIDL channel with a version-appropriate epitaph (`status` for V1, `ZX_ERR_INTERNAL`
/// for V2 / unknown) and returns [`RequestOutcome::FailedSync`].
pub fn fail_sync<O: NodeOwner>(
    owner: &mut O,
    node_id: NodeId,
    version: ConnectionVersion,
    control_handle: &impl fidl::endpoints::ControlHandle,
    status: zx::Status,
    msg: &str,
) -> RequestOutcome {
    owner.log_client_error(Some(node_id), msg);
    let epitaph = match version {
        ConnectionVersion::Version1 => status,
        ConnectionVersion::Version2 | ConnectionVersion::NoConnection => zx::Status::INTERNAL,
    };
    control_handle.shutdown_with_epitaph(epitaph.into());
    if let Some(props) = owner.tree_mut().get_mut(node_id) {
        if let Some(common) = props.node_state_mut().common_mut() {
            common.async_failure_result = Some(status);
        }
    }
    RequestOutcome::FailedSync(status)
}

/// Shared `Node.SetDebugClientInfo` logic updating debug info, inspect properties, and
/// retroactive unfound-node diagnostics.
pub fn set_debug_client_info_internal<O: NodeOwner>(
    owner: &mut O,
    node_id: NodeId,
    mut debug_info: ClientDebugInfo,
) {
    let (was_unfound, server_koid) = {
        let Some(props) = owner.tree_mut().get_mut(node_id) else {
            return;
        };
        if !props.client_debug_info.name.is_empty() {
            let mut combined =
                format!("{} (was {})", debug_info.name, props.client_debug_info.name);
            if combined.len() > MAX_DEBUG_NAME_SIZE {
                let mut end = MAX_DEBUG_NAME_SIZE;
                while end > 0 && !combined.is_char_boundary(end) {
                    end -= 1;
                }
                combined.truncate(end);
            }
            debug_info.name = combined;
        }
        props.client_debug_info = debug_info;
        let id_val = props.client_debug_info.id;
        let name_val = props.client_debug_info.name.clone();
        if let Some(common) = props.node_state_mut().common_mut() {
            common.debug_id_property = Some(common.inspect_node.create_uint("debug_id", id_val));
            common.debug_name_property =
                Some(common.inspect_node.create_string("debug_name", name_val));
            (common.was_unfound_node, common.server_koid)
        } else {
            (false, None)
        }
    };

    if was_unfound {
        // Output the debug info now that we have it, since we previously logged that this
        // token's `server_koid` was not found when it should have been, without having its debug
        // info yet. This is not a failure here; it retroactively provides debug info for that
        // earlier failure.
        let koid_raw = server_koid.map(|k| k.raw_koid()).unwrap_or(0);
        owner.log_client_error(Some(node_id), &format!("Got debug info for node {koid_raw}"));
    }
}

/// Shared `Node.Sync` handler.
pub fn handle_sync<O: NodeOwner, R: fidl::endpoints::Responder>(
    owner: &mut O,
    node_id: NodeId,
    version: ConnectionVersion,
    responder: R,
    reply: impl FnOnce(R) -> Result<(), fidl::Error>,
) -> RequestOutcome {
    fuchsia_trace::duration!(c"gfx", c"Node::SyncImpl");
    if is_node_done(owner, node_id) {
        return fail_sync(
            owner,
            node_id,
            version,
            responder.control_handle(),
            zx::Status::BAD_STATE,
            "Sync() after Close()/Release()",
        );
    }
    let _ = reply(responder);
    RequestOutcome::Continue
}

/// Shared `Node.Close` (V1) / `Node.Release` (V2) handler.
pub fn handle_release<O: NodeOwner>(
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
            "Close()/Release() after Close()/Release()",
        );
    }
    // Enforce that the client sends no further messages between Close()/Release() and channel
    // closure by setting `is_done = true` here.
    if let Some(props) = owner.tree_mut().get_mut(node_id) {
        if let Some(common) = props.node_state_mut().common_mut() {
            common.is_done = true;
        }
    }
    RequestOutcome::Continue
}

/// Shared V1 `Node.SetName` handler.
pub fn handle_set_name_v1<O: NodeOwner>(
    owner: &mut O,
    node_id: NodeId,
    priority: u32,
    name: String,
    control_handle: &impl fidl::endpoints::ControlHandle,
) -> RequestOutcome {
    if is_node_done(owner, node_id) {
        return fail_sync(
            owner,
            node_id,
            ConnectionVersion::Version1,
            control_handle,
            zx::Status::BAD_STATE,
            "SetName() after Close()",
        );
    }
    owner.set_name(priority, name);
    RequestOutcome::Continue
}

/// Shared V2 `Node.SetName` handler.
pub fn handle_set_name_v2<O: NodeOwner>(
    owner: &mut O,
    node_id: NodeId,
    priority: Option<u32>,
    name: Option<String>,
    control_handle: &impl fidl::endpoints::ControlHandle,
) -> RequestOutcome {
    if is_node_done(owner, node_id) {
        return fail_sync(
            owner,
            node_id,
            ConnectionVersion::Version2,
            control_handle,
            zx::Status::BAD_STATE,
            "SetName() after Release()",
        );
    }
    let Some(priority) = priority else {
        return fail_sync(
            owner,
            node_id,
            ConnectionVersion::Version2,
            control_handle,
            zx::Status::BAD_STATE,
            "SetName() requires priority set",
        );
    };
    let Some(name) = name else {
        return fail_sync(
            owner,
            node_id,
            ConnectionVersion::Version2,
            control_handle,
            zx::Status::BAD_STATE,
            "SetName() requires name set",
        );
    };
    owner.set_name(priority, name);
    RequestOutcome::Continue
}

/// Shared V1 `Node.SetDebugClientInfo` handler.
pub fn handle_set_debug_client_info_v1<O: NodeOwner>(
    owner: &mut O,
    node_id: NodeId,
    name: String,
    id: u64,
    control_handle: &impl fidl::endpoints::ControlHandle,
) -> RequestOutcome {
    if is_node_done(owner, node_id) {
        return fail_sync(
            owner,
            node_id,
            ConnectionVersion::Version1,
            control_handle,
            zx::Status::BAD_STATE,
            "SetDebugClientInfo() after Close()",
        );
    }
    set_debug_client_info_internal(owner, node_id, ClientDebugInfo { name, id });
    RequestOutcome::Continue
}

/// Shared V2 `Node.SetDebugClientInfo` handler.
pub fn handle_set_debug_client_info_v2<O: NodeOwner>(
    owner: &mut O,
    node_id: NodeId,
    name: Option<String>,
    id: Option<u64>,
    control_handle: &impl fidl::endpoints::ControlHandle,
) -> RequestOutcome {
    if is_node_done(owner, node_id) {
        return fail_sync(
            owner,
            node_id,
            ConnectionVersion::Version2,
            control_handle,
            zx::Status::BAD_STATE,
            "SetDebugClientInfo() after Release()",
        );
    }
    let Some(name) = name else {
        return fail_sync(
            owner,
            node_id,
            ConnectionVersion::Version2,
            control_handle,
            zx::Status::BAD_STATE,
            "SetDebugClientInfo() requires name set",
        );
    };
    set_debug_client_info_internal(owner, node_id, ClientDebugInfo { name, id: id.unwrap_or(0) });
    RequestOutcome::Continue
}

/// Shared V1 `Node.SetDebugTimeoutLogDeadline` handler.
pub fn handle_set_debug_timeout_log_deadline_v1<O: NodeOwner>(
    owner: &mut O,
    node_id: NodeId,
    deadline: i64,
    control_handle: &impl fidl::endpoints::ControlHandle,
) -> RequestOutcome {
    if is_node_done(owner, node_id) {
        return fail_sync(
            owner,
            node_id,
            ConnectionVersion::Version1,
            control_handle,
            zx::Status::BAD_STATE,
            "SetDebugTimeoutLogDeadline() after Close()",
        );
    }
    owner.set_debug_timeout_log_deadline(zx::MonotonicInstant::from_nanos(deadline));
    RequestOutcome::Continue
}

/// Shared V2 `Node.SetDebugTimeoutLogDeadline` handler.
pub fn handle_set_debug_timeout_log_deadline_v2<O: NodeOwner>(
    owner: &mut O,
    node_id: NodeId,
    deadline: Option<i64>,
    control_handle: &impl fidl::endpoints::ControlHandle,
) -> RequestOutcome {
    if is_node_done(owner, node_id) {
        return fail_sync(
            owner,
            node_id,
            ConnectionVersion::Version2,
            control_handle,
            zx::Status::BAD_STATE,
            "SetDebugTimeoutLogDeadline() after Release()",
        );
    }
    let Some(deadline) = deadline else {
        return fail_sync(
            owner,
            node_id,
            ConnectionVersion::Version2,
            control_handle,
            zx::Status::BAD_STATE,
            "SetDebugTimeoutLogDeadline() requires deadline set",
        );
    };
    owner.set_debug_timeout_log_deadline(zx::MonotonicInstant::from_nanos(deadline));
    RequestOutcome::Continue
}

/// Shared `Node.SetVerboseLogging` handler.
pub fn handle_set_verbose_logging<O: NodeOwner>(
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
            "SetVerboseLogging() after Close()/Release()",
        );
    }
    owner.set_verbose_logging();
    RequestOutcome::Continue
}

/// Shared stage 1 of `Node.GetNodeRef`: validates `!is_done` and duplicates `node_ref` with
/// `ZX_RIGHTS_BASIC & ~ZX_RIGHT_WAIT`.
pub fn common_get_node_ref<O: NodeOwner>(
    owner: &mut O,
    node_id: NodeId,
    version: ConnectionVersion,
    control_handle: &impl fidl::endpoints::ControlHandle,
) -> Result<zx::Event, RequestOutcome> {
    if is_node_done(owner, node_id) {
        return Err(fail_sync(
            owner,
            node_id,
            version,
            control_handle,
            zx::Status::BAD_STATE,
            "GetNodeRef() after Close()/Release()",
        ));
    }
    // No process needs to wait on or signal this event; it only carries `ZX_RIGHT_INSPECT` (etc.)
    // so sysmem can verify the koid in `IsAlternateFor()`.
    // Treat handle duplication failure similarly to a fatal code page-in failure under low memory.
    let to_vend = owner
        .tree_mut()
        .get_or_create_node_ref(node_id)
        .duplicate_handle(zx::Rights::BASIC - zx::Rights::WAIT)
        .expect("node_ref.duplicate_handle failed - sysmem terminating");
    Ok(to_vend)
}

/// Result of [`common_is_alternate_for`].
pub enum IsAlternateOutcome {
    /// Reply with `Ok(is_alternate)`.
    Ok(bool),
    /// Reply with protocol-level application error (`INVALID_ARGS` / `ProtocolDeviation`).
    InvalidArgs,
    /// Reply with protocol-level application error (`NOT_FOUND` / `NotFound`).
    NotFound,
    /// Channel failed via `fail_sync`.
    FailedSync(zx::Status),
}

/// Shared `Node.IsAlternateFor` computation across V1 and V2 nodes.
pub fn common_is_alternate_for<O: NodeOwner>(
    owner: &mut O,
    node_id: NodeId,
    node_ref: zx::Event,
    version: ConnectionVersion,
    control_handle: &impl fidl::endpoints::ControlHandle,
) -> IsAlternateOutcome {
    if is_node_done(owner, node_id) {
        let RequestOutcome::FailedSync(status) = fail_sync(
            owner,
            node_id,
            version,
            control_handle,
            zx::Status::BAD_STATE,
            "IsAlternateFor() after Release()",
        ) else {
            unreachable!();
        };
        return IsAlternateOutcome::FailedSync(status);
    }

    let Ok(koids) = get_handle_koids(node_ref.as_handle_ref(), zx::ObjectType::EVENT) else {
        return IsAlternateOutcome::InvalidArgs;
    };
    let Some(other_id) = owner.tree().find_by_node_ref_koid(koids.this_end) else {
        return IsAlternateOutcome::NotFound;
    };

    let is_alternate = owner.tree().is_alternate_for(node_id, other_id);
    IsAlternateOutcome::Ok(is_alternate)
}

/// Shared V2 `Node.GetBufferCollectionId` handler.
pub fn handle_get_buffer_collection_id_v2<O: NodeOwner>(
    owner: &mut O,
    node_id: NodeId,
    control_handle: &impl fidl::endpoints::ControlHandle,
) -> Result<u64, RequestOutcome> {
    if is_node_done(owner, node_id) {
        return Err(fail_sync(
            owner,
            node_id,
            ConnectionVersion::Version2,
            control_handle,
            zx::Status::BAD_STATE,
            "GetBufferCollectionId after Release",
        ));
    }
    Ok(owner.buffer_collection_id())
}

/// Shared V2 `Node.SetWeak` handler. Returns `(outcome, strong_nodes_hit_zero)`.
pub fn handle_set_weak_v2<O: NodeOwner>(
    owner: &mut O,
    node_id: NodeId,
    control_handle: &impl fidl::endpoints::ControlHandle,
) -> (RequestOutcome, bool) {
    if is_node_done(owner, node_id) {
        return (
            fail_sync(
                owner,
                node_id,
                ConnectionVersion::Version2,
                control_handle,
                zx::Status::BAD_STATE,
                "SetWeak after Release",
            ),
            false,
        );
    }
    let is_ready = owner
        .tree()
        .get(node_id)
        .map(|p| p.node_state().ready_for_allocation(p.has_constraints()))
        .unwrap_or(false);
    if is_ready {
        // BufferCollection after SetConstraints, or BufferCollectionTokenGroup after
        // AllChildrenPresent.
        return (
            fail_sync(
                owner,
                node_id,
                ConnectionVersion::Version2,
                control_handle,
                zx::Status::BAD_STATE,
                "SetWeak after ready for allocation",
            ),
            false,
        );
    }
    let hit_zero = owner.tree_mut().set_weak(node_id);
    // `SetWeak()` implies `SetWeakOk(for_child_nodes_also: false)` for this node only.
    if let Some(props) = owner.tree_mut().get_mut(node_id) {
        props.set_weak_ok(false);
    }
    (RequestOutcome::Continue, hit_zero)
}

/// Shared V2 `Node.SetWeakOk` handler.
pub fn handle_set_weak_ok_v2<O: NodeOwner>(
    owner: &mut O,
    node_id: NodeId,
    for_child_nodes_also: Option<bool>,
    control_handle: &impl fidl::endpoints::ControlHandle,
) -> RequestOutcome {
    if is_node_done(owner, node_id) {
        return fail_sync(
            owner,
            node_id,
            ConnectionVersion::Version2,
            control_handle,
            zx::Status::BAD_STATE,
            "SetWeakOk() when already is_done_",
        );
    }
    if let Some(props) = owner.tree_mut().get_mut(node_id) {
        props.set_weak_ok(for_child_nodes_also.unwrap_or(false));
    }
    RequestOutcome::Continue
}

/// Shared V2 `Node.AttachNodeTracking` handler.
pub fn handle_attach_node_tracking_v2<O: NodeOwner>(
    owner: &mut O,
    node_id: NodeId,
    server_end: Option<zx::EventPair>,
    control_handle: &impl fidl::endpoints::ControlHandle,
) -> RequestOutcome {
    if is_node_done(owner, node_id) {
        return fail_sync(
            owner,
            node_id,
            ConnectionVersion::Version2,
            control_handle,
            zx::Status::BAD_STATE,
            "AttachNodeTracking after Release",
        );
    }
    let Some(server_end) = server_end else {
        return fail_sync(
            owner,
            node_id,
            ConnectionVersion::Version2,
            control_handle,
            zx::Status::INVALID_ARGS,
            "AttachNodeTracking requires server_end field set",
        );
    };
    let ok = owner
        .tree_mut()
        .get_mut(node_id)
        .map(|p| p.attach_node_tracking(server_end))
        .unwrap_or(false);
    if !ok {
        return fail_sync(
            owner,
            node_id,
            ConnectionVersion::Version2,
            control_handle,
            zx::Status::BAD_STATE,
            "AttachNodeTracking failed; too many server_end(s)",
        );
    }
    RequestOutcome::Continue
}

/// Shared V2 `Node.OptInToConstraintsOplock` handler.
pub fn handle_opt_in_to_constraints_oplock_v2<O: NodeOwner>(
    owner: &mut O,
    node_id: NodeId,
    server_end: Option<zx::EventPair>,
    control_handle: &impl fidl::endpoints::ControlHandle,
) -> RequestOutcome {
    if is_node_done(owner, node_id) {
        return fail_sync(
            owner,
            node_id,
            ConnectionVersion::Version2,
            control_handle,
            zx::Status::BAD_STATE,
            "OptInToConstraintsOplock after Release",
        );
    }
    let already_ready = owner
        .tree()
        .get(node_id)
        .is_some_and(|p| p.node_state().ready_for_allocation(p.has_constraints()));
    if already_ready {
        return fail_sync(
            owner,
            node_id,
            ConnectionVersion::Version2,
            control_handle,
            zx::Status::BAD_STATE,
            "OptInToConstraintsOplock after ready for allocation",
        );
    }
    let Some(server_end) = server_end else {
        return fail_sync(
            owner,
            node_id,
            ConnectionVersion::Version2,
            control_handle,
            zx::Status::INVALID_ARGS,
            "OptInToConstraintsOplock requires server_end field set",
        );
    };
    owner.opt_in_to_constraints_oplock(node_id, server_end);
    RequestOutcome::Continue
}

/// Returns whether `node_id` has received `Close()` / `Release()`.
pub fn is_node_done<O: NodeOwner>(owner: &O, node_id: NodeId) -> bool {
    owner.tree().get(node_id).and_then(|p| p.node_state().common()).is_some_and(|c| c.is_done)
}

/// Dispatches `OnBuffersAllocated` to `node_id` (regardless of whether it is a `Collection`,
/// `TokenGroup`, or `OrphanedNode`).
///
/// Precondition: `buffers_logically_allocated()` must be `false` for `node_id`.
pub fn on_buffers_allocated<O: NodeOwner>(
    owner: &mut O,
    node_id: NodeId,
    allocation_result: AllocationResult,
) {
    enum TargetKind {
        Collection,
        TokenGroup,
        Orphaned,
    }

    let kind = {
        let Some(props) = owner.tree().get(node_id) else {
            return;
        };
        match props.node_state() {
            NodeState::Collection(_) => TargetKind::Collection,
            NodeState::TokenGroup(_) => TargetKind::TokenGroup,
            NodeState::Orphaned(_) => TargetKind::Orphaned,
            NodeState::Token(_) => {
                panic!("Unexpected call to Token::on_buffers_allocated()");
            }
            NodeState::Unbound => {
                panic!("Unexpected call to Unbound::on_buffers_allocated()");
            }
        }
    };
    match kind {
        TargetKind::Collection => {
            collection::on_buffers_allocated(owner, node_id, allocation_result)
        }
        TargetKind::TokenGroup => token_group::on_buffers_allocated(owner.tree_mut(), node_id),
        TargetKind::Orphaned => OrphanedNode::on_buffers_allocated(owner.tree_mut(), node_id),
    }
}

/// Fails every node from `tree_to_fail` downward in child-first order, closing channels with
/// version-appropriate epitaphs, cancelling sibling tasks synchronously, untracking token koids,
/// and removing each `NodeProperties` from `NodeTree`.
pub fn fail_down_from<O: NodeOwner>(
    owner: &Rc<RefCell<O>>,
    tree_to_fail: NodeId,
    error: fsysmem2::Error,
) {
    // Keep `owner` alive until this method finishes, even if dropping node tasks removes the last
    // external `Rc`.
    let _keep_alive = Rc::clone(owner);

    let (is_root, tasks, removed_props, strong_hit_zero) = {
        let mut o = owner.borrow_mut();
        if !o.tree().contains(tree_to_fail) {
            return;
        }
        let is_root = o.tree().root() == Some(tree_to_fail);
        let mut bfo = o.tree().breadth_first_all(tree_to_fail);
        let mut tasks = Vec::new();
        let mut removed_props = Vec::with_capacity(bfo.len());
        let mut strong_hit_zero = false;
        while let Some(child_most) = bfo.pop() {
            let (koid_to_untrack, task) = {
                let props = o.tree_mut().get_mut(child_most).expect("child_most must exist");
                debug_assert_eq!(props.child_count(), 0);
                props.node_state_mut().fail(error)
            };
            if let Some(task) = task {
                tasks.push(task);
            }
            if let Some(koid) = koid_to_untrack {
                // Safe even after channel shutdown: Zircon koids are never reused during the
                // lifetime of the running system.
                o.untrack_token_koid(koid);
            }
            let (removed, hit_zero) = o.tree_mut().remove_leaf(child_most);
            if hit_zero {
                strong_hit_zero = true;
            }
            removed_props.push(removed);
        }
        (is_root, tasks, removed_props, strong_hit_zero)
    };
    // Drop `tasks` and `removed_props` outside `owner.borrow_mut()` so dropping `Task` /
    // `lifetime_server_ends` cannot hit re-entrant borrows. Drop `tasks` before `removed_props`
    // so sibling streams close before `lifetime_server_ends` signal `ZX_EVENTPAIR_PEER_CLOSED`.
    drop(tasks);
    drop(removed_props);

    if is_root {
        owner.borrow_mut().on_root_failed();
    }

    if strong_hit_zero {
        O::on_strong_node_count_zero(owner);
    }
}

/// Finds the failure domain root for `member_node` and fails from there down.
pub fn fail_node<O: NodeOwner>(
    owner: &Rc<RefCell<O>>,
    member_node: NodeId,
    error: fsysmem2::Error,
) {
    let tree_to_fail = {
        let o = owner.borrow();
        if !o.tree().contains(member_node) {
            return;
        }
        o.tree().find_tree_to_fail(member_node)
    };
    fail_down_from(owner, tree_to_fail, error);
}

/// Logs a failure reason and calls [`fail_down_from`].
pub fn log_and_fail_down_from<O: NodeOwner>(
    owner: &Rc<RefCell<O>>,
    tree_to_fail: NodeId,
    error: fsysmem2::Error,
    msg: &str,
) {
    {
        let o = owner.borrow();
        let is_root = o.tree().root() == Some(tree_to_fail);
        let prefix = if is_root {
            "LogicalBufferCollection root fail"
        } else {
            "LogicalBufferCollection sub-tree fail"
        };
        o.log_client_info(Some(tree_to_fail), &format!("{prefix}: {msg}"));
    }
    fail_down_from(owner, tree_to_fail, error);
}

/// Finds the failure domain root for `member_node`, logs, and calls [`fail_down_from`].
pub fn log_and_fail_node<O: NodeOwner>(
    owner: &Rc<RefCell<O>>,
    member_node: NodeId,
    error: fsysmem2::Error,
    msg: &str,
) {
    let tree_to_fail = {
        let o = owner.borrow();
        if !o.tree().contains(member_node) {
            return;
        }
        o.tree().find_tree_to_fail(member_node)
    };
    log_and_fail_down_from(owner, tree_to_fail, error, msg);
}

/// Replaces `node_id`'s active `NodeState` with `NodeState::Orphaned`, marks `node_id` weak
/// (notifying `on_strong_node_count_zero` if `strong_node_count` reaches `0`), and returns the
/// replaced `NodeState` (dropped outside the borrow).
pub fn emplace_orphaned<O: NodeOwner>(owner: &Rc<RefCell<O>>, node_id: NodeId) {
    let (old_state, hit_zero) = {
        let mut o = owner.borrow_mut();
        let old = o.tree_mut().set_node_state(node_id, NodeState::Orphaned(OrphanedNode));
        if let NodeState::Token(ref t) = old {
            if let Some(koid) = t.common.server_koid {
                // Safe even though the token channel is already closed: Zircon koids are never
                // reused during the lifetime of the running system.
                o.untrack_token_koid(koid);
            }
        }
        // An OrphanedNode is always weak.
        let hit_zero = o.tree_mut().set_weak(node_id);
        (old, hit_zero)
    };
    drop(old_state);
    if hit_zero {
        O::on_strong_node_count_zero(owner);
    }
}
