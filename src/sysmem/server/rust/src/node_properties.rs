// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Logical node tree (`NodeTree` and `NodeProperties`) for a `LogicalBufferCollection`.
//!
//! `NodeProperties` holds properties that persist across node transmutations (`Token` ->
//! `Collection`, or any live node -> `OrphanedNode`). All `NodeProperties` in a collection live
//! in a generational [`Arena`], referenced by copyable [`NodeId`] handles.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::{Rc, Weak};

use fidl_fuchsia_sysmem2 as fsysmem2;

use crate::arena::{Arena, ArenaId};
use crate::koid_util::get_handle_koids;
use crate::node::NodeState;
use crate::node::orphaned::OrphanedNode;
use crate::oplock::{MAX_SPECULATIVE_OPLOCKS_PER_NODE, WeakOplockState};

/// Maximum number of `AttachNodeTracking` lifetime server-end eventpairs permitted per node.
pub const MAX_LIFETIME_SERVER_ENDS: usize = 256;

/// Tag type distinguishing [`NodeId`] from other arena indices.
pub struct NodeTag;

/// Generational index of a [`NodeProperties`] entry inside a [`NodeTree`].
pub type NodeId = ArenaId<NodeTag>;

/// Debug information attached to a `Node`, either explicitly by a participant, inherited from its
/// parent `Node`, or supplied via `Allocator::SetDebugClientInfo`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ClientDebugInfo {
    pub name: String,
    pub id: u64,
}

/// Controls propagation of failure up the `Node` tree (failures always propagate down the tree),
/// as well as how much of the `Node` tree is involved in initial allocation and subsequent logical
/// allocations.
///
/// Subsequent logical allocations mimic the granularity of initial allocation so that a participant
/// sees consistent allocation granularity with respect to `SetDispensable()` or `AttachToken()`
/// sub-trees regardless of whether it participates in initial allocation or a later logical
/// allocation. A node's `ErrorPropagationMode` implies nothing about the `ErrorPropagationMode` of
/// its parent or children.
///
/// * `Propagate`: Default for root and `Duplicate()` tokens. Child failure always fails the parent.
/// * `PropagateBeforeAllocation`: Resulting mode after `SetDispensable()` (unless already
///   `DoNotPropagate`). Child failure fails the parent only before logical allocation completes.
/// * `DoNotPropagate`: Resulting mode for `AttachToken()` tokens (or a non-selected group child
///   sub-tree). Child failure never propagates to the parent, and the sub-tree is excluded from
///   initial allocation and logically allocated separately afterward. Nested `DoNotPropagate`
///   sub-trees aggregate independently (parent portion first, then the nested `DoNotPropagate`
///   sub-tree) to maximize behavioral similarity with initial allocation.
///
/// INVARIANT: Derived `PartialOrd`/`Ord` relies on the variant order
/// `Propagate < PropagateBeforeAllocation < DoNotPropagate` (e.g., `SetDispensable()` compares
/// `< PropagateBeforeAllocation` so it never downgrades an already-`DoNotPropagate` node).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u32)]
pub enum ErrorPropagationMode {
    Propagate = 0,
    PropagateBeforeAllocation = 1,
    DoNotPropagate = 2,
}

/// Protocol version observed on a node's FIDL connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectionVersion {
    NoConnection = 0,
    Version1 = 1,
    Version2 = 2,
}

/// Logical role of a [`NodeProperties`] in the tree.
///
/// Unlike [`NodeState`], this persists even after the active connection is replaced by
/// `NodeState::Orphaned` following a clean `Close()`/`Release()` + channel close, so that group
/// semantics (`IsAlternateFor`, 1-of-N selection) continue to apply to orphaned groups.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogicalNodeType {
    Invalid,
    Token,
    Collection,
    Group,
}

/// Filter decision returned by tree traversal callbacks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NodeFilterResult {
    pub keep_node: bool,
    pub iterate_children: bool,
}

impl Default for NodeFilterResult {
    fn default() -> Self {
        Self { keep_node: true, iterate_children: true }
    }
}

