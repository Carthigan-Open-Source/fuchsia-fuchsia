// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Hierarchical subtree constraints oplocks (`ConstraintsOplock`).
//!
//! An upstream caller attaches a speculative oplock to a duplicated `BufferCollectionToken`
//! before sending it downstream. Every descendant `Duplicate()`, `BufferCollectionTokenGroup`,
//! and `CreateChild()` inherits membership in that speculative oplock. When every node in the
//! subtree explicitly opts in via `Node.OptInToConstraintsOplock` (providing a duplicable
//! revocation `zx::EventPair` peer) and initial allocation succeeds, sysmem snapshots the
//! subtree's constraints (including full `TokenGroup` structure) into the oplock so subsequent
//! allocations can attach the cached subtree via `BufferCollection.AttachCachedSubtree()`
//! without downstream participant IPC fan-out.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, HashMap};
use std::rc::{Rc, Weak};

use fidl::endpoints::ServerEnd;
use fidl_fuchsia_sysmem2 as fsysmem2;
use fuchsia_async as fasync;
use log::{debug, error, warn};

use crate::koid_util::get_handle_koids;
use crate::node::{SharedStream, StreamSlot};
use crate::node_properties::{
    ClientDebugInfo, ErrorPropagationMode, LogicalNodeType, NodeId, NodeTree,
};
use crate::utils::{OnSignalsSlot, RcHandle, SharedOnSignals};

/// Weak handle to an [`OplockState`], stored on `NodeProperties` and `LogicalBufferCollection`.
pub(crate) type WeakOplockState = Weak<RefCell<OplockState>>;

/// Maximum number of `Active` oplocks retained per `Allocator` connection (not per component).
/// Chosen generously above typical per-connection pipeline counts (e.g. a few dozen unique
/// Scenic/codec topologies) while preventing a single connection from exhausting sysmem memory.
const MAX_OPLOCKS_PER_ALLOCATOR: usize = 256;

/// Maximum number of `Active` oplocks retained globally across all `Allocator` connections. Bounds
/// total server memory and kernel handle usage across multi-component workloads.
const MAX_OPLOCKS_GLOBAL: usize = 1024;

/// Maximum number of in-flight `Speculative` oplocks per `Allocator` connection. Capped
/// separately from `Active` oplocks so failing speculative probes cannot evict hot active
/// entries.
const MAX_SPECULATIVE_OPLOCKS_PER_ALLOCATOR: usize = 64;

/// Maximum number of in-flight `Speculative` oplocks globally across all `Allocator` connections.
const MAX_SPECULATIVE_OPLOCKS_GLOBAL: usize = 256;

/// Maximum number of globally deduplicated participant revocation watchers
/// (`participants_by_peer_koid`). Because components share a single revocation `zx::EventPair`
/// across oplocks, typical systems use tens of entries; capping prevents a client from
/// exhausting Zircon's handle arena or spawning unbounded watcher tasks with fresh eventpairs.
const MAX_PARTICIPANT_WATCHERS_GLOBAL: usize = 1024;

/// Maximum estimated retained `CachedSubtree` bytes for `Active` oplocks per `Allocator`
/// connection.
const MAX_OPLOCK_BYTES_PER_ALLOCATOR: usize = 4 * 1024 * 1024;

/// Maximum estimated retained `CachedSubtree` bytes for `Active` oplocks globally across all
/// `Allocator` connections.
const MAX_OPLOCK_BYTES_GLOBAL: usize = 16 * 1024 * 1024;

/// Maximum number of concurrent `ConstraintsOplock` initiator channels per oplock. Allows
/// pipelined `Duplicate()` + concurrent reuse across a handful of allocations without allowing
/// unbounded task/koid amplification.
const MAX_INITIATOR_CHANNELS_PER_OPLOCK: usize = 8;

/// Maximum number of speculative oplocks tracked on a single node, counting both oplocks
/// attached directly to the node and ancestor-inherited entries. Keeps per-node `Vec` scans
/// negligible while permitting multi-layer nested delegation (e.g. app -> compositor -> driver).
pub(crate) const MAX_SPECULATIVE_OPLOCKS_PER_NODE: usize = 4;

/// Maximum recursion depth allowed in a cached subtree. Prevents stack overflow during
/// validation and splicing while easily accommodating realistic `Token` / `TokenGroup` nesting.
const MAX_OPLOCK_SUBTREE_DEPTH: usize = 16;

/// Maximum total node count (and unique participant eventpair count) allowed in a single cached
/// subtree. Bounds per-oplock memory, kernel handles, and synchronous `wait_one` sweep latency.
const MAX_OPLOCK_SUBTREE_NODES: usize = 64;

/// Returns `true` if `eventpair`'s peer is closed (or if `wait_one` fails with anything other than
/// `TIMED_OUT`, e.g. missing `ZX_RIGHT_WAIT`, treating unreadable handles as revoked rather than
/// permanently valid).
fn is_eventpair_peer_closed(eventpair: &zx::EventPair) -> bool {
    eventpair
        .wait_one(zx::Signals::EVENTPAIR_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST)
        .to_result()
        != Err(zx::Status::TIMED_OUT)
}

/// Shared participant revocation watcher keyed globally by `peer_koid` in `OplockRegistry`,
/// avoiding `O(oplocks * participants)` duplicate handles, `OnSignals` port waits, and tasks when
/// components reuse a single process-lifetime revocation `zx::EventPair` across oplocks.
struct SharedParticipantWatcher {
    eventpair: RcHandle<zx::EventPair>,
    on_signals_slot: OnSignalsSlot<zx::EventPair>,
    _task: fasync::Task<()>,
    oplocks: HashMap<u64, WeakOplockState>,
    /// Most recent synchronous sweep generation in which `eventpair` was observed alive (`0` means
    /// never swept yet).
    last_swept_gen: Cell<u64>,
}

/// Bounded two-tier (per-`Allocator` and global) LRU pool tracking oplocks ordered by
/// `(last_used_seq, oplock_id)` along with optional estimated byte-weight caps.
struct OplockLruPool {
    global_order: BTreeSet<(u64, u64)>,
    per_allocator_order: HashMap<u64, BTreeSet<(u64, u64)>>,
    /// Maps `oplock_id -> (allocator_id, weight_bytes)` for entries currently in `global_order`.
    entry_meta: HashMap<u64, (u64, usize)>,
    global_bytes: usize,
    per_allocator_bytes: HashMap<u64, usize>,
    max_per_allocator: usize,
    max_global: usize,
    max_bytes_per_allocator: usize,
    max_bytes_global: usize,
}

impl OplockLruPool {
    fn new(
        max_per_allocator: usize,
        max_global: usize,
        max_bytes_per_allocator: usize,
        max_bytes_global: usize,
    ) -> Self {
        Self {
            global_order: BTreeSet::new(),
            per_allocator_order: HashMap::new(),
            entry_meta: HashMap::new(),
            global_bytes: 0,
            per_allocator_bytes: HashMap::new(),
            max_per_allocator,
            max_global,
            max_bytes_per_allocator,
            max_bytes_global,
        }
    }

    fn fits_byte_cap(&self, weight_bytes: usize) -> bool {
        weight_bytes <= self.max_bytes_per_allocator && weight_bytes <= self.max_bytes_global
    }

    fn subtract_bytes(&mut self, oplock_id: u64) -> Option<u64> {
        let (alloc_id, bytes) = self.entry_meta.remove(&oplock_id)?;
        self.global_bytes = self.global_bytes.saturating_sub(bytes);
        if let Some(b) = self.per_allocator_bytes.get_mut(&alloc_id) {
            *b = b.saturating_sub(bytes);
            if *b == 0 {
                self.per_allocator_bytes.remove(&alloc_id);
            }
        }
        Some(alloc_id)
    }

    fn insert(&mut self, allocator_id: u64, seq: u64, oplock_id: u64, weight_bytes: usize) {
        if self.global_order.insert((seq, oplock_id)) {
            self.per_allocator_order.entry(allocator_id).or_default().insert((seq, oplock_id));
            self.entry_meta.insert(oplock_id, (allocator_id, weight_bytes));
            if weight_bytes > 0 {
                self.global_bytes = self.global_bytes.saturating_add(weight_bytes);
                let b = self.per_allocator_bytes.entry(allocator_id).or_insert(0);
                *b = b.saturating_add(weight_bytes);
            }
        }
    }

    fn remove(&mut self, allocator_id: u64, seq: u64, oplock_id: u64) {
        let key = (seq, oplock_id);
        if !self.global_order.remove(&key) {
            return;
        }
        self.subtract_bytes(oplock_id);
        if let Some(s) = self.per_allocator_order.get_mut(&allocator_id) {
            s.remove(&key);
            if s.is_empty() {
                self.per_allocator_order.remove(&allocator_id);
            }
        }
    }

    fn touch(&mut self, allocator_id: u64, old_seq: u64, new_seq: u64, oplock_id: u64) {
        if self.global_order.remove(&(old_seq, oplock_id)) {
            self.global_order.insert((new_seq, oplock_id));
        }
        if let Some(s) = self.per_allocator_order.get_mut(&allocator_id)
            && s.remove(&(old_seq, oplock_id))
        {
            s.insert((new_seq, oplock_id));
        }
    }

    fn collect_evictions(
        &mut self,
        by_id: &mut HashMap<u64, WeakOplockState>,
        allocator_id: u64,
        incoming_bytes: usize,
    ) -> Vec<Rc<RefCell<OplockState>>> {
        let mut evict = Vec::new();
        // Enforce per-Allocator count and byte caps.
        while self
            .per_allocator_order
            .get(&allocator_id)
            .is_some_and(|s| s.len() >= self.max_per_allocator)
            || self
                .per_allocator_bytes
                .get(&allocator_id)
                .copied()
                .unwrap_or(0)
                .saturating_add(incoming_bytes)
                > self.max_bytes_per_allocator
        {
            let Some(entry @ (_, old_id)) =
                self.per_allocator_order.get_mut(&allocator_id).and_then(BTreeSet::pop_first)
            else {
                break;
            };
            if self.per_allocator_order.get(&allocator_id).is_some_and(BTreeSet::is_empty) {
                self.per_allocator_order.remove(&allocator_id);
            }
            self.global_order.remove(&entry);
            self.subtract_bytes(old_id);
            if let Some(rc) = by_id.remove(&old_id).and_then(|w| w.upgrade()) {
                evict.push(rc);
            }
        }
        // Enforce global count and byte caps.
        while self.global_order.len() >= self.max_global
            || self.global_bytes.saturating_add(incoming_bytes) > self.max_bytes_global
        {
            let Some(entry @ (_, old_id)) = self.global_order.pop_first() else {
                break;
            };
            let old_alloc_id = self.subtract_bytes(old_id);
            if let Some(alloc_id) = old_alloc_id
                && let Some(s) = self.per_allocator_order.get_mut(&alloc_id)
            {
                s.remove(&entry);
                if s.is_empty() {
                    self.per_allocator_order.remove(&alloc_id);
                }
            }
            if let Some(rc) = by_id.remove(&old_id).and_then(|w| w.upgrade()) {
                evict.push(rc);
            }
        }
        evict
    }
}