/// Snapshot of a logical allocation result shared with each
/// [`crate::node::collection::CollectionNode`].
///
/// On `Ok`, the `BufferCollectionInfo` is shared via `Rc<RefCell<...>>` with
/// `LogicalBufferCollection::allocation_result_info`: when zero strong nodes remain after
/// allocation, [`crate::node::NodeOwner::on_strong_node_count_zero`] clears the strong VMO
/// handles inside the shared `BufferCollectionInfo` while weak nodes remain open. When
/// `fail_down_from(root)` removes all nodes and [`crate::node::NodeOwner::on_root_failed`] clears
/// the collection's own `Rc`, every strong VMO handle is closed immediately.
#[derive(Clone)]
pub enum AllocationResult {
    Ok(Rc<RefCell<fsysmem2::BufferCollectionInfo>>),
    Err(fsysmem2::Error),
}

/// Lazily allocated per-node oplock tracking state so non-oplock nodes do not pay inline storage
/// inside `NodeTree`'s arena, using fixed-capacity arrays (bounded by
/// [`MAX_SPECULATIVE_OPLOCKS_PER_NODE`]) to keep everything in a single `Box` allocation.
struct NodeOplockState {
    /// Speculative constraints oplocks attached to this node or an ancestor token. Propagated to
    /// children created via `NodeTree::new_child`. Unused trailing slots hold dangling `Weak::new`.
    speculative_oplocks: [WeakOplockState; MAX_SPECULATIVE_OPLOCKS_PER_NODE],
    /// Oplock IDs for which `opt_in_to_constraints_oplock()` succeeded (an active speculative
    /// oplock accepted this node's revocation eventpair handle).
    oplock_opted_in_ids: [u64; MAX_SPECULATIVE_OPLOCKS_PER_NODE],
    speculative_len: u8,
    opted_in_len: u8,
}

const _: () = assert!(MAX_SPECULATIVE_OPLOCKS_PER_NODE <= u8::MAX as usize);

impl Default for NodeOplockState {
    fn default() -> Self {
        Self {
            speculative_oplocks: std::array::from_fn(|_| Weak::new()),
            oplock_opted_in_ids: [0; MAX_SPECULATIVE_OPLOCKS_PER_NODE],
            speculative_len: 0,
            opted_in_len: 0,
        }
    }
}

/// Properties that outlive individual protocol-serving `NodeState`s as a node transmutes from
/// `Token` -> `Collection` -> `Orphaned`.
pub struct NodeProperties {
    parent: Option<NodeId>,
    children: Vec<NodeId>,
    node_state: NodeState,

    pub client_debug_info: ClientDebugInfo,

    /// Rights attenuation mask accumulated across `Duplicate()` / `CreateChild()` /
    /// `AttachToken()`. A 1 bit permits the right; a 0 bit attenuates it. Callers applying a
    /// client-supplied mask must skip `&=` when it equals the `zx::Rights::SAME_RIGHTS` sentinel
    /// (`0x8000_0000`, not `u32::MAX`) so real rights are not cleared.
    pub rights_attenuation_mask: u32,

    pub error_propagation_mode: ErrorPropagationMode,

    buffers_logically_allocated: bool,

    is_weak: bool,
    /// Client (or an ancestor via `for_child_nodes_also`) acknowledged that it will monitor
    /// `close_weak_asap` `ZX_EVENTPAIR_PEER_CLOSED` and close remaining weak VMO handles promptly.
    is_weak_ok: bool,
    /// Propagate `is_weak_ok = true` to child nodes created after this flag becomes true.
    is_weak_ok_for_child_nodes_also: bool,
    /// True only when `is_weak_ok` was inherited from an ancestor's `for_child_nodes_also = true`.
    /// Only in this case may a sysmem(1) `BufferCollection` receive weak VMO handles, because the
    /// ancestor sysmem2 client is responsible for monitoring `close_weak_asap` and instructing the
    /// sysmem(1) child to close its VMOs.
    is_weak_ok_from_parent: bool,

    /// Constraints stored in V2 representation (whether supplied via V1 or V2 `SetConstraints`).
    buffer_collection_constraints: Option<Rc<fsysmem2::BufferCollectionConstraints>>,
    /// Settings copied from the collection owning `SetConstraintsRequest.must_match_vmo` at
    /// `SetConstraints` time (the VMO handle itself is dropped immediately).
    must_match_settings: Option<fsysmem2::SingleBufferSettings>,

    // Subtree count of connected clients covering this node plus all direct and indirect children
    // (for the tree's root, this covers the whole tree).
    //
    // TODO(https://fxbug.dev/42150808): Track and limit total `node_count` of the root, but
    // instead of failing the root when the limit is reached, prune a sub-tree selected to prefer
    // more-nested over less nested, and larger node count over smaller node count
    // (lexicographically).
    connected_client_count: u32,

    logical_node_type: LogicalNodeType,