/// Snapshot of a cached constraints subtree rooted at a `BufferCollectionToken` that had a
/// speculative oplock attached.
#[derive(Clone, Debug)]
pub struct CachedSubtree {
    is_group: bool,
    is_image_collection: bool,
    constraints: Option<Rc<fsysmem2::BufferCollectionConstraints>>,
    debug_info: ClientDebugInfo,
    children: Vec<CachedSubtree>,
}

impl CachedSubtree {
    /// Returns `true` if this cached subtree was learned on an image collection (`false` for raw
    /// buffer collections).
    pub(crate) fn is_image_collection(&self) -> bool {
        self.is_image_collection
    }

    /// Returns `true` if any node in this cached subtree specifies non-empty
    /// `image_format_constraints`.
    pub(crate) fn has_any_image_format_constraints(&self) -> bool {
        self.constraints
            .as_ref()
            .and_then(|c| c.image_format_constraints.as_ref())
            .is_some_and(|v| !v.is_empty())
            || self.children.iter().any(Self::has_any_image_format_constraints)
    }

    /// Returns a conservative estimate of inline and heap bytes retained by this subtree.
    fn estimated_bytes(&self) -> usize {
        let mut bytes = std::mem::size_of::<Self>().saturating_add(self.debug_info.name.len());
        if let Some(c) = &self.constraints {
            bytes =
                bytes.saturating_add(std::mem::size_of::<fsysmem2::BufferCollectionConstraints>());
            if let Some(bmc) = &c.buffer_memory_constraints
                && let Some(heaps) = &bmc.permitted_heaps
            {
                bytes = bytes.saturating_add(std::mem::size_of_val(heaps.as_slice()));
                for h in heaps {
                    if let Some(ht) = &h.heap_type {
                        bytes = bytes.saturating_add(ht.len());
                    }
                }
            }
            if let Some(ifcs) = &c.image_format_constraints {
                bytes = bytes.saturating_add(std::mem::size_of_val(ifcs.as_slice()));
                for ifc in ifcs {
                    if let Some(pfms) = &ifc.pixel_format_and_modifiers {
                        bytes = bytes.saturating_add(std::mem::size_of_val(pfms.as_slice()));
                    }
                    if let Some(css) = &ifc.color_spaces {
                        bytes = bytes.saturating_add(std::mem::size_of_val(css.as_slice()));
                    }
                }
            }
        }
        for child in &self.children {
            bytes = bytes.saturating_add(child.estimated_bytes());
        }
        bytes
    }
}

enum OplockStatus {
    Speculative,
    Active(Box<CachedSubtree>),
    Invalidated,
}

type AttachCallback = Box<dyn FnOnce(Result<Rc<RefCell<OplockState>>, fsysmem2::Error>)>;

struct InitiatorChannel {
    koid: zx::Koid,
    stream_slot: Rc<dyn StreamSlot>,
    _task: fasync::Task<()>,
    attach_waiter: Option<AttachCallback>,
}

/// Server-owned state for a single hierarchical subtree constraints oplock.
pub struct OplockState {
    id: u64,
    allocator_id: u64,
    last_used_seq: u64,
    status: OplockStatus,
    scope: fasync::ScopeHandle,
    /// Active `ConstraintsOplock` initiator channels (capped at
    /// `MAX_INITIATOR_CHANNELS_PER_OPLOCK`). Each entry owns its synchronously closable
    /// `StreamSlot`, serving task, and optional `AttachCachedSubtree()` drain waiter.
    initiators: Vec<InitiatorChannel>,
    /// Deduplicated participant revocation eventpair `peer_koid`s tracked globally in
    /// `OplockRegistry::participants_by_peer_koid` while this oplock is valid.
    participants: Vec<zx::Koid>,
    /// Number of `LogicalBufferCollection` instances currently holding this oplock between
    /// `attach_on_drain` completion and allocation completion / collection drop. Prevents
    /// one-shot `AttachCachedSubtree(O_0)` (without prior `Duplicate`) from prematurely
    /// invalidating the oplock before `maybe_allocate` finishes using it.
    in_flight_attaches: usize,
}

impl OplockState {
    pub(crate) fn id(&self) -> u64 {
        self.id
    }

    fn is_active(&self) -> bool {
        matches!(self.status, OplockStatus::Active(_))
    }

    pub(crate) fn is_speculative(&self) -> bool {
        matches!(self.status, OplockStatus::Speculative)
    }

    pub(crate) fn cached_subtree(&self) -> Option<&CachedSubtree> {
        match &self.status {
            OplockStatus::Active(tree) => Some(tree),
            _ => None,
        }
    }
}

/// Registry owning all live `ConstraintsOplock` server-end koid mappings and enforcing two-tier
/// (per-`Allocator` and global) caps with separate pools for `Speculative` and LRU `Active`
/// oplocks.
pub struct OplockRegistry {
    next_id: u64,
    next_use_seq: u64,
    next_allocator_id: u64,
    next_sweep_gen: u64,
    by_koid: HashMap<zx::Koid, Rc<RefCell<OplockState>>>,
    by_id: HashMap<u64, WeakOplockState>,
    /// Globally deduplicated participant revocation watchers keyed by `peer_koid`.
    participants_by_peer_koid: HashMap<zx::Koid, SharedParticipantWatcher>,
    max_participant_watchers: usize,
    /// Active oplocks ordered by `(last_used_seq, oplock_id)` for O(log N) LRU eviction.
    active_pool: OplockLruPool,
    /// Speculative oplocks ordered by `(last_used_seq, oplock_id)` so failing probes cannot
    /// evict proven-`Active` entries.
    speculative_pool: OplockLruPool,
}

impl Default for OplockRegistry {
    fn default() -> Self {
        Self::with_caps(
            MAX_OPLOCKS_PER_ALLOCATOR,
            MAX_OPLOCKS_GLOBAL,
            MAX_SPECULATIVE_OPLOCKS_PER_ALLOCATOR,
            MAX_SPECULATIVE_OPLOCKS_GLOBAL,
            MAX_PARTICIPANT_WATCHERS_GLOBAL,
            MAX_OPLOCK_BYTES_PER_ALLOCATOR,
            MAX_OPLOCK_BYTES_GLOBAL,
        )
    }
}

impl OplockRegistry {
    fn with_caps(
        max_per_allocator: usize,
        max_global: usize,
        max_speculative_per_allocator: usize,
        max_speculative_global: usize,
        max_participant_watchers: usize,
        max_bytes_per_allocator: usize,
        max_bytes_global: usize,
    ) -> Self {
        Self {
            next_id: 1,
            next_use_seq: 1,
            next_allocator_id: 1,
            next_sweep_gen: 1,
            by_koid: HashMap::new(),
            by_id: HashMap::new(),
            participants_by_peer_koid: HashMap::new(),
            max_participant_watchers,
            active_pool: OplockLruPool::new(
                max_per_allocator,
                max_global,
                max_bytes_per_allocator,
                max_bytes_global,
            ),
            speculative_pool: OplockLruPool::new(
                max_speculative_per_allocator,
                max_speculative_global,
                usize::MAX,
                usize::MAX,
            ),
        }
    }

    #[cfg(test)]
    pub(crate) fn new(max_per_allocator: usize, max_global: usize) -> Self {
        Self::with_caps(
            max_per_allocator,
            max_global,
            max_per_allocator,
            max_global,
            MAX_PARTICIPANT_WATCHERS_GLOBAL,
            MAX_OPLOCK_BYTES_PER_ALLOCATOR,
            MAX_OPLOCK_BYTES_GLOBAL,
        )
    }

    #[cfg(test)]
    pub(crate) fn new_with_speculative_caps(
        max_per_allocator: usize,
        max_global: usize,
        max_speculative_per_allocator: usize,
        max_speculative_global: usize,
    ) -> Self {
        Self::with_caps(
            max_per_allocator,
            max_global,
            max_speculative_per_allocator,
            max_speculative_global,
            MAX_PARTICIPANT_WATCHERS_GLOBAL,
            MAX_OPLOCK_BYTES_PER_ALLOCATOR,
            MAX_OPLOCK_BYTES_GLOBAL,
        )
    }

    /// Allocates an unforgeable server-side `Allocator` connection ID for per-allocator oplock
    /// quota enforcement.
    pub(crate) fn next_allocator_id(&mut self) -> u64 {
        let id = self.next_allocator_id;
        self.next_allocator_id += 1;
        id
    }

    /// Invalidates and drains all tracked oplocks on server shutdown.
    pub(crate) fn shutdown(registry: &Rc<RefCell<Self>>) {
        let all: Vec<Rc<RefCell<OplockState>>> =
            registry.borrow().by_id.values().filter_map(Weak::upgrade).collect();
        for st in all {
            Self::invalidate(registry, &st);
        }
    }

    #[cfg(test)]
    pub(crate) fn active_koid_count(&self) -> usize {
        self.by_koid.len()
    }

    #[cfg(test)]
    pub(crate) fn active_oplock_count(&self) -> usize {
        self.by_id.len()
    }

    #[cfg(test)]
    pub(crate) fn participant_watcher_count(&self) -> usize {
        self.participants_by_peer_koid.len()
    }

    fn alloc_use_seq(&mut self) -> u64 {
        let seq = self.next_use_seq;
        self.next_use_seq += 1;
        seq
    }

    /// Allocates a non-zero generation token for a single synchronous sweep pass so
    /// [`Self::sweep_and_check_active`] polls each shared participant watcher at most once per
    /// pass (preserving causal ordering against all messages already processed before the sweep).
    pub(crate) fn begin_sweep(&mut self) -> u64 {
        let sweep_gen = if self.next_sweep_gen == 0 { 1 } else { self.next_sweep_gen };
        self.next_sweep_gen = sweep_gen.wrapping_add(1);
        sweep_gen
    }

    fn is_participant_peer_closed(&self, peer_koid: zx::Koid) -> bool {
        self.is_participant_peer_closed_in_sweep(peer_koid, 0)
    }

    fn is_participant_peer_closed_in_sweep(&self, peer_koid: zx::Koid, sweep_gen: u64) -> bool {
        let Some(watcher) = self.participants_by_peer_koid.get(&peer_koid) else {
            return true;
        };
        if sweep_gen != 0 && watcher.last_swept_gen.get() == sweep_gen {
            return false;
        }
        if is_eventpair_peer_closed(&watcher.eventpair.0) {
            true
        } else {
            if sweep_gen != 0 {
                watcher.last_swept_gen.set(sweep_gen);
            }
            false
        }
    }

    fn on_participant_peer_closed(registry: &Rc<RefCell<Self>>, peer_koid: zx::Koid) {
        let Some(watcher) = registry.borrow_mut().participants_by_peer_koid.remove(&peer_koid)
        else {
            return;
        };
        watcher.on_signals_slot.set(None);
        let oplocks: Vec<Rc<RefCell<OplockState>>> =
            watcher.oplocks.values().filter_map(Weak::upgrade).collect();
        drop(watcher);
        for st_rc in oplocks {
            Self::invalidate(registry, &st_rc);
        }
    }

    /// Creates a new `Speculative` oplock bound to `server_end`, enforcing separate per-`Allocator`
    /// and global speculative caps so failing probes cannot evict proven-`Active` entries.
    pub(crate) fn create_speculative(
        registry: &Rc<RefCell<Self>>,
        allocator_id: u64,
        server_end: ServerEnd<fsysmem2::ConstraintsOplockMarker>,
        scope: &fasync::ScopeHandle,
    ) -> Result<Rc<RefCell<OplockState>>, zx::Status> {
        let koids =
            get_handle_koids(server_end.channel().as_handle_ref(), zx::ObjectType::CHANNEL)?;
        let server_koid = koids.this_end;

        let to_evict = {
            let mut reg = registry.borrow_mut();
            let OplockRegistry { by_id, speculative_pool, .. } = &mut *reg;
            speculative_pool.collect_evictions(by_id, allocator_id, 0)
        };
        for old in to_evict {
            Self::invalidate(registry, &old);
        }

        let (oplock_id, use_seq) = {
            let mut reg = registry.borrow_mut();
            let id = reg.next_id;
            reg.next_id += 1;
            let seq = reg.alloc_use_seq();
            (id, seq)
        };

        let state = Rc::new(RefCell::new(OplockState {
            id: oplock_id,
            allocator_id,
            last_used_seq: use_seq,
            status: OplockStatus::Speculative,
            scope: scope.clone(),
            initiators: Vec::new(),
            participants: Vec::new(),
            in_flight_attaches: 0,
        }));

        {
            let mut reg = registry.borrow_mut();
            reg.by_id.insert(oplock_id, Rc::downgrade(&state));
            reg.speculative_pool.insert(allocator_id, use_seq, oplock_id, 0);
        }

        Self::register_initiator_channel(registry, &state, server_koid, server_end, scope);
        Ok(state)
    }

    fn register_initiator_channel(
        registry: &Rc<RefCell<Self>>,
        state: &Rc<RefCell<OplockState>>,
        server_koid: zx::Koid,
        server_end: ServerEnd<fsysmem2::ConstraintsOplockMarker>,
        scope: &fasync::ScopeHandle,
    ) {
        registry.borrow_mut().by_koid.insert(server_koid, Rc::clone(state));

        let shared_stream = SharedStream::new(server_end.into_stream());
        let stream_slot = shared_stream.as_slot();
        let task = scope.compute_local(Self::serve_oplock(
            Rc::downgrade(registry),
            Rc::downgrade(state),
            server_koid,
            shared_stream,
            scope.clone(),
        ));

        state.borrow_mut().initiators.push(InitiatorChannel {
            koid: server_koid,
            stream_slot,
            _task: task,
            attach_waiter: None,
        });
    }

    async fn serve_oplock(
        reg_weak: Weak<RefCell<Self>>,
        state_weak: WeakOplockState,
        server_koid: zx::Koid,
        stream: SharedStream<fsysmem2::ConstraintsOplockRequestStream>,
        scope: fasync::ScopeHandle,
    ) {
        let mut had_protocol_error = false;
        while let Some(item) = stream.next().await {
            match item {
                Ok(fsysmem2::ConstraintsOplockRequest::Duplicate {
                    payload,
                    control_handle: _,
                }) => {
                    let Some(new_server_end) = payload.oplock_request else {
                        error!("ConstraintsOplock.Duplicate missing required oplock_request");
                        had_protocol_error = true;
                        break;
                    };
                    let (Some(reg), Some(st)) = (reg_weak.upgrade(), state_weak.upgrade()) else {
                        break;
                    };
                    if matches!(st.borrow().status, OplockStatus::Invalidated) {
                        break;
                    }
                    if st.borrow().initiators.len() >= MAX_INITIATOR_CHANNELS_PER_OPLOCK {
                        warn!(
                            "ConstraintsOplock.Duplicate exceeded MAX_INITIATOR_CHANNELS_PER_OPLOCK ({MAX_INITIATOR_CHANNELS_PER_OPLOCK}); dropping duplicate"
                        );
                        drop(new_server_end);
                        continue;
                    }
                    if let Ok(new_koids) = get_handle_koids(
                        new_server_end.channel().as_handle_ref(),
                        zx::ObjectType::CHANNEL,
                    ) {
                        Self::register_initiator_channel(
                            &reg,
                            &st,
                            new_koids.this_end,
                            new_server_end,
                            &scope,
                        );
                    }
                }
                Ok(fsysmem2::ConstraintsOplockRequest::Sync { responder }) => {
                    let _ = responder.send();
                }
                Ok(fsysmem2::ConstraintsOplockRequest::_UnknownMethod { ordinal, .. }) => {
                    error!("ConstraintsOplock unknown method ordinal {ordinal:#x}");
                    had_protocol_error = true;
                    break;
                }
                Err(err) => {
                    error!("ConstraintsOplock stream error: {err}");
                    had_protocol_error = true;
                    break;
                }
            }
        }
        stream.clear();

        // Channel closed (either dropped by client or consumed by `AttachCachedSubtree`).
        // All pipelined `Duplicate()` messages on this channel have now been processed.
        let (Some(reg), Some(st)) = (reg_weak.upgrade(), state_weak.upgrade()) else {
            return;
        };
        reg.borrow_mut().by_koid.remove(&server_koid);

        let (waiter, no_initiators_left, is_invalidated) = {
            let mut st_mut = st.borrow_mut();
            let waiter = st_mut
                .initiators
                .iter()
                .position(|ch| ch.koid == server_koid)
                .and_then(|idx| st_mut.initiators.swap_remove(idx).attach_waiter);
            let no_initiators = st_mut.initiators.is_empty();
            let is_inv = matches!(st_mut.status, OplockStatus::Invalidated);
            if !is_inv && !had_protocol_error && waiter.is_some() {
                st_mut.in_flight_attaches += 1;
            }
            (waiter, no_initiators, is_inv)
        };

        if let Some(cb) = waiter {
            if is_invalidated || had_protocol_error {
                cb(Err(fsysmem2::Error::OplockInvalidated));
            } else {
                cb(Ok(Rc::clone(&st)));
            }
        }

        if no_initiators_left && st.borrow().in_flight_attaches == 0 {
            Self::invalidate(&reg, &st);
        }
    }

    /// Registers a downstream participant's revocation `zx::EventPair` peer on all `Speculative`
    /// oplocks in `states` (handling both single and nested speculative oplocks), deduplicating
    /// participant peer koids per oplock.
    ///
    /// Returns the list of `oplock_id`s that accepted the participant handle (including oplocks
    /// that already tracked the same `peer_koid`).
    pub(crate) fn add_participant_to_oplocks(
        registry: &Rc<RefCell<Self>>,
        states: &[Rc<RefCell<OplockState>>],
        participant_eventpair: zx::EventPair,
        scope: &fasync::ScopeHandle,
    ) -> Vec<u64> {
        if states.is_empty() {
            return Vec::new();
        }
        let Ok(basic_info) = participant_eventpair.basic_info() else {
            return Vec::new();
        };
        if basic_info.object_type != zx::ObjectType::EVENTPAIR
            || !basic_info.rights.contains(zx::Rights::WAIT)
        {
            warn!("OptInToConstraintsOplock eventpair missing ZX_RIGHT_WAIT; ignoring");
            return Vec::new();
        }
        let peer_koid = basic_info.related_koid;
        // If already peer-closed before registration, invalidate all speculative oplocks now
        // (and any existing oplocks sharing this `peer_koid`).
        if is_eventpair_peer_closed(&participant_eventpair) {
            Self::on_participant_peer_closed(registry, peer_koid);
            for state in states {
                if state.borrow().is_speculative() {
                    Self::invalidate(registry, state);
                }
            }
            return Vec::new();
        }

        let mut accepted_ids = Vec::with_capacity(states.len());
        let mut newly_subscribed = Vec::new();
        let mut to_invalidate = Vec::new();
        for state in states {
            let mut st = state.borrow_mut();
            if !st.is_speculative() {
                continue;
            }
            // Deduplicate repeated eventpair peer koids per oplock while still recording opt-in
            // for this node under `st.id`.
            if st.participants.contains(&peer_koid) {
                accepted_ids.push(st.id);
                continue;
            }
            if st.participants.len() >= MAX_OPLOCK_SUBTREE_NODES {
                to_invalidate.push(Rc::clone(state));
                continue;
            }
            st.participants.push(peer_koid);
            newly_subscribed.push((st.id, Rc::downgrade(state)));
            accepted_ids.push(st.id);
        }

        if !newly_subscribed.is_empty() {
            let mut reg = registry.borrow_mut();
            let at_watcher_cap = !reg.participants_by_peer_koid.contains_key(&peer_koid)
                && reg.participants_by_peer_koid.len() >= reg.max_participant_watchers;
            if at_watcher_cap {
                warn!(
                    "OplockRegistry reached MAX_PARTICIPANT_WATCHERS_GLOBAL ({}); \
                     rejecting new participant watcher",
                    reg.max_participant_watchers
                );
                for (id, weak) in newly_subscribed {
                    accepted_ids.retain(|aid| *aid != id);
                    if let Some(st_rc) = weak.upgrade() {
                        to_invalidate.push(st_rc);
                    }
                }
            } else {
                match reg.participants_by_peer_koid.entry(peer_koid) {
                    std::collections::hash_map::Entry::Occupied(mut entry) => {
                        entry.get_mut().oplocks.extend(newly_subscribed);
                    }
                    std::collections::hash_map::Entry::Vacant(entry) => {
                        let ep = RcHandle(Rc::new(participant_eventpair));
                        // Pass `ep.clone()` BY VALUE into `OnSignals::new` (not captured in the
                        // `async move` block) so clearing `on_signals_slot` synchronously drops the
                        // `OnSignals` and its `Rc<zx::EventPair>` clone without waiting for
                        // deferred `fasync::Task` drop.
                        let on_signals = Box::pin(fasync::OnSignals::new(
                            ep.clone(),
                            zx::Signals::EVENTPAIR_PEER_CLOSED,
                        ));
                        let on_signals_slot: OnSignalsSlot<zx::EventPair> =
                            Rc::new(Cell::new(Some(on_signals)));
                        let shared_fut = SharedOnSignals(Rc::clone(&on_signals_slot));
                        let reg_weak = Rc::downgrade(registry);
                        let task = scope.compute_local(async move {
                            if shared_fut.await.is_some()
                                && let Some(reg) = reg_weak.upgrade()
                            {
                                Self::on_participant_peer_closed(&reg, peer_koid);
                            }
                        });
                        entry.insert(SharedParticipantWatcher {
                            eventpair: ep,
                            on_signals_slot,
                            _task: task,
                            oplocks: newly_subscribed.into_iter().collect(),
                            last_swept_gen: Cell::new(0),
                        });
                    }
                }
            }
        }
        for state in to_invalidate {
            Self::invalidate(registry, &state);
        }
        accepted_ids
    }