    /// Only ever `Some` on a `LogicalNodeType::Group` node while enumerating group child
    /// selections (`None` means all children are visible). `remove_leaf` keeps this index
    /// pointing at the same child when an earlier sibling is removed, and resets it to `None` if
    /// the selected child itself is removed.
    which_child: Option<u32>,

    /// Event whose koid proves a client obtained a handle from this specific `Node`, initialized
    /// lazily on first `GetNodeRef` to avoid allocating a kernel event and koid syscall for nodes
    /// that never vend a reference.
    node_ref: Option<(zx::Event, zx::Koid)>,

    /// Lazily allocated speculative oplock attachments and opt-in IDs for this node.
    oplock_state: Option<Box<NodeOplockState>>,

    /// INVARIANT: Declared LAST so Rust (which drops struct fields in forward declaration order)
    /// drops `lifetime_server_ends` LAST - after `node_state` and all other fields - signaling
    /// `ZX_EVENTPAIR_PEER_CLOSED` only once the node is fully gone (including for `OrphanedNode`s,
    /// which can still retain buffer counts).
    lifetime_server_ends: Vec<zx::EventPair>,
}

impl NodeProperties {
    fn new(client_debug_info: ClientDebugInfo) -> Self {
        Self {
            parent: None,
            children: Vec::new(),
            node_state: NodeState::Unbound,
            client_debug_info,
            rights_attenuation_mask: u32::MAX,
            error_propagation_mode: ErrorPropagationMode::Propagate,
            buffers_logically_allocated: false,
            is_weak: false,
            is_weak_ok: false,
            is_weak_ok_for_child_nodes_also: false,
            is_weak_ok_from_parent: false,
            buffer_collection_constraints: None,
            must_match_settings: None,
            connected_client_count: 0,
            logical_node_type: LogicalNodeType::Invalid,
            which_child: None,
            node_ref: None,
            oplock_state: None,
            lifetime_server_ends: Vec::new(),
        }
    }

    pub fn children(&self) -> &[NodeId] {
        &self.children
    }

    pub fn add_speculative_oplock(&mut self, oplock: WeakOplockState) {
        let state = self.oplock_state.get_or_insert_default();
        let len = state.speculative_len as usize;
        assert!(len < MAX_SPECULATIVE_OPLOCKS_PER_NODE);
        state.speculative_oplocks[len] = oplock;
        state.speculative_len += 1;
    }

    pub fn clear_speculative_oplocks(&mut self) {
        if let Some(state) = self.oplock_state.as_mut() {
            if state.opted_in_len == 0 {
                self.oplock_state = None;
            } else {
                for slot in &mut state.speculative_oplocks[..state.speculative_len as usize] {
                    *slot = Weak::new();
                }
                state.speculative_len = 0;
            }
        }
    }

    pub fn speculative_oplocks(&self) -> &[WeakOplockState] {
        self.oplock_state
            .as_deref()
            .map_or(&[], |s| &s.speculative_oplocks[..s.speculative_len as usize])
    }

    pub fn oplock_opted_in_for(&self, oplock_id: u64) -> bool {
        self.oplock_state
            .as_deref()
            .is_some_and(|s| s.oplock_opted_in_ids[..s.opted_in_len as usize].contains(&oplock_id))
    }

    pub fn has_any_oplock_opt_in(&self) -> bool {
        self.oplock_state.as_deref().is_some_and(|s| s.opted_in_len != 0)
    }

    pub fn add_oplock_opt_in_ids(&mut self, ids: &[u64]) {
        if ids.is_empty() {
            return;
        }
        let state = self.oplock_state.get_or_insert_default();
        for &id in ids {
            let len = state.opted_in_len as usize;
            if !state.oplock_opted_in_ids[..len].contains(&id) {
                assert!(len < MAX_SPECULATIVE_OPLOCKS_PER_NODE);
                state.oplock_opted_in_ids[len] = id;
                state.opted_in_len += 1;
            }
        }
    }

    pub fn parent(&self) -> Option<NodeId> {
        self.parent
    }

    pub fn child_count(&self) -> u32 {
        u32::try_from(self.children.len()).expect("child_count fits in u32")
    }

    pub fn child(&self, which: u32) -> NodeId {
        self.children[which as usize]
    }

    pub fn node_state(&self) -> &NodeState {
        &self.node_state
    }

    pub fn node_state_mut(&mut self) -> &mut NodeState {
        &mut self.node_state
    }

    pub fn buffers_logically_allocated(&self) -> bool {
        self.buffers_logically_allocated
    }

    pub fn set_buffers_logically_allocated(&mut self) {
        debug_assert!(!self.buffers_logically_allocated);
        self.buffers_logically_allocated = true;
    }

    pub fn has_constraints(&self) -> bool {
        self.buffer_collection_constraints.is_some()
    }

    pub fn buffer_collection_constraints(&self) -> Option<&fsysmem2::BufferCollectionConstraints> {
        self.buffer_collection_constraints.as_deref()
    }

    pub fn buffer_collection_constraints_rc(
        &self,
    ) -> Option<&Rc<fsysmem2::BufferCollectionConstraints>> {
        self.buffer_collection_constraints.as_ref()
    }

    pub fn set_buffer_collection_constraints(
        &mut self,
        constraints: fsysmem2::BufferCollectionConstraints,
    ) {
        debug_assert!(self.buffer_collection_constraints.is_none());
        self.buffer_collection_constraints = Some(Rc::new(constraints));
    }

    pub fn must_match_settings(&self) -> Option<&fsysmem2::SingleBufferSettings> {
        self.must_match_settings.as_ref()
    }

    pub fn set_must_match_settings(&mut self, settings: fsysmem2::SingleBufferSettings) {
        debug_assert!(self.must_match_settings.is_none());
        self.must_match_settings = Some(settings);
    }

    pub fn is_token(&self) -> bool {
        self.logical_node_type == LogicalNodeType::Token
    }

    pub fn is_token_group(&self) -> bool {
        self.logical_node_type == LogicalNodeType::Group
    }

    pub fn is_collection(&self) -> bool {
        self.logical_node_type == LogicalNodeType::Collection
    }

    /// Applies a client-supplied rights attenuation `mask` unless it is the
    /// `ZX_RIGHT_SAME_RIGHTS` (`0x8000_0000`) sentinel bit, which must not be ANDed into
    /// `rights_attenuation_mask` or it would clear all real rights.
    pub fn attenuate_rights(&mut self, mask: u32) {
        if mask != zx::sys::ZX_RIGHT_SAME_RIGHTS {
            self.rights_attenuation_mask &= mask;
        }
    }

    pub fn set_which_child(&mut self, which_child: u32) {
        debug_assert!(which_child < self.child_count());
        self.which_child = Some(which_child);
    }

    pub fn reset_which_child(&mut self) {
        self.which_child = None;
    }

    pub fn which_child(&self) -> Option<u32> {
        self.which_child
    }

    pub fn is_weak(&self) -> bool {
        self.is_weak
    }

    pub fn is_weak_ok(&self) -> bool {
        self.is_weak_ok
    }

    pub fn is_weak_ok_for_child_nodes_also(&self) -> bool {
        self.is_weak_ok_for_child_nodes_also
    }

    pub fn is_weak_ok_from_parent(&self) -> bool {
        self.is_weak_ok_from_parent
    }

    pub fn set_weak_ok(&mut self, for_child_nodes_also: bool) {
        self.is_weak_ok = true;
        if for_child_nodes_also {
            self.is_weak_ok_for_child_nodes_also = true;
        }
    }

    pub fn attach_node_tracking(&mut self, server_end: zx::EventPair) -> bool {
        debug_assert!(self.lifetime_server_ends.len() <= MAX_LIFETIME_SERVER_ENDS);
        if self.lifetime_server_ends.len() == MAX_LIFETIME_SERVER_ENDS {
            return false;
        }
        self.lifetime_server_ends.push(server_end);
        true
    }

    pub fn connected_client_count(&self) -> u32 {
        self.connected_client_count
    }

    pub fn node_type_name(&self) -> &'static str {
        self.node_state.node_type_string()
    }

    pub fn connection_version(&self) -> ConnectionVersion {
        self.node_state.connection_version()
    }
}

/// Arena-backed tree of [`NodeProperties`] owned by a `LogicalBufferCollection`.
///
/// Maintains subtree aggregate counts, `node_ref_koid` lookup, and `strong_node_count` invariants
/// across all mutations.
#[derive(Default)]
pub struct NodeTree {
    arena: Arena<NodeProperties, NodeTag>,
    root: Option<NodeId>,
    by_node_ref_koid: HashMap<zx::Koid, NodeId>,
    strong_node_count: u32,
}

impl NodeTree {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn root(&self) -> Option<NodeId> {
        self.root
    }

    pub fn strong_node_count(&self) -> u32 {
        self.strong_node_count
    }