    /// Transitions a `Speculative` oplock to `Active(cached_subtree)` after verifying at least
    /// one initiator and one participant handle are present and no participant closed before
    /// activation. Promotes the entry from the speculative pool into the active LRU pool,
    /// enforcing per-`Allocator` and global active LRU caps.
    pub(crate) fn activate(
        registry: &Rc<RefCell<Self>>,
        state: &Rc<RefCell<OplockState>>,
        cached_subtree: CachedSubtree,
    ) {
        let weight_bytes = cached_subtree.estimated_bytes();
        let promote_info = {
            let reg = registry.borrow();
            let mut st = state.borrow_mut();
            if !st.is_speculative() || st.initiators.is_empty() || st.participants.is_empty() {
                None
            } else if !reg.active_pool.fits_byte_cap(weight_bytes) {
                debug!("oplock rejected: cached subtree ({weight_bytes} bytes) exceeds active cap");
                None
            } else if st.participants.iter().any(|&koid| reg.is_participant_peer_closed(koid)) {
                None
            } else {
                st.status = OplockStatus::Active(Box::new(cached_subtree));
                Some((st.id, st.allocator_id, st.last_used_seq))
            }
        };
        let Some((oplock_id, allocator_id, old_seq)) = promote_info else {
            Self::invalidate(registry, state);
            return;
        };

        let to_evict = {
            let mut reg = registry.borrow_mut();
            // Remove from speculative pool first.
            reg.speculative_pool.remove(allocator_id, old_seq, oplock_id);
            // Enforce active LRU count and byte caps before inserting.
            let OplockRegistry { by_id, active_pool, .. } = &mut *reg;
            let evict = active_pool.collect_evictions(by_id, allocator_id, weight_bytes);
            let new_seq = reg.alloc_use_seq();
            state.borrow_mut().last_used_seq = new_seq;
            reg.active_pool.insert(allocator_id, new_seq, oplock_id, weight_bytes);
            evict
        };
        for old in to_evict {
            Self::invalidate(registry, &old);
        }
    }

    /// Immediately invalidates `state`, synchronously closing all initiator `ConstraintsOplock`
    /// channels and dropping any participant `zx::EventPair` handles no longer referenced by other
    /// live oplocks, and notifying any pending attach waiters asynchronously with
    /// `Error::OplockInvalidated`.
    pub(crate) fn invalidate(registry: &Rc<RefCell<Self>>, state: &Rc<RefCell<OplockState>>) {
        let (oplock_id, allocator_id, last_used_seq, was_active, scope, initiators, participants) = {
            let mut st = state.borrow_mut();
            if matches!(st.status, OplockStatus::Invalidated) {
                return;
            }
            let was_active = st.is_active();
            st.status = OplockStatus::Invalidated;
            let initiators = std::mem::take(&mut st.initiators);
            let participants = std::mem::take(&mut st.participants);
            (
                st.id,
                st.allocator_id,
                st.last_used_seq,
                was_active,
                st.scope.clone(),
                initiators,
                participants,
            )
        };

        // Synchronously close all initiator streams BEFORE dropping `fasync::Task`s so
        // `PEER_CLOSED` is immediately visible to clients when `WaitForAllBuffersAllocated`
        // replies.
        let mut koids = Vec::with_capacity(initiators.len());
        let mut waiters = Vec::new();
        for mut init in initiators {
            koids.push(init.koid);
            init.stream_slot.close_stream();
            if let Some(cb) = init.attach_waiter.take() {
                waiters.push(cb);
            }
            drop(init);
        }

        let dropped_watchers = {
            let mut reg_guard = registry.borrow_mut();
            let reg = &mut *reg_guard;
            for k in koids {
                reg.by_koid.remove(&k);
            }
            reg.by_id.remove(&oplock_id);
            if was_active {
                reg.active_pool.remove(allocator_id, last_used_seq, oplock_id);
            } else {
                reg.speculative_pool.remove(allocator_id, last_used_seq, oplock_id);
            }
            let mut dropped = Vec::new();
            for peer_koid in participants {
                let remove_watcher =
                    reg.participants_by_peer_koid.get_mut(&peer_koid).is_some_and(|watcher| {
                        watcher.oplocks.remove(&oplock_id);
                        watcher.oplocks.is_empty()
                    });
                if remove_watcher
                    && let Some(watcher) = reg.participants_by_peer_koid.remove(&peer_koid)
                {
                    dropped.push(watcher);
                }
            }
            dropped
        };

        // Synchronously cancel and drop any shared participant watchers that have no remaining
        // referencing oplocks.
        for watcher in dropped_watchers {
            watcher.on_signals_slot.set(None);
            drop(watcher);
        }

        // Defer waiter callbacks onto the executor scope so `invalidate()` never synchronously
        // re-enters a caller holding `RefCell<LogicalBufferCollection>` mutably.
        if !waiters.is_empty() {
            scope.spawn_local(async move {
                for cb in waiters {
                    cb(Err(fsysmem2::Error::OplockInvalidated));
                }
            });
        }
    }

    /// Centralized synchronous sweep: verifies `state` is `Active` and synchronously checks
    /// `wait_one(ZX_EVENTPAIR_PEER_CLOSED, INFINITE_PAST)` on every participant handle so sysmem
    /// never drops the ball on client-established causal ordering w.r.t. participant revocation.
    ///
    /// If `state` is still `Speculative`, returns `false` without invalidating it so an early
    /// `AttachCachedSubtree` cannot destroy an unrelated in-flight speculative oplock.
    pub(crate) fn sweep_and_check_active(
        registry: &Rc<RefCell<Self>>,
        state: &Rc<RefCell<OplockState>>,
        sweep_gen: u64,
    ) -> bool {
        let (ok, closed_koid) = {
            let reg = registry.borrow();
            let st = state.borrow();
            if !st.is_active() {
                (false, None)
            } else if let Some(koid) = st
                .participants
                .iter()
                .copied()
                .find(|&koid| reg.is_participant_peer_closed_in_sweep(koid, sweep_gen))
            {
                (false, Some(koid))
            } else {
                (true, None)
            }
        };
        if let Some(koid) = closed_koid {
            Self::on_participant_peer_closed(registry, koid);
            if state.borrow().is_active() {
                Self::invalidate(registry, state);
            }
        }
        ok
    }

    /// Resolves `oplock_client_channel` (passed to `BufferCollection.AttachCachedSubtree`),
    /// drops the client end so any pipelined `Duplicate(S_1)` on that channel drains via Zircon
    /// channel FIFO, refreshes LRU recency on active oplocks, and invokes `on_ready`
    /// asynchronously on `scope` once drained (or immediately deferred onto `scope` on error).
    pub(crate) fn attach_on_drain(
        registry: &Rc<RefCell<Self>>,
        oplock_client_channel: zx::Channel,
        scope: &fasync::ScopeHandle,
        on_ready: AttachCallback,
    ) {
        let defer_err = |cb: AttachCallback| {
            scope.spawn_local(async move {
                cb(Err(fsysmem2::Error::OplockInvalidated));
            });
        };

        let Ok(koids) =
            get_handle_koids(oplock_client_channel.as_handle_ref(), zx::ObjectType::CHANNEL)
        else {
            drop(oplock_client_channel);
            defer_err(on_ready);
            return;
        };
        let server_koid = koids.that_end;
        let maybe_state = registry.borrow().by_koid.get(&server_koid).cloned();
        let Some(state) = maybe_state else {
            drop(oplock_client_channel);
            defer_err(on_ready);
            return;
        };

        let lru_refresh = {
            let mut st = state.borrow_mut();
            if matches!(st.status, OplockStatus::Invalidated) {
                drop(st);
                drop(oplock_client_channel);
                defer_err(on_ready);
                return;
            }
            let Some(init) = st.initiators.iter_mut().find(|ch| ch.koid == server_koid) else {
                drop(st);
                drop(oplock_client_channel);
                defer_err(on_ready);
                return;
            };
            init.attach_waiter = Some(on_ready);
            st.is_active().then_some((st.id, st.allocator_id, st.last_used_seq))
        };

        // Refresh LRU position for active oplocks on cache hit.
        if let Some((oplock_id, allocator_id, old_seq)) = lru_refresh {
            let mut reg = registry.borrow_mut();
            let new_seq = reg.alloc_use_seq();
            reg.active_pool.touch(allocator_id, old_seq, new_seq, oplock_id);
            state.borrow_mut().last_used_seq = new_seq;
        }

        // Dropping `oplock_client_channel` signals `PEER_CLOSED` on `server_koid` *after* any
        // pipelined `Duplicate()` messages, waking `serve_oplock` to drain them and fire `on_ready`.
        drop(oplock_client_channel);
    }

    /// Releases one in-flight attach reference previously granted via `attach_on_drain`. If no
    /// initiator channels or in-flight attaches remain, invalidates the oplock immediately.
    pub(crate) fn release_attach(registry: &Rc<RefCell<Self>>, state: &Rc<RefCell<OplockState>>) {
        let should_invalidate = {
            let mut st = state.borrow_mut();
            st.in_flight_attaches = st.in_flight_attaches.saturating_sub(1);
            st.in_flight_attaches == 0
                && st.initiators.is_empty()
                && !matches!(st.status, OplockStatus::Invalidated)
        };
        if should_invalidate {
            Self::invalidate(registry, state);
        }
    }
}

/// Validates that every node in the subtree rooted at `node_id` explicitly opted in to
/// `oplock_id` and conforms to size-independence, `must_match_vmo`, propagation, readiness, and
/// depth/node-count bounds, returning a [`CachedSubtree`] snapshot on success or `None` if any
/// node declined or violated the rules.
pub(crate) fn validate_and_snapshot_subtree(
    tree: &NodeTree,
    node_id: NodeId,
    oplock_id: u64,
    is_image_collection: bool,
) -> Option<CachedSubtree> {
    let mut node_count = 0usize;
    let snapshot = validate_and_snapshot_subtree_inner(
        tree,
        node_id,
        oplock_id,
        is_image_collection,
        0,
        &mut node_count,
    )?;
    if !is_image_collection && snapshot.has_any_image_format_constraints() {
        debug!("oplock rejected: non-image collection subtree contains image_format_constraints");
        return None;
    }
    Some(snapshot)
}