    pub fn get(&self, id: NodeId) -> Option<&NodeProperties> {
        self.arena.get(id)
    }

    pub fn get_mut(&mut self, id: NodeId) -> Option<&mut NodeProperties> {
        self.arena.get_mut(id)
    }

    pub fn contains(&self, id: NodeId) -> bool {
        self.arena.contains(id)
    }

    pub fn find_by_node_ref_koid(&self, koid: zx::Koid) -> Option<NodeId> {
        self.by_node_ref_koid.get(&koid).copied()
    }

    /// Returns (lazily creating and indexing on first call) the `node_ref` event for `id`.
    pub fn get_or_create_node_ref(&mut self, id: NodeId) -> &zx::Event {
        let needs_create = self.arena.get(id).expect("node_id must exist").node_ref.is_none();
        if needs_create {
            let ev = zx::Event::create();
            let koids = get_handle_koids(ev.as_handle_ref(), zx::ObjectType::EVENT)
                .expect("get_handle_koids on freshly created node_ref event must succeed");
            let koid = koids.this_end;
            self.by_node_ref_koid.insert(koid, id);
            self.arena.get_mut(id).expect("node_id must exist").node_ref = Some((ev, koid));
        }
        &self.arena.get(id).expect("node_id must exist").node_ref.as_ref().unwrap().0
    }

    /// Creates the root [`NodeProperties`] of the tree. Must only be called when `root()` is
    /// `None`.
    pub fn new_root(&mut self, client_debug_info: Option<&ClientDebugInfo>) -> NodeId {
        debug_assert!(self.root.is_none());
        let debug_info = client_debug_info.cloned().unwrap_or_default();
        let props = NodeProperties::new(debug_info);
        let id = self.arena.insert(props);
        self.root = Some(id);
        self.strong_node_count += 1;
        id
    }

    /// Creates a new child [`NodeProperties`] linked under `parent_id`, inheriting debug info,
    /// rights attenuation mask, weak status, `is_weak_ok_for_child_nodes_also`, and
    /// `speculative_oplocks`.
    pub fn new_child(&mut self, parent_id: NodeId) -> NodeId {
        let (debug_info, rights_mask, is_weak, weak_ok_for_children, weak_ok, child_oplock_state) = {
            let parent = self.arena.get(parent_id).expect("parent_id must exist");
            let inherited = parent.speculative_oplocks();
            let child_oplock_state = (!inherited.is_empty()).then(|| {
                let mut state = NodeOplockState::default();
                for (dst, src) in state.speculative_oplocks.iter_mut().zip(inherited) {
                    *dst = src.clone();
                }
                state.speculative_len = inherited.len() as u8;
                Box::new(state)
            });
            (
                parent.client_debug_info.clone(),
                parent.rights_attenuation_mask,
                parent.is_weak,
                parent.is_weak_ok_for_child_nodes_also,
                parent.is_weak_ok,
                child_oplock_state,
            )
        };

        let mut child = NodeProperties::new(debug_info);
        child.parent = Some(parent_id);
        child.oplock_state = child_oplock_state;
        // Start from the parent's accumulated mask; callers further attenuate via `&= mask`
        // unless `mask == zx::Rights::SAME_RIGHTS.bits()` (`0x8000_0000`, a sentinel bit that
        // must not be ANDed into the mask or it would clear all real rights).
        child.rights_attenuation_mask = rights_mask;
        child.error_propagation_mode = ErrorPropagationMode::Propagate;

        // `is_weak` propagates at child creation time; later `SetWeak()` on parent intentionally
        // does not retroactively mark existing children weak.
        child.is_weak = is_weak;
        if !is_weak {
            self.strong_node_count += 1;
        }

        // `is_weak_ok` does not propagate to children unless `for_child_nodes_also` was set.
        if weak_ok_for_children {
            debug_assert!(weak_ok);
            child.is_weak_ok_for_child_nodes_also = true;
            child.is_weak_ok = weak_ok;
            child.is_weak_ok_from_parent = true;
        }

        let child_id = self.arena.insert(child);
        self.arena.get_mut(parent_id).expect("parent_id must exist").children.push(child_id);
        child_id
    }

    /// Inserts an already-weak, `Orphaned`, properly typed child under `parent_id` in one step
    /// (used when splicing a cached constraints subtree), avoiding needless clones of the parent's
    /// `client_debug_info` and `speculative_oplocks`.
    pub fn new_weak_orphaned_child(
        &mut self,
        parent_id: NodeId,
        logical_node_type: LogicalNodeType,
        debug_info: ClientDebugInfo,
        constraints: Option<Rc<fsysmem2::BufferCollectionConstraints>>,
    ) -> NodeId {
        let mut child = NodeProperties::new(debug_info);
        child.parent = Some(parent_id);
        child.error_propagation_mode = ErrorPropagationMode::Propagate;
        child.is_weak = true;
        child.logical_node_type = logical_node_type;
        child.node_state = NodeState::Orphaned(OrphanedNode);
        child.buffer_collection_constraints = constraints;
        let child_id = self.arena.insert(child);
        self.arena.get_mut(parent_id).expect("parent_id must exist").children.push(child_id);
        child_id
    }

    /// Replaces the [`NodeState`] stored at `id`, maintaining subtree aggregate counts and
    /// preserving `logical_node_type` across `Orphaned` replacement.
    ///
    /// Returns the previous [`NodeState`]. Because the returned state may own a live
    /// `fasync::Task`, callers MUST drop it outside `owner.borrow_mut()` to avoid re-entrant
    /// `RefCell` borrows.
    pub fn set_node_state(&mut self, id: NodeId, new_state: NodeState) -> NodeState {
        debug_assert!(!matches!(new_state, NodeState::Unbound));

        // Add `new_counts` BEFORE subtracting `old_counts` so subtree counts never transiently
        // hit zero or underflow during node transmutation (e.g., `Token` -> `Collection`).
        let new_counts = NodeCountDelta::for_state(&new_state);
        self.adjust_relevant_node_counts(id, new_counts, true);

        let old_state = {
            let props = self.arena.get_mut(id).expect("node_id must exist");
            match &new_state {
                NodeState::Token(_) => props.logical_node_type = LogicalNodeType::Token,
                NodeState::Collection(_) => props.logical_node_type = LogicalNodeType::Collection,
                NodeState::TokenGroup(_) => props.logical_node_type = LogicalNodeType::Group,
                NodeState::Orphaned(_) | NodeState::Unbound => {
                    // Preserve original logical node type across Orphaned replacement.
                }
            }
            std::mem::replace(&mut props.node_state, new_state)
        };

        if !matches!(old_state, NodeState::Unbound) {
            let old_counts = NodeCountDelta::for_state(&old_state);
            self.adjust_relevant_node_counts(id, old_counts, false);
        }

        old_state
    }

    /// Marks `id` as weak. Returns `true` if `strong_node_count` just transitioned to `0`.
    pub fn set_weak(&mut self, id: NodeId) -> bool {
        let props = self.arena.get_mut(id).expect("node_id must exist");
        if props.is_weak {
            return false;
        }
        props.is_weak = true;
        debug_assert!(self.strong_node_count >= 1);
        self.strong_node_count -= 1;
        self.strong_node_count == 0
    }

    /// Removes a leaf node (`child_count == 0`) from the tree and arena.
    ///
    /// Returns `(removed_properties, strong_nodes_hit_zero)`. Callers must:
    /// * Drop `removed_properties` outside `owner.borrow_mut()` because it may still own a live
    ///   `fasync::Task` (if not already extracted) as well as `lifetime_server_ends` (which drop
    ///   last to signal `ZX_EVENTPAIR_PEER_CLOSED`).
    /// * Invoke [`crate::node::NodeOwner::on_strong_node_count_zero`] if `strong_nodes_hit_zero`
    ///   is `true`.
    ///
    /// If the parent is a group with `which_child` set, adjusts `which_child` so it still refers to
    /// the same child after removal (decrementing it when an earlier sibling is removed), or resets
    /// it to `None` if the removed node was the selected child. Group child enumeration in
    /// `LogicalBufferCollection` runs synchronously, so a removal can't interleave with an
    /// in-progress enumeration.
    pub fn remove_leaf(&mut self, id: NodeId) -> (NodeProperties, bool) {
        let (parent_id, old_counts, is_weak, koid) = {
            let props = self.arena.get(id).expect("node_id must exist");
            debug_assert_eq!(props.child_count(), 0);
            let counts = if matches!(props.node_state, NodeState::Unbound) {
                None
            } else {
                Some(NodeCountDelta::for_state(&props.node_state))
            };
            (props.parent, counts, props.is_weak, props.node_ref.as_ref().map(|&(_, k)| k))
        };

        // Decrement counts along the ancestor chain BEFORE removing `id` from `self.arena`, since
        // `adjust_relevant_node_counts` starts at `id` and walks `props.parent` upward.
        if let Some(counts) = old_counts {
            self.adjust_relevant_node_counts(id, counts, false);
        }

        if let Some(pid) = parent_id {
            let parent = self.arena.get_mut(pid).expect("parent must exist");
            // Typically called to remove the last child, so search from the back.
            let pos = parent
                .children
                .iter()
                .rposition(|&c| c == id)
                .expect("child must be in parent.children");
            parent.children.remove(pos);
            let pos_u32 = u32::try_from(pos).expect("child index fits in u32");
            if let Some(w) = parent.which_child {
                if w == pos_u32 {
                    parent.which_child = None;
                } else if w > pos_u32 {
                    parent.which_child = Some(w - 1);
                }
            }
        } else {
            debug_assert_eq!(self.root, Some(id));
            self.root = None;
        }

        if let Some(koid) = koid {
            self.by_node_ref_koid.remove(&koid);
        }

        let strong_hit_zero = if !is_weak {
            debug_assert!(self.strong_node_count >= 1);
            self.strong_node_count -= 1;
            self.strong_node_count == 0
        } else {
            false
        };

        let removed = self.arena.remove(id).expect("node_id must exist");
        (removed, strong_hit_zero)
    }