/// Returns `true` if `c` contains extent-dependent constraints that cannot be safely cached
/// across allocations of different image dimensions.
///
/// Rationale:
/// - **Non-image exemption:** Raw/linear buffer collections (where neither the overall collection
///   nor this node has `ImageFormatConstraints`) have no 2D image extent concept, so
///   `min_size_bytes` is allowed.
/// - **Field-selection criterion:** Upper-bound and alignment/padding fields (`max_size`,
///   `max_bytes_per_row`, `size_alignment`, `bytes_per_row_divisor`, `pad_for_block_size`) are
///   inherently size-independent hardware capabilities and are permitted. Lower-bound /
///   extent-pinning fields (`min_size`, `min_bytes_per_row`, `required_min_size`,
///   `required_max_size`, `required_max_size_list`, and `min_size_bytes > 1` on image
///   collections) can bake the learning allocation's specific dimensions into the cached subtree
///   and are rejected.
/// - **Neutral defaults & Vulkan `{1, 1}` placeholder:** Accepts FIDL's neutral defaults
///   (`min_size_bytes <= 1`, `required_min_size == {u32::MAX, u32::MAX}`) as well as `{1, 1}`
///   placeholders for `min_size` and `required_max_size` (since Vulkan forbids `0` extents and
///   ICDs such as Gfxstream translate `vk::Extent3D{1, 1, 1}` into `required_max_size = {1, 1}` /
///   `min_size = {1, 1}` with `min_bytes_per_row = 0`, which every valid image satisfies).
///   `min_bytes_per_row > 0` and `min_size_bytes > 1` remain rejected, so ICDs that currently emit
///   non-zero `min_bytes_per_row` or aligned heights (such as Lavapipe and Turnip) safely fall back
///   rather than risking caching extent-dependent constraints.
///   TODO(https://fxbug.dev/598473589): Enable oplock activation on Lavapipe and Turnip once they
///   express alignment via `bytes_per_row_divisor` / `pad_for_block_size` without extent-dependent
///   `min_bytes_per_row` or aligned heights.
fn has_extent_dependent_constraints(
    c: &fsysmem2::BufferCollectionConstraints,
    is_image_collection: bool,
) -> bool {
    let ifcs = c.image_format_constraints.as_deref().unwrap_or(&[]);
    let has_local_ifcs = !ifcs.is_empty();

    if (is_image_collection || has_local_ifcs)
        && c.buffer_memory_constraints
            .as_ref()
            .and_then(|bmc| bmc.min_size_bytes)
            .is_some_and(|v| v > 1)
    {
        debug!("oplock rejected: extent-dependent BufferMemoryConstraints.min_size_bytes > 1");
        return true;
    }

    for ifc in ifcs {
        if ifc.min_size.is_some_and(|s| s.width > 1 || s.height > 1) {
            debug!("oplock rejected: extent-dependent ImageFormatConstraints.min_size");
            return true;
        }
        if ifc.min_bytes_per_row.is_some_and(|v| v > 0) {
            debug!("oplock rejected: extent-dependent ImageFormatConstraints.min_bytes_per_row");
            return true;
        }
        if ifc.required_min_size.is_some_and(|s| s.width != u32::MAX || s.height != u32::MAX) {
            debug!("oplock rejected: extent-dependent ImageFormatConstraints.required_min_size");
            return true;
        }
        if ifc.required_max_size.is_some_and(|s| s.width > 1 || s.height > 1) {
            debug!("oplock rejected: extent-dependent ImageFormatConstraints.required_max_size");
            return true;
        }
        if ifc.required_max_size_list.as_ref().is_some_and(|v| !v.is_empty()) {
            debug!(
                "oplock rejected: extent-dependent ImageFormatConstraints.required_max_size_list"
            );
            return true;
        }
    }
    false
}

fn validate_and_snapshot_subtree_inner(
    tree: &NodeTree,
    node_id: NodeId,
    oplock_id: u64,
    is_image_collection: bool,
    depth: usize,
    node_count: &mut usize,
) -> Option<CachedSubtree> {
    if depth >= MAX_OPLOCK_SUBTREE_DEPTH || *node_count >= MAX_OPLOCK_SUBTREE_NODES {
        return None;
    }
    *node_count += 1;

    let props = tree.get(node_id)?;

    // Reject `DoNotPropagate` nodes (e.g. `AttachToken()` subtrees) and nodes not ready for
    // allocation so unallocated or isolated subtrees are never spliced as `Propagate`.
    if props.error_propagation_mode == ErrorPropagationMode::DoNotPropagate
        || !props.node_state().ready_for_allocation(props.has_constraints())
    {
        return None;
    }

    // Every node in the subtree (including `BufferCollectionTokenGroup` nodes and unconstrained
    // fallback children) must have explicitly opted in to this specific `oplock_id`.
    if !props.oplock_opted_in_for(oplock_id) {
        return None;
    }

    let is_group = props.is_token_group();
    let constraints = if is_group {
        // Empty groups are not cacheable.
        if props.children().is_empty() {
            return None;
        }
        None
    } else {
        // Opting-in participants must not use `must_match_vmo` (which is not stored in
        // `CachedSubtree`).
        if props.must_match_settings().is_some() {
            debug!("oplock rejected: participant set must_match_vmo");
            return None;
        }
        if let Some(c) = props.buffer_collection_constraints()
            && has_extent_dependent_constraints(c, is_image_collection)
        {
            return None;
        }
        props.buffer_collection_constraints_rc().cloned()
    };

    if props.children().len() > MAX_OPLOCK_SUBTREE_NODES - *node_count {
        return None;
    }
    let mut children = Vec::with_capacity(props.children().len());
    for &cid in props.children() {
        children.push(validate_and_snapshot_subtree_inner(
            tree,
            cid,
            oplock_id,
            is_image_collection,
            depth + 1,
            node_count,
        )?);
    }

    Some(CachedSubtree {
        is_group,
        is_image_collection,
        constraints,
        debug_info: props.client_debug_info.clone(),
        children,
    })
}