    /// Iterates starting from `start` in breadth-first order without stack recursion.
    ///
    /// Failing nodes from the back to the front of the returned vector guarantees every node has
    /// zero children when failed and removed.
    pub fn breadth_first_order(
        &self,
        start: NodeId,
        mut filter: impl FnMut(NodeId, &NodeProperties) -> NodeFilterResult,
    ) -> Vec<NodeId> {
        let mut iterate_children_tmp = Vec::new();
        let mut result = Vec::new();

        let start_props = self.arena.get(start).expect("start node must exist");
        let start_res = filter(start, start_props);
        if start_res.keep_node {
            result.push(start);
        }
        if start_res.iterate_children {
            iterate_children_tmp.push(start);
        }

        let mut i = 0;
        while i < iterate_children_tmp.len() {
            let node_id = iterate_children_tmp[i];
            i += 1;
            let children = &self.arena.get(node_id).expect("node must exist").children;
            for &child_id in children {
                let child_props = self.arena.get(child_id).expect("child must exist");
                let child_res = filter(child_id, child_props);
                if child_res.keep_node {
                    result.push(child_id);
                }
                if child_res.iterate_children {
                    iterate_children_tmp.push(child_id);
                }
            }
        }
        result
    }

    /// Convenience breadth-first traversal keeping all nodes under `start`.
    pub fn breadth_first_all(&self, start: NodeId) -> Vec<NodeId> {
        self.breadth_first_order(start, |_, _| NodeFilterResult::default())
    }

    /// Iterates starting from `start` in depth-first pre-order using an explicit heap stack
    /// (avoiding thread stack overflow on deeply nested trees).
    pub fn depth_first_pre_order(
        &self,
        start: NodeId,
        mut filter: impl FnMut(NodeId, &NodeProperties) -> NodeFilterResult,
    ) -> Vec<NodeId> {
        struct StackLevel {
            node_id: NodeId,
            next_child: usize,
            filter_result: NodeFilterResult,
        }

        let mut result = Vec::new();
        let start_props = self.arena.get(start).expect("start node must exist");
        let mut stack = vec![StackLevel {
            node_id: start,
            next_child: 0,
            filter_result: filter(start, start_props),
        }];

        while let Some(cur) = stack.last_mut() {
            if cur.next_child == 0 && cur.filter_result.keep_node {
                result.push(cur.node_id);
            }
            if !cur.filter_result.iterate_children {
                stack.pop();
                continue;
            }
            let cur_props = self.arena.get(cur.node_id).expect("node must exist");
            if cur.next_child == cur_props.children.len() {
                stack.pop();
                continue;
            }
            let child_id = cur_props.children[cur.next_child];
            cur.next_child += 1;
            let child_props = self.arena.get(child_id).expect("child must exist");
            let child_filter = filter(child_id, child_props);
            stack.push(StackLevel {
                node_id: child_id,
                next_child: 0,
                filter_result: child_filter,
            });
        }

        result
    }

    /// Returns `true` iff `id` is currently visible under every ancestor group's `which_child`
    /// selection.
    pub fn is_visible(&self, id: NodeId) -> bool {
        let mut cur = id;
        loop {
            let props = self.arena.get(cur).expect("node must exist");
            let Some(parent_id) = props.parent else {
                return true;
            };
            let parent = self.arena.get(parent_id).expect("parent must exist");
            if let Some(which) = parent.which_child {
                debug_assert!((which as usize) < parent.children.len());
                if parent.children[which as usize] != cur {
                    return false;
                }
            }
            cur = parent_id;
        }
    }

    /// Returns `true` iff `id` has no ancestor (including itself) with
    /// `ErrorPropagationMode::DoNotPropagate`.
    pub fn is_potentially_included_in_initial_allocation(&self, id: NodeId) -> bool {
        let mut cur = Some(id);
        while let Some(nid) = cur {
            let props = self.arena.get(nid).expect("node must exist");
            if props.error_propagation_mode == ErrorPropagationMode::DoNotPropagate {
                return false;
            }
            cur = props.parent;
        }
        true
    }

    /// Walks up from `failing_node` to find the root-most node of its failure domain.
    ///
    /// * `Propagate`: continues up to parent.
    /// * `PropagateBeforeAllocation`: continues up if `!buffers_logically_allocated`, stops here
    ///   otherwise.
    /// * `DoNotPropagate`: stops here.
    pub fn find_tree_to_fail(&self, failing_node: NodeId) -> NodeId {
        let mut cur = failing_node;
        loop {
            let props = self.arena.get(cur).expect("failing_node must exist");
            let Some(parent_id) = props.parent else {
                return cur;
            };
            match props.error_propagation_mode {
                ErrorPropagationMode::Propagate => {
                    cur = parent_id;
                }
                ErrorPropagationMode::PropagateBeforeAllocation => {
                    // A `PropagateBeforeAllocation` (`SetDispensable()`) node is always allocated
                    // in the same logical allocation batch as its parent (unlike `DoNotPropagate`,
                    // which starts a separate logical allocation subtree), so their
                    // `buffers_logically_allocated` flags always match.
                    let parent = self.arena.get(parent_id).expect("parent must exist");
                    debug_assert_eq!(
                        parent.buffers_logically_allocated,
                        props.buffers_logically_allocated
                    );
                    if !props.buffers_logically_allocated {
                        cur = parent_id;
                    } else {
                        return cur;
                    }
                }
                ErrorPropagationMode::DoNotPropagate => {
                    return cur;
                }
            }
        }
    }

    fn depth_of(&self, mut id: NodeId) -> usize {
        let mut depth = 0;
        while let Some(parent) = self.arena.get(id).expect("node must exist").parent {
            depth += 1;
            id = parent;
        }
        depth
    }

    /// Computes `Node.IsAlternateFor`: returns `true` iff the lowest common ancestor of `self_id`
    /// and `other_id` has `LogicalNodeType::Group` (including if that group is now `Orphaned`).
    pub fn is_alternate_for(&self, self_id: NodeId, other_id: NodeId) -> bool {
        let mut a = self_id;
        let mut b = other_id;
        let mut da = self.depth_of(a);
        let mut db = self.depth_of(b);
        while da > db {
            a = self.arena.get(a).expect("node must exist").parent.expect("depth > 0 has parent");
            da -= 1;
        }
        while db > da {
            b = self.arena.get(b).expect("node must exist").parent.expect("depth > 0 has parent");
            db -= 1;
        }
        while a != b {
            a = self
                .arena
                .get(a)
                .expect("node must exist")
                .parent
                .expect("nodes in same tree must share a common ancestor");
            b = self
                .arena
                .get(b)
                .expect("node must exist")
                .parent
                .expect("nodes in same tree must share a common ancestor");
        }
        self.arena.get(a).expect("common ancestor must exist").is_token_group()
    }

    fn adjust_relevant_node_counts(&mut self, id: NodeId, delta: NodeCountDelta, add: bool) {
        if delta.connected_client_count == 0 {
            return;
        }
        let mut cur = Some(id);
        while let Some(nid) = cur {
            let props = self.arena.get_mut(nid).expect("ancestor must exist");
            if add {
                props.connected_client_count += delta.connected_client_count;
            } else {
                props.connected_client_count -= delta.connected_client_count;
            }
            cur = props.parent;
        }
    }
}

#[derive(Clone, Copy)]
struct NodeCountDelta {
    connected_client_count: u32,
}

impl NodeCountDelta {
    fn for_state(state: &NodeState) -> Self {
        Self { connected_client_count: u32::from(state.is_connected_type()) }
    }
}