/// Splices a validated [`CachedSubtree`] into `tree` under `parent_id` as ready weak orphaned
/// nodes (`LogicalNodeType::Group` for groups, `LogicalNodeType::Collection` for all other nodes),
/// so every node in the subtree contributes constraints only and never receives live VMOs or holds
/// strong lifetime references.
pub(crate) fn splice_cached_subtree(
    tree: &mut NodeTree,
    parent_id: NodeId,
    subtree: &CachedSubtree,
) {
    let logical_node_type =
        if subtree.is_group { LogicalNodeType::Group } else { LogicalNodeType::Collection };
    let cid = tree.new_weak_orphaned_child(
        parent_id,
        logical_node_type,
        subtree.debug_info.clone(),
        subtree.constraints.clone(),
    );

    for grand_child in &subtree.children {
        splice_cached_subtree(tree, cid, grand_child);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fidl::endpoints::{Proxy as _, create_endpoints};
    use fidl_fuchsia_images2 as fimages2;
    use fidl_fuchsia_math as fmath;
    use futures::channel::oneshot;

    use crate::node::NodeState;
    use crate::node::orphaned::OrphanedNode;

    fn base_ifc() -> fsysmem2::ImageFormatConstraints {
        fsysmem2::ImageFormatConstraints {
            pixel_format: Some(fimages2::PixelFormat::R8G8B8A8),
            color_spaces: Some(vec![fimages2::ColorSpace::Srgb]),
            bytes_per_row_divisor: Some(64),
            ..Default::default()
        }
    }

    fn dummy_cached_subtree() -> CachedSubtree {
        CachedSubtree {
            is_group: false,
            is_image_collection: false,
            constraints: None,
            debug_info: ClientDebugInfo::default(),
            children: Vec::new(),
        }
    }

    #[fuchsia::test]
    fn has_extent_dependent_constraints_table_driven() {
        // Raw buffer (non-image collection, no local IFCs): min_size_bytes allowed.
        let raw_buf = fsysmem2::BufferCollectionConstraints {
            buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                min_size_bytes: Some(65536),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(!has_extent_dependent_constraints(&raw_buf, false));
        // Same constraints on an image collection (even without local IFCs): rejected.
        assert!(has_extent_dependent_constraints(&raw_buf, true));

        // Neutral default min_size_bytes == 1 on image collection: allowed.
        let neutral_min_bytes = fsysmem2::BufferCollectionConstraints {
            buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                min_size_bytes: Some(1),
                ..Default::default()
            }),
            image_format_constraints: Some(vec![base_ifc()]),
            ..Default::default()
        };
        assert!(!has_extent_dependent_constraints(&neutral_min_bytes, true));
        assert!(!has_extent_dependent_constraints(&neutral_min_bytes, false));

        // min_size_bytes == 2 with local IFCs: rejected even if is_image_collection == false.
        let bad_min_bytes = fsysmem2::BufferCollectionConstraints {
            buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                min_size_bytes: Some(2),
                ..Default::default()
            }),
            image_format_constraints: Some(vec![base_ifc()]),
            ..Default::default()
        };
        assert!(has_extent_dependent_constraints(&bad_min_bytes, false));

        // Table-driven IFC checks: neutral defaults, {1, 1} placeholders,
        // and each rejected field (width-only and height-only).
        let cases: &[(&str, fsysmem2::ImageFormatConstraints, bool)] = &[
            ("base", base_ifc(), false),
            (
                "neutral required_min_size MAX",
                fsysmem2::ImageFormatConstraints {
                    required_min_size: Some(fmath::SizeU { width: u32::MAX, height: u32::MAX }),
                    ..base_ifc()
                },
                false,
            ),
            (
                "placeholder min_size 1x1",
                fsysmem2::ImageFormatConstraints {
                    min_size: Some(fmath::SizeU { width: 1, height: 1 }),
                    ..base_ifc()
                },
                false,
            ),
            (
                "placeholder required_max_size 1x1",
                fsysmem2::ImageFormatConstraints {
                    required_max_size: Some(fmath::SizeU { width: 1, height: 1 }),
                    ..base_ifc()
                },
                false,
            ),
            (
                "min_bytes_per_row 0",
                fsysmem2::ImageFormatConstraints { min_bytes_per_row: Some(0), ..base_ifc() },
                false,
            ),
            (
                "max_size allowed",
                fsysmem2::ImageFormatConstraints {
                    max_size: Some(fmath::SizeU { width: 4096, height: 4096 }),
                    ..base_ifc()
                },
                false,
            ),
            (
                "min_size width > 1",
                fsysmem2::ImageFormatConstraints {
                    min_size: Some(fmath::SizeU { width: 2, height: 1 }),
                    ..base_ifc()
                },
                true,
            ),
            (
                "min_size height > 1",
                fsysmem2::ImageFormatConstraints {
                    min_size: Some(fmath::SizeU { width: 1, height: 2 }),
                    ..base_ifc()
                },
                true,
            ),
            (
                "min_bytes_per_row > 0",
                fsysmem2::ImageFormatConstraints { min_bytes_per_row: Some(64), ..base_ifc() },
                true,
            ),
            (
                "required_min_size width != MAX",
                fsysmem2::ImageFormatConstraints {
                    required_min_size: Some(fmath::SizeU { width: 64, height: u32::MAX }),
                    ..base_ifc()
                },
                true,
            ),
            (
                "required_min_size height != MAX",
                fsysmem2::ImageFormatConstraints {
                    required_min_size: Some(fmath::SizeU { width: u32::MAX, height: 64 }),
                    ..base_ifc()
                },
                true,
            ),
            (
                "required_max_size width > 1",
                fsysmem2::ImageFormatConstraints {
                    required_max_size: Some(fmath::SizeU { width: 2, height: 1 }),
                    ..base_ifc()
                },
                true,
            ),
            (
                "required_max_size height > 1",
                fsysmem2::ImageFormatConstraints {
                    required_max_size: Some(fmath::SizeU { width: 1, height: 2 }),
                    ..base_ifc()
                },
                true,
            ),
            (
                "required_max_size_list non-empty",
                fsysmem2::ImageFormatConstraints {
                    required_max_size_list: Some(vec![fmath::SizeU { width: 64, height: 64 }]),
                    ..base_ifc()
                },
                true,
            ),
        ];

        for (name, ifc, expected_rejected) in cases {
            let c = fsysmem2::BufferCollectionConstraints {
                image_format_constraints: Some(vec![ifc.clone()]),
                ..Default::default()
            };
            assert_eq!(
                has_extent_dependent_constraints(&c, true),
                *expected_rejected,
                "case {name}"
            );
        }
    }

    #[fuchsia::test]
    async fn synchronous_sweep_activate_and_add_participant_without_executor_poll() {
        let scope = fasync::Scope::new();
        let reg = Rc::new(RefCell::new(OplockRegistry::default()));

        // 1. add_participant_to_oplocks with already-closed eventpair invalidates synchronously.
        let (o1_client, o1_server) = create_endpoints::<fsysmem2::ConstraintsOplockMarker>();
        let st1 = OplockRegistry::create_speculative(&reg, 1, o1_server, scope.as_handle())
            .expect("create_speculative");
        let (ep_client, ep_server) = zx::EventPair::create();
        drop(ep_client);
        let accepted = OplockRegistry::add_participant_to_oplocks(
            &reg,
            &[Rc::clone(&st1)],
            ep_server,
            scope.as_handle(),
        );
        assert!(accepted.is_empty());
        assert_eq!(
            o1_client
                .channel()
                .wait_one(zx::Signals::CHANNEL_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST)
                .to_result(),
            Ok(zx::Signals::CHANNEL_PEER_CLOSED)
        );
        assert_eq!(reg.borrow().active_oplock_count(), 0);

        // 2. activate() sees participant dropped without polling executor -> invalidates synchronously.
        let (o2_client, o2_server) = create_endpoints::<fsysmem2::ConstraintsOplockMarker>();
        let st2 = OplockRegistry::create_speculative(&reg, 1, o2_server, scope.as_handle())
            .expect("create_speculative");
        let (ep2_client, ep2_server) = zx::EventPair::create();
        let accepted = OplockRegistry::add_participant_to_oplocks(
            &reg,
            &[Rc::clone(&st2)],
            ep2_server,
            scope.as_handle(),
        );
        assert_eq!(accepted.len(), 1);
        drop(ep2_client);
        OplockRegistry::activate(&reg, &st2, dummy_cached_subtree());
        assert_eq!(
            o2_client
                .channel()
                .wait_one(zx::Signals::CHANNEL_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST)
                .to_result(),
            Ok(zx::Signals::CHANNEL_PEER_CLOSED)
        );
        assert_eq!(reg.borrow().active_oplock_count(), 0);

        // 3. sweep_and_check_active() deduplicates polls within a sweep generation and sees a
        // dropped participant without polling the executor, fanning out revocation to siblings.
        let (o3_client, o3_server) = create_endpoints::<fsysmem2::ConstraintsOplockMarker>();
        let st3 = OplockRegistry::create_speculative(&reg, 1, o3_server, scope.as_handle())
            .expect("create_speculative");
        let (o3_sib_client, o3_sib_server) =
            create_endpoints::<fsysmem2::ConstraintsOplockMarker>();
        let st3_sib = OplockRegistry::create_speculative(&reg, 1, o3_sib_server, scope.as_handle())
            .expect("create_speculative sibling");
        let (ep3_client, ep3_server) = zx::EventPair::create();
        let ep3_server_dup = ep3_server.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
        assert_eq!(
            OplockRegistry::add_participant_to_oplocks(
                &reg,
                &[Rc::clone(&st3)],
                ep3_server,
                scope.as_handle(),
            )
            .len(),
            1
        );
        assert_eq!(
            OplockRegistry::add_participant_to_oplocks(
                &reg,
                &[Rc::clone(&st3_sib)],
                ep3_server_dup,
                scope.as_handle(),
            )
            .len(),
            1
        );
        OplockRegistry::activate(&reg, &st3, dummy_cached_subtree());
        OplockRegistry::activate(&reg, &st3_sib, dummy_cached_subtree());
        let sweep_gen1 = reg.borrow_mut().begin_sweep();
        assert!(OplockRegistry::sweep_and_check_active(&reg, &st3, sweep_gen1));
        drop(ep3_client);
        // Reusing `sweep_gen1` skips re-polling the shared watcher (in production a generation is
        // only shared across a single synchronous sweep pass).
        assert!(OplockRegistry::sweep_and_check_active(&reg, &st3_sib, sweep_gen1));
        let sweep_gen2 = reg.borrow_mut().begin_sweep();
        assert!(!OplockRegistry::sweep_and_check_active(&reg, &st3, sweep_gen2));
        for ch in [o3_client.channel(), o3_sib_client.channel()] {
            assert_eq!(
                ch.wait_one(zx::Signals::CHANNEL_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST)
                    .to_result(),
                Ok(zx::Signals::CHANNEL_PEER_CLOSED)
            );
        }
        assert_eq!(reg.borrow().active_oplock_count(), 0);
        assert_eq!(reg.borrow().active_koid_count(), 0);
        assert_eq!(reg.borrow().participant_watcher_count(), 0);
    }

    #[fuchsia::test]
    async fn participant_cap_and_koid_dedup_and_rights() {
        let scope = fasync::Scope::new();
        let reg = Rc::new(RefCell::new(OplockRegistry::default()));

        // Missing ZX_RIGHT_WAIT is rejected.
        let (_o0_client, o0_server) = create_endpoints::<fsysmem2::ConstraintsOplockMarker>();
        let st0 = OplockRegistry::create_speculative(&reg, 1, o0_server, scope.as_handle())
            .expect("create_speculative");
        let (ep_client, ep_server) = zx::EventPair::create();
        let no_wait = ep_server.replace_handle(zx::Rights::TRANSFER).unwrap();
        assert!(
            OplockRegistry::add_participant_to_oplocks(
                &reg,
                &[Rc::clone(&st0)],
                no_wait,
                scope.as_handle(),
            )
            .is_empty()
        );
        drop(ep_client);
        OplockRegistry::invalidate(&reg, &st0);

        // Deduplication: sending MAX_OPLOCK_SUBTREE_NODES + 10 duplicates of the SAME eventpair
        // stays at 1 unique participant and still returns st1.id each time.
        let (_o1_client, o1_server) = create_endpoints::<fsysmem2::ConstraintsOplockMarker>();
        let st1 = OplockRegistry::create_speculative(&reg, 1, o1_server, scope.as_handle())
            .expect("create_speculative");
        let (shared_client, shared_server) = zx::EventPair::create();
        for _ in 0..(MAX_OPLOCK_SUBTREE_NODES + 10) {
            let dup = shared_server.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
            let ids = OplockRegistry::add_participant_to_oplocks(
                &reg,
                &[Rc::clone(&st1)],
                dup,
                scope.as_handle(),
            );
            assert_eq!(ids, vec![st1.borrow().id()]);
        }
        assert_eq!(st1.borrow().participants.len(), 1);
        drop((shared_client, shared_server));
        OplockRegistry::invalidate(&reg, &st1);

        // Distinct participants exceeding MAX_OPLOCK_SUBTREE_NODES invalidates immediately.
        let (o2_client, o2_server) = create_endpoints::<fsysmem2::ConstraintsOplockMarker>();
        let st2 = OplockRegistry::create_speculative(&reg, 1, o2_server, scope.as_handle())
            .expect("create_speculative");
        let mut client_eps = Vec::new();
        for _ in 0..MAX_OPLOCK_SUBTREE_NODES {
            let (c, s) = zx::EventPair::create();
            client_eps.push(c);
            let ids = OplockRegistry::add_participant_to_oplocks(
                &reg,
                &[Rc::clone(&st2)],
                s,
                scope.as_handle(),
            );
            assert_eq!(ids.len(), 1);
        }
        let (extra_c, extra_s) = zx::EventPair::create();
        client_eps.push(extra_c);
        let ids = OplockRegistry::add_participant_to_oplocks(
            &reg,
            &[Rc::clone(&st2)],
            extra_s,
            scope.as_handle(),
        );
        assert!(ids.is_empty());
        assert_eq!(
            o2_client
                .channel()
                .wait_one(zx::Signals::CHANNEL_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST)
                .to_result(),
            Ok(zx::Signals::CHANNEL_PEER_CLOSED)
        );
        for ep in &client_eps {
            assert_eq!(
                ep.wait_one(
                    zx::Signals::EVENTPAIR_PEER_CLOSED,
                    zx::MonotonicInstant::INFINITE_PAST
                )
                .to_result(),
                Ok(zx::Signals::EVENTPAIR_PEER_CLOSED)
            );
        }
        assert_eq!(reg.borrow().active_oplock_count(), 0);
    }

    #[fuchsia::test]
    async fn lifecycle_all_initiators_closed_sync_and_protocol_errors() {
        let scope = fasync::Scope::new();
        let reg = Rc::new(RefCell::new(OplockRegistry::default()));

        // 1. Closing all initiator channels invalidates the oplock and closes participant handles.
        let (o1_client, o1_server) = create_endpoints::<fsysmem2::ConstraintsOplockMarker>();
        let st1 = OplockRegistry::create_speculative(&reg, 1, o1_server, scope.as_handle())
            .expect("create_speculative");
        let (p1_client, p1_server) = zx::EventPair::create();
        OplockRegistry::add_participant_to_oplocks(
            &reg,
            &[Rc::clone(&st1)],
            p1_server,
            scope.as_handle(),
        );
        OplockRegistry::activate(&reg, &st1, dummy_cached_subtree());

        // Duplicate + Sync.
        let o1_proxy = o1_client.into_proxy();
        let (o1_dup_client, o1_dup_server) =
            create_endpoints::<fsysmem2::ConstraintsOplockMarker>();
        o1_proxy
            .duplicate(fsysmem2::ConstraintsOplockDuplicateRequest {
                oplock_request: Some(o1_dup_server),
                ..Default::default()
            })
            .unwrap();
        o1_proxy.sync().await.unwrap();
        assert_eq!(reg.borrow().active_koid_count(), 2);

        drop(o1_proxy);
        drop(o1_dup_client);
        fasync::OnSignals::new(&p1_client, zx::Signals::EVENTPAIR_PEER_CLOSED).await.unwrap();
        assert_eq!(reg.borrow().active_oplock_count(), 0);
        assert_eq!(reg.borrow().active_koid_count(), 0);

        // 2. activate() when all initiators already closed before learning finished.
        let (o2_client, o2_server) = create_endpoints::<fsysmem2::ConstraintsOplockMarker>();
        let st2 = OplockRegistry::create_speculative(&reg, 1, o2_server, scope.as_handle())
            .expect("create_speculative");
        let (p2_client, p2_server) = zx::EventPair::create();
        OplockRegistry::add_participant_to_oplocks(
            &reg,
            &[Rc::clone(&st2)],
            p2_server,
            scope.as_handle(),
        );
        drop(o2_client);
        // Yield so serve_oplock observes PEER_CLOSED and removes initiator.
        fasync::OnSignals::new(&p2_client, zx::Signals::EVENTPAIR_PEER_CLOSED).await.unwrap();
        OplockRegistry::activate(&reg, &st2, dummy_cached_subtree());
        assert_eq!(reg.borrow().active_oplock_count(), 0);

        // 3. Duplicate with oplock_request: None before attach_on_drain() resolves waiter with Err.
        let (o3_client, o3_server) = create_endpoints::<fsysmem2::ConstraintsOplockMarker>();
        let st3 = OplockRegistry::create_speculative(&reg, 1, o3_server, scope.as_handle())
            .expect("create_speculative");
        let (_p3_client, p3_server) = zx::EventPair::create();
        OplockRegistry::add_participant_to_oplocks(
            &reg,
            &[Rc::clone(&st3)],
            p3_server,
            scope.as_handle(),
        );
        OplockRegistry::activate(&reg, &st3, dummy_cached_subtree());
        let o3_proxy = o3_client.into_proxy();
        o3_proxy.duplicate(fsysmem2::ConstraintsOplockDuplicateRequest::default()).unwrap();
        let o3_chan = o3_proxy.into_channel().unwrap().into_zx_channel();
        let (tx, rx) = oneshot::channel();
        OplockRegistry::attach_on_drain(
            &reg,
            o3_chan,
            scope.as_handle(),
            Box::new(move |res| {
                let _ = tx.send(res.err());
            }),
        );
        assert_eq!(rx.await.unwrap(), Some(fsysmem2::Error::OplockInvalidated));

        // 4. Invalid/garbage message on oplock channel before attach_on_drain() resolves waiter with Err.
        let (o4_client, o4_server) = create_endpoints::<fsysmem2::ConstraintsOplockMarker>();
        let st4 = OplockRegistry::create_speculative(&reg, 1, o4_server, scope.as_handle())
            .expect("create_speculative");
        let (_p4_client, p4_server) = zx::EventPair::create();
        OplockRegistry::add_participant_to_oplocks(
            &reg,
            &[Rc::clone(&st4)],
            p4_server,
            scope.as_handle(),
        );
        OplockRegistry::activate(&reg, &st4, dummy_cached_subtree());
        let o4_chan = o4_client.into_channel();
        o4_chan.write(&[0xff; 16], &mut []).unwrap();
        let (tx4, rx4) = oneshot::channel();
        OplockRegistry::attach_on_drain(
            &reg,
            o4_chan,
            scope.as_handle(),
            Box::new(move |res| {
                let _ = tx4.send(res.err());
            }),
        );
        assert_eq!(rx4.await.unwrap(), Some(fsysmem2::Error::OplockInvalidated));
    }

    #[fuchsia::test]
    async fn participant_revocation_while_attach_waiter_pending_and_initiator_cap() {
        let scope = fasync::Scope::new();
        let reg = Rc::new(RefCell::new(OplockRegistry::default()));

        // 1. Participant revocation while attach_waiter is pending resolves waiter with Err.
        let (o1_client, o1_server) = create_endpoints::<fsysmem2::ConstraintsOplockMarker>();
        let st1 = OplockRegistry::create_speculative(&reg, 1, o1_server, scope.as_handle())
            .expect("create_speculative");
        let (p1_client, p1_server) = zx::EventPair::create();
        OplockRegistry::add_participant_to_oplocks(
            &reg,
            &[Rc::clone(&st1)],
            p1_server,
            scope.as_handle(),
        );
        OplockRegistry::activate(&reg, &st1, dummy_cached_subtree());

        let (tx, rx) = oneshot::channel();
        OplockRegistry::attach_on_drain(
            &reg,
            o1_client.into_channel(),
            scope.as_handle(),
            Box::new(move |res| {
                let _ = tx.send(res.err());
            }),
        );
        // Immediately revoke participant before polling executor -> invalidate() runs with waiter queued.
        drop(p1_client);
        OplockRegistry::invalidate(&reg, &st1);
        assert_eq!(rx.await.unwrap(), Some(fsysmem2::Error::OplockInvalidated));
        assert_eq!(reg.borrow().active_oplock_count(), 0);

        // 2. MAX_INITIATOR_CHANNELS_PER_OPLOCK cap drops extra duplicates.
        let (o2_client, o2_server) = create_endpoints::<fsysmem2::ConstraintsOplockMarker>();
        let st2 = OplockRegistry::create_speculative(&reg, 1, o2_server, scope.as_handle())
            .expect("create_speculative");
        let (p2_client, p2_server) = zx::EventPair::create();
        OplockRegistry::add_participant_to_oplocks(
            &reg,
            &[Rc::clone(&st2)],
            p2_server,
            scope.as_handle(),
        );
        OplockRegistry::activate(&reg, &st2, dummy_cached_subtree());

        let o2_proxy = o2_client.into_proxy();
        let mut kept_dups = Vec::new();
        for _ in 0..(MAX_INITIATOR_CHANNELS_PER_OPLOCK - 1) {
            let (c, s) = create_endpoints::<fsysmem2::ConstraintsOplockMarker>();
            o2_proxy
                .duplicate(fsysmem2::ConstraintsOplockDuplicateRequest {
                    oplock_request: Some(s),
                    ..Default::default()
                })
                .unwrap();
            kept_dups.push(c);
        }
        let (overflow_c, overflow_s) = create_endpoints::<fsysmem2::ConstraintsOplockMarker>();
        o2_proxy
            .duplicate(fsysmem2::ConstraintsOplockDuplicateRequest {
                oplock_request: Some(overflow_s),
                ..Default::default()
            })
            .unwrap();
        o2_proxy.sync().await.unwrap();
        assert_eq!(
            overflow_c
                .channel()
                .wait_one(zx::Signals::CHANNEL_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST)
                .to_result(),
            Ok(zx::Signals::CHANNEL_PEER_CLOSED)
        );
        assert_eq!(reg.borrow().active_koid_count(), MAX_INITIATOR_CHANNELS_PER_OPLOCK);

        drop((o2_proxy, kept_dups, p2_client));
    }

    #[fuchsia::test]
    async fn speculative_cap_does_not_evict_active_oplocks() {
        let scope = fasync::Scope::new();
        // Active caps: (2, 4), Speculative caps: (1, 2).
        let reg = Rc::new(RefCell::new(OplockRegistry::new_with_speculative_caps(2, 4, 1, 2)));

        // Activate one oplock under allocator 1.
        let (a1_client, a1_server) = create_endpoints::<fsysmem2::ConstraintsOplockMarker>();
        let st_a1 = OplockRegistry::create_speculative(&reg, 1, a1_server, scope.as_handle())
            .expect("create_speculative");
        let (_p1_c, p1_s) = zx::EventPair::create();
        OplockRegistry::add_participant_to_oplocks(
            &reg,
            &[Rc::clone(&st_a1)],
            p1_s,
            scope.as_handle(),
        );
        OplockRegistry::activate(&reg, &st_a1, dummy_cached_subtree());

        // Create two speculative probes under allocator 1 (cap = 1) -> second evicts first probe,
        // NOT the active oplock `a1_client`.
        let (s1_client, s1_server) = create_endpoints::<fsysmem2::ConstraintsOplockMarker>();
        let _st_s1 = OplockRegistry::create_speculative(&reg, 1, s1_server, scope.as_handle())
            .expect("create_speculative");
        let (s2_client, s2_server) = create_endpoints::<fsysmem2::ConstraintsOplockMarker>();
        let _st_s2 = OplockRegistry::create_speculative(&reg, 1, s2_server, scope.as_handle())
            .expect("create_speculative");

        assert_eq!(
            s1_client
                .channel()
                .wait_one(zx::Signals::CHANNEL_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST)
                .to_result(),
            Ok(zx::Signals::CHANNEL_PEER_CLOSED)
        );
        assert_eq!(
            a1_client
                .channel()
                .wait_one(zx::Signals::CHANNEL_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST)
                .to_result(),
            Err(zx::Status::TIMED_OUT)
        );
        drop((a1_client, s2_client));
    }

    #[fuchsia::test]
    fn subtree_depth_and_node_count_limits() {
        // Depth == MAX_OPLOCK_SUBTREE_DEPTH - 1 (MAX_OPLOCK_SUBTREE_DEPTH nodes) accepted;
        // depth == MAX_OPLOCK_SUBTREE_DEPTH (17 nodes) rejected.
        let mut tree = NodeTree::new();
        let root = tree.new_root(None);
        let mut cur = root;
        for _ in 0..(MAX_OPLOCK_SUBTREE_DEPTH - 1) {
            tree.get_mut(cur).unwrap().add_oplock_opt_in_ids(&[1]);
            let _ = tree.set_node_state(cur, NodeState::Orphaned(OrphanedNode));
            cur = tree.new_child(cur);
        }
        tree.get_mut(cur).unwrap().add_oplock_opt_in_ids(&[1]);
        let _ = tree.set_node_state(cur, NodeState::Orphaned(OrphanedNode));
        assert!(validate_and_snapshot_subtree(&tree, root, 1, false).is_some());
        let too_deep = tree.new_child(cur);
        tree.get_mut(too_deep).unwrap().add_oplock_opt_in_ids(&[1]);
        let _ = tree.set_node_state(too_deep, NodeState::Orphaned(OrphanedNode));
        assert!(validate_and_snapshot_subtree(&tree, root, 1, false).is_none());

        // Node count == MAX_OPLOCK_SUBTREE_NODES accepted; +1 rejected.
        let mut wide = NodeTree::new();
        let wroot = wide.new_root(None);
        wide.get_mut(wroot).unwrap().add_oplock_opt_in_ids(&[1]);
        let _ = wide.set_node_state(wroot, NodeState::Orphaned(OrphanedNode));
        for _ in 0..(MAX_OPLOCK_SUBTREE_NODES - 1) {
            let cid = wide.new_child(wroot);
            wide.get_mut(cid).unwrap().add_oplock_opt_in_ids(&[1]);
            let _ = wide.set_node_state(cid, NodeState::Orphaned(OrphanedNode));
        }
        assert!(validate_and_snapshot_subtree(&wide, wroot, 1, false).is_some());
        let extra = wide.new_child(wroot);
        wide.get_mut(extra).unwrap().add_oplock_opt_in_ids(&[1]);
        let _ = wide.set_node_state(extra, NodeState::Orphaned(OrphanedNode));
        assert!(validate_and_snapshot_subtree(&wide, wroot, 1, false).is_none());
    }

    #[fuchsia::test]
    async fn shared_participant_watcher_deduplicates_across_oplocks() {
        let scope = fasync::Scope::new();
        let reg = Rc::new(RefCell::new(OplockRegistry::new(8, 8)));

        let (o1_client, o1_server) = create_endpoints::<fsysmem2::ConstraintsOplockMarker>();
        let st1 = OplockRegistry::create_speculative(&reg, 1, o1_server, scope.as_handle())
            .expect("create_speculative 1");
        let (o2_client, o2_server) = create_endpoints::<fsysmem2::ConstraintsOplockMarker>();
        let st2 = OplockRegistry::create_speculative(&reg, 1, o2_server, scope.as_handle())
            .expect("create_speculative 2");

        // Single component revocation eventpair duplicated across two distinct oplocks.
        let (revocation_ep, template_peer) = zx::EventPair::create();
        let peer1 = template_peer.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("dup 1");
        let peer2 = template_peer.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("dup 2");
        drop(template_peer);

        let accepted1 = OplockRegistry::add_participant_to_oplocks(
            &reg,
            &[Rc::clone(&st1)],
            peer1,
            scope.as_handle(),
        );
        let accepted2 = OplockRegistry::add_participant_to_oplocks(
            &reg,
            &[Rc::clone(&st2)],
            peer2,
            scope.as_handle(),
        );
        assert_eq!(accepted1.len(), 1);
        assert_eq!(accepted2.len(), 1);
        // Only ONE shared watcher should exist for the shared peer_koid.
        assert_eq!(reg.borrow().participant_watcher_count(), 1);

        OplockRegistry::activate(&reg, &st1, dummy_cached_subtree());
        OplockRegistry::activate(&reg, &st2, dummy_cached_subtree());

        // Invalidating o1 leaves the shared watcher alive for o2.
        OplockRegistry::invalidate(&reg, &st1);
        assert_eq!(reg.borrow().participant_watcher_count(), 1);
        assert_eq!(
            revocation_ep
                .wait_one(zx::Signals::EVENTPAIR_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST)
                .to_result(),
            Err(zx::Status::TIMED_OUT)
        );

        // Invalidating o2 drops the shared watcher synchronously, closing sysmem's peer.
        OplockRegistry::invalidate(&reg, &st2);
        assert_eq!(reg.borrow().participant_watcher_count(), 0);
        assert_eq!(
            revocation_ep
                .wait_one(zx::Signals::EVENTPAIR_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST)
                .to_result(),
            Ok(zx::Signals::EVENTPAIR_PEER_CLOSED)
        );
        drop((o1_client, o2_client));

        // Dropping the shared revocation eventpair while idle fans out closure to both oplocks.
        let (o3_client, o3_server) = create_endpoints::<fsysmem2::ConstraintsOplockMarker>();
        let st3 = OplockRegistry::create_speculative(&reg, 1, o3_server, scope.as_handle())
            .expect("create_speculative 3");
        let (o4_client, o4_server) = create_endpoints::<fsysmem2::ConstraintsOplockMarker>();
        let st4 = OplockRegistry::create_speculative(&reg, 1, o4_server, scope.as_handle())
            .expect("create_speculative 4");
        let (rev_idle, peer_tmpl) = zx::EventPair::create();
        let p3 = peer_tmpl.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("dup 3");
        let p4 = peer_tmpl.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("dup 4");
        drop(peer_tmpl);
        assert_eq!(
            OplockRegistry::add_participant_to_oplocks(
                &reg,
                &[Rc::clone(&st3)],
                p3,
                scope.as_handle()
            )
            .len(),
            1
        );
        assert_eq!(
            OplockRegistry::add_participant_to_oplocks(
                &reg,
                &[Rc::clone(&st4)],
                p4,
                scope.as_handle()
            )
            .len(),
            1
        );
        OplockRegistry::activate(&reg, &st3, dummy_cached_subtree());
        OplockRegistry::activate(&reg, &st4, dummy_cached_subtree());
        assert_eq!(reg.borrow().participant_watcher_count(), 1);
        drop(rev_idle);
        fasync::OnSignals::new(o3_client.channel(), zx::Signals::CHANNEL_PEER_CLOSED)
            .await
            .expect("o3 closed");
        fasync::OnSignals::new(o4_client.channel(), zx::Signals::CHANNEL_PEER_CLOSED)
            .await
            .expect("o4 closed");
        assert_eq!(reg.borrow().participant_watcher_count(), 0);
        assert_eq!(reg.borrow().active_oplock_count(), 0);
    }

    #[fuchsia::test]
    async fn global_participant_watcher_cap_and_byte_cap_eviction() {
        let scope = fasync::Scope::new();
        let small = dummy_cached_subtree();
        let small_bytes = small.estimated_bytes();
        // Allow at most 2 watchers, 2 * small_bytes per allocator, and 3 * small_bytes globally.
        let reg = Rc::new(RefCell::new(OplockRegistry::with_caps(
            16,
            16,
            16,
            16,
            2,
            small_bytes * 2,
            small_bytes * 3,
        )));

        let (rev1, p1_tmpl) = zx::EventPair::create();
        let (rev2, p2_tmpl) = zx::EventPair::create();
        let (rev3, p3) = zx::EventPair::create();

        let make_active = |alloc_id: u64, peer: zx::EventPair, subtree: CachedSubtree| {
            let (c, s) = create_endpoints::<fsysmem2::ConstraintsOplockMarker>();
            let st = OplockRegistry::create_speculative(&reg, alloc_id, s, scope.as_handle())
                .expect("create_speculative");
            let ids = OplockRegistry::add_participant_to_oplocks(
                &reg,
                &[Rc::clone(&st)],
                peer,
                scope.as_handle(),
            );
            assert_eq!(ids.len(), 1);
            OplockRegistry::activate(&reg, &st, subtree);
            c
        };

        let a1 = make_active(
            1,
            p1_tmpl.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
            small.clone(),
        );
        let a2 = make_active(
            1,
            p2_tmpl.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
            small.clone(),
        );
        assert_eq!(reg.borrow().participant_watcher_count(), 2);

        // A 3rd distinct watcher is rejected and invalidates the speculative oplock without
        // evicting active entries.
        let (cap_c, cap_s) = create_endpoints::<fsysmem2::ConstraintsOplockMarker>();
        let cap_st = OplockRegistry::create_speculative(&reg, 1, cap_s, scope.as_handle())
            .expect("create_speculative cap");
        assert!(
            OplockRegistry::add_participant_to_oplocks(
                &reg,
                &[Rc::clone(&cap_st)],
                p3,
                scope.as_handle(),
            )
            .is_empty()
        );
        assert_eq!(
            cap_c
                .channel()
                .wait_one(zx::Signals::CHANNEL_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST)
                .to_result(),
            Ok(zx::Signals::CHANNEL_PEER_CLOSED)
        );
        assert_eq!(reg.borrow().participant_watcher_count(), 2);
        assert_eq!(
            a1.channel()
                .wait_one(zx::Signals::CHANNEL_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST)
                .to_result(),
            Err(zx::Status::TIMED_OUT)
        );

        // Oversized subtree is rejected without evicting existing active entries.
        let mut oversized = small.clone();
        oversized.debug_info.name = "x".repeat(small_bytes * 2);
        let over_c =
            make_active(1, p1_tmpl.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(), oversized);
        assert_eq!(
            over_c
                .channel()
                .wait_one(zx::Signals::CHANNEL_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST)
                .to_result(),
            Ok(zx::Signals::CHANNEL_PEER_CLOSED)
        );
        assert_eq!(
            a1.channel()
                .wait_one(zx::Signals::CHANNEL_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST)
                .to_result(),
            Err(zx::Status::TIMED_OUT)
        );

        // Adding a 3rd entry for allocator 1 evicts LRU a1 due to per-allocator byte cap.
        let a3 = make_active(
            1,
            p1_tmpl.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
            small.clone(),
        );
        assert_eq!(
            a1.channel()
                .wait_one(zx::Signals::CHANNEL_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST)
                .to_result(),
            Ok(zx::Signals::CHANNEL_PEER_CLOSED)
        );
        // Allocator 2 fills the global byte cap (3), then a 4th evicts global LRU a2.
        let b1 = make_active(
            2,
            p2_tmpl.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
            small.clone(),
        );
        let b2 = make_active(2, p2_tmpl.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(), small);
        assert_eq!(
            a2.channel()
                .wait_one(zx::Signals::CHANNEL_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST)
                .to_result(),
            Ok(zx::Signals::CHANNEL_PEER_CLOSED)
        );
        assert_eq!(reg.borrow().active_pool.global_bytes, small_bytes * 3);
        drop((a3, b1, b2, rev1, rev2, rev3, p1_tmpl, p2_tmpl));
    }

    #[fuchsia::test]
    fn validate_and_snapshot_rejects_raw_collection_with_image_branch() {
        let mut tree = NodeTree::new();
        let root = tree.new_root(None);
        tree.get_mut(root).unwrap().add_oplock_opt_in_ids(&[1]);
        let _ = tree.set_node_state(root, NodeState::Orphaned(OrphanedNode));

        let raw_child = tree.new_child(root);
        tree.get_mut(raw_child).unwrap().add_oplock_opt_in_ids(&[1]);
        let _ = tree.set_node_state(raw_child, NodeState::Orphaned(OrphanedNode));

        let img_child = tree.new_child(root);
        tree.get_mut(img_child).unwrap().add_oplock_opt_in_ids(&[1]);
        tree.get_mut(img_child).unwrap().set_buffer_collection_constraints(
            fsysmem2::BufferCollectionConstraints {
                image_format_constraints: Some(vec![base_ifc()]),
                ..Default::default()
            },
        );
        let _ = tree.set_node_state(img_child, NodeState::Orphaned(OrphanedNode));

        assert!(
            validate_and_snapshot_subtree(&tree, root, 1, /*is_image_collection=*/ false).is_none()
        );
        assert!(
            validate_and_snapshot_subtree(&tree, root, 1, /*is_image_collection=*/ true).is_some()
        );
    }
}
