// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Core buffer collection allocation engine, group child selection, late logical allocation, and
//! three-tier VMO lifecycle tracking (`LogicalBufferCollection`, `LogicalBuffer`,
//! `TrackedParentVmo`).

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::rc::{Rc, Weak};
use std::sync::LazyLock;
#[cfg(test)]
use std::task::Poll;

#[cfg(test)]
use bind_fuchsia_sysmem_heap as sysmem_heap;
use fidl::endpoints::{ClientEnd, ServerEnd};
use fidl_fuchsia_hardware_sysmem as fhw_sysmem;
use fidl_fuchsia_images2 as fimages2;
use fidl_fuchsia_math as fmath;
#[allow(deprecated)]
use fidl_fuchsia_sysmem as fsysmem;
use fidl_fuchsia_sysmem2 as fsysmem2;
use fuchsia_async as fasync;
use fuchsia_inspect as inspect;
use futures::channel::oneshot;

use crate::koid_util::get_handle_koids;
use crate::logging::{ComplainFn, IndentTracker, create_unique_name};
use crate::memory_allocator::MemoryAllocator;
use crate::metrics::SysmemMetrics;
use crate::node::{self, CollectionServerEnd, NodeOwner, NodeState, TokenServerEnd, token};
use crate::node_properties::{
    AllocationResult, ClientDebugInfo, ConnectionVersion, ErrorPropagationMode, NodeFilterResult,
    NodeId, NodeTree,
};
use crate::oplock::{
    CachedSubtree, MAX_SPECULATIVE_OPLOCKS_PER_NODE, OplockRegistry, OplockState, WeakOplockState,
    splice_cached_subtree, validate_and_snapshot_subtree,
};
use crate::pad_for_block_size::padded_size_from_block_size;
use crate::sanitized_constraints::{self, ConstraintsContext, ConstraintsEntry};
use crate::table_diff::log_diffs_buffer_collection_info;
use crate::usage_pixel_format_cost::UsagePixelFormatCost;
use crate::utils::{
    OnSignalsSlot, RcHandle, SharedOnSignals, barrier_after_flush, check_round_up_u32,
    check_round_up_u64,
};
use crate::vmo_zeroing_pool::{VmoCommitCancel, VmoCommitMode, VmoCommitOutcome};

/// Sysmem creates the VMOs so it holds all default VMO rights except `ZX_RIGHT_EXECUTE`.
const SYSMEM_VMO_RIGHTS: zx::Rights = zx::Rights::VMO_DEFAULT.difference(zx::Rights::EXECUTE);

/// 1 GiB cap on total buffer bytes per collection.
const MAX_TOTAL_SIZE_BYTES_PER_COLLECTION: u64 = 1024 * 1024 * 1024;

/// 256 MiB cap on a single buffer's logical size.
const MAX_SIZE_BYTES_PER_BUFFER: u64 = 256 * 1024 * 1024;

/// Maximum number of `BufferCollectionTokenGroup` child combinations tried before giving up with
/// `Error::TooManyGroupChildCombinations`, preventing sysmem from getting stuck on combinatorial
/// blowups.
const MAX_GROUP_CHILD_COMBINATIONS: u32 = 64;

/// Initial delay before logging slow-allocation diagnostics.
const CREATION_TIMER_INITIAL_DELAY: zx::MonotonicDuration = zx::MonotonicDuration::from_seconds(5);

/// Second (and final) delay after the initial slow-allocation warning.
const CREATION_TIMER_SECOND_DELAY: zx::MonotonicDuration = zx::MonotonicDuration::from_seconds(30);

/// Delay after `close_weak_asap` is signaled before complaining loudly and recording a Cobalt
/// metric for still-open weak VMO handles.
const LEAKED_WEAK_VMO_COMPLAIN_DELAY: zx::MonotonicDuration =
    zx::MonotonicDuration::from_seconds(5);

/// Runtime settings shared by `Sysmem` with `LogicalBufferCollection`.
#[derive(Clone, Debug)]
pub struct SysmemSettings {
    /// Maximum logical buffer size (`BufferMemorySettings.size_bytes`) permitted per allocation.
    /// Defaults to `u64::MAX` (unlimited); tests and fuzzers may lower it to simulate OOM or bound
    /// memory pressure.
    pub max_allocation_size: u64,
    /// Whether non-contiguous System RAM (`heap.id == 0`) collections with `usage.cpu == 0` and
    /// Vulkan or display usage eagerly commit and use `WriteCombining` (when supported by Zircon),
    /// and whether `cpu == 0 && vulkan != 0` collections prefer `CoherencyDomain::Ram`.
    /// Defaults to `false` (board opt-in via `fuchsia.sysmem.EagerCommitNonCpuGfx`).
    pub eager_commit_non_cpu_gfx: bool,
}

impl Default for SysmemSettings {
    fn default() -> Self {
        Self { max_allocation_size: u64::MAX, eager_commit_non_cpu_gfx: false }
    }
}

/// Non-owning lookup entry identifying a live `TokenNode` by its server channel koid.
#[derive(Clone)]
pub struct TokenRef {
    pub collection: Weak<RefCell<LogicalBufferCollection>>,
    pub node_id: NodeId,
}

/// Non-owning lookup entry mapping a handed-out strong or weak VMO koid back to its owning
/// `LogicalBufferCollection` and buffer index.
#[derive(Clone)]
pub struct VmoKoidEntry {
    pub collection: Weak<RefCell<LogicalBufferCollection>>,
    pub buffer_collection_id: u64,
    pub buffer_index: u32,
    pub is_weak: bool,
}

/// Narrow interface between `LogicalBufferCollection` and its owning `Sysmem` instance.
///
/// Implemented by production `Sysmem` and by lightweight fakes in unit tests.
pub trait SysmemHost: 'static {
    /// Task scope on the single-threaded sysmem executor used for node loops, VMO zero-children
    /// monitors, and deferred cleanup tasks.
    fn scope(&self) -> &fasync::Scope;

    /// Parent Inspect node under which collections create `"logical-collection-*"` children.
    fn collections_node(&self) -> &inspect::Node;

    /// Usage + pixel-format cost lookup table for format selection.
    fn usage_pixel_format_cost(&self) -> &UsagePixelFormatCost;

    /// Runtime sysmem settings (`max_allocation_size`, etc.).
    fn settings(&self) -> &SysmemSettings;

    /// Sysmem Cobalt metrics recorder.
    fn metrics(&mut self) -> &mut SysmemMetrics;

    /// Registry of active and speculative constraints oplocks.
    fn oplock_registry(&self) -> &Rc<RefCell<OplockRegistry>>;

    /// Returns `true` iff all configured secure heaps/allocators are currently ready.
    fn is_secure_mem_ready(&self) -> bool;

    /// Returns `true` iff secure memory was ever ready during this boot (distinguishing "still
    /// starting up" from "SecureMem cleanly disconnected").
    fn was_secure_mem_ready(&self) -> bool;

    /// Iterates over configured secure heaps until `f` returns `false`.
    fn foreach_secure_heap(&self, f: &mut dyn FnMut(&fsysmem2::Heap) -> bool);

    /// Looks up the `MemoryAllocator` for `settings` (selecting the contiguous System RAM
    /// allocator when `heap == SYSTEM_RAM && is_physically_contiguous`).
    fn get_allocator(
        &self,
        settings: &fsysmem2::BufferMemorySettings,
    ) -> Option<Rc<RefCell<dyn MemoryAllocator>>>;

    /// Looks up advertised [`fhw_sysmem::CoherencyDomainSupport`] for `heap`.
    ///
    /// Returns `None` if `heap` is unregistered or does not advertise `coherency_domain_support`.
    fn get_heap_coherency_domain_support(
        &self,
        heap: &fsysmem2::Heap,
    ) -> Option<fhw_sysmem::CoherencyDomainSupport>;

    /// Registers a newly created `LogicalBufferCollection` (non-owning).
    fn add_logical_buffer_collection(
        &mut self,
        id: u64,
        collection: Weak<RefCell<LogicalBufferCollection>>,
    );

    /// Unregisters a dropped `LogicalBufferCollection`.
    fn remove_logical_buffer_collection(&mut self, id: u64);

    /// Tracks a live token channel's server koid. Returns `true` iff `server_koid` was previously
    /// recorded in the unfound-token list (client forgot `Sync()`).
    fn track_token(&mut self, server_koid: zx::Koid, token_ref: TokenRef) -> bool;

    /// Untracks a token channel's server koid (idempotent).
    fn untrack_token(&mut self, server_koid: zx::Koid);

    /// Looks up a live token by its server channel koid, recording into unfound-token history if
    /// absent.
    fn find_token_by_server_channel_koid(&mut self, server_koid: zx::Koid) -> Option<TokenRef>;

    /// Tracks a handed-out strong or weak VMO koid for `GetVmoInfo` and `must_match_vmo`.
    fn add_vmo_koid(&mut self, koid: zx::Koid, entry: VmoKoidEntry);

    /// Untracks a VMO koid once its parent VMO sees `ZX_VMO_ZERO_CHILDREN`.
    fn remove_vmo_koid(&mut self, koid: zx::Koid);

    /// Looks up a handed-out VMO koid.
    fn find_vmo_koid(&self, koid: zx::Koid) -> Option<VmoKoidEntry>;

    /// Offloads eager `ZX_VMO_OP_COMMIT` (and either `WriteCombining` or
    /// `ZX_VMO_OP_CACHE_CLEAN_INVALIDATE`) for `vmos` (each committed over `0..size_bytes`) off
    /// the single-threaded sysmem executor, returning the completion receiver and an RAII
    /// [`VmoCommitCancel`] token.
    ///
    /// Contract:
    /// * Implementations MUST preserve both the exact count and original index order of `vmos` in
    ///   `VmoCommitOutcome.vmos` (including on error, cancellation, or shutdown), because
    ///   `finalize_allocated_vmos()` zips `outcome.vmos` positionally with `bci.buffers` and
    ///   `vmo_names`.
    /// * `size_bytes` is the raw VMO byte range `0..size_bytes` to commit; empty `vmos` or
    ///   `size_bytes == 0` MUST complete immediately with `Ok(())` without mutating any VMO.
    /// * Callers MUST retain the returned [`VmoCommitCancel`] token for as long as the commit
    ///   should proceed; dropping it signals cancellation.
    ///
    /// Threading invariant: worker threads must only touch `vmos`, `size_bytes`, `mode`, and the
    /// internal cancellation flag, and must always return all `vmos` in `VmoCommitOutcome` so the
    /// main thread returns them to `MemoryAllocator::delete` on any error or cancellation.
    ///
    /// Shutdown-ordering contract: implementors MUST stop and join all offloaded `commit_vmos`
    /// workers (so every in-flight `oneshot::Receiver` is already populated) *before* dropping or
    /// cancelling [`SysmemHost::scope`]. Dropping `SysmemHost::scope()` aborts tasks
    /// asynchronously, and `PendingEagerCommitTask::drop()` drains `rx.try_recv()` to return every
    /// VMO to `MemoryAllocator::delete` on the main thread when the executor drops the aborted
    /// task.
    fn commit_vmos(
        &self,
        vmos: Vec<zx::Vmo>,
        size_bytes: u64,
        mode: VmoCommitMode,
    ) -> (oneshot::Receiver<VmoCommitOutcome>, VmoCommitCancel);

    /// Test-only hook allowing unit tests to override the `VmoCommitMode` chosen in `allocate()`
    /// (decoupling `CachedCleanInvalidate` fallback and `WriteCombining` tests from the global
    /// kernel probe `*SUPPORTS_NON_CONTIGUOUS_WC_SLICE`).
    #[cfg(test)]
    fn eager_commit_mode_override(&self) -> Option<VmoCommitMode> {
        None
    }
}

/// Returns every VMO in `vmos` to `allocator_rc` under a single mutable borrow.
fn delete_vmos(
    allocator_rc: &Rc<RefCell<dyn MemoryAllocator>>,
    vmos: impl IntoIterator<Item = zx::Vmo>,
) {
    let mut allocator = allocator_rc.borrow_mut();
    for vmo in vmos {
        allocator.delete(vmo);
    }
}

/// Outcome of [`LogicalBufferCollection::sweep_and_splice_attached_oplocks`].
enum OplockSweepOutcome {
    /// One or more live nodes are not yet ready for allocation.
    NotReady,
    /// All attached/spliced oplocks passed the synchronous sweep (or none were attached).
    Proceed,
    /// One or more attached/spliced oplocks failed or was invalidated.
    Failed,
}

/// One `AttachCachedSubtree()` entry paired with its monotonic call-order sequence number so
/// `sweep_and_splice_attached_oplocks()` splices attached subtrees in deterministic call order
/// regardless of asynchronous FIFO drain completion order.
struct AttachedOplock {
    call_seq: u64,
    parent_id: NodeId,
    state: Rc<RefCell<OplockState>>,
}

/// Main-thread continuation state for an offloaded eager VMO commit. Stays strictly on the
/// single-threaded `LocalExecutor` (never sent to worker threads).
struct PendingEagerCommit {
    allocator_rc: Rc<RefCell<dyn MemoryAllocator>>,
    bci: fsysmem2::BufferCollectionInfo,
    vmo_names: Option<Vec<zx::Name>>,
    nodes: Vec<NodeId>,
    all_subtree_nodes: Vec<NodeId>,
    use_write_combining: bool,
    /// Pre-computed speculative oplock snapshots captured right before `allocate()` marks
    /// unselected `TokenGroup` children `DoNotPropagate`. Keyed by `oplock_id`.
    precomputed_oplock_snapshots: HashMap<u64, CachedSubtree>,
}

/// Owns the `oneshot::Receiver` and [`PendingEagerCommit`] inside the `spawn_local` continuation
/// future so that dropping the task before it is polled to completion (e.g., during
/// `Sysmem::shutdown` after `VmoZeroingPool::shutdown()` has joined all workers and populated
/// every `oneshot::Receiver`) still drains `rx.try_recv()` and returns every VMO to
/// `MemoryAllocator::delete`.
struct PendingEagerCommitTask {
    rx: oneshot::Receiver<VmoCommitOutcome>,
    pending: Option<PendingEagerCommit>,
}

impl Drop for PendingEagerCommitTask {
    fn drop(&mut self) {
        if let Some(pending) = self.pending.take()
            && let Ok(Some(outcome)) = self.rx.try_recv()
        {
            pending.delete_vmos(outcome.vmos);
        }
    }
}

impl PendingEagerCommit {
    fn delete_vmos(&self, vmos: Vec<zx::Vmo>) {
        delete_vmos(&self.allocator_rc, vmos);
    }

    /// Completes an offloaded eager-commit allocation on the single-threaded sysmem executor once
    /// the worker pool returns `VmoCommitOutcome`.
    fn finish(
        mut self,
        lbc_weak: Weak<RefCell<LogicalBufferCollection>>,
        commit_res: Result<VmoCommitOutcome, oneshot::Canceled>,
    ) {
        fuchsia_trace::duration!(c"gfx", c"PendingEagerCommit::Finish");
        let Some(owner) = lbc_weak.upgrade() else {
            if let Ok(outcome) = commit_res {
                self.delete_vmos(outcome.vmos);
            }
            return;
        };

        let cancelled_or_failed = {
            let mut lbc = owner.borrow_mut();
            lbc.pending_vmo_commit = None;
            lbc.tree.root().is_none()
                || lbc.has_allocation_result
                || lbc.maybe_allocation_error.is_some()
        };
        if cancelled_or_failed {
            if let Ok(outcome) = commit_res {
                self.delete_vmos(outcome.vmos);
            }
            return;
        }

        let committed_vmos = match commit_res {
            Ok(VmoCommitOutcome { vmos, result: Ok(()) }) => vmos,
            Ok(VmoCommitOutcome { vmos, result: Err(status) }) => {
                self.delete_vmos(vmos);
                owner.borrow().log_error(&format!(
                    "offloaded eager VMO commit failed (write_combining={}) - status: {status}",
                    self.use_write_combining
                ));
                LogicalBufferCollection::set_failed_allocation_result(
                    &owner,
                    fsysmem2::Error::NoMemory,
                );
                return;
            }
            Err(oneshot::Canceled) => {
                owner.borrow().log_error("offloaded eager VMO commit task was canceled");
                LogicalBufferCollection::set_failed_allocation_result(
                    &owner,
                    fsysmem2::Error::NoMemory,
                );
                return;
            }
        };

        let finalize_res = owner.borrow_mut().finalize_allocated_vmos(
            &owner,
            &self.allocator_rc,
            &mut self.bci,
            committed_vmos,
            self.vmo_names,
            self.use_write_combining,
        );
        if finalize_res.is_err() {
            LogicalBufferCollection::set_failed_allocation_result(
                &owner,
                fsysmem2::Error::NoMemory,
            );
            return;
        }

        LogicalBufferCollection::complete_initial_allocation(
            &owner,
            &self.nodes,
            &self.all_subtree_nodes,
            self.bci,
            Some(self.precomputed_oplock_snapshots),
        );
        // Re-run `maybe_allocate` in case any `AttachToken()` subtrees became ready while the
        // initial allocation was pending.
        LogicalBufferCollection::maybe_allocate(&owner);
    }
}

/// One-time runtime probe for whether Zircon permits `ZX_VMO_CHILD_SLICE` on non-contiguous VMOs
/// with `ZX_CACHE_POLICY_WRITE_COMBINING`.
///
/// Allows this sysmem change to merge ahead of the Zircon change: when `false`, sysmem falls back
/// to eager `ZX_VMO_OP_COMMIT` + `ZX_VMO_OP_CACHE_CLEAN_INVALIDATE` on `Cached` VMOs, and
/// automatically upgrades to `WriteCombining` + `ZX_VMO_OP_COMMIT` once Zircon supports it.
// TODO(https://fxbug.dev/594470832): Remove this probe and the `Cached` fallback once the Zircon
// non-contiguous uncached-slice change has landed and baked.
static SUPPORTS_NON_CONTIGUOUS_WC_SLICE: LazyLock<bool> = LazyLock::new(|| {
    let page_size = u64::from(zx::system_get_page_size());
    let Ok(vmo) = zx::Vmo::create(page_size) else {
        return false;
    };
    vmo.set_cache_policy(zx::CachePolicy::WriteCombining).is_ok()
        && vmo.create_child(zx::VmoChildOptions::SLICE, 0, page_size).is_ok()
});

/// Returns whether `constraints` request any CPU usage (`usage.cpu != 0`).
fn constraints_require_cpu_usage(constraints: &fsysmem2::BufferCollectionConstraints) -> bool {
    constraints.usage.as_ref().and_then(|u| u.cpu).unwrap_or(0) != 0
}

/// Returns whether a collection's newly allocated VMOs should be eagerly committed (and set to
/// `WriteCombining` when supported by Zircon) off the render path.
///
/// Gated on `eager_commit_non_cpu_gfx` (structured config
/// `fuchsia.sysmem.EagerCommitNonCpuGfx`, default `false`) so software Vulkan renderers and
/// emulators stay `Cached` unless a board opts in. When enabled, applies to non-empty,
/// non-zero-size, non-contiguous System RAM (`heap.id == 0`) collections whose negotiated
/// coherency domain is not `CoherencyDomain::Cpu` and whose usage has no CPU usage (`cpu == 0`)
/// and Vulkan or display usage. Tradeoff: all buffer slots in these collections (including slack)
/// commit their physical RAM upfront, and `WriteCombining` VMOs are marked `skip_reclaim`
/// (non-compressible) in Zircon for their lifetime.
fn should_eager_commit(
    buffer_settings: &fsysmem2::BufferMemorySettings,
    constraints: &fsysmem2::BufferCollectionConstraints,
    buffer_count: usize,
    eager_commit_non_cpu_gfx: bool,
) -> bool {
    eager_commit_non_cpu_gfx
        && buffer_count > 0
        && buffer_settings.raw_vmo_size.unwrap_or(0) > 0
        && buffer_settings.coherency_domain != Some(fsysmem2::CoherencyDomain::Cpu)
        && crate::utils::is_non_contiguous_system_ram(buffer_settings)
        && constraints.usage.as_ref().is_some_and(|u| {
            u.cpu.unwrap_or(0) == 0 && (u.vulkan.unwrap_or(0) != 0 || u.display.unwrap_or(0) != 0)
        })
}

/// Collection debug name + priority set via `Node.SetName`.
struct CollectionName {
    priority: u32,
    name: String,
}

/// Inspect snapshot of one participant's buffer-count constraints recorded at initial allocation.
struct ConstraintInfoSnapshot {
    _inspect_node: inspect::Node,
}

/// Internal log severity levels for `LogicalBufferCollection` diagnostics.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LogSeverity {
    InfoOrDebug,
    Warn,
    Error,
}

/// One log entry buffered during speculative group child selection attempts or `GetVmoInfo`
/// `constraints_to_check` probes.
struct BufferedLogEntry {
    severity: log::Level,
    message: String,
}

/// Tracks a parent VMO (`parent_vmo`, `strong_parent_vmo`, or a per-sent `weak_parent_vmo`) and
/// watches for `ZX_VMO_ZERO_CHILDREN`.
///
/// Each `TrackedParentVmo` keeps its `LogicalBufferCollection` alive as long as child VMOs are
/// outstanding (there is no revocation of child VMOs; once a child VMO has been given out by
/// sysmem, the only mechanism to delete a `TrackedParentVmo` is `ZX_VMO_ZERO_CHILDREN`). This
/// tracking exists for `MemoryAllocator` implementations that require a `delete()` call (e.g., to
/// reclaim a slab allocation or notify an external allocator).
///
/// Never duplicates the underlying VMO handle; the sole `zx::Vmo` is owned via `Rc<zx::Vmo>` and
/// unwrapped synchronously once the wait either fires or is cancelled.
struct TrackedParentVmo {
    vmo: Option<Rc<zx::Vmo>>,
    on_signals_slot: OnSignalsSlot<zx::Vmo>,
    wait_task: Option<fasync::Task<()>>,
    /// For `TrackedParentVmo`s that are direct parents of sysmem-provided VMOs, the child VMO's
    /// koid is retained here for calling `SysmemHost::remove_vmo_koid` on `ZX_VMO_ZERO_CHILDREN`.
    /// Removing it then is sound for `GetVmoInfo` because `GetVmoInfo` by definition requires the
    /// caller to pass an open handle to the VMO.
    child_koid: Option<zx::Koid>,
    client_debug_info: Option<ClientDebugInfo>,
}

impl TrackedParentVmo {
    /// Creates a `TrackedParentVmo` and starts waiting for `ZX_VMO_ZERO_CHILDREN` on `scope`.
    ///
    /// Caller must ensure at least one child VMO of `vmo` already exists before calling this so
    /// `ZX_VMO_ZERO_CHILDREN` does not fire prematurely.
    fn new_and_start_wait(
        vmo: zx::Vmo,
        child_koid: Option<zx::Koid>,
        client_debug_info: Option<ClientDebugInfo>,
        scope: &fasync::Scope,
        on_zero_children: impl FnOnce() + 'static,
    ) -> Self {
        let vmo_rc = Rc::new(vmo);
        let on_signals = Box::pin(fasync::OnSignals::new(
            RcHandle(Rc::clone(&vmo_rc)),
            zx::Signals::VMO_ZERO_CHILDREN,
        ));
        let slot: OnSignalsSlot<zx::Vmo> = Rc::new(Cell::new(Some(on_signals)));
        let shared_fut = SharedOnSignals(Rc::clone(&slot));

        let wait_task = scope.compute_local(async move {
            match shared_fut.await {
                None => {
                    // Synchronously cancelled during `clear_buffers` / `Drop`.
                }
                Some(Ok(signals)) => {
                    debug_assert!(signals.contains(zx::Signals::VMO_ZERO_CHILDREN));
                    on_zero_children();
                }
                Some(Err(zx::Status::CANCELED)) => {}
                Some(Err(status)) => {
                    log::error!("TrackedParentVmo OnSignals failed unexpectedly: {status}");
                }
            }
        });

        Self {
            vmo: Some(vmo_rc),
            on_signals_slot: slot,
            wait_task: Some(wait_task),
            child_koid,
            client_debug_info,
        }
    }

    fn vmo(&self) -> &zx::Vmo {
        self.vmo.as_deref().expect("TrackedParentVmo VMO still present")
    }

    fn child_koid(&self) -> Option<zx::Koid> {
        self.child_koid
    }

    fn client_debug_info(&self) -> Option<&ClientDebugInfo> {
        self.client_debug_info.as_ref()
    }

    /// Synchronously cancels the port wait, drops the wait task handle, and returns the owned
    /// `zx::Vmo` (guaranteed unique handle).
    fn cancel_and_take_vmo(&mut self) -> Option<zx::Vmo> {
        // We MUST cancel the port wait BEFORE closing the last handle to the VMO: closing the last
        // handle while a wait is still registered on the port causes the kernel to reap the
        // `PortObserver` without queuing a packet, making `zx_port_cancel_key` fail with
        // `ZX_ERR_NOT_FOUND`. Synchronously dropping `OnSignals` here calls `zx_port_cancel_key`
        // and releases its `Rc<zx::Vmo>` clone before `self.vmo.take()` unwraps the handle.
        self.on_signals_slot.set(None);
        self.wait_task = None;
        self.vmo
            .take()
            .map(|rc| Rc::try_unwrap(rc).expect("TrackedParentVmo must be sole VMO owner"))
    }
}

impl Drop for TrackedParentVmo {
    fn drop(&mut self) {
        self.on_signals_slot.set(None);
        self.wait_task = None;
    }
}

/// Eventpair held per `LogicalBuffer` to notify weak-VMO holders when zero strong VMOs remain.
struct CloseWeakAsap {
    /// Kept open even after `server_end` closes so `GetVmoInfo` / weak collections can continue
    /// duplicating `client_end` (already observing `ZX_EVENTPAIR_PEER_CLOSED`).
    client_end: zx::EventPair,
    /// Closed as soon as `strong_parent_vmo` hits `ZX_VMO_ZERO_CHILDREN`.
    server_end: Option<zx::EventPair>,
}

/// Manages the three-tier VMO hierarchy for a single allocated buffer (`buffer_index`):
///
/// ```text
/// raw parent_vmo (allocator-owned backing; `ZX_VMO_ZERO_CHILDREN` -> `allocator.delete()`)
///   ├── strong_parent_vmo (slice; `ZX_VMO_ZERO_CHILDREN` -> closes `close_weak_asap.server_end`,
///   │     starts 5s leaked-weak-VMO timer, decrements `strong_parent_vmo_count`)
///   │     └── strong_child_vmo (handed to strong clients via `allocation_result_info`)
///   └── weak_parent_vmos[id] (per-sent slice; `ZX_VMO_ZERO_CHILDREN` -> removes weak koid)
///         └── weak_child_vmo (handed to a weak client)
/// ```
struct LogicalBuffer {
    buffer_index: u32,
    parent_vmo: Option<TrackedParentVmo>,
    strong_parent_vmo: Option<TrackedParentVmo>,
    weak_parent_vmos: HashMap<u64, TrackedParentVmo>,
    next_weak_parent_id: u64,
    close_weak_asap: Option<CloseWeakAsap>,
    /// Monotonic time when `close_weak_asap` was signaled, populated ONLY if at least one weak VMO
    /// was outstanding (`!weak_parent_vmos.is_empty()`). Leaving this `None` for strong-only
    /// collections prevents them from skewing Cobalt `weak_vmo_histograms` low-duration buckets.
    close_weak_asap_time: Option<zx::MonotonicInstant>,
    /// 5-second timer complaining if any weak VMO handles remain open after `close_weak_asap`.
    /// Dropped automatically when `parent_vmo` hits `ZX_VMO_ZERO_CHILDREN` or during sync cleanup.
    complain_about_leaked_weak_timer: Option<fasync::Task<()>>,
    /// Per-buffer `parent_vmo-<koid>` Inspect node, automatically removed when this buffer is
    /// reclaimed or synchronously cleaned up.
    _parent_vmo_inspect_node: inspect::Node,
}

impl LogicalBuffer {
    /// Synchronously tears down all VMO waits and returns `parent_vmo` to `memory_allocator` in
    /// deterministic cleanup order (weak parents -> strong parent -> raw parent), matching the
    /// order async `ZX_VMO_ZERO_CHILDREN` callbacks would fire.
    ///
    /// Used during OOM failure recovery and teardown so partially allocated buffers are reclaimed
    /// synchronously rather than letting an immediate client retry hit spurious OOM while async
    /// cleanup drains.
    ///
    /// Returns `true` iff `strong_parent_vmo_count` just transitioned to `0`.
    fn sync_cleanup(
        &mut self,
        host: &Rc<RefCell<dyn SysmemHost>>,
        memory_allocator: Option<&Weak<RefCell<dyn MemoryAllocator>>>,
        strong_parent_vmo_count: &mut u32,
    ) -> bool {
        self.complain_about_leaked_weak_timer = None;

        // 1. Clean up weak parent VMOs first.
        let mut weak_parents = std::mem::take(&mut self.weak_parent_vmos);
        for (_, mut weak_parent) in weak_parents.drain() {
            if let Some(koid) = weak_parent.child_koid() {
                host.borrow_mut().remove_vmo_koid(koid);
            }
            let _ = weak_parent.cancel_and_take_vmo();
        }

        // 2. Clean up strong parent VMO next.
        let mut hit_zero_strong = false;
        if let Some(mut strong_parent) = self.strong_parent_vmo.take() {
            if let Some(koid) = strong_parent.child_koid() {
                host.borrow_mut().remove_vmo_koid(koid);
            }
            debug_assert!(*strong_parent_vmo_count >= 1);
            *strong_parent_vmo_count -= 1;
            if *strong_parent_vmo_count == 0 {
                hit_zero_strong = true;
            }
            if let Some(cwa) = self.close_weak_asap.as_mut() {
                cwa.server_end = None;
            }
            let _ = strong_parent.cancel_and_take_vmo();
        }

        // 3. Clean up raw parent VMO last and return it to the allocator.
        if let Some(mut parent) = self.parent_vmo.take() {
            if let Some(vmo) = parent.cancel_and_take_vmo() {
                if let Some(alloc) = memory_allocator.and_then(Weak::upgrade) {
                    alloc.borrow_mut().delete(vmo);
                }
            }
        }

        hit_zero_strong
    }

    fn dup_close_weak_asap_client_end(&mut self) -> Result<zx::EventPair, zx::Status> {
        if self.close_weak_asap.is_none() {
            let (client_end, server_end) = zx::EventPair::create();
            // If the last strong VMO has already been deleted, close `server_end` immediately so
            // `client_end` already observes `ZX_EVENTPAIR_PEER_CLOSED`.
            let server_end = self.strong_parent_vmo.is_some().then_some(server_end);
            self.close_weak_asap = Some(CloseWeakAsap { client_end, server_end });
        }
        let cwa = self.close_weak_asap.as_ref().expect("close_weak_asap created");
        cwa.client_end.duplicate_handle(zx::Rights::SAME_RIGHTS)
    }
}

// TODO(https://fxbug.dev/587282662): `maybe_allocate()` should sweep all related incoming channels for
// `ZX_CHANNEL_PEER_CLOSED` and not attempt allocation until all channel closes that were pending
// at the time have been processed. Ignoring new channel closes is fine/good.
/// Coordinates a logical set of shared buffers across a tree of tokens, token groups, and buffer
/// collections, from initial constraint aggregation through VMO allocation and asynchronous
/// zero-children reclamation.
pub struct LogicalBufferCollection {
    host: Rc<RefCell<dyn SysmemHost>>,
    /// Non-owning weak self-reference populated immediately after `Rc::new(RefCell::new(...))`
    /// so internal helpers (`create_weak_vmo`, `set_debug_timeout_log_deadline`, etc.) can spawn
    /// tasks without taking `&Rc<RefCell<Self>>` through `&mut self` trait methods.
    self_weak: Weak<RefCell<Self>>,

    buffer_collection_id: u64,
    /// Unforgeable server-assigned `Allocator` connection ID used for per-allocator oplock caps.
    allocator_id: u64,
    create_time_monotonic: zx::MonotonicInstant,

    tree: NodeTree,

    is_allocate_attempted: bool,
    /// Iff `true`, initial allocation has been attempted and has either succeeded or failed. Both
    /// `maybe_allocation_error` and `allocation_result_info` are meaningful iff this is `true`.
    has_allocation_result: bool,
    maybe_allocation_error: Option<fsysmem2::Error>,
    /// Shared `BufferCollectionInfo` holding strong VMO handles for strong `CollectionNode`s.
    /// Cleared on `on_root_failed()`; its individual VMO handles are cleared when
    /// `strong_node_count` hits `0`.
    allocation_result_info: Option<Rc<RefCell<fsysmem2::BufferCollectionInfo>>>,
    /// Pre-population copy (no VMO handles) retained for late logical allocation comparisons
    /// (`AttachToken`), `GetVmoInfo` weak VMO creation after `fail_down_from`, and `LogSummary`.
    buffer_collection_info_before_population: Option<fsysmem2::BufferCollectionInfo>,

    /// Non-owning weak reference to the chosen `MemoryAllocator` so unregistering an external heap
    /// can drop the allocator and fire its destroy callback.
    memory_allocator: Option<Weak<RefCell<dyn MemoryAllocator>>>,

    name: Option<CollectionName>,

    /// Active buffers indexed by `buffer_index`. Each entry is removed once its `parent_vmo` sees
    /// `ZX_VMO_ZERO_CHILDREN`.
    buffers: BTreeMap<u32, LogicalBuffer>,
    strong_parent_vmo_count: u32,

    /// Buffer-level `AttachLifetimeTracking` eventpair server ends keyed by `buffers_remaining`.
    /// Multiple eventpairs may share the same `buffers_remaining` threshold.
    lifetime_tracking: BTreeMap<u32, Vec<zx::EventPair>>,

    inspect_node: inspect::Node,
    name_property: Option<inspect::StringProperty>,
    vmo_count_property: Option<inspect::UintProperty>,
    /// Inspect properties kept alive for the lifetime of the collection.
    vmo_properties_uint: Vec<inspect::UintProperty>,
    vmo_properties_string: Vec<inspect::StringProperty>,
    constraints_at_allocation: Vec<ConstraintInfoSnapshot>,

    /// Slow-allocation diagnostic timer (default 5s, then +30s). Holds only a `Weak` self-ref so
    /// it never keeps the collection alive.
    creation_timer: Option<fasync::Task<()>>,
    creation_timer_run_count: u32,

    is_verbose_logging: bool,
    /// `true` iff this collection's parent VMOs were permanently configured with
    /// `ZX_CACHE_POLICY_WRITE_COMBINING`. Read by `try_late_logical_allocation()` (`AttachToken()`),
    /// `check_constraints_against_existing_settings()` (`GetVmoInfo` `constraints_to_check`), and
    /// `handle_get_vmo_info()` (`vmo_settings_to_check`). Late `usage.cpu != 0` requests are
    /// rejected even under `CoherencyDomain::Ram` because existing child slices prevent reverting
    /// the cache policy to `Cached`, and `WriteCombining` breaks `zx_vmo_read()`/`zx_vmo_write()`
    /// and incurs uncached CPU read penalties.
    is_write_combining: bool,
    /// RAII cancellation handle for an in-flight offloaded eager `ZX_VMO_OP_COMMIT` on the worker
    /// pool. Dropping this signals the worker to skip remaining work while the main-thread `Scope`
    /// task remains alive to return all allocated VMOs to `MemoryAllocator::delete`.
    pending_vmo_commit: Option<VmoCommitCancel>,
    /// Becomes `true` before initial allocation if waiting on secure allocators was necessary at
    /// least once, and intentionally stays `true` even after secure allocators become ready so
    /// resuming allocation does not create duplicate Inspect `collection-at-allocation-*` nodes.
    waiting_for_secure_allocators_ready: bool,

    /// Scratch flag for group child combination iteration.
    done_with_group_child_selection: bool,

    /// Currently-attributed participant node during constraint combination logging.
    current_node_id: Option<NodeId>,

    /// Interior-mutable log buffer active during speculative group child combination attempts and
    /// `GetVmoInfo` `constraints_to_check` probes.
    log_buffer: RefCell<Option<Vec<BufferedLogEntry>>>,

    /// Speculative constraints oplocks attached to token nodes in this collection:
    /// `(subtree_root_node_id, oplock_state)`. Finalized in `set_allocation_result()`, or
    /// invalidated on `on_root_failed()` / `set_failed_allocation_result()` / `Drop`.
    speculative_oplock_roots: Vec<(NodeId, WeakOplockState)>,
    /// Monotonic call-order sequence number assigned in `attach_cached_subtree()`.
    next_attached_oplock_seq: u64,
    /// Cached subtrees attached via `BufferCollection.AttachCachedSubtree()` that have finished
    /// FIFO channel drain. Swept and sorted by `call_seq` before splicing into `self.tree` right
    /// before initial constraint aggregation in `sweep_and_splice_attached_oplocks()`.
    attached_oplocks: Vec<AttachedOplock>,
    /// Already-spliced cached-subtree oplocks retained until initial allocation completes (or
    /// fails/drops) so `RegisterSecureMem()` retries re-sweep them before allocating.
    spliced_oplocks: Vec<AttachedOplock>,
    /// Count of `AttachCachedSubtree()` calls still waiting for `serve_oplock` FIFO drain.
    pending_cached_subtree_count: usize,
    /// Set to `true` if any `AttachCachedSubtree()` resolved to an invalidated/unknown oplock.
    oplock_attach_failed: bool,
    /// Set to `true` once `attached_oplocks` have been swept and spliced into `self.tree`.
    cached_subtrees_spliced: bool,
}

#[cfg(test)]
impl LogicalBufferCollection {
    pub(crate) fn parent_vmo_info(&self, index: u32) -> Option<zx::VmoInfo> {
        self.buffers.get(&index)?.parent_vmo.as_ref()?.vmo.as_ref()?.info().ok()
    }
}

// `Drop` mutably borrows `self.host` (`remove_logical_buffer_collection`, `remove_vmo_koid`) and
// `self.memory_allocator` (`delete`, `remove_destroy_callback`). Callers must never drop the last
// strong `Rc<RefCell<LogicalBufferCollection>>` while `Sysmem` (`self.host`) or the collection's
// `MemoryAllocator` is borrowed.
impl Drop for LogicalBufferCollection {
    fn drop(&mut self) {
        fuchsia_trace::duration!(c"gfx", c"LogicalBufferCollection::~LogicalBufferCollection");
        self.log_info("~LogicalBufferCollection");

        // Cancel creation timer and signal any pending offloaded VMO commit before member drops.
        self.creation_timer = None;
        self.pending_vmo_commit = None;
        self.cleanup_oplocks();

        // Synchronously cancel any remaining VMO waits and return backing VMOs to allocator.
        self.clear_buffers();

        if let Some(alloc) = self.memory_allocator.as_ref().and_then(Weak::upgrade) {
            alloc.borrow_mut().remove_destroy_callback(self.buffer_collection_id);
        }

        self.host.borrow_mut().remove_logical_buffer_collection(self.buffer_collection_id);
    }
}

/// Returns whether `settings` describes secure (HW-protected) buffers.
fn settings_is_secure(settings: &fsysmem2::SingleBufferSettings) -> bool {
    settings.buffer_settings.as_ref().and_then(|bs| bs.is_secure).unwrap_or(false)
}

/// Returns whether any entry in `entries` requires secure memory, either via its constraints'
/// `secure_required` or via secure `must_match_settings` (`must_match_vmo`).
fn any_entry_requires_secure(entries: &[ConstraintsEntry]) -> bool {
    entries.iter().any(|entry| {
        sanitized_constraints::is_secure_required(&entry.constraints)
            || entry.must_match_settings.as_ref().is_some_and(settings_is_secure)
    })
}

/// Returns whether `create_logical_buffer` should issue a REE `ZX_VMO_OP_CACHE_CLEAN` on the newly
/// allocated parent VMO.
///
/// HW-protected secure allocators advertise `need_clear: true` (for TEE-side zeroing) and
/// `is_already_cleared_on_allocate() == true` while `need_flush: false`; skipping REE cache clean
/// avoids faulting or failing on HW-protected physical pages while preserving cache cleaning
/// whenever REE zeroed the VMO (`need_clear && !already_cleared`) or the heap requests a flush
/// (`need_flush`).
fn should_cache_clean_parent_vmo(
    need_clear: bool,
    need_flush: bool,
    already_cleared: bool,
) -> bool {
    (need_clear && !already_cleared) || need_flush
}

// Test-only count of REE `ZX_VMO_OP_CACHE_CLEAN` ops issued by `create_logical_buffer`. A cache
// clean on the plain (non-HW-protected) VMOs that test allocators return has no observable effect,
// so tests can't otherwise verify that `create_logical_buffer` skipped it. Thread-local is sufficient
// because each `#[fuchsia::test]` runs on its own single-threaded executor.
#[cfg(test)]
thread_local! {
    static TEST_CREATE_LOGICAL_BUFFER_CACHE_CLEAN_COUNT: Cell<usize> = const { Cell::new(0) };
    static TEST_EMITTED_LOGS: RefCell<Option<Vec<(log::Level, String)>>> =
        const { RefCell::new(None) };
}

impl LogicalBufferCollection {
    fn common_create(
        host: Rc<RefCell<dyn SysmemHost>>,
        client_debug_info: Option<&ClientDebugInfo>,
    ) -> (Rc<RefCell<Self>>, NodeId) {
        fuchsia_trace::duration!(c"gfx", c"LogicalBufferCollection::LogicalBufferCollection");

        // Allocate a boot-unique `buffer_collection_id` by generating and immediately closing a
        // cheap Zircon event and taking its kernel-assigned koid.
        let dummy_event = zx::Event::create();
        let buffer_collection_id =
            dummy_event.koid().expect("koid on freshly created event must succeed").raw_koid();
        drop(dummy_event);
        debug_assert_ne!(buffer_collection_id, 0);

        let inspect_node = host
            .borrow()
            .collections_node()
            .create_child(create_unique_name("logical-collection-"));

        let mut tree = NodeTree::new();
        let root_id = tree.new_root(client_debug_info);

        let lbc = Rc::new(RefCell::new(Self {
            host: Rc::clone(&host),
            self_weak: Weak::new(),
            buffer_collection_id,
            allocator_id: 0,
            create_time_monotonic: zx::MonotonicInstant::get(),
            tree,
            is_allocate_attempted: false,
            has_allocation_result: false,
            maybe_allocation_error: None,
            allocation_result_info: None,
            buffer_collection_info_before_population: None,
            memory_allocator: None,
            name: None,
            buffers: BTreeMap::new(),
            strong_parent_vmo_count: 0,
            lifetime_tracking: BTreeMap::new(),
            inspect_node,
            name_property: None,
            vmo_count_property: None,
            vmo_properties_uint: Vec::new(),
            vmo_properties_string: Vec::new(),
            constraints_at_allocation: Vec::new(),
            creation_timer: None,
            creation_timer_run_count: 0,
            is_verbose_logging: false,
            is_write_combining: false,
            pending_vmo_commit: None,
            waiting_for_secure_allocators_ready: false,
            done_with_group_child_selection: false,
            current_node_id: None,
            log_buffer: RefCell::new(None),
            speculative_oplock_roots: Vec::new(),
            next_attached_oplock_seq: 0,
            attached_oplocks: Vec::new(),
            spliced_oplocks: Vec::new(),
            pending_cached_subtree_count: 0,
            oplock_attach_failed: false,
            cached_subtrees_spliced: false,
        }));

        {
            let mut borrow = lbc.borrow_mut();
            borrow.self_weak = Rc::downgrade(&lbc);
            borrow.log_info("LogicalBufferCollection::LogicalBufferCollection()");
            borrow.log_info("LogicalBufferCollection::Create()");
        }

        host.borrow_mut().add_logical_buffer_collection(buffer_collection_id, Rc::downgrade(&lbc));

        let initial_deadline = fasync::MonotonicInstant::after(CREATION_TIMER_INITIAL_DELAY);
        lbc.borrow_mut().arm_creation_timer(initial_deadline);

        (lbc, root_id)
    }

    /// Creates a new `LogicalBufferCollection` rooted at a V1 `BufferCollectionToken`, tagging
    /// it with the server-assigned `allocator_id` used for per-`Allocator` oplock quota caps.
    #[allow(deprecated)]
    pub fn create_v1_with_allocator_id(
        host: Rc<RefCell<dyn SysmemHost>>,
        token_server_end: ServerEnd<fsysmem::BufferCollectionTokenMarker>,
        client_debug_info: Option<&ClientDebugInfo>,
        allocator_id: u64,
    ) -> Rc<RefCell<Self>> {
        let (lbc, root_id) = Self::common_create(host, client_debug_info);
        lbc.borrow_mut().allocator_id = allocator_id;
        token::create_token(&lbc, root_id, TokenServerEnd::V1(token_server_end));
        lbc
    }

    /// Creates a new `LogicalBufferCollection` rooted at a V2 `BufferCollectionToken` with
    /// default `allocator_id = 0` (for unit tests).
    #[cfg(test)]
    pub fn create_v2(
        host: Rc<RefCell<dyn SysmemHost>>,
        token_server_end: ServerEnd<fsysmem2::BufferCollectionTokenMarker>,
        client_debug_info: Option<&ClientDebugInfo>,
    ) -> Rc<RefCell<Self>> {
        Self::create_v2_with_allocator_id(host, token_server_end, client_debug_info, 0)
    }

    /// Creates a new `LogicalBufferCollection` rooted at a V2 `BufferCollectionToken`, tagging
    /// it with the server-assigned `allocator_id` used for per-`Allocator` oplock quota caps.
    pub fn create_v2_with_allocator_id(
        host: Rc<RefCell<dyn SysmemHost>>,
        token_server_end: ServerEnd<fsysmem2::BufferCollectionTokenMarker>,
        client_debug_info: Option<&ClientDebugInfo>,
        allocator_id: u64,
    ) -> Rc<RefCell<Self>> {
        let (lbc, root_id) = Self::common_create(host, client_debug_info);
        lbc.borrow_mut().allocator_id = allocator_id;
        token::create_token(&lbc, root_id, TokenServerEnd::V2(token_server_end));
        lbc
    }

    fn common_convert_token(
        host: &Rc<RefCell<dyn SysmemHost>>,
        token_channel: &zx::Channel,
        client_debug_info: Option<&ClientDebugInfo>,
    ) -> Result<TokenRef, zx::Status> {
        let koids = match get_handle_koids(token_channel.as_handle_ref(), zx::ObjectType::CHANNEL) {
            Ok(k) => k,
            Err(status) => {
                Self::log_error_static(
                    client_debug_info,
                    &format!("Failed to get channel koids - {status}"),
                );
                return Err(zx::Status::INVALID_ARGS);
            }
        };
        let token_server_koid = koids.that_end;

        let Some(token_ref) =
            host.borrow_mut().find_token_by_server_channel_koid(token_server_koid)
        else {
            // Most likely scenario: `Sync()` was not called on the `BufferCollectionToken` (or
            // `BufferCollection`) before sending the token to another process.
            Self::log_error_static(
                client_debug_info,
                &format!(
                    "BindSharedCollection could not find token from server channel koid {}; \
                     perhaps BufferCollectionToken.Sync() was not called",
                    token_server_koid.raw_koid()
                ),
            );
            return Err(zx::Status::NOT_FOUND);
        };

        Ok(token_ref)
    }

    /// Exchanges the client end of a `BufferCollectionToken` for a `BufferCollection` server end.
    ///
    /// Closes `token_channel` after queueing `collection_server_end` on the `TokenNode` so that
    /// all messages previously pipelined on the token channel are processed before transmuting the
    /// node into a `CollectionNode`.
    pub fn bind_shared_collection(
        host: &Rc<RefCell<dyn SysmemHost>>,
        token_channel: zx::Channel,
        collection_server_end: CollectionServerEnd,
        client_debug_info: Option<&ClientDebugInfo>,
    ) {
        let Ok(token_ref) = Self::common_convert_token(host, &token_channel, client_debug_info)
        else {
            // `token_channel` and `collection_server_end` are dropped here.
            return;
        };

        let Some(lbc) = token_ref.collection.upgrade() else {
            return;
        };

        {
            let mut lbc_borrow = lbc.borrow_mut();
            if let Some(token_node) = lbc_borrow
                .tree
                .get_mut(token_ref.node_id)
                .and_then(|p| p.node_state_mut().as_token_mut())
            {
                if token_node.set_buffer_collection_request(collection_server_end) {
                    if let Some(info) = client_debug_info {
                        token_node.queue_allocator_client_debug_info(info.clone());
                    }
                }
            }
        }

        // Dropping `token_channel` closes the client end of the token. The token's FIDL stream
        // drains all previously-queued messages before observing EOF and transmuting into a
        // `CollectionNode`.
        drop(token_channel);
    }

    /// Returns `true` if `token_server_koid` matches a live token, else `false`.
    pub fn validate_buffer_collection_token(
        host: &Rc<RefCell<dyn SysmemHost>>,
        token_server_koid: zx::Koid,
    ) -> bool {
        host.borrow_mut().find_token_by_server_channel_koid(token_server_koid).is_some()
    }

    /// Force-fails this collection from the root down.
    pub fn fail(owner: &Rc<RefCell<Self>>) {
        if owner.borrow().tree.root().is_some() {
            Self::log_and_fail_root_node(
                owner,
                fsysmem2::Error::Unspecified,
                "force-failing LogicalBufferCollection",
            );
        }
    }

    pub fn create_time_monotonic(&self) -> zx::MonotonicInstant {
        self.create_time_monotonic
    }

    pub fn name(&self) -> Option<&str> {
        self.name.as_ref().map(|n| n.name.as_str())
    }

    pub fn single_buffer_settings(&self) -> Option<&fsysmem2::SingleBufferSettings> {
        self.buffer_collection_info_before_population.as_ref()?.settings.as_ref()
    }

    pub fn allocation_result(&self) -> AllocationResult {
        debug_assert!(self.has_allocation_result);
        match (self.maybe_allocation_error, &self.allocation_result_info) {
            (Some(err), None) => AllocationResult::Err(err),
            (None, Some(info)) => AllocationResult::Ok(Rc::clone(info)),
            _ => unreachable!(
                "has_allocation_result requires exactly one of maybe_allocation_error or \
                 allocation_result_info"
            ),
        }
    }

    /// Ensures secure memory is currently ready before running `combine_constraints()` against an
    /// already-allocated secure collection.
    fn ensure_secure_mem_ready_for_existing_collection(
        &self,
        operation: &str,
    ) -> Result<(), fsysmem2::Error> {
        if !self.is_secure_mem_ready() {
            // A secure collection can only be allocated once secure memory is ready (allocation
            // waits until then), so this is reachable only after a clean `UnregisterSecureMem()`
            // (securemem suspend/shutdown), which clears `is_secure_mem_ready` but doesn't fail
            // already-allocated secure collections. Secure memory stays not ready unless/until a
            // later `RegisterSecureMem()`. While not ready, the set of secure heaps isn't
            // trustworthy (`combine_constraints` requires `is_secure_mem_ready()`), so fail rather
            // than report a (possibly false) mismatch.
            debug_assert!(self.host.borrow().was_secure_mem_ready());
            self.log_error(&format!(
                "{operation} on secure collection while secure memory is not ready \
                 (after UnregisterSecureMem)"
            ));
            return Err(fsysmem2::Error::Unspecified);
        }
        Ok(())
    }

    /// Returns `true` iff this collection's parent VMOs use `ZX_CACHE_POLICY_WRITE_COMBINING`.
    pub(crate) fn is_write_combining(&self) -> bool {
        self.is_write_combining
    }

    #[cfg(test)]
    pub(crate) fn set_is_write_combining_for_testing(&mut self, value: bool) {
        self.is_write_combining = value;
    }

    /// Checks whether `constraints` is compatible with this collection's already-allocated
    /// `SingleBufferSettings` (`Allocator.GetVmoInfo` `constraints_to_check`).
    ///
    /// Returns `Ok(true)` only when combining `constraints` with constraints synthesized from the
    /// existing settings generates exactly the existing `SingleBufferSettings` and all collection-
    /// level invariants are satisfied:
    ///
    /// * Buffer counts in `constraints` are ignored (per `GetVmoInfo` docs).
    /// * Empty (default) `constraints` are accepted as passive (`NONE_USAGE`) constraints.
    /// * `constraints` that set only buffer counts (no `usage`, etc.) are rejected.
    /// * Returns `Ok(false)` when `constraints` requires secure memory on a non-secure collection.
    /// * Returns `Ok(false)` when the existing collection uses `WriteCombining` and `constraints`
    ///   requests `usage.cpu != 0`.
    ///
    /// Returns `Err(Error::Unspecified)` if the existing collection is secure but secure memory
    /// is not currently ready (see `ensure_secure_mem_ready_for_existing_collection`).
    pub fn check_constraints_against_existing_settings(
        &mut self,
        mut user_constraints: fsysmem2::BufferCollectionConstraints,
    ) -> Result<bool, fsysmem2::Error> {
        let Some(settings) = self.single_buffer_settings() else {
            return Ok(false);
        };
        let existing_is_secure = settings_is_secure(settings);
        let secure_required = sanitized_constraints::is_secure_required(&user_constraints);
        if secure_required && !existing_is_secure {
            self.log_info(
                "GetVmoInfo constraints_to_check requires secure memory but existing collection \
                 is not secure",
            );
            return Ok(false);
        }
        // Past this point, `secure_required` implies `existing_is_secure`.
        if existing_is_secure {
            self.ensure_secure_mem_ready_for_existing_collection(
                "GetVmoInfo constraints_to_check",
            )?;
        }
        if self.is_write_combining && constraints_require_cpu_usage(&user_constraints) {
            self.log_info(
                "GetVmoInfo constraints_to_check requires CPU usage but existing collection uses \
                 WriteCombining",
            );
            return Ok(false);
        }

        // Per `fuchsia.sysmem2/Allocator.GetVmoInfo`, buffer counts are ignored during
        // `constraints_to_check` validation. Capture emptiness *before* clearing them so
        // invalid buffer-count-only inputs (missing `usage`) are rejected rather than turning into
        // empty passive constraints.
        let was_empty = user_constraints == fsysmem2::BufferCollectionConstraints::default();
        user_constraints.min_buffer_count = None;
        user_constraints.min_buffer_count_for_camping = None;
        user_constraints.min_buffer_count_for_dedicated_slack = None;
        user_constraints.min_buffer_count_for_shared_slack = None;
        user_constraints.max_buffer_count = None;
        if !was_empty && user_constraints == fsysmem2::BufferCollectionConstraints::default() {
            self.log_info(
                "GetVmoInfo constraints_to_check specified only buffer counts without usage",
            );
            return Ok(false);
        }

        // Pass dummy `(Some(1), Some(1))` buffer counts because only `unpopulated.settings` is
        // compared, and add `NONE_USAGE_PERMIT_ALLOCATION` so passive `constraints_to_check`
        // inputs pass aggregated usage sanitization.
        let mut existing_constraints = {
            let settings = self.single_buffer_settings().expect("checked above");
            sanitized_constraints::get_existing_constraints(self, settings, Some(1), Some(1))
        };
        existing_constraints.usage.get_or_insert_with(Default::default).none =
            Some(fsysmem2::NONE_USAGE | fsysmem2::NONE_USAGE_PERMIT_ALLOCATION);

        let constraints_list = vec![
            ConstraintsEntry {
                constraints: existing_constraints,
                must_match_settings: None,
                node_id: None,
            },
            ConstraintsEntry {
                constraints: user_constraints,
                must_match_settings: None,
                node_id: None,
            },
        ];
        // `GetVmoInfo` is a probe: an incompatible `constraints_to_check` is an expected outcome,
        // not an error. Buffer the ERROR/WARN logs that `combine_constraints` and
        // `generate_unpopulated_buffer_collection_info` emit when constraints don't fit, then
        // discard them (attenuated to INFO under verbose logging).
        self.log_buffer_enable();
        let generated = self.generate_settings_for_constraints_check(constraints_list);
        self.log_buffer_discard_and_disable();
        let is_compatible = generated.as_ref() == self.single_buffer_settings();
        if !is_compatible {
            self.log_info(
                "GetVmoInfo constraints_to_check not compatible with existing collection settings",
            );
        }
        Ok(is_compatible)
    }

    /// Combines `constraints_list` and returns the resulting unpopulated `SingleBufferSettings`,
    /// or `None` if the constraints can't be combined or settings can't be generated.
    fn generate_settings_for_constraints_check(
        &mut self,
        constraints_list: Vec<ConstraintsEntry>,
    ) -> Option<fsysmem2::SingleBufferSettings> {
        let combined = sanitized_constraints::combine_constraints(self, constraints_list)?;
        self.generate_unpopulated_buffer_collection_info(&combined).ok()?.settings
    }

    /// Logs a multi-line diagnostic summary of this collection and its remaining buffers (used on
    /// pool exhaustion and periodic leak diagnostics).
    pub fn log_summary(&self, indent: IndentTracker) {
        log::info!("{indent}collection {:#x}:", self.buffer_collection_id);

        let indent = indent.nested(1);
        let name = self.name().unwrap_or("<none>");
        log::info!("{indent}name: {name}");

        if !self.has_allocation_result {
            log::info!("{indent}pending allocation");
            return;
        }

        let mut orig_count: usize = 0;
        let mut per_buffer_mib: Option<f64> = None;
        if let Some(bci) = &self.buffer_collection_info_before_population {
            orig_count = bci.buffers.as_ref().map(|b| b.len()).unwrap_or(0);
            log::info!("{indent}orig buffer count: {orig_count}");
            if let Some(bs) = bci.settings.as_ref().and_then(|s| s.buffer_settings.as_ref()) {
                let mib = bs.size_bytes.unwrap_or(0) as f64 / 1024.0 / 1024.0;
                per_buffer_mib = Some(mib);
                log::info!("{indent}per-buffer MiB: {mib}");
                log::info!(
                    "{indent}is_contiguous: {}",
                    u8::from(bs.is_physically_contiguous.unwrap_or(false))
                );
                log::info!("{indent}is_secure: {}", u8::from(bs.is_secure.unwrap_or(false)));
            }
        }
        log::info!(
            "{indent}strong_node_count_: {} allocation_result_info_.has_value(): {}",
            self.tree.strong_node_count(),
            u8::from(self.allocation_result_info.is_some())
        );

        let mut present_buffers: u32 = 0;
        {
            let b_indent = indent.nested(1);
            let observed_signals = |vmo: &zx::Vmo| match vmo
                .wait_one(zx::Signals::NONE, zx::MonotonicInstant::INFINITE_PAST)
            {
                zx::WaitResult::Ok(s)
                | zx::WaitResult::TimedOut(s)
                | zx::WaitResult::Canceled(s) => s,
                zx::WaitResult::Err(_) => zx::Signals::NONE,
            };
            for i in 0..orig_count {
                let idx = i as u32;
                match self.buffers.get(&idx) {
                    None => {
                        log::info!("{b_indent}[{idx}] absent");
                    }
                    Some(logical_buffer) => {
                        present_buffers += 1;
                        let parent =
                            logical_buffer.parent_vmo.as_ref().expect("parent_vmo present");
                        let pending = observed_signals(parent.vmo());
                        let is_zero_children = pending.contains(zx::Signals::VMO_ZERO_CHILDREN);
                        log::info!(
                            "{b_indent}[{idx}] parent is_zero_children: {}",
                            u8::from(is_zero_children)
                        );

                        let has_strong = logical_buffer.strong_parent_vmo.is_some();
                        log::info!(
                            "{b_indent}[{idx}] strong_parent_vmo_ present: {}",
                            u8::from(has_strong)
                        );
                        if let Some(strong_parent) = &logical_buffer.strong_parent_vmo {
                            let s_indent = b_indent.nested(1);
                            let pending = observed_signals(strong_parent.vmo());
                            let is_zero_children = pending.contains(zx::Signals::VMO_ZERO_CHILDREN);
                            log::info!(
                                "{s_indent}[{idx}] strong is_zero_children: {}",
                                u8::from(is_zero_children)
                            );
                            log::info!(
                                "{s_indent}[{idx}] strong_child_vmo koid: {}",
                                strong_parent.child_koid().map(|k| k.raw_koid()).unwrap_or(0)
                            );
                        }
                    }
                }
            }
        }
        log::info!("{indent}present_buffers: {present_buffers}");
        if let Some(mib) = per_buffer_mib {
            log::info!("{indent}MiB: {}", mib * f64::from(present_buffers));
        }
    }

    // -------------------------------------------------------------------------
    // Logging & speculative log buffering
    // -------------------------------------------------------------------------

    fn log_error_static(client_debug_info: Option<&ClientDebugInfo>, msg: &str) {
        if let Some(info) = client_debug_info
            && !info.name.is_empty()
        {
            log::error!("{msg} - client \"{}\" id {}", info.name, info.id);
        } else {
            log::error!("{msg}");
        }
    }

    fn log_severity_to_level(&self, severity: LogSeverity) -> log::Level {
        match severity {
            LogSeverity::InfoOrDebug => {
                if self.is_verbose_logging {
                    log::Level::Info
                } else {
                    log::Level::Debug
                }
            }
            LogSeverity::Warn => log::Level::Warn,
            LogSeverity::Error => log::Level::Error,
        }
    }

    fn emit_log(level: log::Level, msg: &str) {
        #[cfg(test)]
        TEST_EMITTED_LOGS.with(|logs| {
            if let Some(logs) = logs.borrow_mut().as_mut() {
                logs.push((level, msg.to_string()));
            }
        });
        match level {
            log::Level::Error => log::error!("{msg}"),
            log::Level::Warn => log::warn!("{msg}"),
            log::Level::Info => log::info!("{msg}"),
            log::Level::Debug => log::debug!("{msg}"),
            log::Level::Trace => log::trace!("{msg}"),
        }
    }

    fn log_buffered(&self, level: log::Level, msg: String) {
        let mut buf_guard = self.log_buffer.borrow_mut();
        if let Some(buf) = buf_guard.as_mut() {
            buf.push(BufferedLogEntry { severity: level, message: msg });
        } else {
            Self::emit_log(level, &msg);
        }
    }

    fn log_info(&self, msg: &str) {
        let level = self.log_severity_to_level(LogSeverity::InfoOrDebug);
        if !self.is_verbose_logging && !log::log_enabled!(level) {
            return;
        }
        self.log_buffered(level, msg.to_string());
    }

    fn log_client(&self, severity: LogSeverity, node_id: Option<NodeId>, msg: &str) {
        let level = self.log_severity_to_level(severity);
        if !self.is_verbose_logging && !log::log_enabled!(level) {
            return;
        }
        let collection_name = self.name().unwrap_or("Unknown");
        let client_info = node_id.and_then(|id| self.tree.get(id)).map(|p| &p.client_debug_info);
        let formatted = match client_info {
            Some(info) if !info.name.is_empty() => format!(
                "{msg} - collection \"{collection_name}\" - client \"{}\" id {}",
                info.name, info.id
            ),
            _ => format!("{msg} - collection \"{collection_name}\""),
        };
        self.log_buffered(level, formatted);
    }

    fn log_warn(&self, msg: &str) {
        self.log_client(LogSeverity::Warn, self.current_node_id, msg);
    }

    fn log_error(&self, msg: &str) {
        self.log_client(LogSeverity::Error, self.current_node_id, msg);
    }

    fn log_buffer_enable(&self) {
        let mut buf = self.log_buffer.borrow_mut();
        debug_assert!(buf.is_none());
        *buf = Some(Vec::new());
    }

    fn log_buffer_flush_and_disable(&self) {
        let entries = self
            .log_buffer
            .borrow_mut()
            .take()
            .expect("log_buffer_flush_and_disable called without log_buffer_enable");
        for entry in entries {
            Self::emit_log(entry.severity, &entry.message);
        }
    }

    fn log_buffer_discard_and_disable(&self) {
        let entries = self
            .log_buffer
            .borrow_mut()
            .take()
            .expect("log_buffer_discard_and_disable called without log_buffer_enable");
        if self.is_verbose_logging {
            // Under verbose logging, attenuate buffered speculative-attempt and `GetVmoInfo`
            // `constraints_to_check` probe logs to INFO rather than discarding them completely.
            for entry in entries {
                Self::emit_log(log::Level::Info, &entry.message);
            }
        }
    }

    // -------------------------------------------------------------------------
    // Root failure & creation timeout timer
    // -------------------------------------------------------------------------

    fn log_and_fail_root_node(owner: &Rc<RefCell<Self>>, error: fsysmem2::Error, msg: &str) {
        let root_id = {
            let lbc = owner.borrow();
            lbc.log_buffered(log::Level::Warn, format!("[LogicalBufferCollection] {msg}"));
            lbc.tree.root()
        };
        if let Some(root) = root_id {
            node::fail_down_from(owner, root, error);
        }
    }

    fn fail_root_node(owner: &Rc<RefCell<Self>>, error: fsysmem2::Error) {
        let root_id = owner.borrow().tree.root();
        if let Some(root) = root_id {
            node::fail_down_from(owner, root, error);
        }
    }

    fn arm_creation_timer(&mut self, deadline: fasync::MonotonicInstant) {
        let weak_self = self.self_weak.clone();
        let task = self.host.borrow().scope().compute_local(async move {
            fasync::Timer::new(deadline).await;
            if let Some(lbc) = weak_self.upgrade() {
                lbc.borrow_mut().on_creation_timed_out();
            }
        });
        self.creation_timer = Some(task);
    }

    fn on_creation_timed_out(&mut self) {
        let Some(root_id) = self.tree.root() else {
            return;
        };

        debug_assert!(self.creation_timer_run_count <= 1);
        self.creation_timer_run_count += 1;
        debug_assert!(self.creation_timer_run_count <= 2);

        let name = self.name().unwrap_or("Unknown").to_string();
        let duration_ms = (zx::MonotonicInstant::get() - self.create_time_monotonic).into_millis();
        self.log_error(&format!(
            "Allocation of {name} is taking a while (creation_timer_run_count_: {}, monotonic \
             duration so far: {duration_ms} ms). Waiting for (connected) tokens: ",
            self.creation_timer_run_count
        ));

        let token_nodes = self.tree.breadth_first_order(root_id, |nid, props| {
            let potential = self.tree.is_potentially_included_in_initial_allocation(nid);
            NodeFilterResult {
                keep_node: potential && props.node_state().as_token().is_some(),
                iterate_children: potential,
            }
        });
        for nid in token_nodes {
            let props = self.tree.get(nid).expect("node exists");
            if !props.client_debug_info.name.is_empty() {
                self.log_error(&format!(
                    "Name {} id {}",
                    props.client_debug_info.name, props.client_debug_info.id
                ));
            } else {
                self.log_error("Unknown token");
            }
        }

        self.log_error("Connected collections:");
        let collection_nodes = self.tree.breadth_first_order(root_id, |nid, props| {
            let potential = self.tree.is_potentially_included_in_initial_allocation(nid);
            NodeFilterResult {
                keep_node: potential && props.node_state().as_collection().is_some(),
                iterate_children: potential,
            }
        });
        for nid in collection_nodes {
            let props = self.tree.get(nid).expect("node exists");
            let state_str = if props.has_constraints() { "set" } else { "unset" };
            if !props.client_debug_info.name.is_empty() {
                self.log_error(&format!(
                    "Name \"{}\" id {} (constraints {state_str})",
                    props.client_debug_info.name, props.client_debug_info.id
                ));
            } else {
                self.log_error(&format!("Name unknown (constraints {state_str})"));
            }
        }

        self.log_error("Connected groups:");
        let group_nodes = self.tree.breadth_first_order(root_id, |nid, props| {
            let potential = self.tree.is_potentially_included_in_initial_allocation(nid);
            NodeFilterResult {
                keep_node: potential && props.node_state().as_token_group().is_some(),
                iterate_children: potential,
            }
        });
        for nid in group_nodes {
            let props = self.tree.get(nid).expect("node exists");
            let not_str = if props.node_state().ready_for_allocation(props.has_constraints()) {
                ""
            } else {
                " NOT"
            };
            if !props.client_debug_info.name.is_empty() {
                self.log_error(&format!(
                    "Name \"{}\" id {} (children{not_str} done creating)",
                    props.client_debug_info.name, props.client_debug_info.id
                ));
            } else {
                self.log_error(&format!("Name unknown (children{not_str} done creating)"));
            }
        }

        if self.creation_timer_run_count >= 2 {
            // Stop complaining after two warnings (~5s and ~35s by default).
            self.creation_timer = None;
            return;
        }

        // Schedule one final reminder 30s later if allocation still hasn't completed.
        self.arm_creation_timer(fasync::MonotonicInstant::after(CREATION_TIMER_SECOND_DELAY));
    }

    // -------------------------------------------------------------------------
    // Lifetime tracking & Inspect helpers
    // -------------------------------------------------------------------------

    fn sweep_lifetime_tracking(&mut self) {
        let remaining_buffers = self.buffers.len() as u32;
        while let Some((&threshold, _)) = self.lifetime_tracking.last_key_value() {
            if threshold < remaining_buffers {
                return;
            }
            debug_assert!(threshold >= remaining_buffers);
            // Dropping the server ends signals `ZX_EVENTPAIR_PEER_CLOSED` to clients.
            self.lifetime_tracking.pop_last();
        }
    }

    fn create_parent_vmo_inspect(&self, parent_vmo_koid: zx::Koid) -> inspect::Node {
        let koid_raw = parent_vmo_koid.raw_koid();
        let node = self.inspect_node.create_child(format!("parent_vmo-{koid_raw}"));
        node.record_uint("koid", koid_raw);
        node
    }

    fn initialize_constraint_snapshots(&mut self, constraints_list: &[ConstraintsEntry]) {
        self.constraints_at_allocation.clear();
        for entry in constraints_list {
            let node =
                self.inspect_node.create_child(create_unique_name("collection-at-allocation-"));
            if let Some(v) = entry.constraints.min_buffer_count_for_camping {
                node.record_uint("min_buffer_count_for_camping", u64::from(v));
            }
            if let Some(v) = entry.constraints.min_buffer_count_for_shared_slack {
                node.record_uint("min_buffer_count_for_shared_slack", u64::from(v));
            }
            if let Some(v) = entry.constraints.min_buffer_count_for_dedicated_slack {
                node.record_uint("min_buffer_count_for_dedicated_slack", u64::from(v));
            }
            if let Some(v) = entry.constraints.min_buffer_count {
                node.record_uint("min_buffer_count", u64::from(v));
            }
            let debug_info =
                entry.node_id.and_then(|nid| self.tree.get(nid)).map(|p| &p.client_debug_info);
            node.record_uint("debug_id", debug_info.map_or(0, |d| d.id));
            node.record_string("debug_name", debug_info.map_or("", |d| d.name.as_str()));
            self.constraints_at_allocation.push(ConstraintInfoSnapshot { _inspect_node: node });
        }
    }

    // -------------------------------------------------------------------------
    // Tree filtering & group child selection
    // -------------------------------------------------------------------------

    /// Returns the root and any sub-trees created via `SetDispensable()` or `AttachToken()`.
    fn failure_domain_subtrees(&self) -> Vec<NodeId> {
        let Some(root_id) = self.tree.root() else {
            return Vec::new();
        };
        self.tree.breadth_first_order(root_id, |_nid, props| {
            let keep = props.parent().is_none()
                || props.error_propagation_mode != ErrorPropagationMode::Propagate;
            NodeFilterResult { keep_node: keep, iterate_children: true }
        })
    }

    /// Returns pruned sub-trees eligible for logical allocation: nodes that are not yet logically
    /// allocated and do not have a non-logically-allocated direct parent.
    ///
    /// Each returned root-most node is either the tree root or an
    /// `ErrorPropagationMode::DoNotPropagate` node. Returned sub-trees are not necessarily ready
    /// (all constraints received) or satisfiable yet.
    fn pruned_subtrees_eligible_for_logical_allocation(&self) -> Vec<NodeId> {
        let Some(root_id) = self.tree.root() else {
            return Vec::new();
        };
        self.tree.breadth_first_order(root_id, |_nid, props| {
            if props.buffers_logically_allocated() {
                return NodeFilterResult { keep_node: false, iterate_children: true };
            }
            if let Some(parent_id) = props.parent() {
                let parent = self.tree.get(parent_id).expect("parent exists");
                if !parent.buffers_logically_allocated() {
                    return NodeFilterResult { keep_node: false, iterate_children: false };
                }
                debug_assert_eq!(
                    props.error_propagation_mode,
                    ErrorPropagationMode::DoNotPropagate
                );
            }
            NodeFilterResult { keep_node: true, iterate_children: false }
        })
    }

    /// Per-node filter for walking a pruned subtree rooted at `subtree_id`.
    ///
    /// Relies on the caller iterating parents before children and stopping descent whenever this
    /// returns `false`, which guarantees no `DoNotPropagate` or unselected group child lies on the
    /// path between `subtree_id` and any accepted `nid`.
    fn pruned_subtree_filter_step(&self, subtree_id: NodeId, nid: NodeId) -> bool {
        if nid == subtree_id {
            return true;
        }
        let props = self.tree.get(nid).expect("node exists");
        if props.error_propagation_mode == ErrorPropagationMode::DoNotPropagate {
            return false;
        }
        if let Some(parent_id) = props.parent() {
            let parent = self.tree.get(parent_id).expect("parent exists");
            if let Some(which) = parent.which_child()
                && parent.child(which) != nid
            {
                return false;
            }
        }
        true
    }

    /// Returns the nodes of the logical-allocation granule rooted at `subtree_id` (pruned of any
    /// `ErrorPropagationMode::DoNotPropagate` descendant and any unselected group child).
    ///
    /// `subtree_id` is either the collection root or a `DoNotPropagate` node created via
    /// `AttachToken()`. Pruning is identical for both so that the locally-observable logical
    /// allocation granularity is the same for participants in either case.
    fn nodes_of_pruned_subtree_eligible_for_logical_allocation(
        &self,
        subtree_id: NodeId,
    ) -> Vec<NodeId> {
        let subtree = self.tree.get(subtree_id).expect("subtree exists");
        debug_assert!(!subtree.buffers_logically_allocated());
        debug_assert!(
            self.tree.root() == Some(subtree_id)
                || subtree
                    .parent()
                    .and_then(|pid| self.tree.get(pid))
                    .is_some_and(|p| p.buffers_logically_allocated())
        );
        self.tree.breadth_first_order(subtree_id, |nid, _| {
            let in_pruned = self.pruned_subtree_filter_step(subtree_id, nid);
            NodeFilterResult { keep_node: in_pruned, iterate_children: in_pruned }
        })
    }

    fn prioritized_groups_of_pruned_subtree_eligible_for_logical_allocation(
        &self,
        subtree_id: NodeId,
    ) -> Vec<NodeId> {
        let subtree = self.tree.get(subtree_id).expect("subtree exists");
        debug_assert!(!subtree.buffers_logically_allocated());
        self.tree.depth_first_pre_order(subtree_id, |nid, props| {
            if nid != subtree_id
                && props.error_propagation_mode == ErrorPropagationMode::DoNotPropagate
            {
                // Groups cannot have `DoNotPropagate`, so neither this node nor any descendant is
                // in the pruned subtree.
                debug_assert!(props.node_state().as_token_group().is_none());
                return NodeFilterResult { keep_node: false, iterate_children: false };
            }
            NodeFilterResult { keep_node: props.is_token_group(), iterate_children: true }
        })
    }

    fn reset_group_child_selection(&mut self, groups_by_priority: &[NodeId]) {
        // Intentionally set `false` in both `reset_group_child_selection` and
        // `init_group_child_selection` because both put child selections into a non-"done" state.
        self.done_with_group_child_selection = false;
        for &gid in groups_by_priority {
            if let Some(group) = self.tree.get_mut(gid) {
                group.reset_which_child();
            }
        }
    }

    fn init_group_child_selection(&mut self, groups_by_priority: &[NodeId]) {
        // Intentionally set `false` in both `reset_group_child_selection` and
        // `init_group_child_selection` because both put child selections into a non-"done" state.
        self.done_with_group_child_selection = false;
        for &gid in groups_by_priority {
            self.tree.get_mut(gid).expect("group exists").set_which_child(0);
        }
    }

    fn next_group_child_selection(&mut self, groups_by_priority: &[NodeId]) {
        debug_assert!(groups_by_priority.is_empty() || self.tree.is_visible(groups_by_priority[0]));
        if groups_by_priority.is_empty() {
            self.done_with_group_child_selection = true;
            return;
        }
        for &gid in groups_by_priority.iter().rev() {
            if !self.tree.is_visible(gid) {
                // Another group precedes `gid` in `groups_by_priority` (since
                // `groups_by_priority[0]` is always visible), so skipping `gid` cannot miss
                // combination exhaustion-that is handled when the carry reaches group 0.
                continue;
            }
            let props = self.tree.get_mut(gid).expect("group exists");
            let which = props.which_child().expect("which_child must be set");
            let child_count = props.child_count();
            debug_assert!(which < child_count);
            if which == child_count - 1 {
                // Carry to a higher-priority group.
                props.set_which_child(0);
                continue;
            }
            props.set_which_child(which + 1);
            return;
        }
        // Carried off the top: exhausted all child combinations.
        self.done_with_group_child_selection = true;
    }

    fn log_pruned_subtree(&self, subtree_id: NodeId) {
        debug_assert!(self.is_verbose_logging);
        self.log_info(&format!("collection name: {}", self.name().unwrap_or("<nullopt>")));
        let _ = self.tree.depth_first_pre_order(subtree_id, |nid, props| {
            let in_pruned = self.pruned_subtree_filter_step(subtree_id, nid);
            if in_pruned {
                let mut depth: usize = 0;
                let mut cur = nid;
                while cur != subtree_id {
                    depth += 1;
                    cur = self.tree.get(cur).expect("node exists").parent().expect("parent exists");
                }
                let logical_type = if props.is_token() {
                    "token"
                } else if props.is_token_group() {
                    "group"
                } else if props.is_collection() {
                    "collection"
                } else {
                    "?"
                };
                let version_str = match props.connection_version() {
                    ConnectionVersion::NoConnection => "<none>",
                    ConnectionVersion::Version1 => "v1",
                    ConnectionVersion::Version2 => "v2",
                };
                let indent = IndentTracker::new(depth);
                self.log_info(&format!(
                    "{indent}NodeProperties: {nid:?} ({};{version_str};{logical_type}) \
                     has_constraints: {} ready: {} weak: {} weak_ok: {} \
                     weak_ok_for_child_nodes_also: {} weak_ok_from_parent: {} client_name: {}",
                    props.node_type_name(),
                    u8::from(props.has_constraints()),
                    u8::from(props.node_state().ready_for_allocation(props.has_constraints())),
                    u8::from(props.is_weak()),
                    u8::from(props.is_weak_ok()),
                    u8::from(props.is_weak_ok_for_child_nodes_also()),
                    u8::from(props.is_weak_ok_from_parent()),
                    props.client_debug_info.name
                ));
            }
            NodeFilterResult { keep_node: false, iterate_children: in_pruned }
        });
    }

    fn log_node_constraints(&self, nodes: &[NodeId]) {
        debug_assert!(self.is_verbose_logging);
        for &nid in nodes {
            let props = self.tree.get(nid).expect("node exists");
            self.log_info(&format!(
                "Constraints for NodeProperties: {nid:?} ({})",
                props.node_type_name()
            ));
            match props.buffer_collection_constraints() {
                None => self.log_info(&format!(
                    "No constraints in node: {nid:?} ({})",
                    props.node_type_name()
                )),
                Some(constraints) => {
                    sanitized_constraints::log_constraints(self, Some(nid), constraints);
                }
            }
        }
    }

    // -------------------------------------------------------------------------
    // Main allocation orchestration (`MaybeAllocate`, `TryAllocate`, `TryLateLogicalAllocation`)
    // -------------------------------------------------------------------------

    pub fn maybe_allocate(owner: &Rc<RefCell<Self>>) {
        fuchsia_trace::duration!(c"gfx", c"LogicalBufferCollection::MaybeAllocate");
        let _keep_alive = Rc::clone(owner);
        loop {
            // It is possible for `maybe_allocate` to run just after `on_strong_node_count_zero`
            // spawned an async root-fail task while the last node becomes ready for allocation. In
            // that case allocation may complete and the buffers will be reclaimed shortly after;
            // there is no point checking `strong_node_count == 0` here because the
            // allocation-first vs. fail-before-allocation race exists anyway due to channel
            // message delivery order.
            //
            // 1. Fail any failure domains (`ErrorPropagationMode != Propagate` or root) whose
            //    `connected_client_count` has dropped to zero (failing smaller / deeper sub-trees
            //    first for clearer diagnostics). We blame the root of the failure domain rather
            //    than whichever node closed last, because the failure-domain root is likely to
            //    have a useful debug name/id.
            //
            //    There is no iteration order immune to nodes being removed by `fail_node`, so we
            //    re-enumerate failure domains after every `fail_node` call.
            loop {
                let fail_candidate = {
                    let lbc = owner.borrow();
                    let failure_domains = lbc.failure_domain_subtrees();
                    let mut found = None;
                    for &nid in failure_domains.iter().rev() {
                        let props = lbc.tree.get(nid).expect("failure domain node exists");
                        if props.connected_client_count() == 0 {
                            let is_root = lbc.tree.root() == Some(nid);
                            // While an offloaded eager VMO commit is in flight, logical allocation
                            // has not completed yet (`buffers_logically_allocated == false`). Skip
                            // failing non-root `PropagateBeforeAllocation` (`SetDispensable()`)
                            // subtrees whose last participant pipelined `SetConstraints()` +
                            // `Release()` + close, so `find_tree_to_fail()` does not walk to `root`
                            // and cancel the valid pending allocation. `PendingEagerCommit::finish`
                            // re-runs `maybe_allocate()` to fail the orphaned dispensable subtree
                            // once logical allocation completes.
                            if !is_root
                                && lbc.pending_vmo_commit.is_some()
                                && props.error_propagation_mode
                                    == ErrorPropagationMode::PropagateBeforeAllocation
                            {
                                continue;
                            }
                            let is_oplock_invalidated = lbc.maybe_allocation_error
                                == Some(fsysmem2::Error::OplockInvalidated);
                            if is_root {
                                if lbc.is_allocate_attempted {
                                    lbc.log_client(
                                        LogSeverity::InfoOrDebug,
                                        Some(nid),
                                        "Zero clients remain (after allocation).",
                                    );
                                } else if is_oplock_invalidated {
                                    lbc.log_client(
                                        LogSeverity::InfoOrDebug,
                                        Some(nid),
                                        "Zero clients remain (after oplock invalidation).",
                                    );
                                } else {
                                    lbc.log_client(
                                        LogSeverity::Error,
                                        Some(nid),
                                        "Zero clients remain (before allocation).",
                                    );
                                }
                            } else {
                                lbc.log_client(
                                    if is_oplock_invalidated {
                                        LogSeverity::InfoOrDebug
                                    } else {
                                        LogSeverity::Error
                                    },
                                    Some(nid),
                                    &format!(
                                        "Sub-tree has zero clients remaining - \
                                         failure_propagation_mode(): {} is_allocate_attempted_: {}",
                                        props.error_propagation_mode as u32,
                                        u8::from(lbc.is_allocate_attempted)
                                    ),
                                );
                            }
                            found = Some((nid, is_root));
                            break;
                        }
                    }
                    found
                };

                match fail_candidate {
                    Some((nid, is_root)) => {
                        node::fail_node(owner, nid, fsysmem2::Error::Unspecified);
                        if is_root {
                            return;
                        }
                        // Re-enumerate failure domains after mutating the tree.
                    }
                    None => break,
                }
            }

            let should_return = {
                let lbc = owner.borrow();
                if lbc.tree.root().is_none() {
                    lbc.log_info(
                        "Root node was failed due to sub-tree having zero clients remaining. (1)",
                    );
                    true
                } else if lbc.maybe_allocation_error.is_some() {
                    // Allocation already failed (e.g. `OplockInvalidated` keeping V2
                    // `BufferCollection` channels open until clients read the error and close).
                    true
                } else {
                    !lbc.is_allocate_attempted && lbc.pending_cached_subtree_count > 0
                }
            };
            if should_return {
                return;
            }

            let eligible_subtrees = {
                let lbc = owner.borrow();
                lbc.pruned_subtrees_eligible_for_logical_allocation()
            };

            if eligible_subtrees.is_empty() {
                return;
            }

            let mut did_something = false;
            for eligible_subtree in eligible_subtrees {
                {
                    let lbc = owner.borrow();
                    if lbc.tree.root().is_none() {
                        lbc.log_error(
                            "Root node was failed due to sub-tree having zero clients remaining. (2)",
                        );
                        return;
                    }
                    if !lbc.tree.contains(eligible_subtree) {
                        continue;
                    }
                }
                if Self::process_eligible_subtree(owner, eligible_subtree) {
                    did_something = true;
                }
            }

            if !did_something {
                return;
            }
        }
    }

    /// Processes a single pruned subtree eligible for initial or late logical allocation,
    /// managing speculative log buffering across group child selection attempts.
    ///
    /// Returns `true` if `maybe_allocate` should re-run its outer loop (i.e. allocation completed
    /// or failed rather than being not-ready / `Error::Pending`).
    fn process_eligible_subtree(owner: &Rc<RefCell<Self>>, eligible_subtree: NodeId) -> bool {
        let mut maybe_subtree_error: Option<fsysmem2::Error> =
            Some(fsysmem2::Error::ConstraintsIntersectionEmpty);

        // Buffer speculative logs until the end of this subtree attempt, discarding (or
        // attenuating to INFO under `SetVerboseLogging`) if a later group child combination
        // succeeds. This primarily prevents log spam in common fallback scenarios such as trying
        // display+GPU constraints first and falling back to GPU-only.
        owner.borrow().log_buffer_enable();

        let did_something =
            Self::process_eligible_subtree_inner(owner, eligible_subtree, &mut maybe_subtree_error);

        if matches!(maybe_subtree_error, Some(err) if err != fsysmem2::Error::Pending) {
            owner.borrow().log_buffer_flush_and_disable();
        } else {
            owner.borrow().log_buffer_discard_and_disable();
        }

        did_something
    }

    /// Returns `true` if every node in the pruned subtree rooted at `subtree_id` is ready for
    /// allocation, using an explicit heap stack (zero-allocation when `subtree_id` is a single
    /// node or single-child chain) to avoid stack overflow on deeply nested trees.
    fn all_pruned_subtree_nodes_ready(&self, subtree_id: NodeId) -> bool {
        let mut stack = Vec::new();
        let mut next = Some(subtree_id);
        while let Some(nid) = next.or_else(|| stack.pop()) {
            next = None;
            if !self.pruned_subtree_filter_step(subtree_id, nid) {
                continue;
            }
            let Some(p) = self.tree.get(nid) else {
                continue;
            };
            if !p.node_state().ready_for_allocation(p.has_constraints()) {
                return false;
            }
            if let Some((&first, rest)) = p.children().split_first() {
                stack.extend_from_slice(rest);
                next = Some(first);
            }
        }
        true
    }

    /// Filters out entries whose `parent_id` was removed from `tree` (releasing their attach ref)
    /// and synchronously sweeps remaining oplocks in `entries` in-place. Returns `false` as soon
    /// as any remaining oplock is no longer active (callers release any remaining entries).
    fn sweep_oplock_entries(
        tree: &NodeTree,
        reg: &Rc<RefCell<OplockRegistry>>,
        entries: &mut Vec<AttachedOplock>,
        sweep_gen: u64,
    ) -> bool {
        let mut all_valid = true;
        entries.retain(|entry| {
            if !all_valid {
                return true;
            }
            if !tree.contains(entry.parent_id) {
                OplockRegistry::release_attach(reg, &entry.state);
                return false;
            }
            if !OplockRegistry::sweep_and_check_active(reg, &entry.state, sweep_gen) {
                all_valid = false;
            }
            true
        });
        all_valid
    }

    /// Returns `true` if any live node in the pruned subtree rooted at `subtree_id` specifies
    /// non-empty `image_format_constraints` or `must_match_vmo` pointing to an image collection,
    /// using an iterative walk to avoid stack overflow on deeply nested trees.
    fn pruned_subtree_has_image_format_constraints(&self, subtree_id: NodeId) -> bool {
        let mut stack = Vec::new();
        let mut next = Some(subtree_id);
        while let Some(nid) = next.or_else(|| stack.pop()) {
            next = None;
            if !self.pruned_subtree_filter_step(subtree_id, nid) {
                continue;
            }
            let Some(p) = self.tree.get(nid) else {
                continue;
            };
            if p.buffer_collection_constraints()
                .and_then(|c| c.image_format_constraints.as_ref())
                .is_some_and(|v| !v.is_empty())
                || p.must_match_settings().is_some_and(|s| s.image_format_constraints.is_some())
            {
                return true;
            }
            if let Some((&first, rest)) = p.children().split_first() {
                stack.extend_from_slice(rest);
                next = Some(first);
            }
        }
        false
    }

    /// Waits until all live nodes in `eligible_subtree` are ready, synchronously sweeps attached
    /// and already-spliced oplocks, and splices newly attached cached subtrees into `self.tree`.
    fn sweep_and_splice_attached_oplocks(
        &mut self,
        eligible_subtree: NodeId,
    ) -> OplockSweepOutcome {
        if self.is_allocate_attempted {
            return OplockSweepOutcome::Proceed;
        }
        if !self.oplock_attach_failed
            && self.attached_oplocks.is_empty()
            && self.spliced_oplocks.is_empty()
        {
            return OplockSweepOutcome::Proceed;
        }

        // Wait until all live nodes in `eligible_subtree` are ready so pipelined requests
        // (including `SetConstraints()` and `WaitForAllBuffersAllocated()`) are processed before
        // failing with `Error::OplockInvalidated` or splicing cached subtrees.
        if !self.all_pruned_subtree_nodes_ready(eligible_subtree) {
            return OplockSweepOutcome::NotReady;
        }

        let reg = Rc::clone(self.host.borrow().oplock_registry());
        if self.oplock_attach_failed {
            self.release_attached_and_spliced_oplocks(&reg);
            return OplockSweepOutcome::Failed;
        }

        let sweep_gen = reg.borrow_mut().begin_sweep();

        // Re-sweep already-spliced oplocks on retries (e.g. after waiting for
        // `RegisterSecureMem()`), skipping any whose `parent_id` was removed in the meantime
        // (such as a pruned/dispensable node) while still releasing their attach ref.
        if !self.spliced_oplocks.is_empty()
            && !Self::sweep_oplock_entries(&self.tree, &reg, &mut self.spliced_oplocks, sweep_gen)
        {
            self.release_attached_and_spliced_oplocks(&reg);
            return OplockSweepOutcome::Failed;
        }

        if self.attached_oplocks.is_empty() || self.cached_subtrees_spliced {
            return OplockSweepOutcome::Proceed;
        }

        let mut attached = std::mem::take(&mut self.attached_oplocks);
        if !Self::sweep_oplock_entries(&self.tree, &reg, &mut attached, sweep_gen) {
            for entry in attached {
                OplockRegistry::release_attach(&reg, &entry.state);
            }
            self.release_attached_and_spliced_oplocks(&reg);
            return OplockSweepOutcome::Failed;
        }

        // Reject cross-kind reuse (raw-buffer oplock attached to an image collection, or vice
        // versa) so raw-only `min_size_bytes > 1` constraints learned on a raw collection cannot
        // be silently spliced into an image collection.
        let target_is_image_collection = self
            .pruned_subtree_has_image_format_constraints(eligible_subtree)
            || attached.iter().any(|entry| {
                entry
                    .state
                    .borrow()
                    .cached_subtree()
                    .is_some_and(CachedSubtree::has_any_image_format_constraints)
            });
        let has_kind_mismatch =
            attached.iter().any(|entry| {
                entry.state.borrow().cached_subtree().is_some_and(|cached| {
                    cached.is_image_collection() != target_is_image_collection
                })
            });
        if has_kind_mismatch {
            for entry in attached {
                OplockRegistry::release_attach(&reg, &entry.state);
            }
            self.release_attached_and_spliced_oplocks(&reg);
            return OplockSweepOutcome::Failed;
        }

        attached.sort_by_key(|entry| entry.call_seq);
        for entry in &attached {
            let st_borrow = entry.state.borrow();
            if let Some(cached) = st_borrow.cached_subtree() {
                splice_cached_subtree(&mut self.tree, entry.parent_id, cached);
            }
        }
        // Retain `attached` (without calling `release_attach()`) until initial allocation succeeds
        // (or fails/drops) so `RegisterSecureMem()` retries can re-sweep them.
        debug_assert!(self.spliced_oplocks.is_empty());
        self.spliced_oplocks = attached;
        self.cached_subtrees_spliced = true;
        OplockSweepOutcome::Proceed
    }

    fn release_attached_and_spliced_oplocks(&mut self, reg: &Rc<RefCell<OplockRegistry>>) {
        for entry in std::mem::take(&mut self.attached_oplocks) {
            OplockRegistry::release_attach(reg, &entry.state);
        }
        for entry in std::mem::take(&mut self.spliced_oplocks) {
            OplockRegistry::release_attach(reg, &entry.state);
        }
    }

    fn process_eligible_subtree_inner(
        owner: &Rc<RefCell<Self>>,
        eligible_subtree: NodeId,
        maybe_subtree_error: &mut Option<fsysmem2::Error>,
    ) -> bool {
        if owner.borrow().pending_vmo_commit.is_some() {
            *maybe_subtree_error = Some(fsysmem2::Error::Pending);
            return false;
        }

        // Before running constraint aggregation for initial allocation, wait until all live nodes
        // are ready, then synchronously sweep all attached/spliced cached-subtree oplocks (via
        // `wait_one(ZX_EVENTPAIR_PEER_CLOSED, INFINITE_PAST)`) and splice newly attached subtrees
        // into `self.tree`.
        let sweep_outcome = owner.borrow_mut().sweep_and_splice_attached_oplocks(eligible_subtree);
        match sweep_outcome {
            OplockSweepOutcome::NotReady => return false,
            OplockSweepOutcome::Proceed => {}
            OplockSweepOutcome::Failed => {
                *maybe_subtree_error = Some(fsysmem2::Error::OplockInvalidated);
                Self::set_failed_allocation_result(owner, fsysmem2::Error::OplockInvalidated);
                return true;
            }
        }

        // Recompute `groups` and `all_nodes` AFTER splicing so newly spliced cached `TokenGroup`
        // and `Collection` children are included in group enumeration and constraint aggregation.
        let (groups_by_priority, all_subtree_nodes, was_allocate_attempted) = {
            let mut lbc = owner.borrow_mut();
            let groups = lbc.prioritized_groups_of_pruned_subtree_eligible_for_logical_allocation(
                eligible_subtree,
            );
            lbc.reset_group_child_selection(&groups);
            let all_nodes =
                lbc.nodes_of_pruned_subtree_eligible_for_logical_allocation(eligible_subtree);
            if lbc.is_verbose_logging {
                lbc.log_info("pruned subtree (including all group children):");
                lbc.log_pruned_subtree(eligible_subtree);
            }
            debug_assert_eq!(all_nodes.first().copied(), Some(eligible_subtree));

            let all_ready = all_nodes.iter().all(|&nid| {
                let p = lbc.tree.get(nid).expect("node exists");
                p.node_state().ready_for_allocation(p.has_constraints())
            });
            if !all_ready {
                return false;
            }

            if lbc.is_verbose_logging {
                lbc.log_info("pruned subtree - node constraints:");
                lbc.log_node_constraints(&all_nodes);
                lbc.log_info("pruned subtree (including all group children):");
                lbc.log_pruned_subtree(eligible_subtree);
            }

            debug_assert_eq!(!lbc.is_allocate_attempted, lbc.tree.root() == Some(eligible_subtree));

            let was_attempted = lbc.is_allocate_attempted;
            lbc.init_group_child_selection(&groups);
            (groups, all_nodes, was_attempted)
        };

        let mut combination_ordinal: u32 = 0;
        let mut done_with_subtree = false;
        while !done_with_subtree && !owner.borrow().done_with_group_child_selection {
            if combination_ordinal == MAX_GROUP_CHILD_COMBINATIONS {
                owner.borrow().log_info(
                    "hit kMaxGroupChildCombinations before successful constraint aggregation",
                );
                *maybe_subtree_error = Some(fsysmem2::Error::TooManyGroupChildCombinations);
                break;
            }

            let nodes = {
                let lbc = owner.borrow();
                let nodes =
                    lbc.nodes_of_pruned_subtree_eligible_for_logical_allocation(eligible_subtree);
                debug_assert_eq!(nodes.first().copied(), Some(eligible_subtree));
                if lbc.is_verbose_logging {
                    lbc.log_info("pruned subtree (including only selected group children):");
                    lbc.log_pruned_subtree(eligible_subtree);
                }
                nodes
            };

            if owner.borrow().is_allocate_attempted {
                let late_res = owner.borrow_mut().try_late_logical_allocation(&nodes);
                match late_res {
                    Err(fsysmem2::Error::ConstraintsIntersectionEmpty) => {
                        debug_assert_eq!(
                            *maybe_subtree_error,
                            Some(fsysmem2::Error::ConstraintsIntersectionEmpty)
                        );
                    }
                    Err(other) => {
                        *maybe_subtree_error = Some(other);
                        done_with_subtree = true;
                    }
                    Ok(()) => {
                        *maybe_subtree_error = None;
                        done_with_subtree = true;
                        Self::set_succeeded_late_logical_allocation_result(
                            owner,
                            &nodes,
                            &all_subtree_nodes,
                        );
                    }
                }
            } else {
                let alloc_res = Self::try_allocate(owner, &nodes, &all_subtree_nodes);
                match alloc_res {
                    Err(fsysmem2::Error::ConstraintsIntersectionEmpty) => {
                        debug_assert_eq!(
                            *maybe_subtree_error,
                            Some(fsysmem2::Error::ConstraintsIntersectionEmpty)
                        );
                    }
                    Err(fsysmem2::Error::Pending) => {
                        *maybe_subtree_error = Some(fsysmem2::Error::Pending);
                        done_with_subtree = true;
                    }
                    Err(other) => {
                        *maybe_subtree_error = Some(other);
                        done_with_subtree = true;
                    }
                    Ok(info) => {
                        *maybe_subtree_error = None;
                        done_with_subtree = true;
                        Self::complete_initial_allocation(
                            owner,
                            &nodes,
                            &all_subtree_nodes,
                            info,
                            None,
                        );
                    }
                }
            }

            combination_ordinal += 1;
            if !done_with_subtree {
                owner.borrow_mut().next_group_child_selection(&groups_by_priority);
            }
        }
        owner.borrow_mut().reset_group_child_selection(&groups_by_priority);

        let did_something = *maybe_subtree_error != Some(fsysmem2::Error::Pending);
        if let Some(err) = *maybe_subtree_error {
            if err == fsysmem2::Error::Pending {
                return did_something;
            }
            if was_allocate_attempted {
                Self::set_failed_late_logical_allocation_result(owner, all_subtree_nodes[0], err);
            } else {
                owner.borrow().log_info("fail the initial allocation from root_ down");
                Self::set_failed_allocation_result(owner, err);
            }
        }

        did_something
    }

    fn try_allocate(
        owner: &Rc<RefCell<Self>>,
        nodes: &[NodeId],
        all_subtree_nodes: &[NodeId],
    ) -> Result<fsysmem2::BufferCollectionInfo, fsysmem2::Error> {
        fuchsia_trace::duration!(c"gfx", c"LogicalBufferCollection::TryAllocate");

        let mut lbc = owner.borrow_mut();
        if lbc.pending_vmo_commit.is_some() {
            return Err(fsysmem2::Error::Pending);
        }
        let root_id = lbc.tree.root().expect("root exists");
        debug_assert_ne!(lbc.tree.get(root_id).unwrap().connected_client_count(), 0);
        debug_assert!(!lbc.tree.get(root_id).unwrap().buffers_logically_allocated());
        debug_assert!(!nodes.is_empty());
        debug_assert_eq!(nodes[0], root_id);

        // Clone constraints so the originals remain available for future `AttachToken()` late
        // logical allocations.
        let mut constraints_list = Vec::with_capacity(nodes.len());
        for &nid in nodes {
            let props = lbc.tree.get(nid).expect("node exists");
            debug_assert!(props.node_state().ready_for_allocation(props.has_constraints()));
            if let Some(constraints) = props.buffer_collection_constraints() {
                constraints_list.push(ConstraintsEntry {
                    constraints: constraints.clone(),
                    must_match_settings: props.must_match_settings().cloned(),
                    node_id: Some(nid),
                });
            }
        }

        if constraints_list.is_empty() {
            lbc.log_client(
                LogSeverity::InfoOrDebug,
                Some(root_id),
                "No constraints provided by any participant - failing allocation",
            );
            return Err(fsysmem2::Error::ConstraintsIntersectionEmpty);
        }

        if !lbc.waiting_for_secure_allocators_ready {
            lbc.initialize_constraint_snapshots(&constraints_list);
        }

        let is_secure_required = any_entry_requires_secure(&constraints_list);
        if is_secure_required {
            let (is_ready, was_ready) = {
                let h = lbc.host.borrow();
                (h.is_secure_mem_ready(), h.was_secure_mem_ready())
            };
            if !is_ready {
                if !was_ready {
                    lbc.log_info("secure_required && !is_secure_mem_ready");
                    lbc.waiting_for_secure_allocators_ready = true;
                    return Err(fsysmem2::Error::Pending);
                } else {
                    // In normal operation this won't happen, but if the `SecureMem` driver has
                    // cleanly disconnected from sysmem (`was_secure_mem_ready == true`), we do not
                    // expect securemem to become ready again any time soon (if ever), so fail now
                    // rather than returning `Pending` and waiting forever.
                    lbc.log_error(
                        "secure_required && !is_secure_mem_ready && was_secure_mem_ready",
                    );
                    return Err(fsysmem2::Error::Unspecified);
                }
            }
        }

        let must_match_settings_list =
            sanitized_constraints::augment_constraints_list(&*lbc, &mut constraints_list);

        // Notes on memory pressure:
        //
        // Clients can use `fuchsia.sysmem2.BufferCollection.AttachLifetimeTracking` to wait for
        // old/failed collections' VMOs to finish deleting before allocating a replacement.
        //
        // `try_allocate` intentionally does NOT return `Error::Pending` to wait asynchronously for
        // previously failed collections to finish deleting their VMOs: client threads commonly
        // call `WaitForAllBuffersAllocated` synchronously, which can prevent that thread from
        // closing an old VMO handle until the new allocation succeeds, risking deadlock unless a
        // short deadline were used. With `AttachLifetimeTracking`, the caller explicitly opts in
        // and manages its own deadlock avoidance / deadline.
        //
        // We also do not fail new allocations based on `fuchsia.memorypressure/Level` (WARNING or
        // CRITICAL), since Fuchsia's memory pressure strategy uses pressure signals to reclaim old
        // allocations ASAP rather than failing new ones.
        //
        // Note that even physically-contiguous or protected pools can still OOM independently of
        // draining failed collections, because unused contiguous pages can be loaned to Zircon via
        // VMO range decommit and re-commit is not guaranteed to succeed.

        debug_assert_ne!(lbc.tree.get(root_id).unwrap().connected_client_count(), 0);
        let Some(combined_constraints) =
            sanitized_constraints::combine_constraints(&mut *lbc, constraints_list)
        else {
            lbc.log_info("CombineConstraints() failed");
            return Err(fsysmem2::Error::ConstraintsIntersectionEmpty);
        };

        let mut buffer_collection_info =
            match lbc.generate_unpopulated_buffer_collection_info(&combined_constraints) {
                Ok(info) => info,
                Err(status) => {
                    if status != zx::Status::NOT_SUPPORTED {
                        lbc.log_error("GenerateUnpopulatedBufferCollectionInfo() failed");
                    }
                    // Returning `ConstraintsIntersectionEmpty` permits any enclosing
                    // `BufferCollectionTokenGroup` to try its next child.
                    return Err(fsysmem2::Error::ConstraintsIntersectionEmpty);
                }
            };

        // `get_existing_constraints` relaxes `max_size_bytes` to `raw_vmo_size`, so verify exact
        // `SingleBufferSettings` equality against every `must_match_vmo` after generation.
        if !lbc.check_must_match_settings(&must_match_settings_list, &buffer_collection_info) {
            return Err(fsysmem2::Error::ConstraintsIntersectionEmpty);
        }

        // Above here, a `BufferCollectionTokenGroup` will try its next child. Below here, any
        // failure fails the overall allocation.
        debug_assert!(lbc.buffer_collection_info_before_population.is_none());
        let before_pop = match sysmem_version::v2_clone_buffer_collection_info(
            &buffer_collection_info,
            zx::Rights::empty(),
        ) {
            Ok(cloned) => cloned,
            Err(status) => {
                lbc.log_error(&format!("V2CloneBufferCollectionInfo() failed: {status}"));
                return Err(fsysmem2::Error::Unspecified);
            }
        };
        lbc.buffer_collection_info_before_population = Some(before_pop);

        lbc.allocate(
            owner,
            &combined_constraints,
            &mut buffer_collection_info,
            nodes,
            all_subtree_nodes,
        )
    }

    fn try_late_logical_allocation(&mut self, nodes: &[NodeId]) -> Result<(), fsysmem2::Error> {
        fuchsia_trace::duration!(c"gfx", c"LogicalBufferCollection::TryLateLogicalAllocation");

        debug_assert!(self.is_allocate_attempted);
        debug_assert!(
            self.maybe_allocation_error.is_none() && self.allocation_result_info.is_some()
        );
        let root_id = self.tree.root().expect("root exists");
        debug_assert_ne!(self.tree.get(root_id).unwrap().connected_client_count(), 0);

        // 1. Constraints of all already-logically-allocated nodes (including OrphanedNodes).
        let logically_allocated_nodes = self.tree.breadth_first_order(root_id, |_nid, props| {
            let keep = props.buffers_logically_allocated();
            NodeFilterResult { keep_node: keep, iterate_children: keep }
        });
        let mut constraints_list =
            Vec::with_capacity(logically_allocated_nodes.len() + nodes.len() + 1);
        for nid in logically_allocated_nodes {
            let props = self.tree.get(nid).expect("node exists");
            if let Some(constraints) = props.buffer_collection_constraints() {
                constraints_list.push(ConstraintsEntry {
                    constraints: constraints.clone(),
                    must_match_settings: props.must_match_settings().cloned(),
                    node_id: Some(nid),
                });
            }
        }

        // 2. Constraints of nodes attempting to logically allocate now.
        for &nid in nodes {
            let props = self.tree.get(nid).expect("node exists");
            debug_assert!(props.node_state().ready_for_allocation(props.has_constraints()));
            if let Some(constraints) = props.buffer_collection_constraints() {
                constraints_list.push(ConstraintsEntry {
                    constraints: constraints.clone(),
                    must_match_settings: props.must_match_settings().cloned(),
                    node_id: Some(nid),
                });
            }
        }

        let existing = self
            .buffer_collection_info_before_population
            .as_ref()
            .expect("buffer_collection_info_before_population present");
        let existing_settings = existing.settings.as_ref().expect("settings present");
        let existing_is_secure = settings_is_secure(existing_settings);
        let participant_requires_secure = any_entry_requires_secure(&constraints_list);
        if participant_requires_secure && !existing_is_secure {
            self.log_info(
                "late logical allocation (AttachToken() or must_match_vmo) requires secure memory \
                 but existing collection is not secure",
            );
            return Err(fsysmem2::Error::ConstraintsIntersectionEmpty);
        }
        // Past this point, `participant_requires_secure` implies `existing_is_secure`.
        if existing_is_secure {
            self.ensure_secure_mem_ready_for_existing_collection("late logical allocation")?;
        }

        if self.is_write_combining
            && constraints_list
                .iter()
                .any(|entry| constraints_require_cpu_usage(&entry.constraints))
        {
            self.log_info(
                "late logical allocation (AttachToken()) requires CPU usage \
                 but existing collection uses WriteCombining",
            );
            return Err(fsysmem2::Error::ConstraintsIntersectionEmpty);
        }

        // 3. Synthetic constraints pinning buffer count, pixel format, heap, and coherency domain
        //    to the already-allocated collection.
        let existing_buffer_count =
            u32::try_from(existing.buffers.as_ref().expect("buffers present").len())
                .expect("buffer count fits u32");
        let existing_constraints = sanitized_constraints::get_existing_constraints(
            self,
            existing_settings,
            Some(existing_buffer_count),
            Some(existing_buffer_count),
        );
        if self.is_verbose_logging {
            self.log_info("constraints from initial allocation:");
            sanitized_constraints::log_constraints(self, None, &existing_constraints);
        }
        constraints_list.push(ConstraintsEntry {
            constraints: existing_constraints,
            must_match_settings: None,
            node_id: None,
        });

        let must_match_settings_list =
            sanitized_constraints::augment_constraints_list(self, &mut constraints_list);

        let Some(combined_constraints) =
            sanitized_constraints::combine_constraints(self, constraints_list)
        else {
            return Err(fsysmem2::Error::ConstraintsIntersectionEmpty);
        };

        let unpopulated_bci =
            match self.generate_unpopulated_buffer_collection_info(&combined_constraints) {
                Ok(bci) => bci,
                Err(status) => {
                    if status != zx::Status::NOT_SUPPORTED {
                        self.log_error(&format!(
                            "GenerateUnpopulatedBufferCollectionInfo() failed -> \
                             AttachToken() sequence failed - status: {status}"
                        ));
                    }
                    return Err(fsysmem2::Error::ConstraintsIntersectionEmpty);
                }
            };

        // `get_existing_constraints` relaxes `max_size_bytes` to `raw_vmo_size`, so verify exact
        // `SingleBufferSettings` equality against every `must_match_vmo` after generation.
        if !self.check_must_match_settings(&must_match_settings_list, &unpopulated_bci) {
            return Err(fsysmem2::Error::ConstraintsIntersectionEmpty);
        }

        let existing = self
            .buffer_collection_info_before_population
            .as_ref()
            .expect("buffer_collection_info_before_population present");
        if !Self::compare_buffer_collection_info(existing, &unpopulated_bci) {
            self.log_info(
                "buffer_collection_info_before_population_ is not the same as \
                 unpopulated_buffer_collection_info",
            );
            log_diffs_buffer_collection_info(existing, &unpopulated_bci, &mut |line| {
                self.log_warn(line);
            });
            return Err(fsysmem2::Error::ConstraintsIntersectionEmpty);
        }

        Ok(())
    }

    /// Returns whether `bci.settings` exactly equals every entry in `must_match_settings_list`
    /// (from `SetConstraintsRequest.must_match_vmo`), logging the field differences on the first
    /// mismatch.
    fn check_must_match_settings(
        &self,
        must_match_settings_list: &[fsysmem2::SingleBufferSettings],
        bci: &fsysmem2::BufferCollectionInfo,
    ) -> bool {
        let Some(expected) = must_match_settings_list
            .iter()
            .find(|expected| bci.settings.as_ref() != Some(*expected))
        else {
            return true;
        };
        self.log_info("generated settings do not exactly match must_match_vmo settings");
        let expected_bci = fsysmem2::BufferCollectionInfo {
            settings: Some(expected.clone()),
            ..Default::default()
        };
        let generated_bci =
            fsysmem2::BufferCollectionInfo { settings: bci.settings.clone(), ..Default::default() };
        log_diffs_buffer_collection_info(&expected_bci, &generated_bci, &mut |line| {
            self.log_warn(line);
        });
        false
    }

    fn compare_buffer_collection_info(
        lhs: &fsysmem2::BufferCollectionInfo,
        rhs: &fsysmem2::BufferCollectionInfo,
    ) -> bool {
        debug_assert!(
            lhs.buffers
                .as_deref()
                .unwrap_or(&[])
                .iter()
                .all(|b| b.vmo.is_none() && b.close_weak_asap.is_none())
        );
        debug_assert!(
            rhs.buffers
                .as_deref()
                .unwrap_or(&[])
                .iter()
                .all(|b| b.vmo.is_none() && b.close_weak_asap.is_none())
        );
        lhs == rhs
    }

    // -------------------------------------------------------------------------
    // Delivering allocation results to nodes
    // -------------------------------------------------------------------------

    fn set_failed_allocation_result(owner: &Rc<RefCell<Self>>, error: fsysmem2::Error) {
        let bfo = {
            let mut lbc = owner.borrow_mut();
            debug_assert!(!lbc.has_allocation_result);
            debug_assert!(lbc.maybe_allocation_error.is_none());
            debug_assert!(lbc.allocation_result_info.is_none());

            lbc.creation_timer = None;
            lbc.pending_vmo_commit = None;
            // Invalidate/release all speculative and attached oplocks BEFORE replying to
            // `WaitForAllBuffersAllocated` so clients immediately observe `CHANNEL_PEER_CLOSED`
            // on speculative oplocks upon waking on `Err`.
            lbc.cleanup_oplocks();
            lbc.maybe_allocation_error = Some(error);
            lbc.has_allocation_result = true;
            if lbc.creation_timer_run_count != 0 {
                let ms = (zx::MonotonicInstant::get() - lbc.create_time_monotonic).into_millis();
                lbc.log_info(&format!("allocation eventually failed after {ms} ms"));
            }
            let root_id = lbc.tree.root().expect("root exists");
            lbc.tree.breadth_first_all(root_id)
        };
        Self::send_allocation_result(owner, &bfo);
    }

    /// Logs `bci` (when verbose logging is enabled), marks initial allocation attempted, and
    /// delivers the result to participants (shared by both sync and async-offload paths).
    fn complete_initial_allocation(
        owner: &Rc<RefCell<Self>>,
        nodes: &[NodeId],
        all_subtree_nodes: &[NodeId],
        bci: fsysmem2::BufferCollectionInfo,
        precomputed_oplock_snapshots: Option<HashMap<u64, CachedSubtree>>,
    ) {
        {
            let mut lbc = owner.borrow_mut();
            if lbc.is_verbose_logging {
                let indent = IndentTracker::new(0);
                lbc.log_info(&format!("{indent}BufferCollectionInfo:"));
                sanitized_constraints::log_buffer_collection_info(&*lbc, indent, &bci);
            }
            lbc.is_allocate_attempted = true;
        }
        Self::set_allocation_result(
            owner,
            nodes,
            bci,
            all_subtree_nodes,
            precomputed_oplock_snapshots,
        );
    }

    fn set_allocation_result(
        owner: &Rc<RefCell<Self>>,
        visible_pruned_sub_tree: &[NodeId],
        info: fsysmem2::BufferCollectionInfo,
        whole_pruned_sub_tree: &[NodeId],
        precomputed_oplock_snapshots: Option<HashMap<u64, CachedSubtree>>,
    ) {
        let is_image_collection =
            info.settings.as_ref().is_some_and(|s| s.image_format_constraints.is_some());
        {
            let mut lbc = owner.borrow_mut();
            debug_assert!(!lbc.has_allocation_result);
            assert!(lbc.maybe_allocation_error.is_none());

            lbc.creation_timer = None;
            lbc.allocation_result_info = Some(Rc::new(RefCell::new(info)));
            lbc.has_allocation_result = true;
            if lbc.creation_timer_run_count != 0 {
                let ms = (zx::MonotonicInstant::get() - lbc.create_time_monotonic).into_millis();
                lbc.log_info(&format!("allocation eventually succeeded after {ms} ms"));
            }
            // Release retained `spliced_oplocks` BEFORE replying so one-shot
            // `AttachCachedSubtree()` callers immediately observe participant cleanup and zeroed
            // registry counts when `WaitForAllBuffersAllocated()` returns.
            if !lbc.spliced_oplocks.is_empty() || !lbc.attached_oplocks.is_empty() {
                let reg = Rc::clone(lbc.host.borrow().oplock_registry());
                lbc.release_attached_and_spliced_oplocks(&reg);
            }
        }

        // Finalize any speculative constraints oplocks BEFORE `fail_unselected_group_subtrees()`
        // prunes unselected `BufferCollectionTokenGroup` children (so full group subtrees including
        // fallback children are validated and snapshotted cleanly).
        Self::finalize_speculative_oplocks(
            owner,
            visible_pruned_sub_tree,
            is_image_collection,
            precomputed_oplock_snapshots,
        );

        Self::send_allocation_result(owner, visible_pruned_sub_tree);
        Self::fail_unselected_group_subtrees(owner, whole_pruned_sub_tree);
    }

    fn cleanup_oplocks(&mut self) {
        let speculative = std::mem::take(&mut self.speculative_oplock_roots);
        if speculative.is_empty()
            && self.attached_oplocks.is_empty()
            && self.spliced_oplocks.is_empty()
        {
            return;
        }
        let reg = Rc::clone(self.host.borrow().oplock_registry());
        for (_, weak) in speculative {
            if let Some(st) = weak.upgrade()
                && st.borrow().is_speculative()
            {
                OplockRegistry::invalidate(&reg, &st);
            }
        }
        self.release_attached_and_spliced_oplocks(&reg);
    }

    /// Snapshots all valid speculative oplocks whose root node is in `visible_pruned_sub_tree`.
    /// Called before `allocate()` mutates unselected `TokenGroup` children to `DoNotPropagate`
    /// on the offloaded eager-commit path.
    fn snapshot_speculative_oplocks(
        &self,
        visible_pruned_sub_tree: &[NodeId],
        is_image_collection: bool,
    ) -> HashMap<u64, CachedSubtree> {
        let mut snapshots = HashMap::new();
        for (root_sub_id, weak) in &self.speculative_oplock_roots {
            let Some(st) = weak.upgrade() else {
                continue;
            };
            let oplock_id = {
                let st_b = st.borrow();
                if !st_b.is_speculative() {
                    continue;
                }
                st_b.id()
            };
            if !visible_pruned_sub_tree.contains(root_sub_id) {
                continue;
            }
            if let Some(snapshot) = validate_and_snapshot_subtree(
                &self.tree,
                *root_sub_id,
                oplock_id,
                is_image_collection,
            ) {
                snapshots.insert(oplock_id, snapshot);
            }
        }
        snapshots
    }

    fn finalize_speculative_oplocks(
        owner: &Rc<RefCell<Self>>,
        visible_pruned_sub_tree: &[NodeId],
        is_image_collection: bool,
        mut precomputed_snapshots: Option<HashMap<u64, CachedSubtree>>,
    ) {
        let (reg, roots) = {
            let mut lbc = owner.borrow_mut();
            let roots = std::mem::take(&mut lbc.speculative_oplock_roots);
            if roots.is_empty() {
                return;
            }
            (Rc::clone(lbc.host.borrow().oplock_registry()), roots)
        };
        for (root_sub_id, weak) in roots {
            let Some(st) = weak.upgrade() else {
                continue;
            };
            let oplock_id = {
                let st_b = st.borrow();
                if !st_b.is_speculative() {
                    continue;
                }
                st_b.id()
            };
            if !visible_pruned_sub_tree.contains(&root_sub_id) {
                OplockRegistry::invalidate(&reg, &st);
                continue;
            }
            let maybe_snapshot = match precomputed_snapshots.as_mut() {
                Some(map) => map.remove(&oplock_id),
                None => {
                    let lbc = owner.borrow();
                    validate_and_snapshot_subtree(
                        &lbc.tree,
                        root_sub_id,
                        oplock_id,
                        is_image_collection,
                    )
                }
            };
            match maybe_snapshot {
                Some(snapshot) => OplockRegistry::activate(&reg, &st, snapshot),
                None => OplockRegistry::invalidate(&reg, &st),
            }
        }
    }

    fn send_allocation_result(owner: &Rc<RefCell<Self>>, nodes: &[NodeId]) {
        let maybe_error = {
            let mut lbc = owner.borrow_mut();
            debug_assert!(lbc.has_allocation_result);
            let alloc_res = lbc.allocation_result();
            let is_error = matches!(alloc_res, AllocationResult::Err(_));

            for &nid in nodes {
                let (already_allocated, is_token) = match lbc.tree.get(nid) {
                    Some(p) => (
                        p.buffers_logically_allocated(),
                        matches!(p.node_state(), NodeState::Token(_)),
                    ),
                    None => continue,
                };
                debug_assert!(!already_allocated);
                if is_token && is_error {
                    // An unbound `AttachToken` may still exist when initial allocation fails;
                    // `log_and_fail_root_node` below immediately closes its channel with the
                    // error epitaph.
                    lbc.tree.get_mut(nid).expect("node exists").set_buffers_logically_allocated();
                    continue;
                }
                node::on_buffers_allocated(&mut *lbc, nid, alloc_res.clone());
                debug_assert!(
                    lbc.tree.get(nid).expect("node exists").buffers_logically_allocated()
                );
            }
            lbc.maybe_allocation_error
        };

        if let Some(error) = maybe_error {
            if error == fsysmem2::Error::OplockInvalidated {
                // Keep V2 `BufferCollection` channels open on `OplockInvalidated` so clients that
                // pipelined or subsequently send `WaitForAllBuffersAllocated()` or
                // `CheckAllBuffersAllocated()` reliably receive `Error::OplockInvalidated`. Close
                // any remaining non-V2 / `Token` / `TokenGroup` channels individually (converting
                // them to `OrphanedNode` without propagating failure to V2 collections).
                let (has_v2_collection, dropped_states, dropped_tasks) = {
                    let mut lbc = owner.borrow_mut();
                    let mut has_v2 = false;
                    let mut old_states = Vec::new();
                    let mut tasks = Vec::new();
                    for &nid in nodes {
                        let keep_open = lbc.tree.get(nid).is_some_and(
                            |p| matches!(p.node_state(), NodeState::Collection(c) if c.is_v2()),
                        );
                        if keep_open {
                            has_v2 = true;
                            continue;
                        }
                        let is_live = lbc.tree.get(nid).is_some_and(|p| {
                            matches!(
                                p.node_state(),
                                NodeState::Token(_)
                                    | NodeState::Collection(_)
                                    | NodeState::TokenGroup(_)
                            )
                        });
                        if is_live {
                            let token_koid = {
                                let props = lbc.tree.get_mut(nid).expect("node exists");
                                let (koid, task) = props.node_state_mut().fail(error);
                                if let Some(t) = task {
                                    tasks.push(t);
                                }
                                koid
                            };
                            if let Some(koid) = token_koid {
                                lbc.untrack_token_koid(koid);
                            }
                            let old = lbc.tree.set_node_state(
                                nid,
                                NodeState::Orphaned(node::orphaned::OrphanedNode),
                            );
                            // An OrphanedNode is always weak so `strong_node_count` accurately
                            // reflects remaining live strong V2 collections.
                            let _ = lbc.tree.set_weak(nid);
                            old_states.push(old);
                        }
                    }
                    (has_v2, old_states, tasks)
                };
                drop(dropped_tasks);
                drop(dropped_states);
                if !has_v2_collection {
                    Self::log_and_fail_root_node(
                        owner,
                        error,
                        "LogicalBufferCollection::SendAllocationResult() done sending \
                         OplockInvalidated (no V2 collections remaining) - now auto-failing self.",
                    );
                }
                return;
            }
            Self::log_and_fail_root_node(
                owner,
                error,
                "LogicalBufferCollection::SendAllocationResult() done sending allocation \
                 failure - now auto-failing self.",
            );
        }
    }

    fn set_failed_late_logical_allocation_result(
        owner: &Rc<RefCell<Self>>,
        tree_root: NodeId,
        error: fsysmem2::Error,
    ) {
        {
            let mut lbc = owner.borrow_mut();
            let alloc_res = AllocationResult::Err(error);
            let nodes_to_notify = lbc.tree.breadth_first_all(tree_root);
            for nid in nodes_to_notify {
                let (already_allocated, is_token) = match lbc.tree.get(nid) {
                    Some(p) => (
                        p.buffers_logically_allocated(),
                        matches!(p.node_state(), NodeState::Token(_)),
                    ),
                    None => continue,
                };
                debug_assert!(!already_allocated);
                if is_token {
                    lbc.tree.get_mut(nid).expect("node exists").set_buffers_logically_allocated();
                    continue;
                }
                node::on_buffers_allocated(&mut *lbc, nid, alloc_res.clone());
                debug_assert!(
                    lbc.tree.get(nid).expect("node exists").buffers_logically_allocated()
                );
            }
        }
        node::log_and_fail_down_from(
            owner,
            tree_root,
            error,
            &format!(
                "AttachToken() sequence failed logical allocation - error: {}",
                error.into_primitive()
            ),
        );
    }

    fn set_succeeded_late_logical_allocation_result(
        owner: &Rc<RefCell<Self>>,
        visible_pruned_sub_tree: &[NodeId],
        whole_pruned_sub_tree: &[NodeId],
    ) {
        {
            let mut lbc = owner.borrow_mut();
            let alloc_res = lbc.allocation_result();
            debug_assert!(matches!(alloc_res, AllocationResult::Ok(_)));
            for &nid in visible_pruned_sub_tree {
                debug_assert!(
                    !lbc.tree.get(nid).expect("node exists").buffers_logically_allocated()
                );
                node::on_buffers_allocated(&mut *lbc, nid, alloc_res.clone());
                debug_assert!(
                    lbc.tree.get(nid).expect("node exists").buffers_logically_allocated()
                );
            }
        }
        Self::fail_unselected_group_subtrees(owner, whole_pruned_sub_tree);
    }

    fn fail_unselected_group_subtrees(owner: &Rc<RefCell<Self>>, whole_pruned_sub_tree: &[NodeId]) {
        for &nid in whole_pruned_sub_tree.iter().rev() {
            let should_fail = {
                let mut lbc = owner.borrow_mut();
                match lbc.tree.get_mut(nid) {
                    None => false,
                    Some(props) if props.buffers_logically_allocated() => false,
                    Some(props) => {
                        props.error_propagation_mode = ErrorPropagationMode::DoNotPropagate;
                        true
                    }
                }
            };
            if should_fail {
                // Use `ConstraintsIntersectionEmpty` so an unselected group child looks like a
                // normal failed allocation from the client's perspective. This is preferable to a
                // special "different group child chosen" error code, which would let clients branch
                // on whether their token came from a group and cause inconsistent behavior.
                node::fail_down_from(owner, nid, fsysmem2::Error::ConstraintsIntersectionEmpty);
            }
        }
    }

    // -------------------------------------------------------------------------
    // `BufferCollectionInfo` generation & VMO allocation
    // -------------------------------------------------------------------------

    #[allow(deprecated)]
    fn generate_unpopulated_buffer_collection_info(
        &self,
        constraints: &fsysmem2::BufferCollectionConstraints,
    ) -> Result<fsysmem2::BufferCollectionInfo, zx::Status> {
        fuchsia_trace::duration!(
            c"gfx",
            c"LogicalBufferCollection:GenerateUnpopulatedBufferCollectionInfo"
        );

        let camping = constraints.min_buffer_count_for_camping.expect("camping defaulted");
        let dedicated =
            constraints.min_buffer_count_for_dedicated_slack.expect("dedicated_slack defaulted");
        let shared = constraints.min_buffer_count_for_shared_slack.expect("shared_slack defaulted");
        let Some(sum_min) = camping.checked_add(dedicated).and_then(|v| v.checked_add(shared))
        else {
            self.log_error(&format!(
                "aggregate min_buffer_count overflowed - camping: {camping} \
                 dedicated_slack: {dedicated} shared_slack: {shared}"
            ));
            return Err(zx::Status::NOT_SUPPORTED);
        };
        let min_buffer_count = sum_min.max(constraints.min_buffer_count.expect("min_buffer_count"));
        let max_buffer_count = constraints.max_buffer_count.expect("max_buffer_count");
        if min_buffer_count > max_buffer_count {
            self.log_error(&format!(
                "aggregate min_buffer_count > aggregate max_buffer_count - \
                 min: {min_buffer_count} max: {max_buffer_count}"
            ));
            return Err(zx::Status::NOT_SUPPORTED);
        }
        // Intentionally capped at V1's `MAX_COUNT_BUFFER_COLLECTION_INFO_BUFFERS` (64) so V1/V2
        // clients interoperate on shared collections.
        if min_buffer_count > fsysmem::MAX_COUNT_BUFFER_COLLECTION_INFO_BUFFERS {
            self.log_error(&format!(
                "aggregate min_buffer_count ({min_buffer_count}) > \
                 MAX_COUNT_BUFFER_COLLECTION_INFO_BUFFERS ({})",
                fsysmem::MAX_COUNT_BUFFER_COLLECTION_INFO_BUFFERS
            ));
            return Err(zx::Status::NOT_SUPPORTED);
        }
        if min_buffer_count == 0 {
            self.log_error("aggregate min_buffer_count == 0");
            return Err(zx::Status::NOT_SUPPORTED);
        }

        let bmc = constraints.buffer_memory_constraints.as_ref().expect("bmc present");
        let is_phys_contig = bmc.physically_contiguous_required.expect("phys_contig defaulted");
        let is_secure = bmc.secure_required.expect("secure_required defaulted");
        debug_assert!(!is_secure || sanitized_constraints::is_secure_permitted(self, bmc));

        let heap = match sanitized_constraints::get_heap(self, bmc) {
            Ok(h) => h,
            Err(status) => {
                self.log_error(&format!(
                    "Can not find a heap permitted by buffer constraints, error {status}"
                ));
                return Err(status);
            }
        };

        let mut min_size_bytes = bmc.min_size_bytes.expect("min_size_bytes");
        let max_size_bytes = bmc.max_size_bytes.expect("max_size_bytes");

        let mut buffer_settings = fsysmem2::BufferMemorySettings {
            is_physically_contiguous: Some(is_phys_contig),
            is_secure: Some(is_secure),
            heap: Some(heap),
            ..Default::default()
        };

        let Some(allocator_rc) = self.host.borrow().get_allocator(&buffer_settings) else {
            self.log_error("No memory allocator for buffer settings");
            return Err(zx::Status::NO_MEMORY);
        };

        let eager_commit_non_cpu_gfx = self.host.borrow().settings().eager_commit_non_cpu_gfx;
        let coherency_domain = {
            let alloc = allocator_rc.borrow();
            match sanitized_constraints::get_coherency_domain(
                constraints,
                &buffer_settings,
                eager_commit_non_cpu_gfx,
                &*alloc,
            ) {
                Some(cd) => cd,
                None => {
                    self.log_error("No coherency domain found for buffer constraints");
                    return Err(zx::Status::NOT_SUPPORTED);
                }
            }
        };
        buffer_settings.coherency_domain = Some(coherency_domain);

        // Zero `image_format_constraints` is allowed (e.g., raw buffers). For now, pick which
        // `PixelFormat` to use before determining whether its constraints imply a buffer size
        // within `min_size_bytes..=max_size_bytes`.
        let mut chosen_ifc: Option<fsysmem2::ImageFormatConstraints> = None;
        let ifcs = constraints.image_format_constraints.as_deref().unwrap_or(&[]);
        if !ifcs.is_empty() {
            let host_borrow = self.host.borrow();
            let cost_table = host_borrow.usage_pixel_format_cost();
            let mut best: Option<(usize, Option<f64>)> = None;
            let mut found_unsupported_when_protected = false;
            for (i, ifc) in ifcs.iter().enumerate() {
                let pfm = sanitized_constraints::sanitized_pixel_format_and_modifier(ifc);
                if is_secure && !image_format::is_compatible_with_protected_memory(&pfm) {
                    found_unsupported_when_protected = true;
                    continue;
                }
                // Defer `get_cost()` until a second surviving candidate arrives so single-format
                // allocations skip the linear cost-table scan entirely.
                match &mut best {
                    None => best = Some((i, None)),
                    Some((best_i, best_cost_opt)) => {
                        let best_cost = *best_cost_opt
                            .get_or_insert_with(|| cost_table.get_cost(constraints, *best_i));
                        let cost = cost_table.get_cost(constraints, i);
                        let ord =
                            UsagePixelFormatCost::compare_costs(cost, best_cost).then_with(|| {
                                sanitized_constraints::compare_image_format_constraints_tie_breaker(
                                    ifc,
                                    &ifcs[*best_i],
                                )
                            });
                        if ord.is_lt() {
                            *best_i = i;
                            *best_cost_opt = Some(cost);
                        }
                    }
                }
            }
            drop(host_borrow);

            let Some((best, _)) = best else {
                debug_assert!(found_unsupported_when_protected);
                self.log_error("No formats were compatible with protected memory.");
                return Err(zx::Status::NOT_SUPPORTED);
            };
            let mut selected = ifcs[best].clone();
            if !sanitized_constraints::has_alpha_or_x(selected.pixel_format.unwrap()) {
                // Leave `is_alpha_present` unset in the allocation result when the format has no
                // A/X channel.
                selected.is_alpha_present = None;
            }
            chosen_ifc = Some(selected);
        }

        // Compute the minimum buffer size implied by `image_format_constraints`.
        if let Some(ifc) = &chosen_ifc {
            let pfm = sanitized_constraints::sanitized_pixel_format_and_modifier(ifc);
            let min_size = ifc.min_size.expect("min_size present");
            let max_size = ifc.max_size.expect("max_size present");
            let size_alignment = ifc.size_alignment.expect("size_alignment present");
            let max_w_times_h = ifc.max_width_times_height.expect("max_width_times_height present");
            let color_spaces = ifc.color_spaces.as_deref().expect("color_spaces present");
            debug_assert!(!color_spaces.is_empty());

            let fallback_list = [fmath::SizeU { width: 0, height: 0 }];
            let req_max_list = match ifc.required_max_size_list.as_deref() {
                Some(list) if !list.is_empty() => list,
                _ => &fallback_list[..],
            };

            for req_max in req_max_list {
                let Some(width) =
                    check_round_up_u32(min_size.width.max(req_max.width), size_alignment.width)
                else {
                    self.log_error("size_alignment.width caused size.width round_up overflow");
                    return Err(zx::Status::NOT_SUPPORTED);
                };
                if width > max_size.width {
                    self.log_error("size_alignment.width caused size.width > max_size.width");
                    return Err(zx::Status::NOT_SUPPORTED);
                }

                let Some(height) =
                    check_round_up_u32(min_size.height.max(req_max.height), size_alignment.height)
                else {
                    self.log_error("size_alignment.height caused size.height round_up overflow");
                    return Err(zx::Status::NOT_SUPPORTED);
                };
                if height > max_size.height {
                    self.log_error("size_alignment.height caused size.height > max_size.height");
                    return Err(zx::Status::NOT_SUPPORTED);
                }

                let Ok(bytes_per_row) = image_format::minimum_row_bytes(ifc, width) else {
                    self.log_error(&format!(
                        "ImageFormatMinimumRowBytesChecked() failed for min_image.size.width={width} \
                         (required_max_size.width={}, max_bytes_per_row={})",
                        req_max.width,
                        ifc.max_bytes_per_row.unwrap_or(0)
                    ));
                    return Err(zx::Status::NOT_SUPPORTED);
                };
                // Defense-in-depth: verify format-agnostic row-byte postconditions before sizing
                // the VMO. Avoid assuming `bytes_per_row >= stride_bytes_per_width_pixel * width`
                // here so future sub-byte-per-pixel block-compressed formats remain encapsulated
                // in `image_format`.
                assert!(bytes_per_row >= ifc.min_bytes_per_row.unwrap());
                assert_eq!(bytes_per_row % ifc.bytes_per_row_divisor.unwrap(), 0);
                assert!(bytes_per_row <= ifc.max_bytes_per_row.unwrap());

                let Some(w_times_h) = width.checked_mul(height) else {
                    self.log_error("min_image width*height failed");
                    return Err(zx::Status::NOT_SUPPORTED);
                };
                if u64::from(w_times_h) > max_w_times_h {
                    self.log_error("min_image_width_times_height > max_width_times_height");
                    return Err(zx::Status::NOT_SUPPORTED);
                }

                let min_image = fimages2::ImageFormat {
                    pixel_format: Some(pfm.pixel_format),
                    pixel_format_modifier: Some(pfm.pixel_format_modifier),
                    size: Some(fmath::SizeU { width, height }),
                    bytes_per_row: Some(bytes_per_row),
                    color_space: Some(color_spaces[0]),
                    ..Default::default()
                };
                let Ok(image_min_size_bytes) = image_format::image_size(&min_image) else {
                    self.log_error(&format!(
                        "ImageFormatImageSizeChecked() failed for pixel_format={} modifier={:#x} \
                         size={{{width}, {height}}} bytes_per_row={bytes_per_row}",
                        pfm.pixel_format.into_primitive(),
                        pfm.pixel_format_modifier.into_primitive(),
                    ));
                    return Err(zx::Status::NOT_SUPPORTED);
                };

                if image_min_size_bytes > min_size_bytes {
                    if image_min_size_bytes > max_size_bytes {
                        self.log_error("image_min_size_bytes > max_size_bytes");
                        return Err(zx::Status::NOT_SUPPORTED);
                    }
                    min_size_bytes = image_min_size_bytes;
                }
            }
        }

        // Padding is not permitted to be the sole source of a non-zero buffer size.
        if min_size_bytes == 0 {
            self.log_error("min_size_bytes == 0 (without padding from pad_* fields)");
            return Err(zx::Status::NOT_SUPPORTED);
        }
        if min_size_bytes > MAX_SIZE_BYTES_PER_BUFFER {
            self.log_error("min_size_bytes > kMaxSizeBytesPerBuffer");
            return Err(zx::Status::NO_MEMORY);
        }

        // Finalize logical `size_bytes` before applying `pad_*` fields. Producers are required to
        // ensure `image_format::image_size() <= buffer_settings.size_bytes`, and neither
        // `image_size()` nor `size_bytes` includes trailing `pad_*` bytes-so applying `pad_*`
        // strictly after this ensures producers don't eat into the padding with valid image data.
        // Do not modify `buffer_settings.size_bytes` again below here.
        let logical_size_bytes = min_size_bytes;
        buffer_settings.size_bytes = Some(logical_size_bytes);

        if let Some(ifc) = &chosen_ifc {
            let pad_block = ifc.pad_for_block_size.expect("pad_for_block_size present");
            // Only call `padded_size_from_block_size` when `pad_block.height > 1`:
            // - For `{1, 1}`, no block padding was requested, so `B8G8R8`, tiled, and multi-plane
            //   formats may not satisfy `padded_size_from_block_size` preconditions.
            // - For `{width > 1, height: 1}`, `check_sanitize_image_format_constraints` has
            //   already raised `bytes_per_row_divisor` to a multiple of
            //   `stride_bytes_per_width_pixel * pad_block.width`, so every row is already aligned
            //   to a full block width and zero extra trailing block-row bytes are needed
            //   (`padded_size_from_block_size` also returns `logical_size_bytes` unchanged).
            let size_plus_pad_block = if pad_block.height > 1 {
                let mut complain_cb =
                    |_loc: &std::panic::Location<'_>, _level: log::Level, message: &str| {
                        self.log_error(message);
                    };
                let complain: ComplainFn<'_> = &mut complain_cb;
                match padded_size_from_block_size(ifc, logical_size_bytes, complain) {
                    Ok(padded) => padded,
                    Err(()) => {
                        self.log_error("PaddedSizeFromBlockSize failed - params:");
                        let indent = IndentTracker::new(1);
                        self.log_error(&format!(
                            "{indent}pad_for_block_size: {{{}, {}}}",
                            pad_block.width, pad_block.height
                        ));
                        self.log_error(&format!(
                            "{indent}BufferMemorySettings.size_bytes: {logical_size_bytes}"
                        ));
                        self.log_error(&format!("{indent}image_format_constraints:"));
                        sanitized_constraints::log_image_format_constraints(
                            self, indent, None, ifc,
                        );
                        return Err(zx::Status::NOT_SUPPORTED);
                    }
                }
            } else {
                logical_size_bytes
            };

            if size_plus_pad_block > min_size_bytes {
                if size_plus_pad_block > max_size_bytes {
                    self.log_error(
                        "BufferMemorySettings.size_bytes + pad_for_block_size_bytes > \
                         BufferMemoryConstraints.max_size_bytes",
                    );
                    return Err(zx::Status::NOT_SUPPORTED);
                }
                min_size_bytes = size_plus_pad_block;
            }

            // The worst case for `pad_beyond_image_size_bytes` is simply adding those bytes to
            // `buffer_settings.size_bytes` (`logical_size_bytes`), because by definition no
            // `image_format::image_size` may exceed `buffer_settings.size_bytes`.
            let pad_beyond = ifc.pad_beyond_image_size_bytes.expect("pad_beyond_image_size_bytes");
            let Some(size_plus_pad_beyond) = logical_size_bytes.checked_add(pad_beyond) else {
                self.log_error(
                    "BufferMemorySettings.size_bytes + pad_beyond_image_size_bytes overflowed u64",
                );
                return Err(zx::Status::NOT_SUPPORTED);
            };
            if size_plus_pad_beyond > min_size_bytes {
                if size_plus_pad_beyond > max_size_bytes {
                    self.log_error(
                        "BufferMemorySettings.size_bytes + pad_beyond_image_size_bytes > \
                         BufferMemoryConstraints.max_size_bytes",
                    );
                    return Err(zx::Status::NOT_SUPPORTED);
                }
                min_size_bytes = size_plus_pad_beyond;
            }
        }

        let Some(raw_vmo_size) =
            check_round_up_u64(min_size_bytes, u64::from(zx::system_get_page_size()))
        else {
            self.log_error("raw_vmo_size overflows when rounding to multiple of page_size");
            return Err(zx::Status::NO_MEMORY);
        };
        buffer_settings.raw_vmo_size = Some(raw_vmo_size);

        // For enforcing the collection total size cap, intentionally check unrounded
        // `min_size_bytes` rather than page-rounded `raw_vmo_size`.
        let total_size_bytes = min_size_bytes.checked_mul(u64::from(min_buffer_count));
        if total_size_bytes.is_none_or(|t| t > MAX_TOTAL_SIZE_BYTES_PER_COLLECTION) {
            self.log_error("total_size_bytes > kMaxTotalSizeBytesPerCollection or overflowed");
            return Err(zx::Status::NO_MEMORY);
        }
        debug_assert!(min_size_bytes <= u64::from(u32::MAX));

        let max_allocation_size = self.host.borrow().settings().max_allocation_size;
        if logical_size_bytes > max_allocation_size {
            self.log_error(&format!(
                "GenerateUnpopulatedBufferCollectionInfo() failed because size \
                 {logical_size_bytes} > max_allocation_size {max_allocation_size}"
            ));
            return Err(zx::Status::NO_MEMORY);
        }

        let buffers = (0..min_buffer_count)
            .map(|_| fsysmem2::VmoBuffer { vmo_usable_start: Some(0), ..Default::default() })
            .collect();

        Ok(fsysmem2::BufferCollectionInfo {
            buffer_collection_id: Some(self.buffer_collection_id),
            settings: Some(fsysmem2::SingleBufferSettings {
                buffer_settings: Some(buffer_settings),
                image_format_constraints: chosen_ifc,
                ..Default::default()
            }),
            buffers: Some(buffers),
            ..Default::default()
        })
    }

    /// Allocates backing VMOs for all buffers in `builder`.
    ///
    /// `RefCell` invariant: the caller (`try_allocate`) already holds `owner.borrow_mut()` as
    /// `&mut self`; `owner` is passed strictly for `Rc::clone` / `Rc::downgrade` and MUST NOT be
    /// borrowed inside `allocate`, `finish_allocate_vmo`, or `create_logical_buffer`.
    fn allocate(
        &mut self,
        owner: &Rc<RefCell<Self>>,
        constraints: &fsysmem2::BufferCollectionConstraints,
        builder: &mut fsysmem2::BufferCollectionInfo,
        nodes: &[NodeId],
        all_subtree_nodes: &[NodeId],
    ) -> Result<fsysmem2::BufferCollectionInfo, fsysmem2::Error> {
        fuchsia_trace::duration!(c"gfx", c"LogicalBufferCollection:Allocate");

        let settings = builder.settings.as_ref().expect("settings present");
        let buffers_mut = builder.buffers.as_mut().expect("buffers present");
        let buffer_settings = settings.buffer_settings.as_ref().expect("buffer_settings present");

        let Some(allocator_rc) = self.host.borrow().get_allocator(buffer_settings) else {
            self.log_error("No memory allocator for buffer settings");
            return Err(fsysmem2::Error::NoMemory);
        };
        self.memory_allocator = Some(Rc::downgrade(&allocator_rc));

        // Register destroy callback so that if an external heap disconnects and its allocator is
        // dropped, this collection fails from the root down.
        //
        // Ownership & `RefCell` invariant: captures `weak_owner` to avoid an `Rc` cycle between
        // the allocator and `LogicalBufferCollection`. When invoked on allocator drop,
        // `log_and_fail_root_node` mutably borrows both `lbc` and `Sysmem` (`untrack_token_koid`),
        // which relies on `Sysmem` always dropping allocators outside `sysmem.borrow_mut()`.
        let weak_owner = Rc::downgrade(owner);
        let allocator_id = {
            let mut alloc = allocator_rc.borrow_mut();
            alloc.add_destroy_callback(
                self.buffer_collection_id,
                Box::new(move || {
                    if let Some(lbc) = weak_owner.upgrade() {
                        Self::log_and_fail_root_node(
                            &lbc,
                            fsysmem2::Error::Unspecified,
                            "LogicalBufferCollection memory allocator gone - now auto-failing \
                             self.",
                        );
                    }
                }),
            );
            alloc.id()
        };

        // Record Inspect properties describing the allocated buffers.
        if let Some(ifc) = &settings.image_format_constraints {
            self.vmo_properties_uint.push(self.inspect_node.create_uint(
                "pixel_format",
                u64::from(ifc.pixel_format.unwrap().into_primitive()),
            ));
            if let Some(pm) = ifc.pixel_format_modifier {
                self.vmo_properties_uint.push(
                    self.inspect_node.create_uint("pixel_format_modifier", pm.into_primitive()),
                );
            }
            if let Some(min_size) = ifc.min_size {
                if min_size.width > 0 {
                    self.vmo_properties_uint.push(
                        self.inspect_node.create_uint("min_size_width", u64::from(min_size.width)),
                    );
                }
                if min_size.height > 0 {
                    self.vmo_properties_uint.push(
                        self.inspect_node
                            .create_uint("min_size_height", u64::from(min_size.height)),
                    );
                }
            }
            if let Some(req_max) = ifc.required_max_size {
                if req_max.width > 0 {
                    self.vmo_properties_uint.push(self.inspect_node.create_uint(
                        "deprecated_required_max_size_width",
                        u64::from(req_max.width),
                    ));
                }
                if req_max.height > 0 {
                    self.vmo_properties_uint.push(self.inspect_node.create_uint(
                        "deprecated_required_max_size_height",
                        u64::from(req_max.height),
                    ));
                }
            }
            if let Some(list) = &ifc.required_max_size_list {
                for (index, req_max) in list.iter().enumerate() {
                    debug_assert!(req_max.width > 0);
                    debug_assert!(req_max.height > 0);
                    self.vmo_properties_uint.push(self.inspect_node.create_uint(
                        format!("required_max_size_list[{index}].width"),
                        u64::from(req_max.width),
                    ));
                    self.vmo_properties_uint.push(self.inspect_node.create_uint(
                        format!("required_max_size_list[{index}].height"),
                        u64::from(req_max.height),
                    ));
                }
            }
        }

        self.vmo_properties_uint.push(self.inspect_node.create_uint("allocator_id", allocator_id));
        self.vmo_properties_uint
            .push(self.inspect_node.create_uint("size_bytes", buffer_settings.size_bytes.unwrap()));
        if let Some(heap) = &buffer_settings.heap {
            if let Some(ht) = &heap.heap_type {
                self.vmo_properties_string.push(self.inspect_node.create_string("heap_type", ht));
            }
            if let Some(hid) = heap.id {
                self.vmo_properties_uint.push(self.inspect_node.create_uint("heap_id", hid));
            }
        }
        self.vmo_properties_uint.push(self.inspect_node.create_uint(
            "allocation_timestamp_ns",
            zx::MonotonicInstant::get().into_nanos() as u64,
        ));

        debug_assert!(
            buffer_settings.size_bytes.unwrap()
                <= self.host.borrow().settings().max_allocation_size
        );

        let min_phys_align = constraints
            .buffer_memory_constraints
            .as_ref()
            .and_then(|b| b.min_physical_base_alignment);
        let buffer_count = buffers_mut.len();

        let eager_commit_non_cpu_gfx = self.host.borrow().settings().eager_commit_non_cpu_gfx;
        if should_eager_commit(buffer_settings, constraints, buffer_count, eager_commit_non_cpu_gfx)
        {
            let (raw_vmos, vmo_names) =
                match self.allocate_raw_vmos(&allocator_rc, settings, min_phys_align, buffer_count)
                {
                    Ok(pair) => pair,
                    Err(()) => {
                        self.log_error("AllocateVmo() failed");
                        return Err(fsysmem2::Error::NoMemory);
                    }
                };

            // Offload eager `ZX_VMO_OP_COMMIT` (and `WriteCombining` or
            // `ZX_VMO_OP_CACHE_CLEAN_INVALIDATE`) to `SysmemHost::commit_vmos` so multi-buffer
            // commits do not block sysmem's single-threaded `LocalExecutor`.
            #[cfg(test)]
            let mode_override = self.host.borrow().eager_commit_mode_override();
            #[cfg(not(test))]
            let mode_override: Option<VmoCommitMode> = None;
            let mode = mode_override.unwrap_or_else(|| {
                if *SUPPORTS_NON_CONTIGUOUS_WC_SLICE {
                    VmoCommitMode::WriteCombining
                } else {
                    VmoCommitMode::CachedCleanInvalidate
                }
            });
            let use_write_combining = mode == VmoCommitMode::WriteCombining;
            let commit_size = buffer_settings.raw_vmo_size.unwrap();
            let (rx, cancel) = self.host.borrow().commit_vmos(raw_vmos, commit_size, mode);
            let is_image_collection =
                builder.settings.as_ref().is_some_and(|s| s.image_format_constraints.is_some());
            // Snapshot speculative oplocks BEFORE mutating unselected `TokenGroup` children to
            // `DoNotPropagate` below, while keeping `self.speculative_oplock_roots` intact
            // so `cleanup_oplocks()` still invalidates them if the offloaded commit fails or is
            // canceled.
            let precomputed_oplock_snapshots =
                self.snapshot_speculative_oplocks(nodes, is_image_collection);
            let pending = PendingEagerCommit {
                allocator_rc: Rc::clone(&allocator_rc),
                bci: std::mem::take(builder),
                vmo_names,
                nodes: nodes.to_vec(),
                all_subtree_nodes: all_subtree_nodes.to_vec(),
                use_write_combining,
                precomputed_oplock_snapshots,
            };
            let lbc_weak = Rc::downgrade(owner);
            // Spawn on `SysmemHost::scope()` rather than storing the `Task` on `self`, so
            // dropping `LogicalBufferCollection` cancels worker work via `VmoCommitCancel`
            // while keeping this main-thread continuation alive to return all VMOs to
            // `MemoryAllocator::delete`. `PendingEagerCommitTask::drop` also drains `rx` if the
            // scope is dropped during `Sysmem::shutdown`.
            let mut task = PendingEagerCommitTask { rx, pending: Some(pending) };
            self.host.borrow().scope().spawn_local(async move {
                let commit_res = (&mut task.rx).await;
                let pending = task.pending.take().expect("pending present before finish");
                pending.finish(lbc_weak, commit_res);
            });
            // Isolate unselected `BufferCollectionTokenGroup` children while the commit is in
            // flight so an unselected sibling closing without `Release()` does not walk through
            // `find_tree_to_fail()` to `root` and cancel `pending_vmo_commit`. On commit failure,
            // `set_failed_allocation_result()` still delivers `NoMemory` to all nodes; on success,
            // `fail_unselected_group_subtrees()` closes any remaining unselected nodes.
            for &nid in all_subtree_nodes {
                if !nodes.contains(&nid)
                    && let Some(props) = self.tree.get_mut(nid)
                {
                    props.error_propagation_mode = ErrorPropagationMode::DoNotPropagate;
                }
            }
            self.pending_vmo_commit = Some(cancel);
            return Err(fsysmem2::Error::Pending);
        }

        // Synchronous path: allocate and wrap each buffer in a single pass with no intermediate
        // `Vec` allocations.
        for (i, vmo_buf) in buffers_mut.iter_mut().enumerate() {
            let idx = u32::try_from(i).expect("buffer index fits u32");
            let (raw_parent_vmo, vmo_name) =
                match self.allocate_raw_vmo(&allocator_rc, settings, min_phys_align, idx) {
                    Ok(pair) => pair,
                    Err(()) => {
                        self.log_error("AllocateVmo() failed");
                        self.clear_buffers();
                        return Err(fsysmem2::Error::NoMemory);
                    }
                };
            match self.finish_allocate_vmo(owner, &allocator_rc, idx, raw_parent_vmo, vmo_name) {
                Ok(vmo) => {
                    vmo_buf.vmo = Some(vmo);
                    debug_assert_eq!(vmo_buf.vmo_usable_start, Some(0));
                }
                Err(()) => {
                    self.log_error("AllocateVmo() failed");
                    // Synchronously reclaim any buffers already wrapped for this collection so an
                    // immediate client retry doesn't spuriously hit OOM.
                    self.clear_buffers();
                    return Err(fsysmem2::Error::NoMemory);
                }
            }
        }

        self.record_allocation_complete(buffer_count, /*is_write_combining=*/ false);

        Ok(std::mem::take(builder))
    }

    /// Records shared post-allocation inspect state, cache barrier, and `WriteCombining` flag for
    /// both the synchronous and offloaded eager-commit allocation paths.
    fn record_allocation_complete(&mut self, buffer_count: usize, is_write_combining: bool) {
        self.vmo_count_property =
            Some(self.inspect_node.create_uint("vmo_count", buffer_count as u64));
        // Ensure a sufficient barrier after allocating/clearing/flushing all newly allocated VMOs.
        barrier_after_flush();
        self.is_write_combining = is_write_combining;
    }

    /// Allocates all `buffer_count` raw parent VMOs upfront, deleting already-allocated VMOs if
    /// any allocation fails.
    fn allocate_raw_vmos(
        &self,
        allocator_rc: &Rc<RefCell<dyn MemoryAllocator>>,
        settings: &fsysmem2::SingleBufferSettings,
        min_physical_alignment: Option<u64>,
        buffer_count: usize,
    ) -> Result<(Vec<zx::Vmo>, Option<Vec<zx::Name>>), ()> {
        let mut raw_vmos = Vec::with_capacity(buffer_count);
        let mut vmo_names = self.name.as_ref().map(|_| Vec::with_capacity(buffer_count));
        for i in 0..buffer_count {
            let idx = u32::try_from(i).expect("buffer index fits u32");
            match self.allocate_raw_vmo(allocator_rc, settings, min_physical_alignment, idx) {
                Ok((raw_parent_vmo, vmo_name)) => {
                    raw_vmos.push(raw_parent_vmo);
                    if let (Some(names), Some(name)) = (vmo_names.as_mut(), vmo_name) {
                        names.push(name);
                    }
                }
                Err(()) => {
                    delete_vmos(allocator_rc, raw_vmos);
                    return Err(());
                }
            }
        }
        Ok((raw_vmos, vmo_names))
    }

    /// Wraps already-allocated parent VMOs into tracked `LogicalBuffer`s, populates `bci.buffers`,
    /// records `vmo_count_property`, and issues `barrier_after_flush()`.
    ///
    /// On any error, deletes remaining unconsumed parent VMOs and calls `self.clear_buffers()`.
    ///
    /// `RefCell` invariant: `&mut self` is already borrowed from `owner`; `owner` is passed
    /// strictly for `Rc::clone` / `Rc::downgrade` and MUST NOT be borrowed here.
    fn finalize_allocated_vmos(
        &mut self,
        owner: &Rc<RefCell<Self>>,
        allocator_rc: &Rc<RefCell<dyn MemoryAllocator>>,
        bci: &mut fsysmem2::BufferCollectionInfo,
        parent_vmos: Vec<zx::Vmo>,
        vmo_names: Option<Vec<zx::Name>>,
        is_write_combining: bool,
    ) -> Result<(), ()> {
        let buffers_mut = bci.buffers.as_mut().expect("buffers present");
        let buffer_count = buffers_mut.len();
        debug_assert_eq!(buffer_count, parent_vmos.len());
        if let Some(ref names) = vmo_names {
            debug_assert_eq!(buffer_count, names.len());
        }

        let mut vmo_iter = parent_vmos.into_iter();
        let mut name_iter = vmo_names.map(IntoIterator::into_iter);
        for (i, vmo_buf) in buffers_mut.iter_mut().enumerate() {
            let idx = u32::try_from(i).expect("buffer index fits u32");
            let parent_vmo = vmo_iter.next().expect("vmo count matches");
            let vmo_name = name_iter.as_mut().and_then(Iterator::next);
            match self.finish_allocate_vmo(owner, allocator_rc, idx, parent_vmo, vmo_name) {
                Ok(vmo) => {
                    vmo_buf.vmo = Some(vmo);
                    debug_assert_eq!(vmo_buf.vmo_usable_start, Some(0));
                }
                Err(()) => {
                    self.log_error("AllocateVmo() failed");
                    delete_vmos(allocator_rc, vmo_iter);
                    // Synchronously reclaim any buffers already wrapped for this collection so an
                    // immediate client retry doesn't spuriously hit OOM.
                    self.clear_buffers();
                    return Err(());
                }
            }
        }

        self.record_allocation_complete(buffer_count, is_write_combining);
        Ok(())
    }

    /// Allocates the raw backing parent VMO and computes its formatted debug name.
    fn allocate_raw_vmo(
        &self,
        allocator_rc: &Rc<RefCell<dyn MemoryAllocator>>,
        settings: &fsysmem2::SingleBufferSettings,
        mut min_physical_alignment: Option<u64>,
        index: u32,
    ) -> Result<(zx::Vmo, Option<zx::Name>), ()> {
        let size_bytes = settings.buffer_settings.as_ref().unwrap().size_bytes.unwrap();
        fuchsia_trace::duration!(c"gfx", c"LogicalBufferCollection::AllocateVmo", "size_bytes" => size_bytes);

        let page_size = u64::from(zx::system_get_page_size());
        // Physical VMOs only support slices whose size (and offset) are `page_size` aligned, so
        // `raw_vmo_size` is already rounded up to a multiple of `page_size`.
        let rounded_size_bytes = settings.buffer_settings.as_ref().unwrap().raw_vmo_size.unwrap();
        debug_assert_eq!(rounded_size_bytes % page_size, 0);

        if let Some(align) = min_physical_alignment {
            // Clamp to `page_size` to avoid degenerate cases in `MemoryAllocator`s; all sysmem
            // allocators are at least page-aligned per mapping permission granularity.
            let clamped = align.max(page_size);
            if !clamped.is_power_of_two() {
                self.log_error("*min_physical_alignment somehow not a power of 2");
                return Err(());
            }
            min_physical_alignment = Some(clamped);
        }

        // Truncate at any embedded NUL byte before appending `:{index}` (consistent with
        // NUL-terminated VMO names).
        let vmo_name_str = self.name.as_ref().map(|n| {
            let prefix = n.name.split('\0').next().unwrap_or("");
            format!("{prefix}:{index}")
        });
        // `raw_parent_vmo` may itself be a child VMO of an allocator's overall contiguous VMO,
        // which is an internal detail of the allocator. Zircon's `ZX_VMO_ZERO_CHILDREN` signal on
        // `raw_parent_vmo` will only fire when all direct AND indirect child VMO kernel objects
        // are destroyed (not merely handles closed, avoiding handle-close races and guaranteeing
        // no mappings remain).
        let raw_parent_vmo = match allocator_rc.borrow_mut().allocate(
            rounded_size_bytes,
            min_physical_alignment,
            settings,
            vmo_name_str.as_deref(),
            self.buffer_collection_id,
            index,
        ) {
            Ok(vmo) => vmo,
            Err(status) => {
                self.log_error(&format!(
                    "allocator.Allocate failed - size_bytes: {rounded_size_bytes} status: {status}"
                ));
                return Err(());
            }
        };
        let vmo_name = vmo_name_str.as_deref().map(zx::Name::new_lossy);
        Ok((raw_parent_vmo, vmo_name))
    }

    /// Wraps a raw parent VMO into a tracked `LogicalBuffer` and returns the strong child VMO.
    ///
    /// `RefCell` invariant: `&mut self` is already borrowed from `owner`; `owner` is passed
    /// strictly for `Rc::clone` / `Rc::downgrade` and MUST NOT be borrowed here.
    fn finish_allocate_vmo(
        &mut self,
        owner: &Rc<RefCell<Self>>,
        allocator_rc: &Rc<RefCell<dyn MemoryAllocator>>,
        index: u32,
        raw_parent_vmo: zx::Vmo,
        vmo_name: Option<zx::Name>,
    ) -> Result<zx::Vmo, ()> {
        let (logical_buffer, strong_child_vmo) =
            match self.create_logical_buffer(owner, allocator_rc, index, raw_parent_vmo) {
                Ok(pair) => pair,
                Err(status) => {
                    self.log_error(&format!("LogicalBuffer::Create() failed - status: {status}"));
                    return Err(());
                }
            };

        if let Some(ref name) = vmo_name {
            fuchsia_trace::duration!(c"gfx", c"strong_child_vmo.set_property", "buffer_index" => index);
            if let Err(status) = strong_child_vmo.set_name(name) {
                self.log_info(&format!(
                    "strong_child_vmo.set_property(name) failed (ignoring): {status}"
                ));
            }
        }

        let prev = self.buffers.insert(index, logical_buffer);
        assert!(prev.is_none());
        Ok(strong_child_vmo)
    }

    /// Initializes the 3-tier VMO hierarchy (`parent_vmo` -> `strong_parent_vmo` ->
    /// `strong_child_vmo`), performs any allocator-requested zeroing & cache clean (eager
    /// `WriteCombining` + `ZX_VMO_OP_COMMIT` for non-CPU GPU/display System RAM VMOs is performed
    /// off-thread before this call), tracks the strong child koid, and starts
    /// `ZX_VMO_ZERO_CHILDREN` watches on both parents.
    ///
    /// On any error, synchronously calls `allocator.delete(parent_vmo)` before returning.
    ///
    /// `RefCell` invariant: `&mut self` is already borrowed from `owner`; `owner` is passed
    /// strictly for `Rc::clone` / `Rc::downgrade` and MUST NOT be borrowed here.
    fn create_logical_buffer(
        &mut self,
        owner: &Rc<RefCell<Self>>,
        allocator_rc: &Rc<RefCell<dyn MemoryAllocator>>,
        buffer_index: u32,
        parent_vmo: zx::Vmo,
    ) -> Result<(LogicalBuffer, zx::Vmo), zx::Status> {
        fuchsia_trace::duration!(c"gfx", c"LogicalBuffer::LogicalBuffer", "buffer_index" => buffer_index);

        let delete_on_err = |vmo: zx::Vmo| {
            allocator_rc.borrow_mut().delete(vmo);
        };

        let info = match parent_vmo.info() {
            Ok(info) => info,
            Err(status) => {
                self.log_error(&format!(
                    "raw_parent_vmo.get_info(ZX_INFO_VMO) failed - status {status}"
                ));
                delete_on_err(parent_vmo);
                return Err(status);
            }
        };
        let parent_vmo_inspect_node = self.create_parent_vmo_inspect(info.koid);

        // Write zeroes to the VMO so the allocator doesn't need to, and flush those zeroes to RAM
        // so the newly allocated VMO is fully zeroed in both RAM and CPU coherency domains.
        //
        // Performance note: this accounts for more than half of overall allocation+deallocation
        // time (~2100us out of ~2550us per cycle for 4 MiB on astro). If needed, allocators can
        // report pre-zeroed VMOs via `is_already_cleared_on_allocate()` or zero asynchronously
        // during deallocation.
        //
        // TODO(https://fxbug.dev/42109914): Zero secure/protected VMOs.
        let (need_clear, need_flush, already_cleared) = {
            let alloc = allocator_rc.borrow();
            let hp = alloc.heap_properties();
            debug_assert!(hp.coherency_domain_support.is_some());
            debug_assert!(hp.need_clear.is_some());
            (
                hp.need_clear.unwrap_or(false),
                hp.need_flush.unwrap_or(false),
                alloc.is_already_cleared_on_allocate(),
            )
        };

        if need_clear && !already_cleared {
            fuchsia_trace::duration!(c"gfx", c"LogicalBufferCollection::VmoOpZero", "size_bytes" => info.size_bytes);
            if let Err(status) = parent_vmo.op_range(zx::VmoOp::ZERO, 0, info.size_bytes) {
                self.log_error(&format!(
                    "parent_vmo.op_range(ZX_VMO_OP_ZERO) failed - status: {status}"
                ));
                delete_on_err(parent_vmo);
                return Err(status);
            }
        }
        // Do not run REE `ZX_VMO_OP_CACHE_CLEAN` when `need_clear && already_cleared &&
        // !need_flush`: HW-protected secure allocators set `need_clear: true` (for TEE-side clear)
        // and `is_already_cleared_on_allocate() == true` while `need_flush: false`, and REE cache
        // ops on HW-protected physical pages fault or fail.
        if should_cache_clean_parent_vmo(need_clear, need_flush, already_cleared) {
            fuchsia_trace::duration!(c"gfx", c"LogicalBufferCollection::VmoOpCacheClean", "size_bytes" => info.size_bytes);
            #[cfg(test)]
            TEST_CREATE_LOGICAL_BUFFER_CACHE_CLEAN_COUNT.with(|c| c.set(c.get() + 1));
            // Flush out the zeroes written above, or zeroes already in the pages (but not yet
            // flushed) from `zx_vmo_create_contiguous()` or other allocator strategies.
            // `barrier_after_flush()` is not needed here because Zircon provides its own barrier
            // in `zx_vmo_op_range(ZX_VMO_OP_CACHE_CLEAN)`; `allocate()` calls
            // `barrier_after_flush()` once all VMOs are allocated/cleared/flushed by the
            // allocator.
            if let Err(status) = parent_vmo.op_range(zx::VmoOp::CACHE_CLEAN, 0, info.size_bytes) {
                self.log_error(&format!(
                    "raw_parent_vmo.op_range(ZX_VMO_OP_CACHE_CLEAN) failed - status: {status}"
                ));
                delete_on_err(parent_vmo);
                return Err(status);
            }
        }

        // No duplicate of `parent_vmo` may escape this method, ensuring `TrackedParentVmo`
        // authoritatively knows that when `parent_vmo` sees `ZX_VMO_ZERO_CHILDREN`, zero
        // duplicated handles remain and `allocator.delete()` is coherent.
        let strong_parent_vmo =
            match parent_vmo.create_child(zx::VmoChildOptions::SLICE, 0, info.size_bytes) {
                Ok(v) => v,
                Err(status) => {
                    self.log_error(&format!("zx::vmo::create_child() failed - status: {status}"));
                    delete_on_err(parent_vmo);
                    return Err(status);
                }
            };

        // `attenuated_strong_parent_vmo` exists solely to strip `ZX_RIGHT_EXECUTE` (via
        // `SYSMEM_VMO_RIGHTS`) from `strong_child_vmo`.
        let attenuated_strong_parent_vmo =
            match strong_parent_vmo.duplicate_handle(SYSMEM_VMO_RIGHTS) {
                Ok(v) => v,
                Err(status) => {
                    self.log_error(&format!("zx::object::duplicate() failed - status: {status}"));
                    drop(strong_parent_vmo);
                    delete_on_err(parent_vmo);
                    return Err(status);
                }
            };

        let strong_child_vmo = match attenuated_strong_parent_vmo.create_child(
            zx::VmoChildOptions::SLICE,
            0,
            info.size_bytes,
        ) {
            Ok(v) => v,
            Err(status) => {
                self.log_error(&format!("zx::vmo::create_child() failed - status: {status}"));
                drop(attenuated_strong_parent_vmo);
                drop(strong_parent_vmo);
                delete_on_err(parent_vmo);
                return Err(status);
            }
        };
        // Dropping `attenuated_strong_parent_vmo` immediately is safe because `strong_child_vmo`
        // keeps `strong_parent_vmo`'s child count > 0 for `ZX_VMO_ZERO_CHILDREN`.
        drop(attenuated_strong_parent_vmo);

        let strong_child_vmo_koid = match strong_child_vmo.koid() {
            Ok(k) => k,
            Err(status) => {
                self.log_error("koid failed");
                drop(strong_child_vmo);
                drop(strong_parent_vmo);
                delete_on_err(parent_vmo);
                return Err(status);
            }
        };

        // No fallible steps remain below here; commit state & start `ZX_VMO_ZERO_CHILDREN` waits.
        self.host.borrow_mut().add_vmo_koid(
            strong_child_vmo_koid,
            VmoKoidEntry {
                collection: Rc::downgrade(owner),
                buffer_collection_id: self.buffer_collection_id,
                buffer_index,
                is_weak: false,
            },
        );
        self.strong_parent_vmo_count += 1;

        fuchsia_trace::instant!(
            c"gfx",
            c"Child VMO created",
            fuchsia_trace::Scope::Thread,
            "koid" => strong_child_vmo_koid.raw_koid()
        );

        let host_borrow = self.host.borrow();
        let scope = host_borrow.scope();

        // Both wait tasks hold a strong `Rc<RefCell<LogicalBufferCollection>>` so the collection
        // remains alive to return VMOs to `MemoryAllocator` even after all FIDL channels close.
        let owner_for_parent = Rc::clone(owner);
        let tracked_parent =
            TrackedParentVmo::new_and_start_wait(parent_vmo, None, None, scope, move || {
                Self::on_parent_vmo_zero_children(&owner_for_parent, buffer_index)
            });

        // Since strong `BufferCollection` client ends effectively keep a strong VMO alive (via
        // `strong_node_count() != 0` keeping strong VMOs in `allocation_result_info`), we know
        // `on_strong_parent_vmo_zero_children` won't fire until all strong `BufferCollection`
        // client ends are also gone from the server's point of view (closed from either client end
        // or server end), or synchronous cleanup runs in a creation-time error path. When it does
        // fire, zero sysmem strong VMO handles remain, so we can close `close_weak_asap.server_end`
        // to signal clients holding weak VMOs to close them ASAP.
        let owner_for_strong = Rc::clone(owner);
        let tracked_strong = TrackedParentVmo::new_and_start_wait(
            strong_parent_vmo,
            Some(strong_child_vmo_koid),
            None,
            scope,
            move || Self::on_strong_parent_vmo_zero_children(&owner_for_strong, buffer_index),
        );
        drop(host_borrow);

        let logical_buffer = LogicalBuffer {
            buffer_index,
            parent_vmo: Some(tracked_parent),
            strong_parent_vmo: Some(tracked_strong),
            weak_parent_vmos: HashMap::new(),
            next_weak_parent_id: 0,
            close_weak_asap: None,
            close_weak_asap_time: None,
            complain_about_leaked_weak_timer: None,
            _parent_vmo_inspect_node: parent_vmo_inspect_node,
        };

        Ok((logical_buffer, strong_child_vmo))
    }

    // -------------------------------------------------------------------------
    // Async VMO zero-children handlers & weak VMO lifecycle
    // -------------------------------------------------------------------------

    fn on_parent_vmo_zero_children(owner: &Rc<RefCell<Self>>, buffer_index: u32) {
        fuchsia_trace::duration!(c"gfx", c"TrackedParentVmo::OnZeroChildren");
        // Hold a strong `Rc` for the full scope so removing the last VMO wait task inside
        // `borrow_mut()` cannot drop `LogicalBufferCollection` while it is still borrowed.
        let _keep_alive = Rc::clone(owner);

        // Extract `LogicalBuffer` and cancel its leaked-weak timer before returning the VMO to
        // the allocator; drop the `LogicalBuffer` outside `borrow_mut()`.
        let removed_buffer = {
            let mut lbc = owner.borrow_mut();
            lbc.log_info("TrackedParentVmo::OnZeroChildren()");
            let Some(mut buf) = lbc.buffers.remove(&buffer_index) else {
                return;
            };
            buf.complain_about_leaked_weak_timer = None;

            if let Some(close_weak_time) = buf.close_weak_asap_time {
                let duration = zx::MonotonicInstant::get() - close_weak_time;
                lbc.host.borrow_mut().metrics().log_close_weak_asap_duration(duration);
            }

            if let Some(mut parent) = buf.parent_vmo.take()
                && let Some(vmo) = parent.cancel_and_take_vmo()
                && let Some(alloc) = lbc.memory_allocator.as_ref().and_then(Weak::upgrade)
            {
                alloc.borrow_mut().delete(vmo);
            }

            lbc.sweep_lifetime_tracking();
            buf
        };
        drop(removed_buffer);
    }

    fn on_strong_parent_vmo_zero_children(owner: &Rc<RefCell<Self>>, buffer_index: u32) {
        fuchsia_trace::duration!(c"gfx", c"TrackedParentVmo::OnZeroChildren");
        // Hold a strong `Rc` for the full scope so removing this VMO wait task inside
        // `borrow_mut()` cannot drop `LogicalBufferCollection` while it is still borrowed.
        let _keep_alive = Rc::clone(owner);

        // Drop `old_strong_parent` OUTSIDE `borrow_mut()` so closing the `strong_parent_vmo`
        // handle (which may immediately assert `ZX_VMO_ZERO_CHILDREN` on `parent_vmo`) happens
        // cleanly without holding a `RefCell` borrow.
        let old_strong_parent = {
            let mut lbc_guard = owner.borrow_mut();
            let lbc = &mut *lbc_guard;
            lbc.log_info("TrackedParentVmo::OnZeroChildren()");
            let Some(buf) = lbc.buffers.get_mut(&buffer_index) else {
                return;
            };
            let Some(strong_parent) = buf.strong_parent_vmo.take() else {
                return;
            };

            if let Some(koid) = strong_parent.child_koid() {
                lbc.host.borrow_mut().remove_vmo_koid(koid);
            }

            // Signal clients holding weak VMOs to close them ASAP.
            if let Some(cwa) = buf.close_weak_asap.as_mut() {
                cwa.server_end = None;
            }
            // Only record `close_weak_asap_time` and schedule the 5s leaked-weak-VMO warning timer
            // when weak VMOs are actually outstanding, so strong-only collections neither skew
            // Cobalt `weak_vmo_histograms` low-duration buckets nor allocate/cancel a timer task.
            if !buf.weak_parent_vmos.is_empty() {
                buf.close_weak_asap_time = Some(zx::MonotonicInstant::get());
                let weak_owner = Rc::downgrade(owner);
                let timer_task = lbc.host.borrow().scope().compute_local(async move {
                    fasync::Timer::new(fasync::MonotonicInstant::after(
                        LEAKED_WEAK_VMO_COMPLAIN_DELAY,
                    ))
                    .await;
                    if let Some(lbc) = weak_owner.upgrade() {
                        lbc.borrow()
                            .complain_loudly_about_still_existing_weak_vmo_handles(buffer_index);
                    }
                });
                buf.complain_about_leaked_weak_timer = Some(timer_task);
            }

            debug_assert!(lbc.strong_parent_vmo_count >= 1);
            lbc.strong_parent_vmo_count -= 1;
            if lbc.strong_parent_vmo_count == 0 {
                lbc.schedule_check_for_zero_strong_parent_vmo_count();
            }

            strong_parent
        };
        drop(old_strong_parent);
    }

    fn on_weak_parent_vmo_zero_children(
        owner: &Rc<RefCell<Self>>,
        buffer_index: u32,
        weak_parent_id: u64,
    ) {
        fuchsia_trace::duration!(c"gfx", c"TrackedParentVmo::OnZeroChildren");
        // Hold a strong `Rc` for the full scope so removing this VMO wait task inside
        // `borrow_mut()` cannot drop `LogicalBufferCollection` while it is still borrowed.
        let _keep_alive = Rc::clone(owner);

        // Drop `removed_weak` OUTSIDE `borrow_mut()` so closing the per-sent weak parent VMO
        // handle (which may immediately assert `ZX_VMO_ZERO_CHILDREN` on `parent_vmo`) happens
        // cleanly without holding a `RefCell` borrow.
        let removed_weak = {
            let mut lbc = owner.borrow_mut();
            lbc.log_info("TrackedParentVmo::OnZeroChildren()");
            let Some(buf) = lbc.buffers.get_mut(&buffer_index) else {
                return;
            };
            let Some(weak_parent) = buf.weak_parent_vmos.remove(&weak_parent_id) else {
                return;
            };
            if let Some(koid) = weak_parent.child_koid() {
                lbc.host.borrow_mut().remove_vmo_koid(koid);
            }
            weak_parent
        };
        drop(removed_weak);
    }

    fn complain_loudly_about_still_existing_weak_vmo_handles(&self, buffer_index: u32) {
        let Some(buf) = self.buffers.get(&buffer_index) else {
            return;
        };
        if buf.weak_parent_vmos.is_empty() {
            return;
        }
        let collection_name = self.name().unwrap_or("Unknown");
        for weak_parent in buf.weak_parent_vmos.values() {
            let client_info =
                weak_parent.client_debug_info().expect("weak_parent must have client_debug_info");
            self.host.borrow_mut().metrics().log_close_weak_asap_taking_too_long();

            let client_name =
                if client_info.name.is_empty() { "<empty>" } else { client_info.name.as_str() };
            // The client may have created a child VMO from the handed-out weak VMO and closed the
            // originally handed-out VMO-which still counts as failing to close the weak VMO in a
            // timely manner; the printed `originally-handed-out koid` may or may not still be open.
            let child_koid = weak_parent.child_koid().map(|k| k.raw_koid()).unwrap_or(0);
            self.log_error(
                "#####################################################################################",
            );
            self.log_error(
                "sysmem weak VMO handle still open long after close_weak_asap signalled:",
            );
            self.log_error(&format!(
                "  collection: {:#x} {collection_name}",
                self.buffer_collection_id
            ));
            self.log_error(&format!("  buffer_index: {}", buf.buffer_index));
            self.log_error(&format!("  client: {client_name} (id: {:#x})", client_info.id));
            self.log_error(&format!("  originally-handed-out koid: {child_koid:#x}"));
            self.log_error(
                "#####################################################################################",
            );
        }
    }

    /// Defers `fail_root_node` via `spawn_local` rather than calling it inline: callers
    /// (`on_strong_parent_vmo_zero_children`, `clear_buffers`) currently hold `owner.borrow_mut()`,
    /// and `allocate()`'s OOM path needs to return its error cleanly first.
    fn schedule_check_for_zero_strong_parent_vmo_count(&self) {
        let Some(rc_self) = self.self_weak.upgrade() else {
            // Already dropping; do not schedule a task.
            return;
        };
        self.host.borrow().scope().spawn_local(async move {
            Self::fail_root_node(&rc_self, fsysmem2::Error::Unspecified);
        });
    }

    fn clear_buffers(&mut self) {
        let local_buffers = std::mem::take(&mut self.buffers);
        let mut hit_zero_strong = false;
        for (_, mut buf) in local_buffers {
            if buf.sync_cleanup(
                &self.host,
                self.memory_allocator.as_ref(),
                &mut self.strong_parent_vmo_count,
            ) {
                hit_zero_strong = true;
            }
        }
        self.sweep_lifetime_tracking();
        if hit_zero_strong {
            self.schedule_check_for_zero_strong_parent_vmo_count();
        }
    }

    /// Creates a weak child VMO for `buffer_index` (used by weak `CollectionNode`s and
    /// `Allocator.GetVmoInfo(need_weak: true)`). Returns `Ok(None)` if zero strong VMOs remain.
    pub fn create_weak_vmo_for_buffer(
        &mut self,
        buffer_index: u32,
        client_debug_info: &ClientDebugInfo,
    ) -> Result<Option<zx::Vmo>, zx::Status> {
        // Read `raw_vmo_size` from `buffer_collection_info_before_population` instead of
        // `allocation_result_info` because `allocation_result_info` is cleared on `fail_down_from`
        // (via `on_root_failed`), whereas `buffer_collection_info_before_population` stays set
        // (it holds no VMO handles). This keeps `Allocator.GetVmoInfo(need_weak: true)`
        // deterministic regardless of server event ordering relative to `fail_down_from`;
        // `close_weak_asap` still notifies the client as usual.
        let raw_size_bytes = self
            .buffer_collection_info_before_population
            .as_ref()
            .and_then(|bci| bci.settings.as_ref())
            .and_then(|s| s.buffer_settings.as_ref())
            .and_then(|bs| bs.raw_vmo_size)
            .expect("raw_vmo_size present");
        debug_assert_eq!(raw_size_bytes % u64::from(zx::system_get_page_size()), 0);

        let Some(owner) = self.self_weak.upgrade() else {
            return Ok(None);
        };

        let Some(buf) = self.buffers.get_mut(&buffer_index) else {
            return Ok(None);
        };
        if buf.strong_parent_vmo.is_none() {
            // Zero strong VMOs remain for this buffer.
            return Ok(None);
        }
        let parent_vmo = buf.parent_vmo.as_ref().expect("parent_vmo present");

        let per_sent_weak_parent = parent_vmo
            .vmo()
            .create_child(zx::VmoChildOptions::SLICE, 0, raw_size_bytes)
            .map_err(|status| {
                log::error!("create_child() failed: {status}");
                status
            })?;

        let child_same_rights = per_sent_weak_parent
            .create_child(zx::VmoChildOptions::SLICE, 0, raw_size_bytes)
            .map_err(|status| {
                log::error!("create_child() (2) failed: {status}");
                status
            })?;

        // The caller will duplicate the handle to attenuate rights, which does not change the
        // VMO's koid, so stash `child_koid` here.
        let child_koid = child_same_rights.koid().map_err(|status| {
            log::error!("vmo.get_info() failed: {status}");
            status
        })?;

        let weak_parent_id = buf.next_weak_parent_id;
        buf.next_weak_parent_id += 1;

        self.host.borrow_mut().add_vmo_koid(
            child_koid,
            VmoKoidEntry {
                collection: Rc::downgrade(&owner),
                buffer_collection_id: self.buffer_collection_id,
                buffer_index,
                is_weak: true,
            },
        );

        let owner_for_weak = Rc::clone(&owner);
        let tracked_weak = TrackedParentVmo::new_and_start_wait(
            per_sent_weak_parent,
            Some(child_koid),
            Some(client_debug_info.clone()),
            self.host.borrow().scope(),
            move || {
                Self::on_weak_parent_vmo_zero_children(
                    &owner_for_weak,
                    buffer_index,
                    weak_parent_id,
                )
            },
        );

        let prev = buf.weak_parent_vmos.insert(weak_parent_id, tracked_weak);
        assert!(prev.is_none());

        Ok(Some(child_same_rights))
    }

    /// Duplicates `close_weak_asap` client end for `buffer_index` (or `Ok(None)` if the buffer has
    /// already been reclaimed).
    pub fn dup_close_weak_asap_for_buffer(
        &mut self,
        buffer_index: u32,
    ) -> Result<Option<zx::EventPair>, zx::Status> {
        let Some(buf) = self.buffers.get_mut(&buffer_index) else {
            return Ok(None);
        };
        buf.dup_close_weak_asap_client_end().map(Some).map_err(|status| {
            self.log_error(&format!("DupCloseWeakAsapClientEnd() failed: {status}"));
            status
        })
    }
}

impl ConstraintsContext for LogicalBufferCollection {
    fn is_secure_mem_ready(&self) -> bool {
        self.host.borrow().is_secure_mem_ready()
    }

    fn foreach_secure_heap(&self, f: &mut dyn FnMut(&fsysmem2::Heap) -> bool) {
        self.host.borrow().foreach_secure_heap(f);
    }

    fn get_heap_coherency_domain_support(
        &self,
        heap: &fsysmem2::Heap,
    ) -> Option<fhw_sysmem::CoherencyDomainSupport> {
        self.host.borrow().get_heap_coherency_domain_support(heap)
    }

    fn is_verbose_logging(&self) -> bool {
        self.is_verbose_logging
    }

    fn should_log_info(&self) -> bool {
        self.is_verbose_logging
            || log::log_enabled!(self.log_severity_to_level(LogSeverity::InfoOrDebug))
    }

    fn set_current_node(&mut self, node_id: Option<NodeId>) {
        self.current_node_id = node_id;
    }

    fn log_info(&self, msg: &str) {
        LogicalBufferCollection::log_info(self, msg);
    }

    fn log_warn(&self, msg: &str) {
        LogicalBufferCollection::log_warn(self, msg);
    }

    fn log_error(&self, msg: &str) {
        LogicalBufferCollection::log_error(self, msg);
    }

    fn log_client_info(&self, node_id: Option<NodeId>, msg: &str) {
        self.log_client(LogSeverity::InfoOrDebug, node_id, msg);
    }
}

impl NodeOwner for LogicalBufferCollection {
    fn tree(&self) -> &NodeTree {
        &self.tree
    }

    fn tree_mut(&mut self) -> &mut NodeTree {
        &mut self.tree
    }

    fn buffer_collection_id(&self) -> u64 {
        self.buffer_collection_id
    }

    fn is_verbose_logging(&self) -> bool {
        self.is_verbose_logging
    }

    fn set_name(&mut self, priority: u32, name: String) {
        if self.name.as_ref().is_none_or(|existing| priority > existing.priority) {
            self.name_property = Some(self.inspect_node.create_string("name", &name));
            self.name = Some(CollectionName { priority, name });
        }
    }

    fn set_debug_timeout_log_deadline(&mut self, deadline: zx::MonotonicInstant) {
        // Ignored once allocation has a result, or once `creation_timer_run_count != 0` (too late
        // to adjust the first timer deadline; the second reminder is fixed at +30s after the
        // first).
        if self.has_allocation_result || self.creation_timer_run_count != 0 {
            return;
        }
        self.arm_creation_timer(fasync::MonotonicInstant::from_zx(deadline));
    }

    fn set_verbose_logging(&mut self) {
        self.is_verbose_logging = true;
        self.log_info("SetVerboseLogging()");
    }

    fn inspect_node(&self) -> &inspect::Node {
        &self.inspect_node
    }

    fn on_dependency_ready(owner: &Rc<RefCell<Self>>) {
        Self::maybe_allocate(owner);
    }

    fn on_strong_node_count_zero(owner: &Rc<RefCell<Self>>) {
        let rc_self = Rc::clone(owner);
        owner.borrow().host.borrow().scope().spawn_local(async move {
            let need_fail_before_alloc = {
                let lbc = rc_self.borrow();
                if let Some(info_rc) = &lbc.allocation_result_info {
                    // Regardless of whether allocation completed before spawning this task or raced
                    // in before this task ran, clear sysmem's cached strong VMO handles now that
                    // zero strong nodes remain (there can never be a strong node again). If
                    // clients still hold strong VMOs, weak nodes keep working until all strong
                    // VMOs close; if none were handed out yet, clearing here triggers
                    // `ZX_VMO_ZERO_CHILDREN` on `strong_parent_vmo` and fails the collection from
                    // the root down once `strong_parent_vmo_count == 0`.
                    if let Some(buffers) = info_rc.borrow_mut().buffers.as_mut() {
                        for buf in buffers.iter_mut() {
                            buf.vmo = None;
                        }
                    }
                    false
                } else {
                    // Pre-allocation: zero strong VMOs and zero weak VMOs exist, so
                    // `strong_parent_vmo_count` never became non-zero (and will never trigger
                    // root failure) and no `close_weak_asap` needs signaling. Skip straight to
                    // `log_and_fail_root_node` if `root` is still present (avoiding redundant log
                    // output if already failed for another reason).
                    lbc.tree.root().is_some_and(|root_id| {
                        lbc.maybe_allocation_error != Some(fsysmem2::Error::OplockInvalidated)
                            || lbc
                                .tree
                                .get(root_id)
                                .is_some_and(|p| p.connected_client_count() == 0)
                    })
                }
            };
            if need_fail_before_alloc {
                Self::log_and_fail_root_node(
                    &rc_self,
                    fsysmem2::Error::Unspecified,
                    "Zero strong nodes remaining before allocation; failing \
                     LogicalBufferCollection",
                );
            }
        });
    }

    fn on_root_failed(&mut self) {
        // Cancel any in-flight offloaded VMO commit immediately (including on `Sysmem::shutdown`
        // before `LogicalBufferCollection::drop` runs).
        self.pending_vmo_commit = None;
        self.cleanup_oplocks();
        // All nodes are gone, so no further strong VMOs can be vended; drop cached strong VMO
        // handles immediately so `ZX_VMO_ZERO_CHILDREN` can fire once clients close theirs.
        self.allocation_result_info = None;
    }

    fn attach_lifetime_tracking(&mut self, server_end: zx::EventPair, buffers_remaining: u32) {
        self.lifetime_tracking.entry(buffers_remaining).or_default().push(server_end);
        self.sweep_lifetime_tracking();
    }

    fn find_must_match_settings(
        &self,
        vmo_koid: zx::Koid,
    ) -> Option<fsysmem2::SingleBufferSettings> {
        let entry = self.host.borrow().find_vmo_koid(vmo_koid)?;
        if entry.buffer_collection_id == self.buffer_collection_id {
            // Avoid a `RefCell` re-entrant borrow when `must_match_vmo` refers to a VMO from this
            // same collection.
            return self.single_buffer_settings().cloned();
        }
        let other = entry.collection.upgrade()?;
        let other_borrow = other.borrow();
        other_borrow.single_buffer_settings().cloned()
    }

    fn create_weak_vmo(
        &mut self,
        buffer_index: u32,
        client_debug_info: &ClientDebugInfo,
    ) -> Result<Option<zx::Vmo>, zx::Status> {
        self.create_weak_vmo_for_buffer(buffer_index, client_debug_info)
    }

    fn dup_close_weak_asap_client_end(
        &mut self,
        buffer_index: u32,
    ) -> Result<Option<zx::EventPair>, zx::Status> {
        self.dup_close_weak_asap_for_buffer(buffer_index)
    }

    fn track_token_koid(
        &mut self,
        server_koid: zx::Koid,
        owner: &Rc<RefCell<Self>>,
        node_id: NodeId,
    ) -> bool {
        self.host
            .borrow_mut()
            .track_token(server_koid, TokenRef { collection: Rc::downgrade(owner), node_id })
    }

    fn untrack_token_koid(&mut self, server_koid: zx::Koid) {
        self.host.borrow_mut().untrack_token(server_koid);
    }

    fn spawn_local_task(&self, fut: impl Future<Output = ()> + 'static) -> fasync::Task<()> {
        self.host.borrow().scope().compute_local(fut)
    }

    fn log_client_info(&self, node_id: Option<NodeId>, msg: &str) {
        self.log_client(LogSeverity::InfoOrDebug, node_id, msg);
    }

    fn log_client_error(&self, node_id: Option<NodeId>, msg: &str) {
        self.log_client(LogSeverity::Error, node_id, msg);
    }

    fn log_constraints(&self, node_id: NodeId) {
        if let Some(constraints) =
            self.tree.get(node_id).and_then(|p| p.buffer_collection_constraints())
        {
            sanitized_constraints::log_constraints(self, Some(node_id), constraints);
        }
    }

    fn attach_speculative_oplock(
        &mut self,
        node_id: NodeId,
        oplock_request: ServerEnd<fsysmem2::ConstraintsOplockMarker>,
    ) {
        if self.is_allocate_attempted
            || self.pending_vmo_commit.is_some()
            || self.has_allocation_result
            || !self.tree.is_potentially_included_in_initial_allocation(node_id)
        {
            drop(oplock_request);
            return;
        }
        let Some(props) = self.tree.get(node_id) else {
            drop(oplock_request);
            return;
        };
        // Reject attaching a speculative oplock after children were created or after this node
        // already opted in, or when the per-node speculative oplock cap is reached.
        if !props.children().is_empty()
            || props.has_any_oplock_opt_in()
            || props.speculative_oplocks().len() >= MAX_SPECULATIVE_OPLOCKS_PER_NODE
        {
            drop(oplock_request);
            return;
        }
        let allocator_id = self.allocator_id;
        let (reg, scope) = {
            let host = self.host.borrow();
            (Rc::clone(host.oplock_registry()), host.scope().to_handle())
        };
        if let Ok(state) =
            OplockRegistry::create_speculative(&reg, allocator_id, oplock_request, &scope)
        {
            let weak = Rc::downgrade(&state);
            if let Some(props) = self.tree.get_mut(node_id) {
                props.add_speculative_oplock(weak.clone());
            }
            self.speculative_oplock_roots.push((node_id, weak));
        }
    }

    fn opt_in_to_constraints_oplock(&mut self, node_id: NodeId, server_end: zx::EventPair) {
        if self.is_allocate_attempted
            || self.pending_vmo_commit.is_some()
            || self.has_allocation_result
        {
            drop(server_end);
            return;
        }
        let states: Vec<Rc<RefCell<OplockState>>> = match self.tree.get(node_id) {
            Some(props) if !props.speculative_oplocks().is_empty() => props
                .speculative_oplocks()
                .iter()
                .filter_map(Weak::upgrade)
                .filter(|st| !props.oplock_opted_in_for(st.borrow().id()))
                .collect(),
            _ => {
                drop(server_end);
                return;
            }
        };
        if states.is_empty() {
            drop(server_end);
            return;
        }
        let (reg, scope) = {
            let host = self.host.borrow();
            (Rc::clone(host.oplock_registry()), host.scope().to_handle())
        };
        let accepted_ids =
            OplockRegistry::add_participant_to_oplocks(&reg, &states, server_end, &scope);
        if !accepted_ids.is_empty()
            && let Some(props) = self.tree.get_mut(node_id)
        {
            props.add_oplock_opt_in_ids(&accepted_ids);
        }
    }

    fn attach_cached_subtree(
        owner: &Rc<RefCell<Self>>,
        node_id: NodeId,
        oplock: ClientEnd<fsysmem2::ConstraintsOplockMarker>,
    ) {
        let (call_seq, reg, scope) = {
            let mut lbc = owner.borrow_mut();
            if lbc.is_allocate_attempted
                || lbc.pending_vmo_commit.is_some()
                || lbc.has_allocation_result
                || lbc.cached_subtrees_spliced
            {
                drop(oplock);
                drop(lbc);
                node::log_and_fail_node(
                    owner,
                    node_id,
                    fsysmem2::Error::ProtocolDeviation,
                    "AttachCachedSubtree() attempted after allocation started or completed",
                );
                return;
            }
            if !lbc.tree.is_potentially_included_in_initial_allocation(node_id) {
                drop(oplock);
                drop(lbc);
                node::log_and_fail_node(
                    owner,
                    node_id,
                    fsysmem2::Error::ProtocolDeviation,
                    "AttachCachedSubtree() is not permitted on AttachToken() subtrees",
                );
                return;
            }
            if lbc.pending_cached_subtree_count + lbc.attached_oplocks.len()
                >= fsysmem2::MAX_COUNT_DUPLICATES as usize
            {
                drop(oplock);
                drop(lbc);
                node::log_and_fail_node(
                    owner,
                    node_id,
                    fsysmem2::Error::ProtocolDeviation,
                    "AttachCachedSubtree() exceeded per-collection cap (MAX_COUNT_DUPLICATES)",
                );
                return;
            }
            let call_seq = lbc.next_attached_oplock_seq;
            lbc.next_attached_oplock_seq += 1;
            lbc.pending_cached_subtree_count += 1;
            let host = lbc.host.borrow();
            (call_seq, Rc::clone(host.oplock_registry()), host.scope().to_handle())
        };
        let owner_weak = Rc::downgrade(owner);
        let reg_weak = Rc::downgrade(&reg);
        OplockRegistry::attach_on_drain(
            &reg,
            oplock.into_channel(),
            &scope,
            Box::new(move |res| {
                let Some(lbc_rc) = owner_weak.upgrade() else {
                    if let (Ok(st), Some(reg_rc)) = (res, reg_weak.upgrade()) {
                        OplockRegistry::release_attach(&reg_rc, &st);
                    }
                    return;
                };
                let should_maybe_allocate = {
                    let mut lbc = lbc_rc.borrow_mut();
                    lbc.pending_cached_subtree_count =
                        lbc.pending_cached_subtree_count.saturating_sub(1);
                    let closed_or_started = lbc.tree.root().is_none()
                        || lbc.is_allocate_attempted
                        || lbc.pending_vmo_commit.is_some()
                        || lbc.has_allocation_result
                        || lbc.cached_subtrees_spliced;
                    let all_drained = lbc.pending_cached_subtree_count == 0;
                    match res {
                        Ok(st) => {
                            if closed_or_started {
                                if let Some(reg_rc) = reg_weak.upgrade() {
                                    OplockRegistry::release_attach(&reg_rc, &st);
                                }
                                false
                            } else {
                                lbc.attached_oplocks.push(AttachedOplock {
                                    call_seq,
                                    parent_id: node_id,
                                    state: st,
                                });
                                all_drained
                            }
                        }
                        Err(_) => {
                            if closed_or_started {
                                false
                            } else {
                                lbc.oplock_attach_failed = true;
                                all_drained
                            }
                        }
                    }
                };
                if should_maybe_allocate {
                    Self::maybe_allocate(&lbc_rc);
                }
            }),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use fidl::endpoints::{Proxy as _, create_endpoints};

    use crate::memory_allocator::{
        HeapKey, MemoryAllocatorOwner, SystemRamMemoryAllocator,
        build_heap_properties_with_coherency_domain_support,
    };
    use crate::snapshot_annotation::SnapshotAnnotationRegister;

    struct FakeAllocatorOwner {
        heap_node: inspect::Node,
        metrics: SysmemMetrics,
    }

    impl FakeAllocatorOwner {
        fn new(inspector: &inspect::Inspector) -> Self {
            Self {
                heap_node: inspector.root().create_child("heaps"),
                metrics: SysmemMetrics::new(),
            }
        }
    }

    impl MemoryAllocatorOwner for FakeAllocatorOwner {
        fn heap_node(&self) -> &inspect::Node {
            &self.heap_node
        }
        fn bti(&self) -> Option<&zx::Bti> {
            None
        }
        fn create_physical_vmo(&self, _base: u64, _size: u64) -> Result<zx::Vmo, zx::Status> {
            Err(zx::Status::NOT_SUPPORTED)
        }
        fn snapshot_annotation_register(&mut self) -> Option<&mut SnapshotAnnotationRegister> {
            None
        }
        fn metrics(&mut self) -> &mut SysmemMetrics {
            &mut self.metrics
        }
    }

    /// Minimal secure-heap `MemoryAllocator` backed by plain VMOs.
    struct MockSecureAllocator {
        props: fhw_sysmem::HeapProperties,
        already_cleared: bool,
    }
    impl MemoryAllocator for MockSecureAllocator {
        fn allocate(
            &mut self,
            raw_vmo_size: u64,
            _min_physical_alignment: Option<u64>,
            _settings: &fsysmem2::SingleBufferSettings,
            _name: Option<&str>,
            _buffer_collection_id: u64,
            _buffer_index: u32,
        ) -> Result<zx::Vmo, zx::Status> {
            zx::Vmo::create(raw_vmo_size)
        }
        fn delete(&mut self, _parent_vmo: zx::Vmo) {}
        fn heap_properties(&self) -> &fhw_sysmem::HeapProperties {
            &self.props
        }
        fn add_destroy_callback(&mut self, _key: u64, _callback: Box<dyn FnOnce()>) {}
        fn remove_destroy_callback(&mut self, _key: u64) {}
        fn is_empty(&self) -> bool {
            true
        }
        fn id(&self) -> u64 {
            99
        }
        fn is_already_cleared_on_allocate(&self) -> bool {
            self.already_cleared
        }
    }

    /// Registers a `MockSecureAllocator` as a secure heap on `fake_host` and returns the heap.
    fn add_mock_secure_heap(
        fake_host: &Rc<RefCell<FakeSysmemHost>>,
        heap_type: &str,
        need_flush: bool,
        already_cleared: bool,
    ) -> fsysmem2::Heap {
        let secure_heap = sysmem_version::make_heap(heap_type, 0);
        let secure_key = HeapKey::try_from_heap(&secure_heap).unwrap();
        let mut h = fake_host.borrow_mut();
        h.allocators.insert(
            secure_key.clone(),
            Rc::new(RefCell::new(MockSecureAllocator {
                props: build_heap_properties_with_coherency_domain_support(
                    /*cpu_supported=*/ false, /*ram_supported=*/ false,
                    /*inaccessible_supported=*/ true, /*need_clear=*/ true, need_flush,
                ),
                already_cleared,
            })),
        );
        h.secure_heaps.push(secure_key);
        secure_heap
    }

    struct FakeSysmemHost {
        scope: fasync::Scope,
        inspector: inspect::Inspector,
        collections_node: inspect::Node,
        cost_table: UsagePixelFormatCost,
        settings: SysmemSettings,
        metrics: SysmemMetrics,
        oplock_registry: Rc<RefCell<OplockRegistry>>,
        secure_mem_ready: bool,
        /// Separate from `secure_mem_ready` so tests can model the post-`UnregisterSecureMem()`
        /// state (`was_secure_mem_ready && !secure_mem_ready`).
        was_secure_mem_ready: bool,
        allocators: HashMap<HeapKey, Rc<RefCell<dyn MemoryAllocator>>>,
        secure_heaps: Vec<HeapKey>,
        collections: HashMap<u64, Weak<RefCell<LogicalBufferCollection>>>,
        tokens: HashMap<zx::Koid, TokenRef>,
        unfound_tokens: VecDeque<zx::Koid>,
        vmo_koids: HashMap<zx::Koid, VmoKoidEntry>,
        /// Optional test hook to hold offloaded VMO commits until manually released.
        hold_vmo_commits: bool,
        /// Optional test hook to force offloaded VMO commits to fail with this status.
        fail_vmo_commits_with: Option<zx::Status>,
        /// Optional test hook to override `VmoCommitMode` in `allocate()`.
        eager_commit_mode_override: Option<VmoCommitMode>,
        held_vmo_commits: RefCell<Vec<HeldVmoCommit>>,
    }

    struct HeldVmoCommit {
        vmos: Vec<zx::Vmo>,
        size_bytes: u64,
        mode: VmoCommitMode,
        canceled: Arc<AtomicBool>,
        tx: oneshot::Sender<VmoCommitOutcome>,
    }

    impl FakeSysmemHost {
        fn new() -> Rc<RefCell<Self>> {
            let inspector = inspect::Inspector::default();
            let collections_node = inspector.root().create_child("collections");
            let alloc_owner = FakeAllocatorOwner::new(&inspector);
            let ram_alloc: Rc<RefCell<dyn MemoryAllocator>> =
                Rc::new(RefCell::new(SystemRamMemoryAllocator::new(&alloc_owner)));
            let mut allocators = HashMap::new();
            allocators.insert(HeapKey::new(sysmem_heap::HEAP_TYPE_SYSTEM_RAM, 0), ram_alloc);

            Rc::new(RefCell::new(Self {
                scope: fasync::Scope::new_with_name("test-sysmem"),
                inspector,
                collections_node,
                cost_table: UsagePixelFormatCost::default(),
                settings: SysmemSettings::default(),
                metrics: SysmemMetrics::new(),
                oplock_registry: Rc::new(RefCell::new(OplockRegistry::default())),
                secure_mem_ready: true,
                was_secure_mem_ready: true,
                allocators,
                secure_heaps: Vec::new(),
                collections: HashMap::new(),
                tokens: HashMap::new(),
                unfound_tokens: VecDeque::new(),
                vmo_koids: HashMap::new(),
                hold_vmo_commits: false,
                fail_vmo_commits_with: None,
                eager_commit_mode_override: None,
                held_vmo_commits: RefCell::new(Vec::new()),
            }))
        }

        fn release_held_vmo_commits(&self) {
            let pending = std::mem::take(&mut *self.held_vmo_commits.borrow_mut());
            for held in pending {
                let outcome = if let Some(status) = self.fail_vmo_commits_with {
                    VmoCommitOutcome { vmos: held.vmos, result: Err(status) }
                } else {
                    crate::vmo_zeroing_pool::commit_vmo_batch(
                        held.vmos,
                        held.size_bytes,
                        held.mode,
                        &held.canceled,
                    )
                };
                let _ = held.tx.send(outcome);
            }
        }

        fn as_dyn(rc: &Rc<RefCell<Self>>) -> Rc<RefCell<dyn SysmemHost>> {
            Rc::clone(rc) as Rc<RefCell<dyn SysmemHost>>
        }
    }

    impl SysmemHost for FakeSysmemHost {
        fn scope(&self) -> &fasync::Scope {
            &self.scope
        }
        fn collections_node(&self) -> &inspect::Node {
            &self.collections_node
        }
        fn usage_pixel_format_cost(&self) -> &UsagePixelFormatCost {
            &self.cost_table
        }
        fn settings(&self) -> &SysmemSettings {
            &self.settings
        }
        fn metrics(&mut self) -> &mut SysmemMetrics {
            &mut self.metrics
        }
        fn oplock_registry(&self) -> &Rc<RefCell<OplockRegistry>> {
            &self.oplock_registry
        }
        fn is_secure_mem_ready(&self) -> bool {
            self.secure_mem_ready
        }
        fn was_secure_mem_ready(&self) -> bool {
            self.was_secure_mem_ready
        }
        fn foreach_secure_heap(&self, f: &mut dyn FnMut(&fsysmem2::Heap) -> bool) {
            for key in &self.secure_heaps {
                if !f(key.as_heap()) {
                    break;
                }
            }
        }
        fn get_allocator(
            &self,
            settings: &fsysmem2::BufferMemorySettings,
        ) -> Option<Rc<RefCell<dyn MemoryAllocator>>> {
            let key = HeapKey::try_from_heap(settings.heap.as_ref()?)?;
            self.allocators.get(&key).cloned()
        }
        fn get_heap_coherency_domain_support(
            &self,
            heap: &fsysmem2::Heap,
        ) -> Option<fhw_sysmem::CoherencyDomainSupport> {
            let key = HeapKey::try_from_heap(heap)?;
            self.allocators
                .get(&key)
                .and_then(|a| a.borrow().heap_properties().coherency_domain_support.clone())
        }
        fn add_logical_buffer_collection(
            &mut self,
            id: u64,
            collection: Weak<RefCell<LogicalBufferCollection>>,
        ) {
            self.collections.insert(id, collection);
        }
        fn remove_logical_buffer_collection(&mut self, id: u64) {
            self.collections.remove(&id);
        }
        fn track_token(&mut self, server_koid: zx::Koid, token_ref: TokenRef) -> bool {
            self.tokens.insert(server_koid, token_ref);
            if let Some(pos) = self.unfound_tokens.iter().position(|&k| k == server_koid) {
                self.unfound_tokens.remove(pos);
                return true;
            }
            false
        }
        fn untrack_token(&mut self, server_koid: zx::Koid) {
            self.tokens.remove(&server_koid);
        }
        fn find_token_by_server_channel_koid(&mut self, server_koid: zx::Koid) -> Option<TokenRef> {
            if let Some(tr) = self.tokens.get(&server_koid).cloned() {
                return Some(tr);
            }
            if server_koid.raw_koid() != 0 {
                self.unfound_tokens.push_back(server_koid);
                while self.unfound_tokens.len() > 8 {
                    self.unfound_tokens.pop_front();
                }
            }
            None
        }
        fn add_vmo_koid(&mut self, koid: zx::Koid, entry: VmoKoidEntry) {
            self.vmo_koids.insert(koid, entry);
        }
        fn remove_vmo_koid(&mut self, koid: zx::Koid) {
            self.vmo_koids.remove(&koid);
        }
        fn find_vmo_koid(&self, koid: zx::Koid) -> Option<VmoKoidEntry> {
            self.vmo_koids.get(&koid).cloned()
        }
        fn commit_vmos(
            &self,
            vmos: Vec<zx::Vmo>,
            size_bytes: u64,
            mode: VmoCommitMode,
        ) -> (oneshot::Receiver<VmoCommitOutcome>, VmoCommitCancel) {
            let (tx, rx) = oneshot::channel();
            let (cancel, canceled) = VmoCommitCancel::new_pair();
            if self.hold_vmo_commits {
                self.held_vmo_commits.borrow_mut().push(HeldVmoCommit {
                    vmos,
                    size_bytes,
                    mode,
                    canceled,
                    tx,
                });
            } else if let Some(status) = self.fail_vmo_commits_with {
                let _ = tx.send(VmoCommitOutcome { vmos, result: Err(status) });
            } else {
                let _ = tx.send(crate::vmo_zeroing_pool::commit_vmo_batch(
                    vmos, size_bytes, mode, &canceled,
                ));
            }
            (rx, cancel)
        }
        fn eager_commit_mode_override(&self) -> Option<VmoCommitMode> {
            self.eager_commit_mode_override
        }
    }

    fn bind_v2_token(
        host: &Rc<RefCell<dyn SysmemHost>>,
        token_client: fidl::endpoints::ClientEnd<fsysmem2::BufferCollectionTokenMarker>,
    ) -> fsysmem2::BufferCollectionProxy {
        let (coll_client, coll_server) = create_endpoints::<fsysmem2::BufferCollectionMarker>();
        LogicalBufferCollection::bind_shared_collection(
            host,
            token_client.into_channel(),
            CollectionServerEnd::V2(coll_server),
            None,
        );
        coll_client.into_proxy()
    }

    /// Attaches a single token to `collection` via `AttachToken` and binds it as a V2
    /// `BufferCollection`.
    async fn attach_v2_collection(
        host: &Rc<RefCell<dyn SysmemHost>>,
        collection: &fsysmem2::BufferCollectionProxy,
    ) -> fsysmem2::BufferCollectionProxy {
        let (att_client, att_server) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        collection
            .attach_token(fsysmem2::BufferCollectionAttachTokenRequest {
                rights_attenuation_mask: Some(zx::Rights::SAME_RIGHTS),
                token_request: Some(att_server),
                ..Default::default()
            })
            .unwrap();
        collection.sync().await.unwrap();
        bind_v2_token(host, att_client)
    }

    /// Attaches a token to `collection` via `AttachToken`, duplicates it, and binds both tokens as
    /// V2 `BufferCollection`s (so late allocation won't start until both set constraints).
    async fn attach_v2_pair(
        host: &Rc<RefCell<dyn SysmemHost>>,
        collection: &fsysmem2::BufferCollectionProxy,
    ) -> (fsysmem2::BufferCollectionProxy, fsysmem2::BufferCollectionProxy) {
        let (att1_client, att1_server) =
            create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        collection
            .attach_token(fsysmem2::BufferCollectionAttachTokenRequest {
                rights_attenuation_mask: Some(zx::Rights::SAME_RIGHTS),
                token_request: Some(att1_server),
                ..Default::default()
            })
            .unwrap();
        collection.sync().await.unwrap();
        let att1_tok = att1_client.into_proxy();
        let (att2_client, att2_server) =
            create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        att1_tok
            .duplicate(fsysmem2::BufferCollectionTokenDuplicateRequest {
                rights_attenuation_mask: Some(zx::Rights::SAME_RIGHTS),
                token_request: Some(att2_server),
                ..Default::default()
            })
            .unwrap();
        att1_tok.sync().await.unwrap();
        (bind_v2_token(host, att1_tok.into_client_end().unwrap()), bind_v2_token(host, att2_client))
    }

    fn basic_image_constraints(
        min_buffers: u32,
        pixel_format: fimages2::PixelFormat,
        width: u32,
        height: u32,
    ) -> fsysmem2::BufferCollectionConstraints {
        fsysmem2::BufferCollectionConstraints {
            usage: Some(fsysmem2::BufferUsage {
                cpu: Some(fsysmem2::CPU_USAGE_READ_OFTEN | fsysmem2::CPU_USAGE_WRITE_OFTEN),
                ..Default::default()
            }),
            min_buffer_count_for_camping: Some(min_buffers),
            buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                cpu_domain_supported: Some(true),
                ram_domain_supported: Some(true),
                ..Default::default()
            }),
            image_format_constraints: Some(vec![fsysmem2::ImageFormatConstraints {
                pixel_format: Some(pixel_format),
                pixel_format_modifier: Some(fimages2::PixelFormatModifier::Linear),
                color_spaces: Some(vec![fimages2::ColorSpace::Srgb]),
                min_size: Some(fmath::SizeU { width, height }),
                max_size: Some(fmath::SizeU { width: 4096, height: 4096 }),
                ..Default::default()
            }]),
            ..Default::default()
        }
    }

    #[fuchsia::test]
    async fn multi_participant_aggregation_and_do_not_care_fanout() {
        let fake_host = FakeSysmemHost::new();
        let host_dyn = FakeSysmemHost::as_dyn(&fake_host);

        let (tok1_client, tok1_server) =
            create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        let _lbc = LogicalBufferCollection::create_v2(Rc::clone(&host_dyn), tok1_server, None);
        let tok1 = tok1_client.into_proxy();

        let (tok2_client, tok2_server) =
            create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        tok1.duplicate(fsysmem2::BufferCollectionTokenDuplicateRequest {
            rights_attenuation_mask: Some(zx::Rights::SAME_RIGHTS),
            token_request: Some(tok2_server),
            ..Default::default()
        })
        .unwrap();
        tok1.sync().await.unwrap();

        let c1 = bind_v2_token(&host_dyn, tok1.into_client_end().unwrap());
        let c2 = bind_v2_token(&host_dyn, tok2_client);

        // Participant 1 offers BGRA32 (100x60) with camping=2.
        c1.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(basic_image_constraints(2, fimages2::PixelFormat::B8G8R8A8, 100, 60)),
            ..Default::default()
        })
        .unwrap();

        // Participant 2 specifies DoNotCare format + DoNotCare color space with camping=1 and
        // min_size=128x64 + bytes_per_row_divisor=64.
        c2.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(fsysmem2::BufferCollectionConstraints {
                usage: Some(fsysmem2::BufferUsage {
                    cpu: Some(fsysmem2::CPU_USAGE_READ_OFTEN),
                    ..Default::default()
                }),
                min_buffer_count_for_camping: Some(1),
                image_format_constraints: Some(vec![fsysmem2::ImageFormatConstraints {
                    pixel_format: Some(fimages2::PixelFormat::DoNotCare),
                    color_spaces: Some(vec![fimages2::ColorSpace::DoNotCare]),
                    min_size: Some(fmath::SizeU { width: 128, height: 64 }),
                    bytes_per_row_divisor: Some(64),
                    ..Default::default()
                }]),
                ..Default::default()
            }),
            ..Default::default()
        })
        .unwrap();

        let r1 = c1.wait_for_all_buffers_allocated().await.unwrap().expect("c1 allocated");
        let r2 = c2.wait_for_all_buffers_allocated().await.unwrap().expect("c2 allocated");
        let bci1 = r1.buffer_collection_info.unwrap();
        let bci2 = r2.buffer_collection_info.unwrap();

        assert_eq!(bci1.buffers.as_ref().unwrap().len(), 3);
        assert_eq!(bci2.buffers.as_ref().unwrap().len(), 3);
        let ifc = bci1.settings.as_ref().unwrap().image_format_constraints.as_ref().unwrap();
        assert_eq!(ifc.pixel_format, Some(fimages2::PixelFormat::B8G8R8A8));
        assert_eq!(ifc.min_size, Some(fmath::SizeU { width: 128, height: 64 }));
        assert_eq!(ifc.bytes_per_row_divisor, Some(64));
        // 128 * 4 = 512 bytes/row * 64 rows = 32768 bytes.
        let bs = bci1.settings.as_ref().unwrap().buffer_settings.as_ref().unwrap();
        assert_eq!(bs.size_bytes, Some(32768));
        assert_eq!(bs.coherency_domain, Some(fsysmem2::CoherencyDomain::Cpu));

        // Verify VMO koids were registered and buffers are writable via c1, readable via c2.
        let vmo1 = bci1.buffers.unwrap().into_iter().next().unwrap().vmo.unwrap();
        let vmo2 = bci2.buffers.unwrap().into_iter().next().unwrap().vmo.unwrap();
        assert!(vmo1.basic_info().unwrap().rights.contains(zx::Rights::WRITE));
        assert!(!vmo2.basic_info().unwrap().rights.contains(zx::Rights::WRITE));
        let koid = vmo1.koid().unwrap();
        let entry = fake_host.borrow().find_vmo_koid(koid).expect("VMO koid tracked");
        assert_eq!(entry.buffer_index, 0);
        assert!(!entry.is_weak);
    }

    #[fuchsia::test]
    async fn pad_for_block_size_and_pad_beyond_image_size() {
        let fake_host = FakeSysmemHost::new();
        let host_dyn = FakeSysmemHost::as_dyn(&fake_host);

        let (tok_client, tok_server) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        let _lbc = LogicalBufferCollection::create_v2(Rc::clone(&host_dyn), tok_server, None);
        let coll = bind_v2_token(&host_dyn, tok_client);

        let mut constraints = basic_image_constraints(1, fimages2::PixelFormat::B8G8R8A8, 64, 17);
        let ifc = &mut constraints.image_format_constraints.as_mut().unwrap()[0];
        ifc.max_size = Some(fmath::SizeU { width: 128, height: 64 });
        ifc.bytes_per_row_divisor = Some(64); // 16 pixels * 4 bytes = 64 bytes
        ifc.pad_for_block_size = Some(fmath::SizeU { width: 16, height: 16 });
        ifc.pad_beyond_image_size_bytes = Some(8192);

        coll.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(constraints),
            ..Default::default()
        })
        .unwrap();

        let res = coll.wait_for_all_buffers_allocated().await.unwrap().expect("allocated");
        let bci = res.buffer_collection_info.unwrap();
        let bs = bci.settings.unwrap().buffer_settings.unwrap();
        // Logical size is 64 * 4 * 17 = 4352 bytes; pad_beyond adds 8192 -> 12544; rounded up to
        // page size (>= 16384 on 4K pages).
        assert_eq!(bs.size_bytes, Some(64 * 4 * 17));
        assert!(bs.raw_vmo_size.unwrap() >= 64 * 4 * 17 + 8192);
        let vmo = bci.buffers.unwrap().into_iter().next().unwrap().vmo.unwrap();
        assert_eq!(vmo.get_size().unwrap(), bs.raw_vmo_size.unwrap());
    }

    #[fuchsia::test]
    async fn group_child_selection_falls_back_to_second_child() {
        let fake_host = FakeSysmemHost::new();
        let host_dyn = FakeSysmemHost::as_dyn(&fake_host);

        let (root_client, root_server) =
            create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        let _lbc = LogicalBufferCollection::create_v2(Rc::clone(&host_dyn), root_server, None);
        let root_tok = root_client.into_proxy();

        // Duplicate a token for the fixed participant (only supports NV12).
        let (fixed_client, fixed_server) =
            create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        root_tok
            .duplicate(fsysmem2::BufferCollectionTokenDuplicateRequest {
                rights_attenuation_mask: Some(zx::Rights::SAME_RIGHTS),
                token_request: Some(fixed_server),
                ..Default::default()
            })
            .unwrap();

        // Create a TokenGroup with 2 children: child 0 wants BGRA32 (incompatible), child 1 wants
        // NV12 (compatible).
        let (group_client, group_server) =
            create_endpoints::<fsysmem2::BufferCollectionTokenGroupMarker>();
        root_tok
            .create_buffer_collection_token_group(
                fsysmem2::BufferCollectionTokenCreateBufferCollectionTokenGroupRequest {
                    group_request: Some(group_server),
                    ..Default::default()
                },
            )
            .unwrap();
        root_tok.sync().await.unwrap();
        let group = group_client.into_proxy();

        let (ch0_client, ch0_server) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        let (ch1_client, ch1_server) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        group
            .create_child(fsysmem2::BufferCollectionTokenGroupCreateChildRequest {
                token_request: Some(ch0_server),
                rights_attenuation_mask: Some(zx::Rights::SAME_RIGHTS),
                ..Default::default()
            })
            .unwrap();
        group
            .create_child(fsysmem2::BufferCollectionTokenGroupCreateChildRequest {
                token_request: Some(ch1_server),
                rights_attenuation_mask: Some(zx::Rights::SAME_RIGHTS),
                ..Default::default()
            })
            .unwrap();
        group.all_children_present().unwrap();
        group.sync().await.unwrap();

        let c_root = bind_v2_token(&host_dyn, root_tok.into_client_end().unwrap());
        let c_fixed = bind_v2_token(&host_dyn, fixed_client);
        let c_ch0 = bind_v2_token(&host_dyn, ch0_client);
        let c_ch1 = bind_v2_token(&host_dyn, ch1_client);

        c_root.set_constraints(Default::default()).unwrap();
        let mut nv12 = basic_image_constraints(1, fimages2::PixelFormat::Nv12, 64, 64);
        nv12.image_format_constraints.as_mut().unwrap()[0].color_spaces =
            Some(vec![fimages2::ColorSpace::Rec709]);
        c_fixed
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(nv12.clone()),
                ..Default::default()
            })
            .unwrap();
        c_ch0
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(basic_image_constraints(
                    1,
                    fimages2::PixelFormat::B8G8R8A8,
                    64,
                    64,
                )),
                ..Default::default()
            })
            .unwrap();
        c_ch1
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(nv12),
                ..Default::default()
            })
            .unwrap();

        // Fixed participant & child 1 succeed with NV12; child 0 fails with
        // ConstraintsIntersectionEmpty.
        let r_fixed = c_fixed.wait_for_all_buffers_allocated().await.unwrap().expect("fixed ok");
        let r_ch1 = c_ch1.wait_for_all_buffers_allocated().await.unwrap().expect("ch1 ok");
        assert_eq!(
            r_fixed
                .buffer_collection_info
                .unwrap()
                .settings
                .unwrap()
                .image_format_constraints
                .unwrap()
                .pixel_format,
            Some(fimages2::PixelFormat::Nv12)
        );
        assert_eq!(r_ch1.buffer_collection_info.unwrap().buffers.unwrap().len(), 2);

        // Unselected group child 0 is failed via `node::fail_down_from(...,
        // ConstraintsIntersectionEmpty)` (which closes V2 channels with a `zx::Status::INTERNAL`
        // epitaph).
        let r_ch0 = c_ch0.wait_for_all_buffers_allocated().await;
        assert!(matches!(
            r_ch0,
            Err(fidl::Error::ClientChannelClosed {
                epitaph: fidl::Epitaph::Explicit(Err(zx::Status::INTERNAL)),
                ..
            })
        ));
    }

    #[fuchsia::test]
    async fn attach_token_late_logical_allocation_and_must_match_vmo() {
        let fake_host = FakeSysmemHost::new();
        let host_dyn = FakeSysmemHost::as_dyn(&fake_host);

        let (tok_client, tok_server) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        let _lbc = LogicalBufferCollection::create_v2(Rc::clone(&host_dyn), tok_server, None);
        let c1 = bind_v2_token(&host_dyn, tok_client);

        c1.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(basic_image_constraints(2, fimages2::PixelFormat::B8G8R8A8, 64, 64)),
            ..Default::default()
        })
        .unwrap();

        let res1 = c1.wait_for_all_buffers_allocated().await.unwrap().expect("initial alloc");
        let bci1 = res1.buffer_collection_info.unwrap();
        let first_vmo = bci1.buffers.unwrap()[0]
            .vmo
            .as_ref()
            .unwrap()
            .duplicate_handle(zx::Rights::SAME_RIGHTS)
            .unwrap();

        // 1. Compatible AttachToken succeeds without changing the collection.
        let (att_ok_client, att_ok_server) =
            create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        c1.attach_token(fsysmem2::BufferCollectionAttachTokenRequest {
            rights_attenuation_mask: Some(zx::Rights::SAME_RIGHTS),
            token_request: Some(att_ok_server),
            ..Default::default()
        })
        .unwrap();
        c1.sync().await.unwrap();
        let c_att_ok = bind_v2_token(&host_dyn, att_ok_client);
        c_att_ok
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(fsysmem2::BufferCollectionConstraints {
                    usage: Some(fsysmem2::BufferUsage {
                        cpu: Some(fsysmem2::CPU_USAGE_READ_OFTEN),
                        ..Default::default()
                    }),
                    min_buffer_count: Some(1),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .unwrap();
        let res_ok = c_att_ok.wait_for_all_buffers_allocated().await.unwrap().expect("late ok");
        assert_eq!(res_ok.buffer_collection_info.unwrap().buffers.unwrap().len(), 2);

        // 2. Incompatible AttachToken subtree (2 participants so participant A can legitimately
        //    queue `WaitForAllBuffersAllocated` after its `SetConstraints`, then participant B
        //    triggers late logical allocation failure) fails with `ConstraintsIntersectionEmpty`
        //    without failing c1.
        let (c_att_fail1, c_att_fail2) = attach_v2_pair(&host_dyn, &c1).await;
        c_att_fail1
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(basic_image_constraints(
                    5,
                    fimages2::PixelFormat::B8G8R8A8,
                    64,
                    64,
                )),
                ..Default::default()
            })
            .unwrap();
        let wait_fail = c_att_fail1.wait_for_all_buffers_allocated();
        c_att_fail1.sync().await.unwrap();

        c_att_fail2.set_constraints(Default::default()).unwrap();
        let res_fail = wait_fail.await.unwrap();
        assert_eq!(res_fail.unwrap_err(), fsysmem2::Error::ConstraintsIntersectionEmpty);

        // c1 is still healthy!
        c1.sync().await.unwrap();

        // 3. Separate collection using `must_match_vmo` inherits c1's exact buffer settings.
        let (tok2_client, tok2_server) =
            create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        let _lbc2 = LogicalBufferCollection::create_v2(Rc::clone(&host_dyn), tok2_server, None);
        let c2 = bind_v2_token(&host_dyn, tok2_client);
        c2.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(fsysmem2::BufferCollectionConstraints {
                usage: Some(fsysmem2::BufferUsage {
                    cpu: Some(fsysmem2::CPU_USAGE_READ_OFTEN),
                    ..Default::default()
                }),
                min_buffer_count: Some(1),
                ..Default::default()
            }),
            must_match_vmo: Some(first_vmo),
            ..Default::default()
        })
        .unwrap();
        let res2 = c2.wait_for_all_buffers_allocated().await.unwrap().expect("must_match ok");
        let bci2 = res2.buffer_collection_info.unwrap();
        assert_eq!(bci2.settings, bci1.settings);
    }

    #[fuchsia::test]
    async fn weak_vmo_close_weak_asap_and_lifetime_tracking() {
        let fake_host = FakeSysmemHost::new();
        let host_dyn = FakeSysmemHost::as_dyn(&fake_host);

        let (tok1_client, tok1_server) =
            create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        let lbc = LogicalBufferCollection::create_v2(Rc::clone(&host_dyn), tok1_server, None);
        let collection_id = lbc.borrow().buffer_collection_id();
        drop(lbc);
        let tok1 = tok1_client.into_proxy();

        let (tok2_client, tok2_server) =
            create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        tok1.duplicate(fsysmem2::BufferCollectionTokenDuplicateRequest {
            rights_attenuation_mask: Some(zx::Rights::SAME_RIGHTS),
            token_request: Some(tok2_server),
            ..Default::default()
        })
        .unwrap();
        tok1.sync().await.unwrap();

        let c_strong = bind_v2_token(&host_dyn, tok1.into_client_end().unwrap());
        let c_weak = bind_v2_token(&host_dyn, tok2_client);

        let (lt_client, lt_server) = zx::EventPair::create();
        c_strong
            .attach_lifetime_tracking(fsysmem2::BufferCollectionAttachLifetimeTrackingRequest {
                server_end: Some(lt_server),
                buffers_remaining: Some(0),
                ..Default::default()
            })
            .unwrap();

        c_weak.set_weak().unwrap();
        c_strong
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(basic_image_constraints(
                    1,
                    fimages2::PixelFormat::B8G8R8A8,
                    64,
                    64,
                )),
                ..Default::default()
            })
            .unwrap();
        c_weak
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(fsysmem2::BufferCollectionConstraints {
                    usage: Some(fsysmem2::BufferUsage {
                        cpu: Some(fsysmem2::CPU_USAGE_READ_OFTEN),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .unwrap();

        let r_strong = c_strong.wait_for_all_buffers_allocated().await.unwrap().expect("strong ok");
        let r_weak = c_weak.wait_for_all_buffers_allocated().await.unwrap().expect("weak ok");

        let strong_vmo = r_strong
            .buffer_collection_info
            .unwrap()
            .buffers
            .unwrap()
            .into_iter()
            .next()
            .unwrap()
            .vmo
            .unwrap();
        let weak_buf =
            r_weak.buffer_collection_info.unwrap().buffers.unwrap().into_iter().next().unwrap();
        let weak_vmo = weak_buf.vmo.expect("weak vmo present");
        let close_weak_asap = weak_buf.close_weak_asap.expect("close_weak_asap present");

        // Release strong collection and drop strong VMO -> `close_weak_asap` must signal
        // `ZX_EVENTPAIR_PEER_CLOSED`, while lifetime tracking stays open until `weak_vmo` closes!
        c_strong.release().unwrap();
        drop(c_strong);
        drop(strong_vmo);

        let sigs = fasync::OnSignals::new(&close_weak_asap, zx::Signals::EVENTPAIR_PEER_CLOSED)
            .await
            .unwrap();
        assert!(sigs.contains(zx::Signals::EVENTPAIR_PEER_CLOSED));

        // Lifetime tracking eventpair is NOT closed yet while weak_vmo is still open.
        assert_eq!(
            lt_client
                .wait_one(zx::Signals::EVENTPAIR_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST)
                .to_result(),
            Err(zx::Status::TIMED_OUT)
        );

        // Close weak VMO -> parent_vmo sees ZX_VMO_ZERO_CHILDREN -> lifetime tracking closes and
        // LogicalBufferCollection is reclaimed!
        drop(weak_vmo);
        drop(c_weak);
        let lt_sigs =
            fasync::OnSignals::new(&lt_client, zx::Signals::EVENTPAIR_PEER_CLOSED).await.unwrap();
        assert!(lt_sigs.contains(zx::Signals::EVENTPAIR_PEER_CLOSED));

        // Let the collection's final task drop and verify it was removed from `FakeSysmemHost`.
        let scope = fake_host.borrow().scope.to_handle();
        scope.on_no_tasks().await;
        assert!(!fake_host.borrow().collections.contains_key(&collection_id));
    }

    #[fuchsia::test]
    async fn max_allocation_size_limit_rejects_oversized_collection() {
        let fake_host = FakeSysmemHost::new();
        fake_host.borrow_mut().settings.max_allocation_size = 4096;
        let host_dyn = FakeSysmemHost::as_dyn(&fake_host);

        let (tok1_client, tok1_server) =
            create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        let _lbc = LogicalBufferCollection::create_v2(Rc::clone(&host_dyn), tok1_server, None);
        let tok1 = tok1_client.into_proxy();
        let (tok2_client, tok2_server) =
            create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        tok1.duplicate(fsysmem2::BufferCollectionTokenDuplicateRequest {
            rights_attenuation_mask: Some(zx::Rights::SAME_RIGHTS),
            token_request: Some(tok2_server),
            ..Default::default()
        })
        .unwrap();
        tok1.sync().await.unwrap();

        let c1 = bind_v2_token(&host_dyn, tok1.into_client_end().unwrap());
        let c2 = bind_v2_token(&host_dyn, tok2_client);

        c1.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(basic_image_constraints(1, fimages2::PixelFormat::B8G8R8A8, 64, 64)),
            ..Default::default()
        })
        .unwrap();
        // Queue `WaitForAllBuffersAllocated` after `SetConstraints` while c2 hasn't finished yet,
        // so c1 observes the exact domain error before root failure closes the channel.
        let wait_fut = c1.wait_for_all_buffers_allocated();
        c1.sync().await.unwrap();

        c2.set_constraints(Default::default()).unwrap();
        let res = wait_fut.await.unwrap();
        assert_eq!(res.unwrap_err(), fsysmem2::Error::ConstraintsIntersectionEmpty);
    }

    #[fuchsia::test]
    async fn secure_required_against_non_secure_collection_when_secure_mem_not_ready() {
        let fake_host = FakeSysmemHost::new();
        {
            let mut h = fake_host.borrow_mut();
            h.secure_mem_ready = false;
            h.was_secure_mem_ready = false;
        }
        let host_dyn = FakeSysmemHost::as_dyn(&fake_host);

        let (tok_client, tok_server) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        let lbc = LogicalBufferCollection::create_v2(Rc::clone(&host_dyn), tok_server, None);
        let c1 = bind_v2_token(&host_dyn, tok_client);

        c1.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(basic_image_constraints(1, fimages2::PixelFormat::B8G8R8A8, 64, 64)),
            ..Default::default()
        })
        .unwrap();
        let res = c1.wait_for_all_buffers_allocated().await.unwrap().expect("initial alloc");
        assert_eq!(res.buffer_collection_info.unwrap().buffers.unwrap().len(), 1);

        // `check_constraints_against_existing_settings` with `secure_required: true` on a System
        // RAM collection when `!is_secure_mem_ready()` must return `Ok(false)` without panicking.
        let secure_constraints = fsysmem2::BufferCollectionConstraints {
            usage: Some(fsysmem2::BufferUsage {
                video: Some(fsysmem2::VIDEO_USAGE_HW_DECODER),
                ..Default::default()
            }),
            buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                secure_required: Some(true),
                inaccessible_domain_supported: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(
            lbc.borrow_mut()
                .check_constraints_against_existing_settings(secure_constraints.clone()),
            Ok(false)
        );

        // Late `AttachToken` with `secure_required: true` on the same non-secure collection when
        // `!is_secure_mem_ready()` must fail cleanly with `ConstraintsIntersectionEmpty` without
        // panicking or failing `c1`.
        let (c_att1, c_att2) = attach_v2_pair(&host_dyn, &c1).await;
        c_att1
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(secure_constraints),
                ..Default::default()
            })
            .unwrap();
        let wait_att = c_att1.wait_for_all_buffers_allocated();
        c_att1.sync().await.unwrap();

        c_att2.set_constraints(Default::default()).unwrap();
        assert_eq!(
            wait_att.await.unwrap().unwrap_err(),
            fsysmem2::Error::ConstraintsIntersectionEmpty
        );
        c1.sync().await.unwrap();
    }

    #[fuchsia::test]
    async fn must_match_secure_vmo_against_non_secure_collection_when_secure_mem_not_ready() {
        let fake_host = FakeSysmemHost::new();
        let secure_heap = add_mock_secure_heap(
            &fake_host,
            "HEAP_TYPE.TEST_SECURE_MUST_MATCH_UNREADY",
            /*need_flush=*/ false,
            /*already_cleared=*/ true,
        );
        let host_dyn = FakeSysmemHost::as_dyn(&fake_host);

        // Allocate both a secure collection and a non-secure collection while `secure_mem_ready`
        // is true.
        let (sec_tok_client, sec_tok_server) =
            create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        let _lbc_sec =
            LogicalBufferCollection::create_v2(Rc::clone(&host_dyn), sec_tok_server, None);
        let c_sec = bind_v2_token(&host_dyn, sec_tok_client);
        c_sec
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(fsysmem2::BufferCollectionConstraints {
                    usage: Some(fsysmem2::BufferUsage {
                        video: Some(fsysmem2::VIDEO_USAGE_HW_DECODER),
                        ..Default::default()
                    }),
                    min_buffer_count: Some(1),
                    buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                        min_size_bytes: Some(4096),
                        secure_required: Some(true),
                        inaccessible_domain_supported: Some(true),
                        permitted_heaps: Some(vec![secure_heap]),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .unwrap();
        let sec_bci = c_sec
            .wait_for_all_buffers_allocated()
            .await
            .unwrap()
            .expect("secure alloc ok")
            .buffer_collection_info
            .unwrap();
        let secure_vmo = sec_bci.buffers.as_ref().unwrap()[0]
            .vmo
            .as_ref()
            .unwrap()
            .duplicate_handle(zx::Rights::SAME_RIGHTS)
            .unwrap();

        let (tok_client, tok_server) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        let _lbc_non_sec =
            LogicalBufferCollection::create_v2(Rc::clone(&host_dyn), tok_server, None);
        let c_non_sec = bind_v2_token(&host_dyn, tok_client);
        c_non_sec
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(basic_image_constraints(
                    1,
                    fimages2::PixelFormat::B8G8R8A8,
                    64,
                    64,
                )),
                ..Default::default()
            })
            .unwrap();
        let _ =
            c_non_sec.wait_for_all_buffers_allocated().await.unwrap().expect("non-secure alloc");

        // Model `UnregisterSecureMem()` (`!is_secure_mem_ready()`).
        fake_host.borrow_mut().secure_mem_ready = false;

        // Attach a token to the non-secure collection with non-secure constraints and
        // `must_match_vmo` pointing to the secure VMO. This specifically exercises the
        // `must_match_settings` arm of `any_entry_requires_secure()` and must fail cleanly with
        // `ConstraintsIntersectionEmpty` without hitting the `is_secure_mem_ready()` assert or
        // failing `c_non_sec`.
        let (c_att1, c_att2) = attach_v2_pair(&host_dyn, &c_non_sec).await;
        c_att1
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(fsysmem2::BufferCollectionConstraints {
                    usage: Some(fsysmem2::BufferUsage {
                        cpu: Some(fsysmem2::CPU_USAGE_READ),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                must_match_vmo: Some(secure_vmo),
                ..Default::default()
            })
            .unwrap();
        let wait_att = c_att1.wait_for_all_buffers_allocated();
        c_att1.sync().await.unwrap();
        c_att2.set_constraints(Default::default()).unwrap();
        assert_eq!(
            wait_att.await.unwrap().unwrap_err(),
            fsysmem2::Error::ConstraintsIntersectionEmpty
        );
        c_non_sec.sync().await.unwrap();
    }

    #[fuchsia::test]
    async fn secure_collection_after_secure_mem_unready_fails_get_vmo_info_and_attach_token() {
        let fake_host = FakeSysmemHost::new();
        let secure_heap = add_mock_secure_heap(
            &fake_host,
            "HEAP_TYPE.TEST_SECURE_UNREADY",
            /*need_flush=*/ false,
            /*already_cleared=*/ true,
        );
        let host_dyn = FakeSysmemHost::as_dyn(&fake_host);

        let secure_constraints = fsysmem2::BufferCollectionConstraints {
            usage: Some(fsysmem2::BufferUsage {
                video: Some(fsysmem2::VIDEO_USAGE_HW_DECODER),
                ..Default::default()
            }),
            min_buffer_count: Some(1),
            buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                min_size_bytes: Some(4096),
                secure_required: Some(true),
                inaccessible_domain_supported: Some(true),
                permitted_heaps: Some(vec![secure_heap]),
                ..Default::default()
            }),
            ..Default::default()
        };
        // Passive constraints that don't themselves require secure memory.
        let passive_constraints = fsysmem2::BufferCollectionConstraints::default();

        let (tok_client, tok_server) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        let lbc = LogicalBufferCollection::create_v2(Rc::clone(&host_dyn), tok_server, None);
        let c1 = bind_v2_token(&host_dyn, tok_client);
        c1.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(secure_constraints.clone()),
            ..Default::default()
        })
        .unwrap();
        let res = c1.wait_for_all_buffers_allocated().await.unwrap().expect("secure alloc ok");
        let bci = res.buffer_collection_info.unwrap();
        assert_eq!(
            bci.settings.as_ref().unwrap().buffer_settings.as_ref().unwrap().is_secure,
            Some(true),
            "collection must be secure for this test to be meaningful"
        );
        let vmo_before = bci.buffers.as_ref().unwrap()[0]
            .vmo
            .as_ref()
            .unwrap()
            .duplicate_handle(zx::Rights::SAME_RIGHTS)
            .unwrap();
        let vmo_after = bci.buffers.as_ref().unwrap()[0]
            .vmo
            .as_ref()
            .unwrap()
            .duplicate_handle(zx::Rights::SAME_RIGHTS)
            .unwrap();

        let (alloc_client, alloc_server) = create_endpoints::<fsysmem2::AllocatorMarker>();
        crate::allocator::create_owned_v2(Rc::clone(&host_dyn), alloc_server, None);
        let allocator = alloc_client.into_proxy();

        // While secure memory is ready, GetVmoInfo constraint checks work normally (both via
        // `Allocator.GetVmoInfo` FIDL and directly).
        let vmo_info = allocator
            .get_vmo_info(fsysmem2::AllocatorGetVmoInfoRequest {
                vmo: Some(vmo_before),
                constraints_to_check: Some(secure_constraints.clone()),
                ..Default::default()
            })
            .await
            .unwrap()
            .expect("GetVmoInfo ok while secure_mem_ready");
        assert_eq!(vmo_info.constraints_ok, Some(true));
        assert_eq!(
            lbc.borrow_mut()
                .check_constraints_against_existing_settings(secure_constraints.clone()),
            Ok(true)
        );
        assert_eq!(
            lbc.borrow_mut()
                .check_constraints_against_existing_settings(passive_constraints.clone()),
            Ok(true)
        );

        // Model a clean `UnregisterSecureMem()`: secure memory was ready, but no longer is, and
        // the already-allocated secure collection stays alive.
        fake_host.borrow_mut().secure_mem_ready = false;

        let err = allocator
            .get_vmo_info(fsysmem2::AllocatorGetVmoInfoRequest {
                vmo: Some(vmo_after),
                constraints_to_check: Some(secure_constraints.clone()),
                ..Default::default()
            })
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(err, fsysmem2::Error::Unspecified);
        assert_eq!(
            lbc.borrow_mut()
                .check_constraints_against_existing_settings(secure_constraints.clone()),
            Err(fsysmem2::Error::Unspecified)
        );
        assert_eq!(
            lbc.borrow_mut().check_constraints_against_existing_settings(passive_constraints),
            Err(fsysmem2::Error::Unspecified)
        );

        // Late `AttachToken` allocation against the secure collection must fail cleanly with
        // `Unspecified` without failing `c1`.
        let (c_att1, c_att2) = attach_v2_pair(&host_dyn, &c1).await;
        c_att1
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(secure_constraints),
                ..Default::default()
            })
            .unwrap();
        // Queue `WaitForAllBuffersAllocated` before the last attached participant sets
        // constraints (triggering late allocation), so `c_att1` observes the domain error before
        // failure closes the channel.
        let wait_att = c_att1.wait_for_all_buffers_allocated();
        c_att1.sync().await.unwrap();
        c_att2.set_constraints(Default::default()).unwrap();
        assert_eq!(wait_att.await.unwrap().unwrap_err(), fsysmem2::Error::Unspecified);
        c1.sync().await.unwrap();
    }

    #[fuchsia::test]
    async fn must_match_vmo_secure_after_secure_mem_unready_fails_with_unspecified() {
        let fake_host = FakeSysmemHost::new();
        let secure_heap = add_mock_secure_heap(
            &fake_host,
            "HEAP_TYPE.TEST_SECURE_MUST_MATCH_UNSPECIFIED",
            /*need_flush=*/ false,
            /*already_cleared=*/ true,
        );
        let host_dyn = FakeSysmemHost::as_dyn(&fake_host);

        let (tok1_client, tok1_server) =
            create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        let _lbc1 = LogicalBufferCollection::create_v2(Rc::clone(&host_dyn), tok1_server, None);
        let c1 = bind_v2_token(&host_dyn, tok1_client);
        c1.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(fsysmem2::BufferCollectionConstraints {
                usage: Some(fsysmem2::BufferUsage {
                    video: Some(fsysmem2::VIDEO_USAGE_HW_DECODER),
                    ..Default::default()
                }),
                min_buffer_count: Some(1),
                buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                    min_size_bytes: Some(4096),
                    secure_required: Some(true),
                    inaccessible_domain_supported: Some(true),
                    permitted_heaps: Some(vec![secure_heap]),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        })
        .unwrap();
        let bci1 = c1
            .wait_for_all_buffers_allocated()
            .await
            .unwrap()
            .expect("secure alloc ok")
            .buffer_collection_info
            .unwrap();
        assert_eq!(
            bci1.settings.as_ref().unwrap().buffer_settings.as_ref().unwrap().is_secure,
            Some(true),
            "collection must be secure for this test to be meaningful"
        );
        let secure_vmo = bci1.buffers.as_ref().unwrap()[0]
            .vmo
            .as_ref()
            .unwrap()
            .duplicate_handle(zx::Rights::SAME_RIGHTS)
            .unwrap();

        // Model a clean `UnregisterSecureMem()` (`!is_secure_mem_ready() && was_secure_mem_ready()`).
        fake_host.borrow_mut().secure_mem_ready = false;

        // A separate collection referencing the secure VMO via `must_match_vmo` with unset
        // `secure_required` relies on the `must_match_settings` arm of
        // `any_entry_requires_secure()` in `try_allocate()` to fail with `Unspecified` instead of
        // hitting the `is_secure_mem_ready()` debug_assert in `combine_constraints()`.
        let (tok2a_client, tok2a_server) =
            create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        let _lbc2 = LogicalBufferCollection::create_v2(Rc::clone(&host_dyn), tok2a_server, None);
        let tok2a = tok2a_client.into_proxy();
        let (tok2b_client, tok2b_server) =
            create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        tok2a
            .duplicate(fsysmem2::BufferCollectionTokenDuplicateRequest {
                rights_attenuation_mask: Some(zx::Rights::SAME_RIGHTS),
                token_request: Some(tok2b_server),
                ..Default::default()
            })
            .unwrap();
        tok2a.sync().await.unwrap();
        let c2a = bind_v2_token(&host_dyn, tok2a.into_client_end().unwrap());
        let c2b = bind_v2_token(&host_dyn, tok2b_client);

        c2a.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(fsysmem2::BufferCollectionConstraints {
                usage: Some(fsysmem2::BufferUsage {
                    video: Some(fsysmem2::VIDEO_USAGE_HW_DECODER),
                    ..Default::default()
                }),
                min_buffer_count: Some(1),
                buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                    inaccessible_domain_supported: Some(true),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            must_match_vmo: Some(secure_vmo),
            ..Default::default()
        })
        .unwrap();
        // Queue `WaitForAllBuffersAllocated` before `c2b` triggers `try_allocate()` failure so
        // `c2a` observes the domain error before channel closure.
        let wait_c2 = c2a.wait_for_all_buffers_allocated();
        c2a.sync().await.unwrap();
        c2b.set_constraints(Default::default()).unwrap();
        assert_eq!(wait_c2.await.unwrap().unwrap_err(), fsysmem2::Error::Unspecified);
        c1.sync().await.unwrap();
    }

    #[fuchsia::test]
    async fn empty_constraints_list_with_attached_token_fails_cleanly() {
        let fake_host = FakeSysmemHost::new();
        let host_dyn = FakeSysmemHost::as_dyn(&fake_host);

        let (tok_client, tok_server) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        let _lbc = LogicalBufferCollection::create_v2(Rc::clone(&host_dyn), tok_server, None);
        let c1 = bind_v2_token(&host_dyn, tok_client);

        // Attach and bind a late child token so `root.connected_client_count` stays > 0 after
        // `c1` calls `Release()` and closes without ever calling `SetConstraints()`.
        let c_att = attach_v2_collection(&host_dyn, &c1).await;
        c_att
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(fsysmem2::BufferCollectionConstraints {
                    usage: Some(fsysmem2::BufferUsage {
                        cpu: Some(fsysmem2::CPU_USAGE_READ),
                        ..Default::default()
                    }),
                    min_buffer_count: Some(1),
                    buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                        min_size_bytes: Some(4096),
                        cpu_domain_supported: Some(true),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .unwrap();
        c_att.sync().await.unwrap();
        let wait_att = c_att.wait_for_all_buffers_allocated();

        // Releasing and dropping `c1` without `SetConstraints()` turns the root into an
        // `OrphanedNode` with `buffer_collection_constraints() == None`, producing an empty
        // `constraints_list` in `try_allocate`. Must fail cleanly with
        // `ConstraintsIntersectionEmpty` instead of hitting a debug assert.
        c1.release().unwrap();
        drop(c1);

        let res = wait_att.await.unwrap();
        assert_eq!(res.unwrap_err(), fsysmem2::Error::ConstraintsIntersectionEmpty);
    }

    #[fuchsia::test]
    fn should_cache_clean_parent_vmo_truth_table() {
        // (need_clear, need_flush, already_cleared, expected)
        const CASES: [(bool, bool, bool, bool); 8] = [
            (false, false, false, false),
            (false, false, true, false),
            (false, true, false, true),
            (false, true, true, true),
            (true, false, false, true),
            // Regression case: a secure allocator that already cleared the buffer and doesn't
            // need a flush must NOT get an REE `ZX_VMO_OP_CACHE_CLEAN`.
            (true, false, true, false),
            (true, true, false, true),
            (true, true, true, true),
        ];
        for (need_clear, need_flush, already_cleared, expected) in CASES {
            assert_eq!(
                should_cache_clean_parent_vmo(need_clear, need_flush, already_cleared),
                expected,
                "need_clear={need_clear} need_flush={need_flush} already_cleared={already_cleared}"
            );
        }
    }

    #[fuchsia::test]
    async fn create_logical_buffer_cache_clean_for_parent_vmo() {
        // Test the skip case (`need_clear && already_cleared && !need_flush`) alongside positive
        // controls for both true arms of `should_cache_clean_parent_vmo()`.
        for (heap_type, need_flush, already_cleared, expected_count, msg) in [
            (
                "HEAP_TYPE.TEST_SECURE_NO_FLUSH",
                /*need_flush=*/ false,
                /*already_cleared=*/ true,
                0,
                "create_logical_buffer must skip REE CACHE_CLEAN when need_clear && already_cleared && !need_flush",
            ),
            (
                "HEAP_TYPE.TEST_SECURE_NEED_FLUSH",
                /*need_flush=*/ true,
                /*already_cleared=*/ true,
                1,
                "create_logical_buffer must issue REE CACHE_CLEAN when need_flush is true",
            ),
            (
                "HEAP_TYPE.TEST_SECURE_NOT_CLEARED",
                /*need_flush=*/ false,
                /*already_cleared=*/ false,
                1,
                "create_logical_buffer must issue REE CACHE_CLEAN when need_clear && !already_cleared",
            ),
        ] {
            let fake_host = FakeSysmemHost::new();
            let secure_heap =
                add_mock_secure_heap(&fake_host, heap_type, need_flush, already_cleared);
            let host_dyn = FakeSysmemHost::as_dyn(&fake_host);

            let (tok_client, tok_server) =
                create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
            let _lbc = LogicalBufferCollection::create_v2(Rc::clone(&host_dyn), tok_server, None);
            let c1 = bind_v2_token(&host_dyn, tok_client);

            TEST_CREATE_LOGICAL_BUFFER_CACHE_CLEAN_COUNT.with(|c| c.set(0));
            c1.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(fsysmem2::BufferCollectionConstraints {
                    usage: Some(fsysmem2::BufferUsage {
                        video: Some(fsysmem2::VIDEO_USAGE_HW_DECODER),
                        ..Default::default()
                    }),
                    min_buffer_count: Some(1),
                    buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                        min_size_bytes: Some(4096),
                        secure_required: Some(true),
                        inaccessible_domain_supported: Some(true),
                        permitted_heaps: Some(vec![secure_heap]),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .unwrap();
            let resp = c1.wait_for_all_buffers_allocated().await.unwrap().expect("secure alloc ok");
            assert_eq!(resp.buffer_collection_info.unwrap().buffers.unwrap().len(), 1);
            assert_eq!(
                TEST_CREATE_LOGICAL_BUFFER_CACHE_CLEAN_COUNT.with(|c| c.get()),
                expected_count,
                "{msg}"
            );
        }
    }

    #[fuchsia::test]
    async fn attach_token_and_must_match_vmo_with_padding_succeeds() {
        let fake_host = FakeSysmemHost::new();
        let host_dyn = FakeSysmemHost::as_dyn(&fake_host);

        let padded_constraints = |pad_block: Option<fmath::SizeU>, pad_beyond: Option<u64>| {
            fsysmem2::BufferCollectionConstraints {
                usage: Some(fsysmem2::BufferUsage {
                    cpu: Some(fsysmem2::CPU_USAGE_READ | fsysmem2::CPU_USAGE_WRITE),
                    ..Default::default()
                }),
                min_buffer_count: Some(1),
                buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                    cpu_domain_supported: Some(true),
                    ..Default::default()
                }),
                image_format_constraints: Some(vec![fsysmem2::ImageFormatConstraints {
                    pixel_format: Some(fimages2::PixelFormat::R8G8B8A8),
                    color_spaces: Some(vec![fimages2::ColorSpace::Srgb]),
                    // Non-block-aligned height (33 rows @ 512 bytes/row = 16,896 bytes) ensures
                    // `pad_for_block_size(16, 16)` actually adds trailing block-row padding beyond
                    // normal page rounding (33 -> 48 rows = 24,576 bytes > 20,480).
                    min_size: Some(fmath::SizeU { width: 128, height: 33 }),
                    max_size: Some(fmath::SizeU { width: 256, height: 256 }),
                    pad_for_block_size: pad_block,
                    pad_beyond_image_size_bytes: pad_beyond,
                    ..Default::default()
                }]),
                ..Default::default()
            }
        };

        let page_size = u64::from(zx::system_get_page_size());
        for (label, pad_block, pad_beyond) in [
            ("pad_for_block_size", Some(fmath::SizeU { width: 16, height: 16 }), None),
            ("pad_beyond_image_size_bytes", None, Some(8192)),
        ] {
            let (tok_client, tok_server) =
                create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
            let lbc = LogicalBufferCollection::create_v2(Rc::clone(&host_dyn), tok_server, None);
            let c1 = bind_v2_token(&host_dyn, tok_client);

            c1.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(padded_constraints(pad_block, pad_beyond)),
                ..Default::default()
            })
            .unwrap();
            let bci1 = c1
                .wait_for_all_buffers_allocated()
                .await
                .unwrap()
                .expect(label)
                .buffer_collection_info
                .unwrap();
            let bs1 = bci1.settings.as_ref().unwrap().buffer_settings.as_ref().unwrap();
            let unpadded_vmo_size = bs1.size_bytes.unwrap().next_multiple_of(page_size);
            assert!(
                bs1.raw_vmo_size.unwrap() > unpadded_vmo_size,
                "{label}: expected raw_vmo_size ({}) > unpadded page-rounded size_bytes ({})",
                bs1.raw_vmo_size.unwrap(),
                unpadded_vmo_size
            );
            let vmo1 = bci1.buffers.as_ref().unwrap()[0]
                .vmo
                .as_ref()
                .unwrap()
                .duplicate_handle(zx::Rights::SAME_RIGHTS)
                .unwrap();

            // 1. `AttachToken()` late logical allocation against the padded collection must
            //    succeed (previously failed because `get_existing_constraints` capped
            //    `max_size_bytes` at `size_bytes` instead of `raw_vmo_size`).
            let c_att = attach_v2_collection(&host_dyn, &c1).await;
            c_att
                .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                    constraints: Some(padded_constraints(pad_block, pad_beyond)),
                    ..Default::default()
                })
                .unwrap();
            let _ = c_att.wait_for_all_buffers_allocated().await.unwrap().expect(label);

            // 2. `GetVmoInfo` (`check_constraints_against_existing_settings`) must also accept
            //    compatible constraints against the padded collection.
            assert!(
                lbc.borrow_mut()
                    .check_constraints_against_existing_settings(padded_constraints(
                        pad_block, pad_beyond
                    ))
                    .unwrap(),
                "{label}: GetVmoInfo constraints check should succeed"
            );

            // 3. A new collection specifying `must_match_vmo` pointing to `vmo1` must succeed.
            let (tok2_client, tok2_server) =
                create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
            let _lbc2 = LogicalBufferCollection::create_v2(Rc::clone(&host_dyn), tok2_server, None);
            let c2 = bind_v2_token(&host_dyn, tok2_client);
            c2.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(padded_constraints(pad_block, pad_beyond)),
                must_match_vmo: Some(vmo1),
                ..Default::default()
            })
            .unwrap();
            let bci2 = c2
                .wait_for_all_buffers_allocated()
                .await
                .unwrap()
                .expect(label)
                .buffer_collection_info
                .unwrap();
            assert_eq!(bci2.settings, bci1.settings, "{label}: must_match_vmo settings must match");
        }
    }

    #[fuchsia::test]
    async fn must_match_vmo_rejects_size_growth_within_raw_vmo_size() {
        let fake_host = FakeSysmemHost::new();
        let host_dyn = FakeSysmemHost::as_dyn(&fake_host);

        // Allocate a non-page-aligned collection (`size_bytes = 3000 < raw_vmo_size = page_size`)
        // so that `get_existing_constraints`'s `max_size_bytes = raw_vmo_size` alone would allow a
        // slightly larger `size_bytes`, specifically exercising the exact `must_match_settings`
        // equality check in `try_allocate` and `try_late_logical_allocation`.
        let (tok1_client, tok1_server) =
            create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        let _lbc1 = LogicalBufferCollection::create_v2(Rc::clone(&host_dyn), tok1_server, None);
        let c1 = bind_v2_token(&host_dyn, tok1_client);
        c1.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(fsysmem2::BufferCollectionConstraints {
                usage: Some(fsysmem2::BufferUsage {
                    cpu: Some(fsysmem2::CPU_USAGE_READ),
                    ..Default::default()
                }),
                min_buffer_count: Some(1),
                buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                    min_size_bytes: Some(3000),
                    cpu_domain_supported: Some(true),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        })
        .unwrap();
        let bci1 = c1
            .wait_for_all_buffers_allocated()
            .await
            .unwrap()
            .expect("initial alloc")
            .buffer_collection_info
            .unwrap();
        let bs1 = bci1.settings.as_ref().unwrap().buffer_settings.as_ref().unwrap();
        let orig_size = bs1.size_bytes.unwrap();
        let raw_vmo_size = bs1.raw_vmo_size.unwrap();
        assert_eq!(orig_size, 3000);
        assert!(raw_vmo_size > orig_size);
        let vmo1_a = bci1.buffers.as_ref().unwrap()[0]
            .vmo
            .as_ref()
            .unwrap()
            .duplicate_handle(zx::Rights::SAME_RIGHTS)
            .unwrap();
        let vmo1_b = bci1.buffers.as_ref().unwrap()[0]
            .vmo
            .as_ref()
            .unwrap()
            .duplicate_handle(zx::Rights::SAME_RIGHTS)
            .unwrap();

        let larger_size = orig_size + 500;
        assert!(larger_size <= raw_vmo_size);

        // 1. Initial allocation (2 participants so participant A can legitimately queue
        //    `WaitForAllBuffersAllocated` before participant B triggers allocation failure) with
        //    `must_match_vmo` and `min_size_bytes` strictly inside `(orig_size, raw_vmo_size]`
        //    must fail because the resulting `size_bytes` would grow past `must_match_vmo`'s
        //    `size_bytes`.
        let (tok2a_client, tok2a_server) =
            create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        let _lbc2 = LogicalBufferCollection::create_v2(Rc::clone(&host_dyn), tok2a_server, None);
        let tok2a = tok2a_client.into_proxy();
        let (tok2b_client, tok2b_server) =
            create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        tok2a
            .duplicate(fsysmem2::BufferCollectionTokenDuplicateRequest {
                rights_attenuation_mask: Some(zx::Rights::SAME_RIGHTS),
                token_request: Some(tok2b_server),
                ..Default::default()
            })
            .unwrap();
        tok2a.sync().await.unwrap();
        let c2a = bind_v2_token(&host_dyn, tok2a.into_client_end().unwrap());
        let c2b = bind_v2_token(&host_dyn, tok2b_client);

        c2a.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(fsysmem2::BufferCollectionConstraints {
                usage: Some(fsysmem2::BufferUsage {
                    cpu: Some(fsysmem2::CPU_USAGE_READ),
                    ..Default::default()
                }),
                min_buffer_count: Some(1),
                buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                    min_size_bytes: Some(larger_size),
                    cpu_domain_supported: Some(true),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            must_match_vmo: Some(vmo1_a),
            ..Default::default()
        })
        .unwrap();
        let wait_c2 = c2a.wait_for_all_buffers_allocated();
        c2a.sync().await.unwrap();
        c2b.set_constraints(Default::default()).unwrap();
        assert_eq!(
            wait_c2.await.unwrap().unwrap_err(),
            fsysmem2::Error::ConstraintsIntersectionEmpty
        );

        // 2. Late `AttachToken` allocation with `must_match_vmo` pointing to `vmo1` against a
        //    collection whose `size_bytes` is `larger_size` (same `raw_vmo_size`) must also fail
        //    without failing `c3`.
        let (tok3_client, tok3_server) =
            create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        let _lbc3 = LogicalBufferCollection::create_v2(Rc::clone(&host_dyn), tok3_server, None);
        let c3 = bind_v2_token(&host_dyn, tok3_client);
        c3.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(fsysmem2::BufferCollectionConstraints {
                usage: Some(fsysmem2::BufferUsage {
                    cpu: Some(fsysmem2::CPU_USAGE_READ),
                    ..Default::default()
                }),
                min_buffer_count: Some(1),
                buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                    min_size_bytes: Some(larger_size),
                    cpu_domain_supported: Some(true),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        })
        .unwrap();
        let bci3 = c3
            .wait_for_all_buffers_allocated()
            .await
            .unwrap()
            .expect("c3 alloc")
            .buffer_collection_info
            .unwrap();
        let bs3 = bci3.settings.as_ref().unwrap().buffer_settings.as_ref().unwrap();
        assert_eq!(bs3.size_bytes, Some(larger_size));
        assert_eq!(bs3.raw_vmo_size, Some(raw_vmo_size));

        let (c3_att1, c3_att2) = attach_v2_pair(&host_dyn, &c3).await;

        c3_att1
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(fsysmem2::BufferCollectionConstraints {
                    usage: Some(fsysmem2::BufferUsage {
                        cpu: Some(fsysmem2::CPU_USAGE_READ),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                must_match_vmo: Some(vmo1_b),
                ..Default::default()
            })
            .unwrap();
        let wait_att = c3_att1.wait_for_all_buffers_allocated();
        c3_att1.sync().await.unwrap();
        c3_att2.set_constraints(Default::default()).unwrap();
        assert_eq!(
            wait_att.await.unwrap().unwrap_err(),
            fsysmem2::Error::ConstraintsIntersectionEmpty
        );
        // `c3` remains healthy.
        c3.sync().await.unwrap();
    }

    #[fuchsia::test]
    async fn attach_token_and_get_vmo_info_with_non_dominating_required_max_size_list() {
        let fake_host = FakeSysmemHost::new();
        let host_dyn = FakeSysmemHost::as_dyn(&fake_host);

        let req_constraints = |sizes: Vec<fmath::SizeU>| fsysmem2::BufferCollectionConstraints {
            usage: Some(fsysmem2::BufferUsage {
                cpu: Some(fsysmem2::CPU_USAGE_READ),
                ..Default::default()
            }),
            min_buffer_count: Some(1),
            buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                cpu_domain_supported: Some(true),
                ..Default::default()
            }),
            image_format_constraints: Some(vec![fsysmem2::ImageFormatConstraints {
                pixel_format: Some(fimages2::PixelFormat::R8G8B8A8),
                color_spaces: Some(vec![fimages2::ColorSpace::Srgb]),
                required_max_size_list: Some(sizes),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let both = || {
            vec![fmath::SizeU { width: 100, height: 200 }, fmath::SizeU { width: 200, height: 100 }]
        };
        let reversed = || {
            vec![fmath::SizeU { width: 200, height: 100 }, fmath::SizeU { width: 100, height: 200 }]
        };
        let subset = || vec![fmath::SizeU { width: 200, height: 100 }];

        let (tok_client, tok_server) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        let lbc = LogicalBufferCollection::create_v2(Rc::clone(&host_dyn), tok_server, None);
        let c1 = bind_v2_token(&host_dyn, tok_client);
        c1.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(req_constraints(both())),
            ..Default::default()
        })
        .unwrap();
        let alloc1 = c1.wait_for_all_buffers_allocated().await.unwrap().expect("initial alloc");
        let vmo1 = alloc1.buffer_collection_info.unwrap().buffers.unwrap()[0]
            .vmo
            .as_ref()
            .unwrap()
            .duplicate_handle(zx::Rights::SAME_RIGHTS)
            .unwrap();

        // `GetVmoInfo` must succeed for identical, reversed, and compatible subset lists.
        assert!(
            lbc.borrow_mut()
                .check_constraints_against_existing_settings(req_constraints(both()))
                .unwrap()
        );
        assert!(
            lbc.borrow_mut()
                .check_constraints_against_existing_settings(req_constraints(reversed()))
                .unwrap()
        );
        assert!(
            lbc.borrow_mut()
                .check_constraints_against_existing_settings(req_constraints(subset()))
                .unwrap()
        );

        // `AttachToken` late logical allocation must succeed for a compatible subset list.
        let c_att = attach_v2_collection(&host_dyn, &c1).await;
        c_att
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(req_constraints(subset())),
                ..Default::default()
            })
            .unwrap();
        let _ = c_att.wait_for_all_buffers_allocated().await.unwrap().expect("late attach ok");

        // `must_match_vmo` with a compatible subset list must also succeed even though
        // `augment_constraints_list` appends `must_match_settings` after participant entries.
        let (tok2_client, tok2_server) =
            create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        let _lbc2 = LogicalBufferCollection::create_v2(Rc::clone(&host_dyn), tok2_server, None);
        let c2 = bind_v2_token(&host_dyn, tok2_client);
        c2.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(req_constraints(subset())),
            must_match_vmo: Some(vmo1),
            ..Default::default()
        })
        .unwrap();
        let _ = c2.wait_for_all_buffers_allocated().await.unwrap().expect("must_match_vmo ok");
    }

    #[fuchsia::test]
    async fn check_constraints_against_existing_settings_validates_settings_and_ignores_counts() {
        let fake_host = FakeSysmemHost::new();
        let host_dyn = FakeSysmemHost::as_dyn(&fake_host);

        // Allocate a non-contiguous CPU-domain raw buffer (4096 bytes, no image format).
        let (tok_client, tok_server) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        let lbc = LogicalBufferCollection::create_v2(Rc::clone(&host_dyn), tok_server, None);
        let c1 = bind_v2_token(&host_dyn, tok_client);
        c1.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(fsysmem2::BufferCollectionConstraints {
                usage: Some(fsysmem2::BufferUsage {
                    cpu: Some(fsysmem2::CPU_USAGE_READ),
                    ..Default::default()
                }),
                min_buffer_count: Some(2),
                buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                    min_size_bytes: Some(4096),
                    cpu_domain_supported: Some(true),
                    ram_domain_supported: Some(false),
                    inaccessible_domain_supported: Some(false),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        })
        .unwrap();
        let _ = c1.wait_for_all_buffers_allocated().await.unwrap().expect("raw alloc");

        // 1. Compatible constraints with huge/zero buffer counts must succeed (counts ignored).
        assert!(
            lbc.borrow_mut()
                .check_constraints_against_existing_settings(
                    fsysmem2::BufferCollectionConstraints {
                        usage: Some(fsysmem2::BufferUsage {
                            cpu: Some(fsysmem2::CPU_USAGE_READ),
                            ..Default::default()
                        }),
                        min_buffer_count: Some(99),
                        min_buffer_count_for_camping: Some(50),
                        min_buffer_count_for_dedicated_slack: Some(20),
                        min_buffer_count_for_shared_slack: Some(20),
                        max_buffer_count: Some(0),
                        buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                            min_size_bytes: Some(1024),
                            cpu_domain_supported: Some(true),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }
                )
                .unwrap()
        );

        // 2. Passive `NONE_USAGE` and empty `BufferCollectionConstraints::default()` must succeed.
        assert!(
            lbc.borrow_mut()
                .check_constraints_against_existing_settings(
                    fsysmem2::BufferCollectionConstraints {
                        usage: Some(fsysmem2::BufferUsage {
                            none: Some(fsysmem2::NONE_USAGE),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }
                )
                .unwrap()
        );
        assert!(
            lbc.borrow_mut()
                .check_constraints_against_existing_settings(Default::default())
                .unwrap()
        );

        // 3. Invalid buffer-count-only constraints (omitting `usage`) must be rejected.
        assert!(
            !lbc.borrow_mut()
                .check_constraints_against_existing_settings(
                    fsysmem2::BufferCollectionConstraints {
                        min_buffer_count: Some(1),
                        ..Default::default()
                    }
                )
                .unwrap()
        );

        // 4. Incompatible coherency domain (`Ram` only vs allocated `Cpu`) must be rejected.
        assert!(
            !lbc.borrow_mut()
                .check_constraints_against_existing_settings(
                    fsysmem2::BufferCollectionConstraints {
                        usage: Some(fsysmem2::BufferUsage {
                            vulkan: Some(fsysmem2::VULKAN_BUFFER_USAGE_TRANSFER_SRC),
                            ..Default::default()
                        }),
                        buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                            cpu_domain_supported: Some(false),
                            ram_domain_supported: Some(true),
                            inaccessible_domain_supported: Some(false),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }
                )
                .unwrap()
        );

        // 5. `physically_contiguous_required: true` on non-contiguous VMO must be rejected.
        assert!(
            !lbc.borrow_mut()
                .check_constraints_against_existing_settings(
                    fsysmem2::BufferCollectionConstraints {
                        usage: Some(fsysmem2::BufferUsage {
                            cpu: Some(fsysmem2::CPU_USAGE_READ),
                            ..Default::default()
                        }),
                        buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                            physically_contiguous_required: Some(true),
                            cpu_domain_supported: Some(true),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }
                )
                .unwrap()
        );

        // 6. Image format constraints against a raw buffer collection must be rejected.
        assert!(
            !lbc.borrow_mut()
                .check_constraints_against_existing_settings(
                    fsysmem2::BufferCollectionConstraints {
                        usage: Some(fsysmem2::BufferUsage {
                            cpu: Some(fsysmem2::CPU_USAGE_READ),
                            ..Default::default()
                        }),
                        image_format_constraints: Some(vec![fsysmem2::ImageFormatConstraints {
                            pixel_format: Some(fimages2::PixelFormat::R8G8B8A8),
                            color_spaces: Some(vec![fimages2::ColorSpace::Srgb]),
                            min_size: Some(fmath::SizeU { width: 16, height: 16 }),
                            ..Default::default()
                        }]),
                        ..Default::default()
                    }
                )
                .unwrap()
        );

        // 7. Oversized image constraints against an image collection must be rejected — both when
        //    failing `generate_unpopulated_buffer_collection_info()` (`64x64`, > `raw_vmo_size`)
        //    and when growing within `(size_bytes, raw_vmo_size]` (`24x24`, caught by exact
        //    `SingleBufferSettings` equality).
        let (tok2_client, tok2_server) =
            create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        let lbc_img = LogicalBufferCollection::create_v2(Rc::clone(&host_dyn), tok2_server, None);
        let c_img = bind_v2_token(&host_dyn, tok2_client);
        c_img
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(fsysmem2::BufferCollectionConstraints {
                    usage: Some(fsysmem2::BufferUsage {
                        cpu: Some(fsysmem2::CPU_USAGE_READ),
                        ..Default::default()
                    }),
                    min_buffer_count: Some(1),
                    buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                        cpu_domain_supported: Some(true),
                        ..Default::default()
                    }),
                    image_format_constraints: Some(vec![fsysmem2::ImageFormatConstraints {
                        pixel_format: Some(fimages2::PixelFormat::R8G8B8A8),
                        color_spaces: Some(vec![fimages2::ColorSpace::Srgb]),
                        min_size: Some(fmath::SizeU { width: 16, height: 16 }),
                        max_size: Some(fmath::SizeU { width: 128, height: 128 }),
                        ..Default::default()
                    }]),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .unwrap();
        let _ = c_img.wait_for_all_buffers_allocated().await.unwrap().expect("img alloc");

        // `64x64` passes `combine_constraints()` (`<= 128x128`) and fails in
        // `generate_unpopulated_buffer_collection_info()` (`16384 > raw_vmo_size = 4096`).
        assert!(
            !lbc_img
                .borrow_mut()
                .check_constraints_against_existing_settings(
                    fsysmem2::BufferCollectionConstraints {
                        usage: Some(fsysmem2::BufferUsage {
                            cpu: Some(fsysmem2::CPU_USAGE_READ),
                            ..Default::default()
                        }),
                        image_format_constraints: Some(vec![fsysmem2::ImageFormatConstraints {
                            pixel_format: Some(fimages2::PixelFormat::R8G8B8A8),
                            color_spaces: Some(vec![fimages2::ColorSpace::Srgb]),
                            min_size: Some(fmath::SizeU { width: 64, height: 64 }),
                            ..Default::default()
                        }]),
                        ..Default::default()
                    }
                )
                .unwrap()
        );

        // `24x24` (`2304` bytes) is strictly inside `(size_bytes = 1024, raw_vmo_size = 4096]`, so
        // it passes both `combine_constraints()` and `generate_unpopulated_buffer_collection_info()`
        // and must be rejected by the final `SingleBufferSettings` equality check.
        assert!(
            !lbc_img
                .borrow_mut()
                .check_constraints_against_existing_settings(
                    fsysmem2::BufferCollectionConstraints {
                        usage: Some(fsysmem2::BufferUsage {
                            cpu: Some(fsysmem2::CPU_USAGE_READ),
                            ..Default::default()
                        }),
                        image_format_constraints: Some(vec![fsysmem2::ImageFormatConstraints {
                            pixel_format: Some(fimages2::PixelFormat::R8G8B8A8),
                            color_spaces: Some(vec![fimages2::ColorSpace::Srgb]),
                            min_size: Some(fmath::SizeU { width: 24, height: 24 }),
                            ..Default::default()
                        }]),
                        ..Default::default()
                    }
                )
                .unwrap()
        );
    }

    struct TestLogCapture;

    impl TestLogCapture {
        fn start() -> Self {
            TEST_EMITTED_LOGS.with(|logs| {
                let mut slot = logs.borrow_mut();
                assert!(slot.is_none(), "nested TestLogCapture not supported");
                *slot = Some(Vec::new());
            });
            Self
        }

        fn take(&self) -> Vec<(log::Level, String)> {
            TEST_EMITTED_LOGS.with(|logs| {
                std::mem::take(logs.borrow_mut().as_mut().expect("TestLogCapture active"))
            })
        }
    }

    impl Drop for TestLogCapture {
        fn drop(&mut self) {
            TEST_EMITTED_LOGS.with(|logs| {
                *logs.borrow_mut() = None;
            });
        }
    }

    #[fuchsia::test]
    async fn check_constraints_against_existing_settings_probe_logging() {
        assert!(log::log_enabled!(log::Level::Error));
        assert!(log::log_enabled!(log::Level::Warn));

        let fake_host = FakeSysmemHost::new();
        let host_dyn = FakeSysmemHost::as_dyn(&fake_host);

        let (tok_client, tok_server) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        let lbc = LogicalBufferCollection::create_v2(Rc::clone(&host_dyn), tok_server, None);
        let c1 = bind_v2_token(&host_dyn, tok_client);
        c1.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(fsysmem2::BufferCollectionConstraints {
                usage: Some(fsysmem2::BufferUsage {
                    cpu: Some(fsysmem2::CPU_USAGE_READ),
                    ..Default::default()
                }),
                min_buffer_count: Some(1),
                buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                    min_size_bytes: Some(4096),
                    cpu_domain_supported: Some(true),
                    ram_domain_supported: Some(false),
                    inaccessible_domain_supported: Some(false),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        })
        .unwrap();
        let _ = c1.wait_for_all_buffers_allocated().await.unwrap().expect("raw alloc");

        // Fails inside `combine_constraints()` (`min_size_bytes > max_size_bytes`).
        let combine_fail_constraints = fsysmem2::BufferCollectionConstraints {
            usage: Some(fsysmem2::BufferUsage {
                cpu: Some(fsysmem2::CPU_USAGE_READ),
                ..Default::default()
            }),
            buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                min_size_bytes: Some(8192),
                cpu_domain_supported: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        };

        // Passes `combine_constraints()` (all coherency domains AND to false) and fails inside
        // `generate_unpopulated_buffer_collection_info()` (`No coherency domain found`).
        let generate_fail_constraints = fsysmem2::BufferCollectionConstraints {
            usage: Some(fsysmem2::BufferUsage {
                vulkan: Some(fsysmem2::VULKAN_BUFFER_USAGE_TRANSFER_SRC),
                ..Default::default()
            }),
            buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                cpu_domain_supported: Some(false),
                ram_domain_supported: Some(true),
                inaccessible_domain_supported: Some(false),
                ..Default::default()
            }),
            ..Default::default()
        };

        let compatible_constraints = fsysmem2::BufferCollectionConstraints {
            usage: Some(fsysmem2::BufferUsage {
                cpu: Some(fsysmem2::CPU_USAGE_READ),
                ..Default::default()
            }),
            buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                min_size_bytes: Some(1024),
                cpu_domain_supported: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        };

        const INCOMPATIBLE_MSG: &str =
            "GetVmoInfo constraints_to_check not compatible with existing collection settings";
        let has_error_or_warn = |logs: &[(log::Level, String)]| {
            logs.iter().any(|(lvl, _)| matches!(lvl, log::Level::Error | log::Level::Warn))
        };

        let capture = TestLogCapture::start();

        // 1. Default logging: incompatible probe failing in `combine_constraints()` emits 0
        //    Error/Warn logs and leaves `log_buffer` as `None`.
        assert!(
            !lbc.borrow_mut()
                .check_constraints_against_existing_settings(combine_fail_constraints.clone())
                .unwrap()
        );
        assert!(lbc.borrow().log_buffer.borrow().is_none());
        let logs = capture.take();
        assert!(!has_error_or_warn(&logs), "unexpected Error/Warn logs: {logs:?}");

        // 2. Default logging: incompatible probe failing in
        //    `generate_unpopulated_buffer_collection_info()` emits 0 Error/Warn logs and leaves
        //    `log_buffer` as `None`.
        assert!(
            !lbc.borrow_mut()
                .check_constraints_against_existing_settings(generate_fail_constraints.clone())
                .unwrap()
        );
        assert!(lbc.borrow().log_buffer.borrow().is_none());
        let logs = capture.take();
        assert!(!has_error_or_warn(&logs), "unexpected Error/Warn logs: {logs:?}");

        // Enable verbose logging and discard the `SetVerboseLogging()` entry.
        lbc.borrow_mut().set_verbose_logging();
        let _ = capture.take();

        // 3. Verbose logging: `combine_constraints()` failure emits 0 Error/Warn, attenuates
        //    buffered entries to Info, emits the incompatibility Info line, and resets
        //    `log_buffer`.
        assert!(
            !lbc.borrow_mut()
                .check_constraints_against_existing_settings(combine_fail_constraints)
                .unwrap()
        );
        assert!(lbc.borrow().log_buffer.borrow().is_none());
        let logs = capture.take();
        assert!(!has_error_or_warn(&logs), "unexpected Error/Warn logs: {logs:?}");
        assert!(
            logs.iter().any(|(lvl, msg)| *lvl == log::Level::Info
                && msg.contains("min_size_bytes > max_size_bytes")),
            "expected attenuated combine_constraints Info log, got: {logs:?}"
        );
        assert!(
            logs.iter().any(|(lvl, msg)| *lvl == log::Level::Info && msg == INCOMPATIBLE_MSG),
            "expected incompatibility Info log, got: {logs:?}"
        );

        // 4. Verbose logging: `generate_unpopulated_buffer_collection_info()` failure emits 0
        //    Error/Warn, attenuates buffered entries to Info, emits the incompatibility Info line,
        //    and resets `log_buffer`.
        assert!(
            !lbc.borrow_mut()
                .check_constraints_against_existing_settings(generate_fail_constraints)
                .unwrap()
        );
        assert!(lbc.borrow().log_buffer.borrow().is_none());
        let logs = capture.take();
        assert!(!has_error_or_warn(&logs), "unexpected Error/Warn logs: {logs:?}");
        assert!(
            logs.iter().any(|(lvl, msg)| *lvl == log::Level::Info
                && msg.contains("No coherency domain found for buffer constraints")),
            "expected attenuated generate_unpopulated_buffer_collection_info Info log, got: {logs:?}"
        );
        assert!(
            logs.iter().any(|(lvl, msg)| *lvl == log::Level::Info && msg == INCOMPATIBLE_MSG),
            "expected incompatibility Info log, got: {logs:?}"
        );

        // 5. Verbose logging: compatible probe emits 0 Error/Warn, does not emit the
        //    incompatibility Info line, and resets `log_buffer`.
        assert!(
            lbc.borrow_mut()
                .check_constraints_against_existing_settings(compatible_constraints)
                .unwrap()
        );
        assert!(lbc.borrow().log_buffer.borrow().is_none());
        let logs = capture.take();
        assert!(!has_error_or_warn(&logs), "unexpected Error/Warn logs: {logs:?}");
        assert!(
            !logs.iter().any(|(_, msg)| msg == INCOMPATIBLE_MSG),
            "compatible probe must not emit incompatibility Info log, got: {logs:?}"
        );

        // 6. Verbose logging: early `Ok(false)` paths emit informative Info logs and 0 Error/Warn.
        assert!(
            !lbc.borrow_mut()
                .check_constraints_against_existing_settings(
                    fsysmem2::BufferCollectionConstraints {
                        buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                            secure_required: Some(true),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }
                )
                .unwrap()
        );
        let logs = capture.take();
        assert!(!has_error_or_warn(&logs), "unexpected Error/Warn logs: {logs:?}");
        assert!(
            logs.iter().any(
                |(lvl, msg)| *lvl == log::Level::Info && msg.contains("requires secure memory")
            ),
            "expected secure_required early-return Info log, got: {logs:?}"
        );

        assert!(
            !lbc.borrow_mut()
                .check_constraints_against_existing_settings(
                    fsysmem2::BufferCollectionConstraints {
                        min_buffer_count: Some(1),
                        ..Default::default()
                    }
                )
                .unwrap()
        );
        let logs = capture.take();
        assert!(!has_error_or_warn(&logs), "unexpected Error/Warn logs: {logs:?}");
        assert!(
            logs.iter().any(|(lvl, msg)| *lvl == log::Level::Info
                && msg.contains("only buffer counts without usage")),
            "expected buffer-count-only early-return Info log, got: {logs:?}"
        );
    }

    #[fuchsia::test]
    async fn parent_vmo_inspect_nodes_track_buffer_reclamation() {
        let fake_host = FakeSysmemHost::new();
        let host_dyn = FakeSysmemHost::as_dyn(&fake_host);

        let (tok_client, tok_server) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        let _lbc = LogicalBufferCollection::create_v2(Rc::clone(&host_dyn), tok_server, None);
        let c = bind_v2_token(&host_dyn, tok_client);

        let (lt_server, lt_client) = zx::EventPair::create();
        c.attach_lifetime_tracking(fsysmem2::BufferCollectionAttachLifetimeTrackingRequest {
            server_end: Some(lt_server),
            buffers_remaining: Some(1),
            ..Default::default()
        })
        .unwrap();

        c.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(basic_image_constraints(2, fimages2::PixelFormat::B8G8R8A8, 64, 64)),
            ..Default::default()
        })
        .unwrap();

        let resp = c.wait_for_all_buffers_allocated().await.unwrap().expect("alloc succeeded");
        let mut buffers = resp.buffer_collection_info.unwrap().buffers.unwrap();
        assert_eq!(buffers.len(), 2);

        let inspector = fake_host.borrow().inspector.clone();
        let parent_vmo_children = || async {
            let hierarchy = fuchsia_inspect::reader::read(&inspector).await.unwrap();
            let collections = hierarchy.get_child("collections").expect("collections child");
            assert_eq!(collections.children.len(), 1);
            let mut names: Vec<String> = collections.children[0]
                .children
                .iter()
                .map(|child| child.name.clone())
                .filter(|name| name.starts_with("parent_vmo-"))
                .collect();
            names.sort();
            names
        };

        let initial_nodes = parent_vmo_children().await;
        assert_eq!(initial_nodes.len(), 2, "expected 2 parent_vmo nodes, got {initial_nodes:?}");

        // Release and drop the strong collection proxy so `on_strong_node_count_zero()` clears
        // sysmem's cached strong VMO handles, then drop buffer 0's VMO handle while keeping
        // buffer 1 alive.
        c.release().unwrap();
        drop(c);
        let buf1 = buffers.pop().unwrap();
        let buf0 = buffers.pop().unwrap();
        drop(buf0);

        // `attach_lifetime_tracking(buffers_remaining = 1)` closes `lt_server` right inside
        // `on_parent_vmo_zero_children()` once buffer 0 is reclaimed.
        fasync::OnSignals::new(&lt_client, zx::Signals::EVENTPAIR_PEER_CLOSED).await.unwrap();

        let remaining_nodes = parent_vmo_children().await;
        assert_eq!(
            remaining_nodes.len(),
            1,
            "expected only buffer 1's parent_vmo node to remain, got {remaining_nodes:?}"
        );
        assert!(initial_nodes.contains(&remaining_nodes[0]));
        drop(buf1);
    }

    #[fuchsia::test]
    async fn multi_format_selection_uses_cost_table_and_tie_breaker() {
        let make_ifc = |pf: fimages2::PixelFormat| fsysmem2::ImageFormatConstraints {
            pixel_format: Some(pf),
            pixel_format_modifier: Some(fimages2::PixelFormatModifier::Linear),
            color_spaces: Some(vec![fimages2::ColorSpace::Srgb]),
            min_size: Some(fmath::SizeU { width: 64, height: 64 }),
            max_size: Some(fmath::SizeU { width: 4096, height: 4096 }),
            ..Default::default()
        };

        let make_cost_entry = |pf: fimages2::PixelFormat, cost: f32| fsysmem2::FormatCostEntry {
            key: Some(fsysmem2::FormatCostKey {
                pixel_format: Some(pf),
                pixel_format_modifier: Some(fimages2::PixelFormatModifier::Linear),
                buffer_usage_bits: Some(fsysmem2::BufferUsage {
                    cpu: Some(fsysmem2::CPU_USAGE_READ_OFTEN),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            cost: Some(cost),
            ..Default::default()
        };

        let allocate_with =
            |entries: Vec<fsysmem2::FormatCostEntry>,
             ifcs: Vec<fsysmem2::ImageFormatConstraints>| async move {
                let fake_host = FakeSysmemHost::new();
                fake_host.borrow_mut().cost_table = UsagePixelFormatCost::new(entries);
                let host_dyn = FakeSysmemHost::as_dyn(&fake_host);

                let (tok_client, tok_server) =
                    create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
                let _lbc =
                    LogicalBufferCollection::create_v2(Rc::clone(&host_dyn), tok_server, None);
                let c = bind_v2_token(&host_dyn, tok_client);

                let mut constraints =
                    basic_image_constraints(1, fimages2::PixelFormat::R8G8B8A8, 64, 64);
                constraints.image_format_constraints = Some(ifcs);
                c.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                    constraints: Some(constraints),
                    ..Default::default()
                })
                .unwrap();

                let resp =
                    c.wait_for_all_buffers_allocated().await.unwrap().expect("alloc succeeded");
                resp.buffer_collection_info
                    .unwrap()
                    .settings
                    .unwrap()
                    .image_format_constraints
                    .unwrap()
                    .pixel_format
                    .unwrap()
            };

        // 1. Cheaper candidate at index 1 beats index 0.
        let chosen = allocate_with(
            vec![
                make_cost_entry(fimages2::PixelFormat::R8G8B8A8, 100.0),
                make_cost_entry(fimages2::PixelFormat::B8G8R8A8, 10.0),
            ],
            vec![
                make_ifc(fimages2::PixelFormat::R8G8B8A8),
                make_ifc(fimages2::PixelFormat::B8G8R8A8),
            ],
        )
        .await;
        assert_eq!(chosen, fimages2::PixelFormat::B8G8R8A8);

        // 2. Cheaper candidate at index 0 stays selected over index 1.
        let chosen = allocate_with(
            vec![
                make_cost_entry(fimages2::PixelFormat::R8G8B8A8, 10.0),
                make_cost_entry(fimages2::PixelFormat::B8G8R8A8, 100.0),
            ],
            vec![
                make_ifc(fimages2::PixelFormat::R8G8B8A8),
                make_ifc(fimages2::PixelFormat::B8G8R8A8),
            ],
        )
        .await;
        assert_eq!(chosen, fimages2::PixelFormat::R8G8B8A8);

        // 3. Equal-cost candidates select according to `compare_image_format_constraints_tie_breaker()`.
        let ifc_rgba = make_ifc(fimages2::PixelFormat::R8G8B8A8);
        let ifc_bgra = make_ifc(fimages2::PixelFormat::B8G8R8A8);
        let expected_winner =
            if sanitized_constraints::compare_image_format_constraints_tie_breaker(
                &ifc_rgba, &ifc_bgra,
            )
            .is_lt()
            {
                fimages2::PixelFormat::R8G8B8A8
            } else {
                fimages2::PixelFormat::B8G8R8A8
            };
        let equal_costs = vec![
            make_cost_entry(fimages2::PixelFormat::R8G8B8A8, 50.0),
            make_cost_entry(fimages2::PixelFormat::B8G8R8A8, 50.0),
        ];
        // Test both input orders to ensure the tie-breaker (not index order) decides.
        assert_eq!(
            allocate_with(equal_costs.clone(), vec![ifc_rgba.clone(), ifc_bgra.clone()]).await,
            expected_winner
        );
        assert_eq!(allocate_with(equal_costs, vec![ifc_bgra, ifc_rgba]).await, expected_winner);
    }

    /// Independent kernel probe for unit tests (decoupled from production
    /// `SUPPORTS_NON_CONTIGUOUS_WC_SLICE`).
    fn probe_kernel_wc_slice_support() -> bool {
        let page_size = u64::from(zx::system_get_page_size());
        zx::Vmo::create(page_size).is_ok_and(|v| {
            v.set_cache_policy(zx::CachePolicy::WriteCombining).is_ok()
                && v.create_child(zx::VmoChildOptions::SLICE, 0, page_size).is_ok()
        })
    }

    #[fuchsia::test]
    async fn non_cpu_gpu_display_system_ram_uses_write_combining() {
        let fake_host = FakeSysmemHost::new();
        fake_host.borrow_mut().settings.eager_commit_non_cpu_gfx = true;
        let host_dyn = FakeSysmemHost::as_dyn(&fake_host);
        let kernel_supports_wc_slice = probe_kernel_wc_slice_support();
        let expected_eager_policy = if kernel_supports_wc_slice {
            zx::CachePolicy::WriteCombining
        } else {
            zx::CachePolicy::Cached
        };

        let allocate_with_usage = |usage: fsysmem2::BufferUsage| {
            let host_dyn = Rc::clone(&host_dyn);
            async move {
                let (tok_client, tok_server) =
                    create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
                let lbc =
                    LogicalBufferCollection::create_v2(Rc::clone(&host_dyn), tok_server, None);
                let coll = bind_v2_token(&host_dyn, tok_client);
                let mut constraints =
                    basic_image_constraints(1, fimages2::PixelFormat::R8G8B8A8, 64, 64);
                constraints.usage = Some(usage);
                coll.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                    constraints: Some(constraints),
                    ..Default::default()
                })
                .unwrap();
                let resp =
                    coll.wait_for_all_buffers_allocated().await.unwrap().expect("alloc succeeded");
                let bci = resp.buffer_collection_info.unwrap();
                let coherency_domain = bci
                    .settings
                    .as_ref()
                    .unwrap()
                    .buffer_settings
                    .as_ref()
                    .unwrap()
                    .coherency_domain;
                let vmo = bci.buffers.unwrap().into_iter().next().unwrap().vmo.unwrap();
                let parent_info = lbc.borrow().parent_vmo_info(0).unwrap();
                (lbc, coll, vmo, coherency_domain, parent_info)
            }
        };

        // 1. Display + Vulkan with cpu == 0 -> Ram domain, eagerly committed, WriteCombining.
        {
            let (_lbc, _coll, vmo, domain, parent_info) =
                allocate_with_usage(fsysmem2::BufferUsage {
                    display: Some(fsysmem2::DISPLAY_USAGE_LAYER),
                    vulkan: Some(fsysmem2::VULKAN_IMAGE_USAGE_COLOR_ATTACHMENT),
                    ..Default::default()
                })
                .await;
            assert_eq!(domain, Some(fsysmem2::CoherencyDomain::Ram));
            assert_eq!(vmo.info().unwrap().cache_policy(), expected_eager_policy);
            assert_eq!(parent_info.populated_bytes, parent_info.size_bytes);
            assert!(parent_info.size_bytes > 0);
        }

        // 2. Vulkan-only with cpu == 0 -> Ram domain, eagerly committed, WriteCombining.
        {
            let (_lbc, _coll, vmo, domain, parent_info) =
                allocate_with_usage(fsysmem2::BufferUsage {
                    vulkan: Some(fsysmem2::VULKAN_IMAGE_USAGE_COLOR_ATTACHMENT),
                    ..Default::default()
                })
                .await;
            assert_eq!(domain, Some(fsysmem2::CoherencyDomain::Ram));
            assert_eq!(vmo.info().unwrap().cache_policy(), expected_eager_policy);
            assert_eq!(parent_info.populated_bytes, parent_info.size_bytes);
        }

        // 3. Display-only with cpu == 0 -> Ram domain, eagerly committed, WriteCombining.
        {
            let (_lbc, _coll, vmo, domain, parent_info) =
                allocate_with_usage(fsysmem2::BufferUsage {
                    display: Some(fsysmem2::DISPLAY_USAGE_LAYER),
                    ..Default::default()
                })
                .await;
            assert_eq!(domain, Some(fsysmem2::CoherencyDomain::Ram));
            assert_eq!(vmo.info().unwrap().cache_policy(), expected_eager_policy);
            assert_eq!(parent_info.populated_bytes, parent_info.size_bytes);
        }

        // 4. Video-only with cpu == 0 -> stays Cached and demand-backed (uncommitted).
        {
            let (_lbc, _coll, vmo, _domain, parent_info) =
                allocate_with_usage(fsysmem2::BufferUsage {
                    video: Some(fsysmem2::VIDEO_USAGE_HW_DECODER),
                    ..Default::default()
                })
                .await;
            assert_eq!(vmo.info().unwrap().cache_policy(), zx::CachePolicy::Cached);
            assert_eq!(parent_info.populated_bytes, 0);
        }

        // 5. Display + CPU usage -> stays Cached and demand-backed (uncommitted).
        {
            let (_lbc, _coll, vmo, _domain, parent_info) =
                allocate_with_usage(fsysmem2::BufferUsage {
                    cpu: Some(fsysmem2::CPU_USAGE_READ_OFTEN),
                    display: Some(fsysmem2::DISPLAY_USAGE_LAYER),
                    ..Default::default()
                })
                .await;
            assert_eq!(vmo.info().unwrap().cache_policy(), zx::CachePolicy::Cached);
            assert_eq!(parent_info.populated_bytes, 0);
        }

        // 5b. Vulkan + CPU usage (display == 0) -> Cpu domain, stays Cached and uncommitted.
        {
            let (_lbc, _coll, vmo, domain, parent_info) =
                allocate_with_usage(fsysmem2::BufferUsage {
                    cpu: Some(fsysmem2::CPU_USAGE_READ_OFTEN),
                    vulkan: Some(fsysmem2::VULKAN_IMAGE_USAGE_COLOR_ATTACHMENT),
                    ..Default::default()
                })
                .await;
            assert_eq!(domain, Some(fsysmem2::CoherencyDomain::Cpu));
            assert_eq!(vmo.info().unwrap().cache_policy(), zx::CachePolicy::Cached);
            assert_eq!(parent_info.populated_bytes, 0);
        }

        // 6. Late AttachToken() with cpu != 0 is rejected on WriteCombining collections, while
        //    late AttachToken() with cpu == 0 succeeds.
        {
            let (_lbc, coll, _vmo, _domain, _parent_info) =
                allocate_with_usage(fsysmem2::BufferUsage {
                    display: Some(fsysmem2::DISPLAY_USAGE_LAYER),
                    vulkan: Some(fsysmem2::VULKAN_IMAGE_USAGE_COLOR_ATTACHMENT),
                    ..Default::default()
                })
                .await;

            // Late AttachToken with cpu == 0 succeeds.
            let late_ok = attach_v2_collection(&host_dyn, &coll).await;
            let mut late_ok_constraints =
                basic_image_constraints(0, fimages2::PixelFormat::R8G8B8A8, 64, 64);
            late_ok_constraints.usage = Some(fsysmem2::BufferUsage {
                vulkan: Some(fsysmem2::VULKAN_IMAGE_USAGE_SAMPLED),
                ..Default::default()
            });
            late_ok
                .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                    constraints: Some(late_ok_constraints),
                    ..Default::default()
                })
                .unwrap();
            late_ok
                .wait_for_all_buffers_allocated()
                .await
                .unwrap()
                .expect("late cpu==0 attach succeeded");

            // Late AttachToken with cpu != 0 fails with exact `ConstraintsIntersectionEmpty` when
            // WriteCombining is active (and succeeds on the Cached fallback), leaving `coll`
            // healthy.
            let (late_cpu, late_peer) = attach_v2_pair(&host_dyn, &coll).await;
            let mut late_cpu_constraints =
                basic_image_constraints(0, fimages2::PixelFormat::R8G8B8A8, 64, 64);
            late_cpu_constraints.usage = Some(fsysmem2::BufferUsage {
                cpu: Some(fsysmem2::CPU_USAGE_READ_OFTEN),
                ..Default::default()
            });
            late_cpu
                .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                    constraints: Some(late_cpu_constraints),
                    ..Default::default()
                })
                .unwrap();
            let wait_fut = late_cpu.wait_for_all_buffers_allocated();
            late_cpu.sync().await.unwrap();
            late_peer.set_constraints(Default::default()).unwrap();
            let late_cpu_res = wait_fut.await;
            if kernel_supports_wc_slice {
                assert_eq!(
                    late_cpu_res.unwrap(),
                    Err(fsysmem2::Error::ConstraintsIntersectionEmpty),
                    "expected exact ConstraintsIntersectionEmpty for late cpu!=0 attach"
                );
            } else {
                late_cpu_res.unwrap().expect("late cpu!=0 attach succeeds on Cached fallback");
            }
            coll.sync().await.unwrap();
        }
    }

    /// Wrapping `SystemRamMemoryAllocator` that counts `allocate` and `delete` calls to verify
    /// every allocated VMO is returned to `MemoryAllocator::delete` on the main thread.
    struct CountingRamAllocator {
        inner: SystemRamMemoryAllocator,
        allocate_count: Rc<Cell<usize>>,
        delete_count: Rc<Cell<usize>>,
    }

    impl MemoryAllocator for CountingRamAllocator {
        fn allocate(
            &mut self,
            raw_vmo_size: u64,
            min_physical_alignment: Option<u64>,
            settings: &fsysmem2::SingleBufferSettings,
            name: Option<&str>,
            buffer_collection_id: u64,
            buffer_index: u32,
        ) -> Result<zx::Vmo, zx::Status> {
            let vmo = self.inner.allocate(
                raw_vmo_size,
                min_physical_alignment,
                settings,
                name,
                buffer_collection_id,
                buffer_index,
            )?;
            self.allocate_count.set(self.allocate_count.get() + 1);
            Ok(vmo)
        }
        fn delete(&mut self, parent_vmo: zx::Vmo) {
            self.delete_count.set(self.delete_count.get() + 1);
            self.inner.delete(parent_vmo);
        }
        fn heap_properties(&self) -> &fhw_sysmem::HeapProperties {
            self.inner.heap_properties()
        }
        fn add_destroy_callback(&mut self, key: u64, callback: Box<dyn FnOnce()>) {
            self.inner.add_destroy_callback(key, callback);
        }
        fn remove_destroy_callback(&mut self, key: u64) {
            self.inner.remove_destroy_callback(key);
        }
        fn is_empty(&self) -> bool {
            self.inner.is_empty()
        }
        fn id(&self) -> u64 {
            self.inner.id()
        }
    }

    fn install_counting_ram_allocator(
        fake_host: &Rc<RefCell<FakeSysmemHost>>,
    ) -> (Rc<Cell<usize>>, Rc<Cell<usize>>) {
        let allocate_count = Rc::new(Cell::new(0));
        let delete_count = Rc::new(Cell::new(0));
        let alloc_owner = FakeAllocatorOwner::new(&fake_host.borrow().inspector);
        let counting: Rc<RefCell<dyn MemoryAllocator>> =
            Rc::new(RefCell::new(CountingRamAllocator {
                inner: SystemRamMemoryAllocator::new(&alloc_owner),
                allocate_count: Rc::clone(&allocate_count),
                delete_count: Rc::clone(&delete_count),
            }));
        fake_host
            .borrow_mut()
            .allocators
            .insert(HeapKey::new(sysmem_heap::HEAP_TYPE_SYSTEM_RAM, 0), counting);
        (allocate_count, delete_count)
    }

    /// Yields once to the local executor so ready port packets and spawned local tasks can run.
    async fn yield_now() {
        let mut yielded = false;
        std::future::poll_fn(|cx| {
            if yielded {
                Poll::Ready(())
            } else {
                yielded = true;
                cx.waker().wake_by_ref();
                Poll::Pending
            }
        })
        .await;
    }

    /// Creates a v2 `LogicalBufferCollection` with a single bound `BufferCollectionProxy` and
    /// submits non-CPU display+vulkan `R8G8B8A8` 64x64 constraints for `min_buffer_count` buffers.
    fn create_gpu_display_collection(
        host_dyn: &Rc<RefCell<dyn SysmemHost>>,
        min_buffer_count: u32,
    ) -> (Rc<RefCell<LogicalBufferCollection>>, fsysmem2::BufferCollectionProxy) {
        let (tok_client, tok_server) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        let lbc = LogicalBufferCollection::create_v2(Rc::clone(host_dyn), tok_server, None);
        let coll = bind_v2_token(host_dyn, tok_client);
        let mut constraints =
            basic_image_constraints(min_buffer_count, fimages2::PixelFormat::R8G8B8A8, 64, 64);
        constraints.usage = Some(fsysmem2::BufferUsage {
            display: Some(fsysmem2::DISPLAY_USAGE_LAYER),
            vulkan: Some(fsysmem2::VULKAN_IMAGE_USAGE_COLOR_ATTACHMENT),
            ..Default::default()
        });
        coll.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(constraints),
            ..Default::default()
        })
        .unwrap();
        (lbc, coll)
    }

    #[fuchsia::test]
    async fn cpu_domain_only_vulkan_stays_cached() {
        let fake_host = FakeSysmemHost::new();
        fake_host.borrow_mut().settings.eager_commit_non_cpu_gfx = true;
        let host_dyn = FakeSysmemHost::as_dyn(&fake_host);
        let (tok_client, tok_server) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        let lbc = LogicalBufferCollection::create_v2(Rc::clone(&host_dyn), tok_server, None);
        let coll = bind_v2_token(&host_dyn, tok_client);
        let mut constraints = basic_image_constraints(1, fimages2::PixelFormat::R8G8B8A8, 64, 64);
        constraints.usage = Some(fsysmem2::BufferUsage {
            vulkan: Some(fsysmem2::VULKAN_IMAGE_USAGE_COLOR_ATTACHMENT),
            ..Default::default()
        });
        constraints.buffer_memory_constraints.as_mut().unwrap().ram_domain_supported = Some(false);
        constraints.buffer_memory_constraints.as_mut().unwrap().cpu_domain_supported = Some(true);
        coll.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(constraints),
            ..Default::default()
        })
        .unwrap();
        let resp = coll.wait_for_all_buffers_allocated().await.unwrap().expect("alloc succeeded");
        let bci = resp.buffer_collection_info.unwrap();
        assert_eq!(
            bci.settings.as_ref().unwrap().buffer_settings.as_ref().unwrap().coherency_domain,
            Some(fsysmem2::CoherencyDomain::Cpu)
        );
        let vmo = bci.buffers.unwrap().into_iter().next().unwrap().vmo.unwrap();
        assert_eq!(vmo.info().unwrap().cache_policy(), zx::CachePolicy::Cached);
        let parent_info = lbc.borrow().parent_vmo_info(0).unwrap();
        assert_eq!(parent_info.populated_bytes, 0);
        assert!(!lbc.borrow().is_write_combining);
    }

    #[fuchsia::test]
    async fn dropping_collection_while_eager_commit_pending_deletes_vmos_on_main_thread() {
        let fake_host = FakeSysmemHost::new();
        fake_host.borrow_mut().settings.eager_commit_non_cpu_gfx = true;
        let (allocate_count, delete_count) = install_counting_ram_allocator(&fake_host);
        fake_host.borrow_mut().hold_vmo_commits = true;
        let host_dyn = FakeSysmemHost::as_dyn(&fake_host);

        let (lbc, coll) = create_gpu_display_collection(&host_dyn, 2);
        coll.sync().await.unwrap();

        // Offloaded commit is now queued and collection is waiting in `Pending`.
        assert_eq!(allocate_count.get(), 2);
        assert_eq!(delete_count.get(), 0);
        assert_eq!(fake_host.borrow().held_vmo_commits.borrow().len(), 1);
        assert!(lbc.borrow().pending_vmo_commit.is_some());

        // Disconnect client and drop strong collection reference before the worker finishes.
        drop(coll);
        let lbc_weak = Rc::downgrade(&lbc);
        drop(lbc);

        // Drain the client close event on the executor; `VmoCommitCancel` must mark the held job
        // canceled.
        for _ in 0..100 {
            if lbc_weak.upgrade().is_none() {
                break;
            }
            yield_now().await;
        }
        assert!(lbc_weak.upgrade().is_none(), "lbc must drop after client disconnects");
        assert!(fake_host.borrow().held_vmo_commits.borrow()[0].canceled.load(Ordering::Relaxed));

        // Release the held worker commit; worker skips `COMMIT` and main-thread `Scope` task
        // returns all VMOs to `MemoryAllocator::delete`.
        fake_host.borrow().release_held_vmo_commits();
        let scope = fake_host.borrow().scope.to_handle();
        scope.on_no_tasks().await;
        assert_eq!(delete_count.get(), 2);
    }

    #[fuchsia::test]
    async fn eager_commit_worker_error_deletes_all_vmos_and_fails_collection() {
        let fake_host = FakeSysmemHost::new();
        fake_host.borrow_mut().settings.eager_commit_non_cpu_gfx = true;
        let (allocate_count, delete_count) = install_counting_ram_allocator(&fake_host);
        fake_host.borrow_mut().fail_vmo_commits_with = Some(zx::Status::NO_MEMORY);
        let host_dyn = FakeSysmemHost::as_dyn(&fake_host);

        let (_lbc, coll) = create_gpu_display_collection(&host_dyn, 2);

        let res = coll.wait_for_all_buffers_allocated().await;
        assert!(matches!(res, Ok(Err(fsysmem2::Error::NoMemory))));
        assert_eq!(allocate_count.get(), 2);
        assert_eq!(delete_count.get(), 2);
    }

    #[fuchsia::test]
    async fn attach_token_while_eager_commit_pending_completes_after_commit() {
        let fake_host = FakeSysmemHost::new();
        fake_host.borrow_mut().settings.eager_commit_non_cpu_gfx = true;
        fake_host.borrow_mut().hold_vmo_commits = true;
        let host_dyn = FakeSysmemHost::as_dyn(&fake_host);

        let (_lbc, coll) = create_gpu_display_collection(&host_dyn, 1);
        coll.sync().await.unwrap();

        // Attach a late cpu==0 participant while initial eager commit is still in flight.
        let late = attach_v2_collection(&host_dyn, &coll).await;
        let mut late_constraints =
            basic_image_constraints(0, fimages2::PixelFormat::R8G8B8A8, 64, 64);
        late_constraints.usage = Some(fsysmem2::BufferUsage {
            vulkan: Some(fsysmem2::VULKAN_IMAGE_USAGE_SAMPLED),
            ..Default::default()
        });
        late.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(late_constraints),
            ..Default::default()
        })
        .unwrap();
        late.sync().await.unwrap();

        // Release the held commit; both initial and attached collections must succeed.
        fake_host.borrow().release_held_vmo_commits();
        coll.wait_for_all_buffers_allocated().await.unwrap().expect("initial alloc succeeded");
        late.wait_for_all_buffers_allocated().await.unwrap().expect("late attach succeeded");
    }

    #[fuchsia::test]
    async fn get_vmo_info_constraints_to_check_rejects_cpu_usage_on_write_combining_collection() {
        let fake_host = FakeSysmemHost::new();
        fake_host.borrow_mut().settings.eager_commit_non_cpu_gfx = true;
        // First, exercise the `CachedCleanInvalidate` fallback explicitly via mode override.
        fake_host.borrow_mut().eager_commit_mode_override =
            Some(VmoCommitMode::CachedCleanInvalidate);
        let host_dyn = FakeSysmemHost::as_dyn(&fake_host);

        let (lbc, coll) = create_gpu_display_collection(&host_dyn, 1);
        coll.wait_for_all_buffers_allocated().await.unwrap().unwrap();
        assert!(!lbc.borrow().is_write_combining);
        let cpu_check = basic_image_constraints(0, fimages2::PixelFormat::R8G8B8A8, 64, 64);
        assert_eq!(
            lbc.borrow_mut().check_constraints_against_existing_settings(cpu_check.clone()),
            Ok(true)
        );

        // Deterministically test the `is_write_combining == true` rejection regardless of kernel
        // version, plus `usage.cpu == 0` remaining compatible.
        lbc.borrow_mut().is_write_combining = true;
        assert_eq!(
            lbc.borrow_mut().check_constraints_against_existing_settings(cpu_check),
            Ok(false)
        );

        let mut gpu_check = basic_image_constraints(0, fimages2::PixelFormat::R8G8B8A8, 64, 64);
        gpu_check.usage = Some(fsysmem2::BufferUsage {
            vulkan: Some(fsysmem2::VULKAN_IMAGE_USAGE_SAMPLED),
            ..Default::default()
        });
        assert_eq!(
            lbc.borrow_mut().check_constraints_against_existing_settings(gpu_check),
            Ok(true)
        );
    }

    #[fuchsia::test]
    async fn on_root_failed_cancels_pending_eager_commit_and_scope_drop_deletes_vmos() {
        let fake_host = FakeSysmemHost::new();
        fake_host.borrow_mut().settings.eager_commit_non_cpu_gfx = true;
        let (allocate_count, delete_count) = install_counting_ram_allocator(&fake_host);
        fake_host.borrow_mut().hold_vmo_commits = true;
        let host_dyn = FakeSysmemHost::as_dyn(&fake_host);

        let (lbc, coll) = create_gpu_display_collection(&host_dyn, 2);
        coll.sync().await.unwrap();

        assert_eq!(allocate_count.get(), 2);
        assert_eq!(delete_count.get(), 0);
        assert!(!fake_host.borrow().held_vmo_commits.borrow()[0].canceled.load(Ordering::Relaxed));

        // Simulating `Sysmem::shutdown`: `LogicalBufferCollection::fail` runs `on_root_failed`,
        // which must immediately cancel the pending commit even while `lbc` is still strongly held.
        LogicalBufferCollection::fail(&lbc);
        assert!(fake_host.borrow().held_vmo_commits.borrow()[0].canceled.load(Ordering::Relaxed));

        // Pool finishes and populates the `oneshot::Receiver`, then `Sysmem::shutdown` cancels the
        // `Scope` without polling the continuation future to completion.
        // `PendingEagerCommitTask::drop` must still return every VMO to `MemoryAllocator::delete`.
        fake_host.borrow().release_held_vmo_commits();
        let old_scope = std::mem::replace(
            &mut fake_host.borrow_mut().scope,
            fasync::Scope::new_with_name("test-sysmem-replacement"),
        );
        old_scope.cancel().await;
        assert_eq!(delete_count.get(), 2);
    }

    #[fuchsia::test]
    fn should_eager_commit_truth_table() {
        let base_bs = || fsysmem2::BufferMemorySettings {
            raw_vmo_size: Some(4096),
            is_physically_contiguous: Some(false),
            coherency_domain: Some(fsysmem2::CoherencyDomain::Ram),
            heap: Some(sysmem_version::make_heap(sysmem_heap::HEAP_TYPE_SYSTEM_RAM, 0)),
            ..Default::default()
        };
        let base_constraints = || fsysmem2::BufferCollectionConstraints {
            usage: Some(fsysmem2::BufferUsage {
                vulkan: Some(fsysmem2::VULKAN_IMAGE_USAGE_COLOR_ATTACHMENT),
                ..Default::default()
            }),
            ..Default::default()
        };

        assert!(should_eager_commit(&base_bs(), &base_constraints(), 1, true));
        // Config disabled.
        assert!(!should_eager_commit(&base_bs(), &base_constraints(), 1, false));
        // Zero buffer count.
        assert!(!should_eager_commit(&base_bs(), &base_constraints(), 0, true));
        // Zero raw_vmo_size.
        let mut bs = base_bs();
        bs.raw_vmo_size = Some(0);
        assert!(!should_eager_commit(&bs, &base_constraints(), 1, true));
        // Physically contiguous.
        let mut bs = base_bs();
        bs.is_physically_contiguous = Some(true);
        assert!(!should_eager_commit(&bs, &base_constraints(), 1, true));
        // CoherencyDomain::Cpu.
        let mut bs = base_bs();
        bs.coherency_domain = Some(fsysmem2::CoherencyDomain::Cpu);
        assert!(!should_eager_commit(&bs, &base_constraints(), 1, true));
        // Non-SYSTEM_RAM heap.
        let mut bs = base_bs();
        bs.heap = Some(sysmem_version::make_heap("fuchsia.goldfish.HostVisible", 0));
        assert!(!should_eager_commit(&bs, &base_constraints(), 1, true));
        // SYSTEM_RAM with heap.id != 0.
        let mut bs = base_bs();
        bs.heap = Some(sysmem_version::make_heap(sysmem_heap::HEAP_TYPE_SYSTEM_RAM, 1));
        assert!(!should_eager_commit(&bs, &base_constraints(), 1, true));
        // CPU usage set.
        let mut c = base_constraints();
        c.usage.as_mut().unwrap().cpu = Some(fsysmem2::CPU_USAGE_READ);
        assert!(!should_eager_commit(&base_bs(), &c, 1, true));
        // Video-only usage (no vulkan/display).
        let mut c = base_constraints();
        c.usage = Some(fsysmem2::BufferUsage {
            video: Some(fsysmem2::VIDEO_USAGE_HW_DECODER),
            ..Default::default()
        });
        assert!(!should_eager_commit(&base_bs(), &c, 1, true));
        // Display-only usage succeeds.
        let mut c = base_constraints();
        c.usage = Some(fsysmem2::BufferUsage {
            display: Some(fsysmem2::DISPLAY_USAGE_LAYER),
            ..Default::default()
        });
        assert!(should_eager_commit(&base_bs(), &c, 1, true));
    }

    #[fuchsia::test]
    async fn eager_commit_non_cpu_gfx_config_toggle_controls_eager_commit_and_ram_preference() {
        let fake_host = FakeSysmemHost::new();
        let host_dyn = FakeSysmemHost::as_dyn(&fake_host);

        // Default (`eager_commit_non_cpu_gfx == false`): non-CPU Vulkan stays Cpu domain,
        // Cached, and uncommitted.
        {
            let (tok_client, tok_server) =
                create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
            let lbc = LogicalBufferCollection::create_v2(Rc::clone(&host_dyn), tok_server, None);
            let coll = bind_v2_token(&host_dyn, tok_client);
            let mut constraints =
                basic_image_constraints(1, fimages2::PixelFormat::R8G8B8A8, 64, 64);
            constraints.usage = Some(fsysmem2::BufferUsage {
                vulkan: Some(fsysmem2::VULKAN_IMAGE_USAGE_COLOR_ATTACHMENT),
                ..Default::default()
            });
            coll.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(constraints),
                ..Default::default()
            })
            .unwrap();
            let bci = coll
                .wait_for_all_buffers_allocated()
                .await
                .unwrap()
                .unwrap()
                .buffer_collection_info
                .unwrap();
            assert_eq!(
                bci.settings.as_ref().unwrap().buffer_settings.as_ref().unwrap().coherency_domain,
                Some(fsysmem2::CoherencyDomain::Cpu)
            );
            let parent_info = lbc.borrow().parent_vmo_info(0).unwrap();
            assert_eq!(parent_info.cache_policy(), zx::CachePolicy::Cached);
            assert_eq!(parent_info.populated_bytes, 0);
        }

        // Enabled (`eager_commit_non_cpu_gfx == true`): same constraints get Ram domain and
        // eager commit.
        fake_host.borrow_mut().settings.eager_commit_non_cpu_gfx = true;
        {
            let (tok_client, tok_server) =
                create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
            let lbc = LogicalBufferCollection::create_v2(Rc::clone(&host_dyn), tok_server, None);
            let coll = bind_v2_token(&host_dyn, tok_client);
            let mut constraints =
                basic_image_constraints(1, fimages2::PixelFormat::R8G8B8A8, 64, 64);
            constraints.usage = Some(fsysmem2::BufferUsage {
                vulkan: Some(fsysmem2::VULKAN_IMAGE_USAGE_COLOR_ATTACHMENT),
                ..Default::default()
            });
            coll.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(constraints),
                ..Default::default()
            })
            .unwrap();
            let bci = coll
                .wait_for_all_buffers_allocated()
                .await
                .unwrap()
                .unwrap()
                .buffer_collection_info
                .unwrap();
            assert_eq!(
                bci.settings.as_ref().unwrap().buffer_settings.as_ref().unwrap().coherency_domain,
                Some(fsysmem2::CoherencyDomain::Ram)
            );
            let parent_info = lbc.borrow().parent_vmo_info(0).unwrap();
            assert_eq!(parent_info.populated_bytes, parent_info.size_bytes);
            assert!(parent_info.size_bytes > 0);
        }
    }

    #[fuchsia::test]
    async fn cached_clean_invalidate_fallback_and_deterministic_wc_cpu_reject() {
        let fake_host = FakeSysmemHost::new();
        fake_host.borrow_mut().settings.eager_commit_non_cpu_gfx = true;
        fake_host.borrow_mut().eager_commit_mode_override =
            Some(VmoCommitMode::CachedCleanInvalidate);
        let host_dyn = FakeSysmemHost::as_dyn(&fake_host);

        let (lbc, coll) = create_gpu_display_collection(&host_dyn, 1);
        let bci = coll
            .wait_for_all_buffers_allocated()
            .await
            .unwrap()
            .unwrap()
            .buffer_collection_info
            .unwrap();
        let vmo = bci.buffers.unwrap().into_iter().next().unwrap().vmo.unwrap();
        let info = vmo.info().unwrap();
        assert_eq!(info.cache_policy(), zx::CachePolicy::Cached);
        let parent_info = lbc.borrow().parent_vmo_info(0).unwrap();
        assert_eq!(parent_info.populated_bytes, parent_info.size_bytes);
        assert!(parent_info.size_bytes > 0);
        assert!(!lbc.borrow().is_write_combining);

        // On CachedCleanInvalidate fallback, late CPU AttachToken() succeeds.
        let late_ok = attach_v2_collection(&host_dyn, &coll).await;
        let mut late_cpu_constraints =
            basic_image_constraints(0, fimages2::PixelFormat::R8G8B8A8, 64, 64);
        late_cpu_constraints.usage = Some(fsysmem2::BufferUsage {
            cpu: Some(fsysmem2::CPU_USAGE_READ_OFTEN),
            ..Default::default()
        });
        late_ok
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(late_cpu_constraints.clone()),
                ..Default::default()
            })
            .unwrap();
        late_ok
            .wait_for_all_buffers_allocated()
            .await
            .unwrap()
            .expect("cached fallback allows cpu");

        // Deterministically test `is_write_combining == true` late AttachToken() rejection with
        // exact `ConstraintsIntersectionEmpty` regardless of kernel version.
        lbc.borrow_mut().is_write_combining = true;
        let (late_cpu, late_peer) = attach_v2_pair(&host_dyn, &coll).await;
        late_cpu
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(late_cpu_constraints),
                ..Default::default()
            })
            .unwrap();
        let wait_fut = late_cpu.wait_for_all_buffers_allocated();
        late_cpu.sync().await.unwrap();
        late_peer.set_constraints(Default::default()).unwrap();
        assert_eq!(wait_fut.await.unwrap(), Err(fsysmem2::Error::ConstraintsIntersectionEmpty));
        coll.sync().await.unwrap();
    }

    #[fuchsia::test]
    async fn unselected_group_child_closed_while_eager_commit_pending_does_not_fail_collection() {
        let fake_host = FakeSysmemHost::new();
        fake_host.borrow_mut().settings.eager_commit_non_cpu_gfx = true;
        fake_host.borrow_mut().hold_vmo_commits = true;
        let host_dyn = FakeSysmemHost::as_dyn(&fake_host);

        let (tok_client, tok_server) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        let _lbc = LogicalBufferCollection::create_v2(Rc::clone(&host_dyn), tok_server, None);
        let tok = tok_client.into_proxy();
        let (group_client, group_server) =
            create_endpoints::<fsysmem2::BufferCollectionTokenGroupMarker>();
        tok.create_buffer_collection_token_group(
            fsysmem2::BufferCollectionTokenCreateBufferCollectionTokenGroupRequest {
                group_request: Some(group_server),
                ..Default::default()
            },
        )
        .unwrap();
        tok.sync().await.unwrap();
        let group = group_client.into_proxy();

        let (c0_tok, c0_server) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        let (c1_tok, c1_server) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        group
            .create_child(fsysmem2::BufferCollectionTokenGroupCreateChildRequest {
                token_request: Some(c0_server),
                ..Default::default()
            })
            .unwrap();
        group
            .create_child(fsysmem2::BufferCollectionTokenGroupCreateChildRequest {
                token_request: Some(c1_server),
                ..Default::default()
            })
            .unwrap();
        group.all_children_present().unwrap();
        group.sync().await.unwrap();

        let c0 = bind_v2_token(&host_dyn, c0_tok);
        let c1 = bind_v2_token(&host_dyn, c1_tok);
        let root_coll = bind_v2_token(&host_dyn, tok.into_client_end().unwrap());

        let mut gpu_constraints =
            basic_image_constraints(1, fimages2::PixelFormat::R8G8B8A8, 64, 64);
        gpu_constraints.usage = Some(fsysmem2::BufferUsage {
            display: Some(fsysmem2::DISPLAY_USAGE_LAYER),
            vulkan: Some(fsysmem2::VULKAN_IMAGE_USAGE_COLOR_ATTACHMENT),
            ..Default::default()
        });
        root_coll.set_constraints(Default::default()).unwrap();
        c0.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(gpu_constraints.clone()),
            ..Default::default()
        })
        .unwrap();
        c1.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(gpu_constraints),
            ..Default::default()
        })
        .unwrap();
        c0.sync().await.unwrap();
        assert_eq!(fake_host.borrow().held_vmo_commits.borrow().len(), 1);

        // Drop the unselected child (`c1`) without `Release()` while commit is held.
        drop(c1);
        c0.sync().await.unwrap();

        fake_host.borrow().release_held_vmo_commits();
        let bci = c0
            .wait_for_all_buffers_allocated()
            .await
            .unwrap()
            .expect("collection must succeed after unselected sibling drop")
            .buffer_collection_info
            .unwrap();
        let vmo = bci.buffers.unwrap().into_iter().next().unwrap().vmo.unwrap();
        let expected_policy = if probe_kernel_wc_slice_support() {
            zx::CachePolicy::WriteCombining
        } else {
            zx::CachePolicy::Cached
        };
        assert_eq!(vmo.info().unwrap().cache_policy(), expected_policy);
    }

    #[fuchsia::test]
    async fn dispensable_last_participant_release_close_while_eager_commit_pending_succeeds() {
        let fake_host = FakeSysmemHost::new();
        fake_host.borrow_mut().settings.eager_commit_non_cpu_gfx = true;
        fake_host.borrow_mut().hold_vmo_commits = true;
        let host_dyn = FakeSysmemHost::as_dyn(&fake_host);

        let (tok_client, tok_server) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        let lbc = LogicalBufferCollection::create_v2(Rc::clone(&host_dyn), tok_server, None);
        let tok = tok_client.into_proxy();
        let (disp_tok_client, disp_tok_server) =
            create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        tok.duplicate(fsysmem2::BufferCollectionTokenDuplicateRequest {
            rights_attenuation_mask: Some(zx::Rights::SAME_RIGHTS),
            token_request: Some(disp_tok_server),
            ..Default::default()
        })
        .unwrap();
        tok.sync().await.unwrap();

        let disp_tok = disp_tok_client.into_proxy();
        disp_tok.set_dispensable().unwrap();
        disp_tok.sync().await.unwrap();

        let coll_main = bind_v2_token(&host_dyn, tok.into_client_end().unwrap());
        let coll_disp = bind_v2_token(&host_dyn, disp_tok.into_client_end().unwrap());

        let mut gpu_constraints =
            basic_image_constraints(1, fimages2::PixelFormat::R8G8B8A8, 64, 64);
        gpu_constraints.usage = Some(fsysmem2::BufferUsage {
            display: Some(fsysmem2::DISPLAY_USAGE_LAYER),
            vulkan: Some(fsysmem2::VULKAN_IMAGE_USAGE_COLOR_ATTACHMENT),
            ..Default::default()
        });
        coll_main
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(gpu_constraints.clone()),
                ..Default::default()
            })
            .unwrap();
        coll_main.sync().await.unwrap();

        // Dispensable participant is the last to call `SetConstraints()`, then pipelines
        // `Release()` and channel close while `pending_vmo_commit` is held.
        coll_disp
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(gpu_constraints),
                ..Default::default()
            })
            .unwrap();
        coll_disp.release().unwrap();
        drop(coll_disp);
        coll_main.sync().await.unwrap();

        assert!(lbc.borrow().pending_vmo_commit.is_some(), "pending commit must stay active");
        assert!(!fake_host.borrow().held_vmo_commits.borrow()[0].canceled.load(Ordering::Relaxed));

        fake_host.borrow().release_held_vmo_commits();
        coll_main.wait_for_all_buffers_allocated().await.unwrap().expect("allocation must succeed");
    }

    #[fuchsia::test]
    async fn token_group_fallback_to_eager_commit_discards_speculative_logs() {
        let fake_host = FakeSysmemHost::new();
        fake_host.borrow_mut().settings.eager_commit_non_cpu_gfx = true;
        let host_dyn = FakeSysmemHost::as_dyn(&fake_host);
        let log_capture = TestLogCapture::start();

        let (tok_client, tok_server) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        let _lbc = LogicalBufferCollection::create_v2(Rc::clone(&host_dyn), tok_server, None);
        let tok = tok_client.into_proxy();
        let (group_client, group_server) =
            create_endpoints::<fsysmem2::BufferCollectionTokenGroupMarker>();
        tok.create_buffer_collection_token_group(
            fsysmem2::BufferCollectionTokenCreateBufferCollectionTokenGroupRequest {
                group_request: Some(group_server),
                ..Default::default()
            },
        )
        .unwrap();
        tok.sync().await.unwrap();
        let group = group_client.into_proxy();

        let (c0_tok, c0_server) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        let (c1_tok, c1_server) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        group
            .create_child(fsysmem2::BufferCollectionTokenGroupCreateChildRequest {
                token_request: Some(c0_server),
                ..Default::default()
            })
            .unwrap();
        group
            .create_child(fsysmem2::BufferCollectionTokenGroupCreateChildRequest {
                token_request: Some(c1_server),
                ..Default::default()
            })
            .unwrap();
        group.all_children_present().unwrap();
        group.sync().await.unwrap();

        let c0 = bind_v2_token(&host_dyn, c0_tok);
        let c1 = bind_v2_token(&host_dyn, c1_tok);
        let root_coll = bind_v2_token(&host_dyn, tok.into_client_end().unwrap());

        let mut root_constraints =
            basic_image_constraints(1, fimages2::PixelFormat::R8G8B8A8, 64, 64);
        root_constraints.usage = Some(fsysmem2::BufferUsage {
            display: Some(fsysmem2::DISPLAY_USAGE_LAYER),
            ..Default::default()
        });
        root_coll
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(root_constraints),
                ..Default::default()
            })
            .unwrap();

        // Child 0 requests incompatible pixel format so it fails speculatively.
        let mut c0_constraints =
            basic_image_constraints(0, fimages2::PixelFormat::B8G8R8A8, 64, 64);
        c0_constraints.usage = Some(fsysmem2::BufferUsage {
            vulkan: Some(fsysmem2::VULKAN_IMAGE_USAGE_COLOR_ATTACHMENT),
            ..Default::default()
        });
        c0.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(c0_constraints),
            ..Default::default()
        })
        .unwrap();

        // Child 1 matches root and eager-commits.
        let mut c1_constraints =
            basic_image_constraints(0, fimages2::PixelFormat::R8G8B8A8, 64, 64);
        c1_constraints.usage = Some(fsysmem2::BufferUsage {
            vulkan: Some(fsysmem2::VULKAN_IMAGE_USAGE_COLOR_ATTACHMENT),
            ..Default::default()
        });
        c1.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(c1_constraints),
            ..Default::default()
        })
        .unwrap();

        let bci = c1
            .wait_for_all_buffers_allocated()
            .await
            .unwrap()
            .expect("child 1 fallback succeeded")
            .buffer_collection_info
            .unwrap();
        let vmo = bci.buffers.unwrap().into_iter().next().unwrap().vmo.unwrap();
        let expected_policy = if probe_kernel_wc_slice_support() {
            zx::CachePolicy::WriteCombining
        } else {
            zx::CachePolicy::Cached
        };
        assert_eq!(vmo.info().unwrap().cache_policy(), expected_policy);

        let logs = log_capture.take();
        let err_or_warn: Vec<_> = logs
            .into_iter()
            .filter(|(lvl, _)| matches!(lvl, log::Level::Error | log::Level::Warn))
            .collect();
        assert!(err_or_warn.is_empty(), "expected zero ERROR/WARN logs, got {err_or_warn:?}");
    }

    #[fuchsia::test]
    async fn eager_commit_fail_while_lbc_held_deletes_vmos_without_allocation_result() {
        let fake_host = FakeSysmemHost::new();
        fake_host.borrow_mut().settings.eager_commit_non_cpu_gfx = true;
        let (allocate_count, delete_count) = install_counting_ram_allocator(&fake_host);
        fake_host.borrow_mut().hold_vmo_commits = true;
        let host_dyn = FakeSysmemHost::as_dyn(&fake_host);

        let (lbc, coll) = create_gpu_display_collection(&host_dyn, 2);
        coll.sync().await.unwrap();
        assert_eq!(allocate_count.get(), 2);
        assert_eq!(delete_count.get(), 0);

        // Fail `lbc` while keeping `lbc` strongly held, then release the held commit and let
        // `PendingEagerCommit::finish()` run to exercise its `cancelled_or_failed` branch.
        LogicalBufferCollection::fail(&lbc);
        fake_host.borrow().release_held_vmo_commits();
        let scope = fake_host.borrow().scope.to_handle();
        scope.on_no_tasks().await;
        assert_eq!(delete_count.get(), 2);
        assert!(!lbc.borrow().has_allocation_result);
    }

    #[fuchsia::test]
    async fn eager_commit_mid_batch_allocate_and_finalize_rollback_deletes_all_vmos() {
        struct FaultyRamAllocator {
            inner: SystemRamMemoryAllocator,
            fail_on_index: Option<u32>,
            resizable_on_index: Option<u32>,
            allocate_count: Rc<Cell<usize>>,
            delete_count: Rc<Cell<usize>>,
        }
        impl MemoryAllocator for FaultyRamAllocator {
            fn allocate(
                &mut self,
                raw_vmo_size: u64,
                min_physical_alignment: Option<u64>,
                settings: &fsysmem2::SingleBufferSettings,
                name: Option<&str>,
                buffer_collection_id: u64,
                buffer_index: u32,
            ) -> Result<zx::Vmo, zx::Status> {
                if self.fail_on_index == Some(buffer_index) {
                    return Err(zx::Status::NO_MEMORY);
                }
                let vmo = if self.resizable_on_index == Some(buffer_index) {
                    // Resizable VMOs cannot have `ZX_VMO_CHILD_SLICE` children, forcing
                    // `finalize_allocated_vmos()` to fail on `buffer_index`.
                    zx::Vmo::create_with_opts(zx::VmoOptions::RESIZABLE, raw_vmo_size)?
                } else {
                    self.inner.allocate(
                        raw_vmo_size,
                        min_physical_alignment,
                        settings,
                        name,
                        buffer_collection_id,
                        buffer_index,
                    )?
                };
                self.allocate_count.set(self.allocate_count.get() + 1);
                Ok(vmo)
            }
            fn delete(&mut self, parent_vmo: zx::Vmo) {
                self.delete_count.set(self.delete_count.get() + 1);
                self.inner.delete(parent_vmo);
            }
            fn heap_properties(&self) -> &fhw_sysmem::HeapProperties {
                self.inner.heap_properties()
            }
            fn add_destroy_callback(&mut self, key: u64, callback: Box<dyn FnOnce()>) {
                self.inner.add_destroy_callback(key, callback);
            }
            fn remove_destroy_callback(&mut self, key: u64) {
                self.inner.remove_destroy_callback(key);
            }
            fn is_empty(&self) -> bool {
                self.inner.is_empty()
            }
            fn id(&self) -> u64 {
                self.inner.id()
            }
        }

        // 1. Mid-batch rollback in `allocate_raw_vmos()` (buffer 1 of 2 fails).
        {
            let fake_host = FakeSysmemHost::new();
            fake_host.borrow_mut().settings.eager_commit_non_cpu_gfx = true;
            let allocate_count = Rc::new(Cell::new(0));
            let delete_count = Rc::new(Cell::new(0));
            let alloc_owner = FakeAllocatorOwner::new(&fake_host.borrow().inspector);
            let faulty: Rc<RefCell<dyn MemoryAllocator>> =
                Rc::new(RefCell::new(FaultyRamAllocator {
                    inner: SystemRamMemoryAllocator::new(&alloc_owner),
                    fail_on_index: Some(1),
                    resizable_on_index: None,
                    allocate_count: Rc::clone(&allocate_count),
                    delete_count: Rc::clone(&delete_count),
                }));
            fake_host
                .borrow_mut()
                .allocators
                .insert(HeapKey::new(sysmem_heap::HEAP_TYPE_SYSTEM_RAM, 0), faulty);
            let host_dyn = FakeSysmemHost::as_dyn(&fake_host);
            let (_lbc, coll) = create_gpu_display_collection(&host_dyn, 2);
            let res = coll.wait_for_all_buffers_allocated().await;
            assert!(
                matches!(
                    res,
                    Ok(Err(fsysmem2::Error::NoMemory))
                        | Err(fidl::Error::ClientChannelClosed {
                            epitaph: fidl::Epitaph::Explicit(Err(zx::Status::INTERNAL)),
                            ..
                        })
                ),
                "expected NoMemory (or INTERNAL epitaph after auto-fail), got {res:?}"
            );
            assert_eq!(allocate_count.get(), 1);
            assert_eq!(delete_count.get(), allocate_count.get());
        }

        // 2. Mid-batch rollback in `finalize_allocated_vmos()` (buffer 1 of 3 is resizable so
        //    `create_child(SLICE)` fails).
        {
            let fake_host = FakeSysmemHost::new();
            fake_host.borrow_mut().settings.eager_commit_non_cpu_gfx = true;
            fake_host.borrow_mut().eager_commit_mode_override =
                Some(VmoCommitMode::CachedCleanInvalidate);
            let allocate_count = Rc::new(Cell::new(0));
            let delete_count = Rc::new(Cell::new(0));
            let alloc_owner = FakeAllocatorOwner::new(&fake_host.borrow().inspector);
            let faulty: Rc<RefCell<dyn MemoryAllocator>> =
                Rc::new(RefCell::new(FaultyRamAllocator {
                    inner: SystemRamMemoryAllocator::new(&alloc_owner),
                    fail_on_index: None,
                    resizable_on_index: Some(1),
                    allocate_count: Rc::clone(&allocate_count),
                    delete_count: Rc::clone(&delete_count),
                }));
            fake_host
                .borrow_mut()
                .allocators
                .insert(HeapKey::new(sysmem_heap::HEAP_TYPE_SYSTEM_RAM, 0), faulty);
            let host_dyn = FakeSysmemHost::as_dyn(&fake_host);
            let (_lbc, coll) = create_gpu_display_collection(&host_dyn, 3);
            let res = coll.wait_for_all_buffers_allocated().await;
            assert!(
                matches!(
                    res,
                    Ok(Err(fsysmem2::Error::NoMemory))
                        | Err(fidl::Error::ClientChannelClosed {
                            epitaph: fidl::Epitaph::Explicit(Err(zx::Status::INTERNAL)),
                            ..
                        })
                ),
                "expected NoMemory (or INTERNAL epitaph after auto-fail), got {res:?}"
            );
            assert_eq!(allocate_count.get(), 3);
            assert_eq!(delete_count.get(), allocate_count.get());
        }
    }

    #[fuchsia::test]
    async fn eager_commit_named_multi_buffer_collection_names_children_by_index() {
        let fake_host = FakeSysmemHost::new();
        fake_host.borrow_mut().settings.eager_commit_non_cpu_gfx = true;
        let host_dyn = FakeSysmemHost::as_dyn(&fake_host);

        let (tok_client, tok_server) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        let lbc = LogicalBufferCollection::create_v2(Rc::clone(&host_dyn), tok_server, None);
        let coll = bind_v2_token(&host_dyn, tok_client);
        coll.set_name(&fsysmem2::NodeSetNameRequest {
            priority: Some(10),
            name: Some("GpuSwapchain".to_string()),
            ..Default::default()
        })
        .unwrap();
        let mut constraints = basic_image_constraints(2, fimages2::PixelFormat::R8G8B8A8, 64, 64);
        constraints.usage = Some(fsysmem2::BufferUsage {
            display: Some(fsysmem2::DISPLAY_USAGE_LAYER),
            vulkan: Some(fsysmem2::VULKAN_IMAGE_USAGE_COLOR_ATTACHMENT),
            ..Default::default()
        });
        coll.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(constraints),
            ..Default::default()
        })
        .unwrap();
        let bci = coll
            .wait_for_all_buffers_allocated()
            .await
            .unwrap()
            .expect("named alloc succeeded")
            .buffer_collection_info
            .unwrap();
        let expected_policy = if probe_kernel_wc_slice_support() {
            zx::CachePolicy::WriteCombining
        } else {
            zx::CachePolicy::Cached
        };
        let buffers = bci.buffers.unwrap();
        assert_eq!(buffers.len(), 2);
        for (i, buf) in buffers.into_iter().enumerate() {
            let vmo = buf.vmo.unwrap();
            assert_eq!(vmo.get_name().unwrap().as_bstr(), format!("GpuSwapchain:{i}"));
            let info = vmo.info().unwrap();
            assert_eq!(info.cache_policy(), expected_policy);
            assert!(info.size_bytes > 0);
            let parent_info = lbc.borrow().parent_vmo_info(i as u32).unwrap();
            assert_eq!(parent_info.populated_bytes, parent_info.size_bytes);
            assert!(parent_info.size_bytes > 0);
        }
    }

    fn size_independent_participant_constraints(
        bytes_per_row_divisor: u32,
        max_width: Option<u32>,
        max_height: Option<u32>,
    ) -> fsysmem2::BufferCollectionConstraints {
        fsysmem2::BufferCollectionConstraints {
            usage: Some(fsysmem2::BufferUsage {
                vulkan: Some(fsysmem2::VULKAN_IMAGE_USAGE_SAMPLED),
                ..Default::default()
            }),
            buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                cpu_domain_supported: Some(true),
                ram_domain_supported: Some(true),
                ..Default::default()
            }),
            image_format_constraints: Some(vec![fsysmem2::ImageFormatConstraints {
                pixel_format: Some(fimages2::PixelFormat::R8G8B8A8),
                color_spaces: Some(vec![fimages2::ColorSpace::Srgb]),
                bytes_per_row_divisor: Some(bytes_per_row_divisor),
                max_size: match (max_width, max_height) {
                    (Some(w), Some(h)) => Some(fmath::SizeU { width: w, height: h }),
                    _ => None,
                },
                ..Default::default()
            }]),
            ..Default::default()
        }
    }

    async fn learn_single_participant_oplock(
        host_dyn: &Rc<RefCell<dyn SysmemHost>>,
        allocator_id: u64,
        participant_constraints: fsysmem2::BufferCollectionConstraints,
    ) -> (ClientEnd<fsysmem2::ConstraintsOplockMarker>, zx::EventPair) {
        let debug_info =
            ClientDebugInfo { name: format!("alloc-{allocator_id}"), id: allocator_id };
        let (tok_client, tok_server) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        let _lbc = LogicalBufferCollection::create_v2_with_allocator_id(
            Rc::clone(host_dyn),
            tok_server,
            Some(&debug_info),
            allocator_id,
        );
        let tok_proxy = tok_client.into_proxy();
        let (part_tok_client, part_tok_server) =
            create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        tok_proxy
            .duplicate(fsysmem2::BufferCollectionTokenDuplicateRequest {
                rights_attenuation_mask: Some(zx::Rights::SAME_RIGHTS),
                token_request: Some(part_tok_server),
                ..Default::default()
            })
            .unwrap();
        let part_tok_proxy = part_tok_client.into_proxy();
        let (oplock_client, oplock_server) =
            create_endpoints::<fsysmem2::ConstraintsOplockMarker>();
        part_tok_proxy
            .attach_speculative_oplock(
                fsysmem2::BufferCollectionTokenAttachSpeculativeOplockRequest {
                    oplock_request: Some(oplock_server),
                    ..Default::default()
                },
            )
            .unwrap();
        tok_proxy.sync().await.unwrap();

        let init_coll = bind_v2_token(host_dyn, tok_proxy.into_client_end().unwrap());
        let part_coll = bind_v2_token(host_dyn, part_tok_proxy.into_client_end().unwrap());
        let (part_ep_client, part_ep_server) = zx::EventPair::create();
        part_coll
            .opt_in_to_constraints_oplock(fsysmem2::NodeOptInToConstraintsOplockRequest {
                server_end: Some(part_ep_server),
                ..Default::default()
            })
            .unwrap();
        part_coll
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(participant_constraints),
                ..Default::default()
            })
            .unwrap();
        part_coll.release().unwrap();
        drop(part_coll);

        init_coll
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(basic_image_constraints(
                    1,
                    fimages2::PixelFormat::R8G8B8A8,
                    64,
                    64,
                )),
                ..Default::default()
            })
            .unwrap();
        init_coll.wait_for_all_buffers_allocated().await.unwrap().expect("learn alloc succeeded");
        (oplock_client, part_ep_client)
    }

    async fn learn_token_group_oplock(
        host_dyn: &Rc<RefCell<dyn SysmemHost>>,
        opt_in_group: bool,
        opt_in_fallback_child: bool,
    ) -> (ClientEnd<fsysmem2::ConstraintsOplockMarker>, Vec<zx::EventPair>) {
        let (tok_client, tok_server) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        let _lbc = LogicalBufferCollection::create_v2(Rc::clone(host_dyn), tok_server, None);
        let tok_proxy = tok_client.into_proxy();
        let (hub_tok_client, hub_tok_server) =
            create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        tok_proxy
            .duplicate(fsysmem2::BufferCollectionTokenDuplicateRequest {
                rights_attenuation_mask: Some(zx::Rights::SAME_RIGHTS),
                token_request: Some(hub_tok_server),
                ..Default::default()
            })
            .unwrap();
        let hub_tok_proxy = hub_tok_client.into_proxy();
        let (oplock_client, oplock_server) =
            create_endpoints::<fsysmem2::ConstraintsOplockMarker>();
        hub_tok_proxy
            .attach_speculative_oplock(
                fsysmem2::BufferCollectionTokenAttachSpeculativeOplockRequest {
                    oplock_request: Some(oplock_server),
                    ..Default::default()
                },
            )
            .unwrap();
        tok_proxy.sync().await.unwrap();

        let mut participant_eps = Vec::new();
        let (hub_ep_c, hub_ep_s) = zx::EventPair::create();
        participant_eps.push(hub_ep_c);
        hub_tok_proxy
            .opt_in_to_constraints_oplock(fsysmem2::NodeOptInToConstraintsOplockRequest {
                server_end: Some(hub_ep_s),
                ..Default::default()
            })
            .unwrap();

        let (group_client, group_server) =
            create_endpoints::<fsysmem2::BufferCollectionTokenGroupMarker>();
        hub_tok_proxy
            .create_buffer_collection_token_group(
                fsysmem2::BufferCollectionTokenCreateBufferCollectionTokenGroupRequest {
                    group_request: Some(group_server),
                    ..Default::default()
                },
            )
            .unwrap();
        let group_proxy = group_client.into_proxy();
        if opt_in_group {
            let (grp_ep_c, grp_ep_s) = zx::EventPair::create();
            participant_eps.push(grp_ep_c);
            group_proxy
                .opt_in_to_constraints_oplock(fsysmem2::NodeOptInToConstraintsOplockRequest {
                    server_end: Some(grp_ep_s),
                    ..Default::default()
                })
                .unwrap();
        }

        let (c0_tok_client, c0_tok_server) =
            create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        group_proxy
            .create_child(fsysmem2::BufferCollectionTokenGroupCreateChildRequest {
                token_request: Some(c0_tok_server),
                rights_attenuation_mask: Some(zx::Rights::SAME_RIGHTS),
                ..Default::default()
            })
            .unwrap();
        let (c1_tok_client, c1_tok_server) =
            create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        group_proxy
            .create_child(fsysmem2::BufferCollectionTokenGroupCreateChildRequest {
                token_request: Some(c1_tok_server),
                rights_attenuation_mask: Some(zx::Rights::SAME_RIGHTS),
                ..Default::default()
            })
            .unwrap();
        group_proxy.all_children_present().unwrap();
        group_proxy.sync().await.unwrap();
        hub_tok_proxy.release().unwrap();
        drop(hub_tok_proxy);

        let c0_coll = bind_v2_token(host_dyn, c0_tok_client);
        let (c0_ep_c, c0_ep_s) = zx::EventPair::create();
        participant_eps.push(c0_ep_c);
        c0_coll
            .opt_in_to_constraints_oplock(fsysmem2::NodeOptInToConstraintsOplockRequest {
                server_end: Some(c0_ep_s),
                ..Default::default()
            })
            .unwrap();
        c0_coll
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(size_independent_participant_constraints(
                    256,
                    Some(128),
                    Some(128),
                )),
                ..Default::default()
            })
            .unwrap();
        c0_coll.release().unwrap();
        drop(c0_coll);

        let c1_tok_proxy = c1_tok_client.into_proxy();
        if opt_in_fallback_child {
            let (c1_ep_c, c1_ep_s) = zx::EventPair::create();
            participant_eps.push(c1_ep_c);
            c1_tok_proxy
                .opt_in_to_constraints_oplock(fsysmem2::NodeOptInToConstraintsOplockRequest {
                    server_end: Some(c1_ep_s),
                    ..Default::default()
                })
                .unwrap();
        }
        c1_tok_proxy.release().unwrap();
        drop(c1_tok_proxy);
        group_proxy.release().unwrap();
        drop(group_proxy);

        let init_coll = bind_v2_token(host_dyn, tok_proxy.into_client_end().unwrap());
        init_coll
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(basic_image_constraints(
                    1,
                    fimages2::PixelFormat::R8G8B8A8,
                    64,
                    64,
                )),
                ..Default::default()
            })
            .unwrap();
        init_coll.wait_for_all_buffers_allocated().await.unwrap().expect("group learn ok");
        (oplock_client, participant_eps)
    }

    async fn reuse_oplock_zero_sync(
        host_dyn: &Rc<RefCell<dyn SysmemHost>>,
        oplock_client: ClientEnd<fsysmem2::ConstraintsOplockMarker>,
        width: u32,
        height: u32,
    ) -> (
        ClientEnd<fsysmem2::ConstraintsOplockMarker>,
        Result<fsysmem2::BufferCollectionInfo, fsysmem2::Error>,
    ) {
        let oplock_proxy = oplock_client.into_proxy();
        let (next_client, next_server) = create_endpoints::<fsysmem2::ConstraintsOplockMarker>();
        oplock_proxy
            .duplicate(fsysmem2::ConstraintsOplockDuplicateRequest {
                oplock_request: Some(next_server),
                ..Default::default()
            })
            .unwrap();
        let transfer_client = oplock_proxy.into_client_end().unwrap();

        let (tok_client, tok_server) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        let _lbc = LogicalBufferCollection::create_v2(Rc::clone(host_dyn), tok_server, None);
        let coll = bind_v2_token(host_dyn, tok_client);
        coll.attach_cached_subtree(fsysmem2::BufferCollectionAttachCachedSubtreeRequest {
            oplock: Some(transfer_client),
            ..Default::default()
        })
        .unwrap();
        coll.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(basic_image_constraints(
                1,
                fimages2::PixelFormat::R8G8B8A8,
                width,
                height,
            )),
            ..Default::default()
        })
        .unwrap();
        let res = coll
            .wait_for_all_buffers_allocated()
            .await
            .expect("FIDL call succeeded")
            .map(|resp| resp.buffer_collection_info.unwrap());
        (next_client, res)
    }

    #[fuchsia::test]
    async fn oplock_basic_learn_and_zero_sync_reuse() {
        let fake_host = FakeSysmemHost::new();
        let host_dyn = FakeSysmemHost::as_dyn(&fake_host);

        let (oplock_client, part_ep_client) = learn_single_participant_oplock(
            &host_dyn,
            1,
            size_independent_participant_constraints(256, None, None),
        )
        .await;
        assert_eq!(fake_host.borrow().oplock_registry.borrow().active_oplock_count(), 1);

        // Zero-Sync() reuse with 128x128.
        let (oplock1_client, res1) =
            reuse_oplock_zero_sync(&host_dyn, oplock_client, 128, 128).await;
        let s1 = res1.expect("cached alloc 1 succeeded").settings.unwrap();
        assert_eq!(s1.image_format_constraints.as_ref().unwrap().bytes_per_row_divisor, Some(256));
        assert_eq!(
            s1.image_format_constraints.as_ref().unwrap().min_size,
            Some(fmath::SizeU { width: 128, height: 128 })
        );
        assert!(s1.buffer_settings.as_ref().unwrap().size_bytes.unwrap() >= 128 * 4 * 128);

        // Second reuse with 32x32.
        let (oplock2_client, res2) =
            reuse_oplock_zero_sync(&host_dyn, oplock1_client, 32, 32).await;
        assert_eq!(
            res2.expect("cached alloc 2 succeeded")
                .settings
                .unwrap()
                .image_format_constraints
                .unwrap()
                .bytes_per_row_divisor,
            Some(256)
        );

        drop((oplock2_client, part_ep_client));
    }

    #[fuchsia::test]
    async fn oplock_participant_close_revokes_synchronously() {
        let fake_host = FakeSysmemHost::new();
        let host_dyn = FakeSysmemHost::as_dyn(&fake_host);

        let (oplock_client, part_ep_client) = learn_single_participant_oplock(
            &host_dyn,
            1,
            size_independent_participant_constraints(256, None, None),
        )
        .await;

        // Multi-initiator invalidation: Duplicate() + Sync().await BEFORE dropping
        // participant so both channels are registered and observe synchronous PEER_CLOSED.
        let oplock_proxy = oplock_client.into_proxy();
        let (oplock1_client, oplock1_server) =
            create_endpoints::<fsysmem2::ConstraintsOplockMarker>();
        oplock_proxy
            .duplicate(fsysmem2::ConstraintsOplockDuplicateRequest {
                oplock_request: Some(oplock1_server),
                ..Default::default()
            })
            .unwrap();
        oplock_proxy.sync().await.unwrap();
        let oplock0_client = oplock_proxy.into_client_end().unwrap();

        // Drain AttachCachedSubtree() into attached_oplocks BEFORE dropping participant so
        // sweep_and_check_active() is guaranteed to run on maybe_allocate().
        let (tok2_client, tok2_server) =
            create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        let lbc2 = LogicalBufferCollection::create_v2(Rc::clone(&host_dyn), tok2_server, None);
        let coll2 = bind_v2_token(&host_dyn, tok2_client);
        coll2
            .attach_cached_subtree(fsysmem2::BufferCollectionAttachCachedSubtreeRequest {
                oplock: Some(oplock0_client),
                ..Default::default()
            })
            .unwrap();
        coll2.sync().await.unwrap();
        for _ in 0..64 {
            if lbc2.borrow().pending_cached_subtree_count == 0 {
                break;
            }
            yield_now().await;
        }
        assert_eq!(lbc2.borrow().pending_cached_subtree_count, 0);
        assert_eq!(lbc2.borrow().attached_oplocks.len(), 1);

        // Close participant eventpair and immediately trigger allocation without yielding.
        drop(part_ep_client);
        coll2
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(basic_image_constraints(
                    1,
                    fimages2::PixelFormat::R8G8B8A8,
                    64,
                    64,
                )),
                ..Default::default()
            })
            .unwrap();

        // Must deliver exact Ok(Err(OplockInvalidated)) reliably.
        let err = coll2.wait_for_all_buffers_allocated().await;
        assert!(
            matches!(err, Ok(Err(fsysmem2::Error::OplockInvalidated))),
            "expected exact Ok(Err(OplockInvalidated)), got {err:?}"
        );
        // CheckAllBuffersAllocated() must also return OplockInvalidated while channel stays open.
        assert_eq!(
            coll2.check_all_buffers_allocated().await.unwrap(),
            Err(fsysmem2::Error::OplockInvalidated)
        );
        // Initiator duplicate channel must already observe non-blocking PEER_CLOSED.
        assert_eq!(
            oplock1_client
                .channel()
                .wait_one(zx::Signals::CHANNEL_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST)
                .to_result(),
            Ok(zx::Signals::CHANNEL_PEER_CLOSED)
        );
        assert_eq!(fake_host.borrow().oplock_registry.borrow().active_oplock_count(), 0);
        assert_eq!(fake_host.borrow().oplock_registry.borrow().active_koid_count(), 0);
    }

    #[fuchsia::test]
    async fn oplock_token_group_full_subtree_and_fallback_child() {
        let fake_host = FakeSysmemHost::new();
        let host_dyn = FakeSysmemHost::as_dyn(&fake_host);

        let (oplock_client, participant_eps) = learn_token_group_oplock(
            &host_dyn, /*opt_in_group=*/ true, /*opt_in_fallback=*/ true,
        )
        .await;

        // First reuse: 64x64 with pipelined Duplicate() -> child 0 preferred (divisor 256).
        let (oplock1_client, res_64) =
            reuse_oplock_zero_sync(&host_dyn, oplock_client, 64, 64).await;
        assert_eq!(
            res_64
                .expect("64x64 reuse succeeded")
                .settings
                .unwrap()
                .image_format_constraints
                .unwrap()
                .bytes_per_row_divisor,
            Some(256)
        );

        // Final one-shot 256x256 reuse (exceeds child 0's 128x128 max_size) -> falls back to
        // child 1 (divisor 4) and closes all participant handles & zeros registry counts.
        let (tok2_client, tok2_server) =
            create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        let _lbc2 = LogicalBufferCollection::create_v2(Rc::clone(&host_dyn), tok2_server, None);
        let coll2 = bind_v2_token(&host_dyn, tok2_client);
        coll2
            .attach_cached_subtree(fsysmem2::BufferCollectionAttachCachedSubtreeRequest {
                oplock: Some(oplock1_client),
                ..Default::default()
            })
            .unwrap();
        coll2
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(basic_image_constraints(
                    1,
                    fimages2::PixelFormat::R8G8B8A8,
                    256,
                    256,
                )),
                ..Default::default()
            })
            .unwrap();
        let bci2 = coll2
            .wait_for_all_buffers_allocated()
            .await
            .unwrap()
            .expect("cached TokenGroup fallback to child 1 succeeded")
            .buffer_collection_info
            .unwrap();
        assert_eq!(
            bci2.settings.unwrap().image_format_constraints.unwrap().bytes_per_row_divisor,
            Some(4)
        );
        for ep in &participant_eps {
            assert_eq!(
                ep.wait_one(
                    zx::Signals::EVENTPAIR_PEER_CLOSED,
                    zx::MonotonicInstant::INFINITE_PAST
                )
                .to_result(),
                Ok(zx::Signals::EVENTPAIR_PEER_CLOSED)
            );
        }
        assert_eq!(fake_host.borrow().oplock_registry.borrow().active_oplock_count(), 0);
        assert_eq!(fake_host.borrow().oplock_registry.borrow().active_koid_count(), 0);
    }

    #[fuchsia::test]
    async fn oplock_token_group_rejected_when_group_or_fallback_child_does_not_opt_in() {
        let fake_host = FakeSysmemHost::new();
        let host_dyn = FakeSysmemHost::as_dyn(&fake_host);

        // 1. Omitting opt-in on fallback child rejects oplock synchronously.
        let (oplock1, eps1) = learn_token_group_oplock(
            &host_dyn, /*opt_in_group=*/ true, /*opt_in_fallback=*/ false,
        )
        .await;
        assert_eq!(
            oplock1
                .channel()
                .wait_one(zx::Signals::CHANNEL_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST)
                .to_result(),
            Ok(zx::Signals::CHANNEL_PEER_CLOSED)
        );
        for ep in &eps1 {
            assert_eq!(
                ep.wait_one(
                    zx::Signals::EVENTPAIR_PEER_CLOSED,
                    zx::MonotonicInstant::INFINITE_PAST
                )
                .to_result(),
                Ok(zx::Signals::EVENTPAIR_PEER_CLOSED)
            );
        }
        assert_eq!(fake_host.borrow().oplock_registry.borrow().active_oplock_count(), 0);

        // 2. Omitting opt-in on TokenGroup itself rejects oplock synchronously.
        let (oplock2, eps2) = learn_token_group_oplock(
            &host_dyn, /*opt_in_group=*/ false, /*opt_in_fallback=*/ true,
        )
        .await;
        assert_eq!(
            oplock2
                .channel()
                .wait_one(zx::Signals::CHANNEL_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST)
                .to_result(),
            Ok(zx::Signals::CHANNEL_PEER_CLOSED)
        );
        for ep in &eps2 {
            assert_eq!(
                ep.wait_one(
                    zx::Signals::EVENTPAIR_PEER_CLOSED,
                    zx::MonotonicInstant::INFINITE_PAST
                )
                .to_result(),
                Ok(zx::Signals::EVENTPAIR_PEER_CLOSED)
            );
        }
        assert_eq!(fake_host.borrow().oplock_registry.borrow().active_oplock_count(), 0);
    }

    #[fuchsia::test]
    async fn oplock_rejected_synchronously_when_min_size_bytes_set_with_image_format_constraints() {
        let fake_host = FakeSysmemHost::new();
        let host_dyn = FakeSysmemHost::as_dyn(&fake_host);

        let mut bad_constraints = size_independent_participant_constraints(256, None, None);
        bad_constraints.buffer_memory_constraints.as_mut().unwrap().min_size_bytes = Some(4096);
        let (oplock_client, part_ep_client) =
            learn_single_participant_oplock(&host_dyn, 1, bad_constraints).await;

        // Non-blocking PEER_CLOSED must already be asserted right after
        // wait_for_all_buffers_allocated() returns.
        assert_eq!(
            oplock_client
                .channel()
                .wait_one(zx::Signals::CHANNEL_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST)
                .to_result(),
            Ok(zx::Signals::CHANNEL_PEER_CLOSED)
        );
        assert_eq!(
            part_ep_client
                .wait_one(zx::Signals::EVENTPAIR_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST)
                .to_result(),
            Ok(zx::Signals::EVENTPAIR_PEER_CLOSED)
        );
        assert_eq!(fake_host.borrow().oplock_registry.borrow().active_oplock_count(), 0);
    }

    #[fuchsia::test]
    async fn oplock_eviction_caps_per_allocator_and_global_lru() {
        let fake_host = FakeSysmemHost::new();
        // Per-allocator cap = 2, global cap = 3.
        fake_host.borrow_mut().oplock_registry = Rc::new(RefCell::new(OplockRegistry::new(2, 3)));
        let host_dyn = FakeSysmemHost::as_dyn(&fake_host);

        let c = size_independent_participant_constraints(256, None, None);
        let (o_a1, p_a1) = learn_single_participant_oplock(&host_dyn, 100, c.clone()).await;
        let (o_a2, p_a2) = learn_single_participant_oplock(&host_dyn, 100, c.clone()).await;

        // Reuse o_a1 BEFORE learning o_a3 so o_a2 becomes LRU and is evicted instead of o_a1.
        let (o_a1, res) = reuse_oplock_zero_sync(&host_dyn, o_a1, 64, 64).await;
        assert!(res.is_ok());

        let (o_a3, p_a3) = learn_single_participant_oplock(&host_dyn, 100, c.clone()).await;
        assert_eq!(
            o_a2.channel()
                .wait_one(zx::Signals::CHANNEL_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST)
                .to_result(),
            Ok(zx::Signals::CHANNEL_PEER_CLOSED)
        );
        assert_eq!(
            p_a2.wait_one(zx::Signals::EVENTPAIR_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST)
                .to_result(),
            Ok(zx::Signals::EVENTPAIR_PEER_CLOSED)
        );
        assert_eq!(
            o_a1.channel()
                .wait_one(zx::Signals::CHANNEL_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST)
                .to_result(),
            Err(zx::Status::TIMED_OUT)
        );
        assert_eq!(fake_host.borrow().oplock_registry.borrow().active_oplock_count(), 2);

        // Allocator 200 learns 2 oplocks -> global cap (3) evicts o_a1 (now LRU globally).
        let (_o_b1, _p_b1) = learn_single_participant_oplock(&host_dyn, 200, c.clone()).await;
        assert_eq!(fake_host.borrow().oplock_registry.borrow().active_oplock_count(), 3);
        let (_o_b2, _p_b2) = learn_single_participant_oplock(&host_dyn, 200, c).await;
        assert_eq!(
            o_a1.channel()
                .wait_one(zx::Signals::CHANNEL_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST)
                .to_result(),
            Ok(zx::Signals::CHANNEL_PEER_CLOSED)
        );
        assert_eq!(
            p_a1.wait_one(zx::Signals::EVENTPAIR_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST)
                .to_result(),
            Ok(zx::Signals::EVENTPAIR_PEER_CLOSED)
        );
        assert_eq!(fake_host.borrow().oplock_registry.borrow().active_oplock_count(), 3);
        assert_eq!(
            o_a3.channel()
                .wait_one(zx::Signals::CHANNEL_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST)
                .to_result(),
            Err(zx::Status::TIMED_OUT)
        );
        drop((o_a3, p_a3));
    }

    #[fuchsia::test]
    async fn oplock_error_delivery_koid_miss_speculative_and_two_v2_collections() {
        let fake_host = FakeSysmemHost::new();
        let host_dyn = FakeSysmemHost::as_dyn(&fake_host);

        // 1. Koid-miss (unknown oplock) with pipelined SetConstraints + WaitForAllBuffersAllocated.
        let (fake_oplock_c, _fake_oplock_s) =
            create_endpoints::<fsysmem2::ConstraintsOplockMarker>();
        let (tok_c, tok_s) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        let _lbc = LogicalBufferCollection::create_v2(Rc::clone(&host_dyn), tok_s, None);
        let coll = bind_v2_token(&host_dyn, tok_c);
        coll.attach_cached_subtree(fsysmem2::BufferCollectionAttachCachedSubtreeRequest {
            oplock: Some(fake_oplock_c),
            ..Default::default()
        })
        .unwrap();
        coll.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(basic_image_constraints(1, fimages2::PixelFormat::R8G8B8A8, 64, 64)),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(
            coll.wait_for_all_buffers_allocated().await.unwrap(),
            Err(fsysmem2::Error::OplockInvalidated)
        );
        assert_eq!(
            coll.check_all_buffers_allocated().await.unwrap(),
            Err(fsysmem2::Error::OplockInvalidated)
        );

        // 2. Attaching a still-Speculative oplock fails attacher without invalidating learning oplock.
        let (ltok_c, ltok_s) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        let _lbc_learn = LogicalBufferCollection::create_v2(Rc::clone(&host_dyn), ltok_s, None);
        let ltok_proxy = ltok_c.into_proxy();
        let (lpart_c, lpart_s) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        ltok_proxy
            .duplicate(fsysmem2::BufferCollectionTokenDuplicateRequest {
                rights_attenuation_mask: Some(zx::Rights::SAME_RIGHTS),
                token_request: Some(lpart_s),
                ..Default::default()
            })
            .unwrap();
        let lpart_proxy = lpart_c.into_proxy();
        let (spec_c, spec_s) = create_endpoints::<fsysmem2::ConstraintsOplockMarker>();
        lpart_proxy
            .attach_speculative_oplock(
                fsysmem2::BufferCollectionTokenAttachSpeculativeOplockRequest {
                    oplock_request: Some(spec_s),
                    ..Default::default()
                },
            )
            .unwrap();
        ltok_proxy.sync().await.unwrap();
        let spec_proxy = spec_c.into_proxy();
        let (spec_dup_c, spec_dup_s) = create_endpoints::<fsysmem2::ConstraintsOplockMarker>();
        spec_proxy
            .duplicate(fsysmem2::ConstraintsOplockDuplicateRequest {
                oplock_request: Some(spec_dup_s),
                ..Default::default()
            })
            .unwrap();
        spec_proxy.sync().await.unwrap();

        let (att_tok_c, att_tok_s) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        let _lbc_att = LogicalBufferCollection::create_v2(Rc::clone(&host_dyn), att_tok_s, None);
        let att_coll = bind_v2_token(&host_dyn, att_tok_c);
        att_coll
            .attach_cached_subtree(fsysmem2::BufferCollectionAttachCachedSubtreeRequest {
                oplock: Some(spec_dup_c),
                ..Default::default()
            })
            .unwrap();
        att_coll
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(basic_image_constraints(
                    1,
                    fimages2::PixelFormat::R8G8B8A8,
                    64,
                    64,
                )),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            att_coll.wait_for_all_buffers_allocated().await.unwrap(),
            Err(fsysmem2::Error::OplockInvalidated)
        );
        // Learning oplock must still be open!
        assert_eq!(
            spec_proxy
                .as_channel()
                .as_ref()
                .wait_one(zx::Signals::CHANNEL_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST)
                .to_result(),
            Err(zx::Status::TIMED_OUT)
        );

        // 3. Two V2 collections on an OplockInvalidated collection: dropping A does not kill B.
        let (t2_c, t2_s) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        let _lbc2 = LogicalBufferCollection::create_v2(Rc::clone(&host_dyn), t2_s, None);
        let t2_proxy = t2_c.into_proxy();
        let (t2b_c, t2b_s) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        t2_proxy
            .duplicate(fsysmem2::BufferCollectionTokenDuplicateRequest {
                rights_attenuation_mask: Some(zx::Rights::SAME_RIGHTS),
                token_request: Some(t2b_s),
                ..Default::default()
            })
            .unwrap();
        t2_proxy.sync().await.unwrap();
        let coll_a = bind_v2_token(&host_dyn, t2_proxy.into_client_end().unwrap());
        let coll_b = bind_v2_token(&host_dyn, t2b_c);
        let (bad_op_c, _bad_op_s) = create_endpoints::<fsysmem2::ConstraintsOplockMarker>();
        coll_a
            .attach_cached_subtree(fsysmem2::BufferCollectionAttachCachedSubtreeRequest {
                oplock: Some(bad_op_c),
                ..Default::default()
            })
            .unwrap();
        coll_a
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(basic_image_constraints(
                    1,
                    fimages2::PixelFormat::R8G8B8A8,
                    64,
                    64,
                )),
                ..Default::default()
            })
            .unwrap();
        coll_b
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(basic_image_constraints(
                    1,
                    fimages2::PixelFormat::R8G8B8A8,
                    64,
                    64,
                )),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            coll_a.wait_for_all_buffers_allocated().await.unwrap(),
            Err(fsysmem2::Error::OplockInvalidated)
        );
        // Drop coll_a without Release(); coll_b must still receive OplockInvalidated!
        drop(coll_a);
        assert_eq!(
            coll_b.wait_for_all_buffers_allocated().await.unwrap(),
            Err(fsysmem2::Error::OplockInvalidated)
        );
    }

    #[fuchsia::test]
    async fn oplock_failed_learning_closes_synchronously_and_must_match_vmo_rejected() {
        let fake_host = FakeSysmemHost::new();
        let host_dyn = FakeSysmemHost::as_dyn(&fake_host);

        // 1. Failed learning allocation closes speculative oplock BEFORE Wait replies.
        let (tok_c, tok_s) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        let _lbc = LogicalBufferCollection::create_v2(Rc::clone(&host_dyn), tok_s, None);
        let tok_proxy = tok_c.into_proxy();
        let (op_c, op_s) = create_endpoints::<fsysmem2::ConstraintsOplockMarker>();
        tok_proxy
            .attach_speculative_oplock(
                fsysmem2::BufferCollectionTokenAttachSpeculativeOplockRequest {
                    oplock_request: Some(op_s),
                    ..Default::default()
                },
            )
            .unwrap();
        let coll = bind_v2_token(&host_dyn, tok_proxy.into_client_end().unwrap());
        let (_ep_c, ep_s) = zx::EventPair::create();
        coll.opt_in_to_constraints_oplock(fsysmem2::NodeOptInToConstraintsOplockRequest {
            server_end: Some(ep_s),
            ..Default::default()
        })
        .unwrap();
        // Empty constraints -> ConstraintsIntersectionEmpty failure.
        coll.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest::default()).unwrap();
        let res = coll.wait_for_all_buffers_allocated().await;
        assert!(res.is_err() || matches!(res, Ok(Err(_))));
        assert_eq!(
            op_c.channel()
                .wait_one(zx::Signals::CHANNEL_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST)
                .to_result(),
            Ok(zx::Signals::CHANNEL_PEER_CLOSED)
        );
        assert_eq!(fake_host.borrow().oplock_registry.borrow().active_oplock_count(), 0);

        // 2. Opted-in participant passing must_match_vmo rejects oplock.
        let (src_tok_c, src_tok_s) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        let _src_lbc = LogicalBufferCollection::create_v2(Rc::clone(&host_dyn), src_tok_s, None);
        let src_coll = bind_v2_token(&host_dyn, src_tok_c);
        src_coll
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(basic_image_constraints(
                    1,
                    fimages2::PixelFormat::R8G8B8A8,
                    64,
                    64,
                )),
                ..Default::default()
            })
            .unwrap();
        let src_vmo = src_coll
            .wait_for_all_buffers_allocated()
            .await
            .unwrap()
            .unwrap()
            .buffer_collection_info
            .unwrap()
            .buffers
            .unwrap()
            .into_iter()
            .next()
            .unwrap()
            .vmo
            .unwrap();

        let (t_c, t_s) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        let _lbc2 = LogicalBufferCollection::create_v2(Rc::clone(&host_dyn), t_s, None);
        let t_proxy = t_c.into_proxy();
        let (p_c, p_s) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        t_proxy
            .duplicate(fsysmem2::BufferCollectionTokenDuplicateRequest {
                rights_attenuation_mask: Some(zx::Rights::SAME_RIGHTS),
                token_request: Some(p_s),
                ..Default::default()
            })
            .unwrap();
        let p_proxy = p_c.into_proxy();
        let (mm_op_c, mm_op_s) = create_endpoints::<fsysmem2::ConstraintsOplockMarker>();
        p_proxy
            .attach_speculative_oplock(
                fsysmem2::BufferCollectionTokenAttachSpeculativeOplockRequest {
                    oplock_request: Some(mm_op_s),
                    ..Default::default()
                },
            )
            .unwrap();
        t_proxy.sync().await.unwrap();
        let ic = bind_v2_token(&host_dyn, t_proxy.into_client_end().unwrap());
        let pc = bind_v2_token(&host_dyn, p_proxy.into_client_end().unwrap());
        let (mm_ep_c, mm_ep_s) = zx::EventPair::create();
        pc.opt_in_to_constraints_oplock(fsysmem2::NodeOptInToConstraintsOplockRequest {
            server_end: Some(mm_ep_s),
            ..Default::default()
        })
        .unwrap();
        pc.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            must_match_vmo: Some(src_vmo),
            ..Default::default()
        })
        .unwrap();
        pc.release().unwrap();
        ic.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(basic_image_constraints(1, fimages2::PixelFormat::R8G8B8A8, 64, 64)),
            ..Default::default()
        })
        .unwrap();
        ic.wait_for_all_buffers_allocated().await.unwrap().expect("alloc with must_match_vmo ok");
        assert_eq!(
            mm_op_c
                .channel()
                .wait_one(zx::Signals::CHANNEL_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST)
                .to_result(),
            Ok(zx::Signals::CHANNEL_PEER_CLOSED)
        );
        assert_eq!(
            mm_ep_c
                .wait_one(zx::Signals::EVENTPAIR_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST)
                .to_result(),
            Ok(zx::Signals::EVENTPAIR_PEER_CLOSED)
        );
    }

    #[fuchsia::test]
    async fn oplock_per_id_opt_in_and_nested_ordering_and_caps() {
        let fake_host = FakeSysmemHost::new();
        let host_dyn = FakeSysmemHost::as_dyn(&fake_host);

        // 1. Node opts into outer oplock, then attaches inner oplock -> inner must NOT activate.
        let (t1_c, t1_s) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        let _lbc1 = LogicalBufferCollection::create_v2(Rc::clone(&host_dyn), t1_s, None);
        let t1_proxy = t1_c.into_proxy();
        let (outer_c, outer_s) = create_endpoints::<fsysmem2::ConstraintsOplockMarker>();
        t1_proxy
            .attach_speculative_oplock(
                fsysmem2::BufferCollectionTokenAttachSpeculativeOplockRequest {
                    oplock_request: Some(outer_s),
                    ..Default::default()
                },
            )
            .unwrap();
        let (ep1_c, ep1_s) = zx::EventPair::create();
        t1_proxy
            .opt_in_to_constraints_oplock(fsysmem2::NodeOptInToConstraintsOplockRequest {
                server_end: Some(ep1_s),
                ..Default::default()
            })
            .unwrap();
        let (inner_c, inner_s) = create_endpoints::<fsysmem2::ConstraintsOplockMarker>();
        t1_proxy
            .attach_speculative_oplock(
                fsysmem2::BufferCollectionTokenAttachSpeculativeOplockRequest {
                    oplock_request: Some(inner_s),
                    ..Default::default()
                },
            )
            .unwrap();
        // Verify `inner_c` was already closed when `attach_speculative_oplock` saw
        // `has_any_oplock_opt_in()`.
        t1_proxy.sync().await.unwrap();
        assert_eq!(
            inner_c
                .channel()
                .wait_one(zx::Signals::CHANNEL_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST)
                .to_result(),
            Ok(zx::Signals::CHANNEL_PEER_CLOSED)
        );
        drop((t1_proxy, outer_c, ep1_c));

        // 2. Ancestor attaches oplock AFTER child already created -> closed immediately.
        let (t2_c, t2_s) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        let _lbc2 = LogicalBufferCollection::create_v2(Rc::clone(&host_dyn), t2_s, None);
        let t2_proxy = t2_c.into_proxy();
        let (child_c, child_s) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        t2_proxy
            .duplicate(fsysmem2::BufferCollectionTokenDuplicateRequest {
                rights_attenuation_mask: Some(zx::Rights::SAME_RIGHTS),
                token_request: Some(child_s),
                ..Default::default()
            })
            .unwrap();
        let (late_op_c, late_op_s) = create_endpoints::<fsysmem2::ConstraintsOplockMarker>();
        t2_proxy
            .attach_speculative_oplock(
                fsysmem2::BufferCollectionTokenAttachSpeculativeOplockRequest {
                    oplock_request: Some(late_op_s),
                    ..Default::default()
                },
            )
            .unwrap();
        t2_proxy.sync().await.unwrap();
        assert_eq!(
            late_op_c
                .channel()
                .wait_one(zx::Signals::CHANNEL_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST)
                .to_result(),
            Ok(zx::Signals::CHANNEL_PEER_CLOSED)
        );
        drop((t2_proxy, child_c));

        // 3. Per-collection cap on AttachCachedSubtree (MAX_COUNT_DUPLICATES) fails with ProtocolDeviation.
        let (t3_c, t3_s) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        let _lbc3 = LogicalBufferCollection::create_v2(Rc::clone(&host_dyn), t3_s, None);
        let c3 = bind_v2_token(&host_dyn, t3_c);
        // AttachNodeTracking eventpair to verify the channel closes before the eventpair.
        let (track_c, track_s) = zx::EventPair::create();
        c3.attach_node_tracking(fsysmem2::NodeAttachNodeTrackingRequest {
            server_end: Some(track_s),
            ..Default::default()
        })
        .unwrap();
        for _ in 0..=fsysmem2::MAX_COUNT_DUPLICATES {
            let (dummy_c, _dummy_s) = create_endpoints::<fsysmem2::ConstraintsOplockMarker>();
            let _ =
                c3.attach_cached_subtree(fsysmem2::BufferCollectionAttachCachedSubtreeRequest {
                    oplock: Some(dummy_c),
                    ..Default::default()
                });
        }
        fasync::OnSignals::new(&track_c, zx::Signals::EVENTPAIR_PEER_CLOSED).await.unwrap();
        // Invariant: BufferCollection channel MUST already be closed by the time AttachNodeTracking fires.
        let sigs = c3
            .as_channel()
            .as_ref()
            .wait_one(zx::Signals::CHANNEL_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST)
            .to_result()
            .expect("c3 channel peer closed");
        assert!(sigs.contains(zx::Signals::CHANNEL_PEER_CLOSED));
    }

    #[fuchsia::test]
    async fn oplock_attach_token_isolation_and_secure_mem_retry_and_composition() {
        let fake_host = FakeSysmemHost::new();
        let host_dyn = FakeSysmemHost::as_dyn(&fake_host);

        let (op1, ep1) = learn_single_participant_oplock(
            &host_dyn,
            1,
            size_independent_participant_constraints(256, None, None),
        )
        .await;
        // 192 is not a divisor of 256, so lcm(256, 192, 64) = 768 proves op2 is not masked by op1.
        let (op2, ep2) = learn_single_participant_oplock(
            &host_dyn,
            1,
            size_independent_participant_constraints(192, None, None),
        )
        .await;

        // 1. Pre-allocation AttachToken() calling AttachCachedSubtree() fails only AttachToken().
        let (t1_c, t1_s) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        let _lbc1 = LogicalBufferCollection::create_v2(Rc::clone(&host_dyn), t1_s, None);
        let c1 = bind_v2_token(&host_dyn, t1_c);
        let (at_tok_c, at_tok_s) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        c1.attach_token(fsysmem2::BufferCollectionAttachTokenRequest {
            rights_attenuation_mask: Some(zx::Rights::SAME_RIGHTS),
            token_request: Some(at_tok_s),
            ..Default::default()
        })
        .unwrap();
        c1.sync().await.unwrap();
        // Speculative oplock on AttachToken() is dropped.
        let at_tok_proxy = at_tok_c.into_proxy();
        let (at_spec_c, at_spec_s) = create_endpoints::<fsysmem2::ConstraintsOplockMarker>();
        at_tok_proxy
            .attach_speculative_oplock(
                fsysmem2::BufferCollectionTokenAttachSpeculativeOplockRequest {
                    oplock_request: Some(at_spec_s),
                    ..Default::default()
                },
            )
            .unwrap();
        at_tok_proxy.sync().await.unwrap();
        assert_eq!(
            at_spec_c
                .channel()
                .wait_one(zx::Signals::CHANNEL_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST)
                .to_result(),
            Ok(zx::Signals::CHANNEL_PEER_CLOSED)
        );
        // AttachCachedSubtree() on AttachToken() fails ONLY the AttachToken(), not root c1.
        let at_coll = bind_v2_token(&host_dyn, at_tok_proxy.into_client_end().unwrap());
        let (bad_op_c, _bad_op_s) = create_endpoints::<fsysmem2::ConstraintsOplockMarker>();
        at_coll
            .attach_cached_subtree(fsysmem2::BufferCollectionAttachCachedSubtreeRequest {
                oplock: Some(bad_op_c),
                ..Default::default()
            })
            .unwrap();
        fasync::OnSignals::new(at_coll.as_channel(), zx::Signals::CHANNEL_PEER_CLOSED)
            .await
            .unwrap();
        // Root collection c1 still allocates cleanly!
        c1.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(basic_image_constraints(1, fimages2::PixelFormat::R8G8B8A8, 64, 64)),
            ..Default::default()
        })
        .unwrap();
        c1.wait_for_all_buffers_allocated()
            .await
            .unwrap()
            .expect("root alloc unaffected by AttachToken");

        // 2. Composing two AttachCachedSubtree() calls + live Duplicate() arriving after drain +
        //    post-allocation AttachCachedSubtree() rejection + late AttachToken() enforcing cached
        //    constraints.
        let (t2_c, t2_s) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        let lbc2 = LogicalBufferCollection::create_v2(Rc::clone(&host_dyn), t2_s, None);
        let t2_proxy = t2_c.into_proxy();
        let (live_dup_c, live_dup_s) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        t2_proxy
            .duplicate(fsysmem2::BufferCollectionTokenDuplicateRequest {
                rights_attenuation_mask: Some(zx::Rights::SAME_RIGHTS),
                token_request: Some(live_dup_s),
                ..Default::default()
            })
            .unwrap();
        t2_proxy.sync().await.unwrap();
        let c2 = bind_v2_token(&host_dyn, t2_proxy.into_client_end().unwrap());
        c2.attach_cached_subtree(fsysmem2::BufferCollectionAttachCachedSubtreeRequest {
            oplock: Some(op1),
            ..Default::default()
        })
        .unwrap();
        c2.attach_cached_subtree(fsysmem2::BufferCollectionAttachCachedSubtreeRequest {
            oplock: Some(op2),
            ..Default::default()
        })
        .unwrap();
        c2.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(basic_image_constraints(1, fimages2::PixelFormat::R8G8B8A8, 64, 64)),
            ..Default::default()
        })
        .unwrap();
        // Drain completes before live_dup sets constraints (!all_live_ready deferral).
        c2.sync().await.unwrap();
        for _ in 0..64 {
            if lbc2.borrow().pending_cached_subtree_count == 0 {
                break;
            }
            yield_now().await;
        }
        assert_eq!(lbc2.borrow().pending_cached_subtree_count, 0);
        assert_eq!(lbc2.borrow().attached_oplocks.len(), 2);
        let live_coll = bind_v2_token(&host_dyn, live_dup_c);
        live_coll
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(size_independent_participant_constraints(64, None, None)),
                ..Default::default()
            })
            .unwrap();
        let bci = c2
            .wait_for_all_buffers_allocated()
            .await
            .unwrap()
            .expect("composed alloc succeeded")
            .buffer_collection_info
            .unwrap();
        assert_eq!(
            bci.settings.unwrap().image_format_constraints.unwrap().bytes_per_row_divisor,
            Some(768)
        );
        // Late AttachToken() enforces spliced cached constraints (768 bytes/row > max 512).
        let (late_tok_c, late_tok_s) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        c2.attach_token(fsysmem2::BufferCollectionAttachTokenRequest {
            rights_attenuation_mask: Some(zx::Rights::SAME_RIGHTS),
            token_request: Some(late_tok_s),
            ..Default::default()
        })
        .unwrap();
        c2.sync().await.unwrap();
        let late_coll = bind_v2_token(&host_dyn, late_tok_c);
        let mut bad_late = size_independent_participant_constraints(64, None, None);
        bad_late.image_format_constraints.as_mut().unwrap()[0].max_bytes_per_row = Some(512);
        late_coll
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(bad_late),
                ..Default::default()
            })
            .unwrap();
        fasync::OnSignals::new(late_coll.as_channel(), zx::Signals::CHANNEL_PEER_CLOSED)
            .await
            .unwrap();
        // Post-allocation AttachCachedSubtree() is rejected.
        let (post_op_c, _post_op_s) = create_endpoints::<fsysmem2::ConstraintsOplockMarker>();
        c2.attach_cached_subtree(fsysmem2::BufferCollectionAttachCachedSubtreeRequest {
            oplock: Some(post_op_c),
            ..Default::default()
        })
        .unwrap();
        fasync::OnSignals::new(c2.as_channel(), zx::Signals::CHANNEL_PEER_CLOSED).await.unwrap();
        drop((ep1, ep2, live_coll));

        // 3. secure_mem_ready = false, revoke participant while waiting for RegisterSecureMem().
        let mut secure_part = size_independent_participant_constraints(256, None, None);
        secure_part.buffer_memory_constraints.as_mut().unwrap().inaccessible_domain_supported =
            Some(true);
        let (sec_op, sec_ep) = learn_single_participant_oplock(&host_dyn, 1, secure_part).await;
        fake_host.borrow_mut().secure_mem_ready = false;
        fake_host.borrow_mut().was_secure_mem_ready = false;

        let (ts_c, ts_s) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        let sec_lbc = LogicalBufferCollection::create_v2(Rc::clone(&host_dyn), ts_s, None);
        let sec_coll = bind_v2_token(&host_dyn, ts_c);
        sec_coll
            .attach_cached_subtree(fsysmem2::BufferCollectionAttachCachedSubtreeRequest {
                oplock: Some(sec_op),
                ..Default::default()
            })
            .unwrap();
        let mut sec_init = basic_image_constraints(1, fimages2::PixelFormat::R8G8B8A8, 64, 64);
        sec_init.buffer_memory_constraints.as_mut().unwrap().secure_required = Some(true);
        sec_init.buffer_memory_constraints.as_mut().unwrap().inaccessible_domain_supported =
            Some(true);
        sec_coll
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(sec_init),
                ..Default::default()
            })
            .unwrap();
        sec_coll.sync().await.unwrap();
        for _ in 0..64 {
            if sec_lbc.borrow().waiting_for_secure_allocators_ready {
                break;
            }
            yield_now().await;
        }
        assert_eq!(sec_lbc.borrow().pending_cached_subtree_count, 0);
        assert!(sec_lbc.borrow().cached_subtrees_spliced);
        assert!(sec_lbc.borrow().waiting_for_secure_allocators_ready);
        assert_eq!(sec_lbc.borrow().spliced_oplocks.len(), 1);
        // Revoke participant while waiting for RegisterSecureMem().
        drop(sec_ep);
        fake_host.borrow_mut().secure_mem_ready = true;
        fake_host.borrow_mut().was_secure_mem_ready = true;
        LogicalBufferCollection::maybe_allocate(&sec_lbc);
        assert_eq!(
            sec_coll.wait_for_all_buffers_allocated().await.unwrap(),
            Err(fsysmem2::Error::OplockInvalidated)
        );
    }

    #[fuchsia::test]
    async fn oplock_pending_vmo_commit_guards_and_group_snapshot() {
        // FakeSysmemHost with eager_commit_non_cpu_gfx + hold_vmo_commits enabled.
        let fake_host = FakeSysmemHost::new();
        fake_host.borrow_mut().settings.eager_commit_non_cpu_gfx = true;
        fake_host.borrow_mut().hold_vmo_commits = true;
        let host_dyn = FakeSysmemHost::as_dyn(&fake_host);

        let (tok_c, tok_s) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        let lbc = LogicalBufferCollection::create_v2(Rc::clone(&host_dyn), tok_s, None);
        let tok_proxy = tok_c.into_proxy();
        let (hub_c, hub_s) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        tok_proxy
            .duplicate(fsysmem2::BufferCollectionTokenDuplicateRequest {
                rights_attenuation_mask: Some(zx::Rights::SAME_RIGHTS),
                token_request: Some(hub_s),
                ..Default::default()
            })
            .unwrap();
        let hub_proxy = hub_c.into_proxy();
        let (op_c, op_s) = create_endpoints::<fsysmem2::ConstraintsOplockMarker>();
        hub_proxy
            .attach_speculative_oplock(
                fsysmem2::BufferCollectionTokenAttachSpeculativeOplockRequest {
                    oplock_request: Some(op_s),
                    ..Default::default()
                },
            )
            .unwrap();
        tok_proxy.sync().await.unwrap();

        let (hub_ep_c, hub_ep_s) = zx::EventPair::create();
        hub_proxy
            .opt_in_to_constraints_oplock(fsysmem2::NodeOptInToConstraintsOplockRequest {
                server_end: Some(hub_ep_s),
                ..Default::default()
            })
            .unwrap();
        let (grp_c, grp_s) = create_endpoints::<fsysmem2::BufferCollectionTokenGroupMarker>();
        hub_proxy
            .create_buffer_collection_token_group(
                fsysmem2::BufferCollectionTokenCreateBufferCollectionTokenGroupRequest {
                    group_request: Some(grp_s),
                    ..Default::default()
                },
            )
            .unwrap();
        let grp_proxy = grp_c.into_proxy();
        let (grp_ep_c, grp_ep_s) = zx::EventPair::create();
        grp_proxy
            .opt_in_to_constraints_oplock(fsysmem2::NodeOptInToConstraintsOplockRequest {
                server_end: Some(grp_ep_s),
                ..Default::default()
            })
            .unwrap();
        let (c0_c, c0_s) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        grp_proxy
            .create_child(fsysmem2::BufferCollectionTokenGroupCreateChildRequest {
                token_request: Some(c0_s),
                rights_attenuation_mask: Some(zx::Rights::SAME_RIGHTS),
                ..Default::default()
            })
            .unwrap();
        let (c1_c, c1_s) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        grp_proxy
            .create_child(fsysmem2::BufferCollectionTokenGroupCreateChildRequest {
                token_request: Some(c1_s),
                rights_attenuation_mask: Some(zx::Rights::SAME_RIGHTS),
                ..Default::default()
            })
            .unwrap();
        grp_proxy.all_children_present().unwrap();
        grp_proxy.sync().await.unwrap();
        hub_proxy.release().unwrap();
        drop(hub_proxy);

        let c0_coll = bind_v2_token(&host_dyn, c0_c);
        let (c0_ep_c, c0_ep_s) = zx::EventPair::create();
        c0_coll
            .opt_in_to_constraints_oplock(fsysmem2::NodeOptInToConstraintsOplockRequest {
                server_end: Some(c0_ep_s),
                ..Default::default()
            })
            .unwrap();
        c0_coll
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(size_independent_participant_constraints(
                    256,
                    Some(128),
                    Some(128),
                )),
                ..Default::default()
            })
            .unwrap();
        c0_coll.release().unwrap();

        let c1_proxy = c1_c.into_proxy();
        let (c1_ep_c, c1_ep_s) = zx::EventPair::create();
        c1_proxy
            .opt_in_to_constraints_oplock(fsysmem2::NodeOptInToConstraintsOplockRequest {
                server_end: Some(c1_ep_s),
                ..Default::default()
            })
            .unwrap();
        // Bind child 1 as a collection with size-independent constraints so it is ready.
        let c1_coll = bind_v2_token(&host_dyn, c1_proxy.into_client_end().unwrap());
        c1_coll
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(size_independent_participant_constraints(64, None, None)),
                ..Default::default()
            })
            .unwrap();
        grp_proxy.release().unwrap();

        let init_coll = bind_v2_token(&host_dyn, tok_proxy.into_client_end().unwrap());
        let mut init_constraints =
            basic_image_constraints(1, fimages2::PixelFormat::R8G8B8A8, 64, 64);
        init_constraints.usage = Some(fsysmem2::BufferUsage {
            display: Some(fsysmem2::DISPLAY_USAGE_LAYER),
            vulkan: Some(fsysmem2::VULKAN_IMAGE_USAGE_COLOR_ATTACHMENT),
            ..Default::default()
        });
        init_coll
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(init_constraints),
                ..Default::default()
            })
            .unwrap();
        init_coll.sync().await.unwrap();
        assert!(lbc.borrow().pending_vmo_commit.is_some());

        // Close unselected child 1 mid-commit -> pre-computed snapshot must preserve full group.
        drop(c1_coll);
        // Release held VMO commits so allocation completes.
        fake_host.borrow_mut().release_held_vmo_commits();
        init_coll.wait_for_all_buffers_allocated().await.unwrap().expect("eager commit alloc ok");
        assert_eq!(fake_host.borrow().oplock_registry.borrow().active_oplock_count(), 1);
        assert_eq!(
            op_c.channel()
                .wait_one(zx::Signals::CHANNEL_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST)
                .to_result(),
            Err(zx::Status::TIMED_OUT)
        );
        drop((hub_ep_c, grp_ep_c, c0_ep_c, c1_ep_c, op_c));
    }

    #[fuchsia::test]
    async fn oplock_repeated_opt_in_with_distinct_eventpair_is_noop() {
        let fake_host = FakeSysmemHost::new();
        let host_dyn = FakeSysmemHost::as_dyn(&fake_host);
        let (tok_c, tok_s) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        let _lbc = LogicalBufferCollection::create_v2(Rc::clone(&host_dyn), tok_s, None);
        let tok_proxy = tok_c.into_proxy();

        let (p_tok_c, p_tok_s) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        tok_proxy
            .duplicate(fsysmem2::BufferCollectionTokenDuplicateRequest {
                rights_attenuation_mask: Some(zx::Rights::SAME_RIGHTS),
                token_request: Some(p_tok_s),
                ..Default::default()
            })
            .unwrap();
        let (op_c, op_s) = create_endpoints::<fsysmem2::ConstraintsOplockMarker>();
        let p_tok_proxy = p_tok_c.into_proxy();
        p_tok_proxy
            .attach_speculative_oplock(
                fsysmem2::BufferCollectionTokenAttachSpeculativeOplockRequest {
                    oplock_request: Some(op_s),
                    ..Default::default()
                },
            )
            .unwrap();

        // First opt-in with ep1.
        let (ep1_c, ep1_s) = zx::EventPair::create();
        p_tok_proxy
            .opt_in_to_constraints_oplock(fsysmem2::NodeOptInToConstraintsOplockRequest {
                server_end: Some(ep1_s),
                ..Default::default()
            })
            .unwrap();
        // Second opt-in on the same node with a distinct eventpair ep2 must be a harmless no-op
        // that drops ep2_s immediately without attaching a second watcher.
        let (ep2_c, ep2_s) = zx::EventPair::create();
        p_tok_proxy
            .opt_in_to_constraints_oplock(fsysmem2::NodeOptInToConstraintsOplockRequest {
                server_end: Some(ep2_s),
                ..Default::default()
            })
            .unwrap();
        p_tok_proxy.sync().await.unwrap();

        // ep2's server end was dropped immediately; closing ep2_c must NOT invalidate the oplock.
        assert_eq!(
            ep2_c
                .wait_one(zx::Signals::EVENTPAIR_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST)
                .to_result(),
            Ok(zx::Signals::EVENTPAIR_PEER_CLOSED)
        );
        drop(ep2_c);

        let p_coll = bind_v2_token(&host_dyn, p_tok_proxy.into_client_end().unwrap());
        p_coll
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(size_independent_participant_constraints(64, None, None)),
                ..Default::default()
            })
            .unwrap();
        let init_coll = bind_v2_token(&host_dyn, tok_proxy.into_client_end().unwrap());
        init_coll
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(basic_image_constraints(
                    1,
                    fimages2::PixelFormat::R8G8B8A8,
                    64,
                    64,
                )),
                ..Default::default()
            })
            .unwrap();
        init_coll.wait_for_all_buffers_allocated().await.unwrap().expect("alloc ok");
        assert_eq!(fake_host.borrow().oplock_registry.borrow().active_oplock_count(), 1);
        assert_eq!(
            op_c.channel()
                .wait_one(zx::Signals::CHANNEL_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST)
                .to_result(),
            Err(zx::Status::TIMED_OUT)
        );
        drop((ep1_c, op_c, p_coll, init_coll));
    }

    #[fuchsia::test]
    async fn oplock_invalidated_orphans_strong_non_v2_node_without_leaking_strong_count() {
        let fake_host = FakeSysmemHost::new();
        let host_dyn = FakeSysmemHost::as_dyn(&fake_host);
        let (tok_c, tok_s) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        let lbc = LogicalBufferCollection::create_v2(Rc::clone(&host_dyn), tok_s, None);
        let tok_proxy = tok_c.into_proxy();

        // Create a live strong non-V2 `TokenGroup` node alongside the V2 initiator collection.
        let (grp_c, grp_s) = create_endpoints::<fsysmem2::BufferCollectionTokenGroupMarker>();
        tok_proxy
            .create_buffer_collection_token_group(
                fsysmem2::BufferCollectionTokenCreateBufferCollectionTokenGroupRequest {
                    group_request: Some(grp_s),
                    ..Default::default()
                },
            )
            .unwrap();
        let grp_proxy = grp_c.into_proxy();
        let (child_c, child_s) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        grp_proxy
            .create_child(fsysmem2::BufferCollectionTokenGroupCreateChildRequest {
                token_request: Some(child_s),
                ..Default::default()
            })
            .unwrap();
        // Release the group's child so the group is ready, while keeping `grp_proxy` open (a live
        // strong non-V2 `TokenGroup` node) when `OplockInvalidated` fires.
        child_c.into_proxy().release().unwrap();
        grp_proxy.all_children_present().unwrap();
        grp_proxy.sync().await.unwrap();

        let init_coll = bind_v2_token(&host_dyn, tok_proxy.into_client_end().unwrap());
        // Attach an unknown oplock to trigger `OplockInvalidated`.
        let (bad_op_c, _bad_op_s) = create_endpoints::<fsysmem2::ConstraintsOplockMarker>();
        init_coll
            .attach_cached_subtree(fsysmem2::BufferCollectionAttachCachedSubtreeRequest {
                oplock: Some(bad_op_c),
                ..Default::default()
            })
            .unwrap();
        init_coll
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(basic_image_constraints(
                    1,
                    fimages2::PixelFormat::R8G8B8A8,
                    64,
                    64,
                )),
                ..Default::default()
            })
            .unwrap();

        let err = init_coll
            .wait_for_all_buffers_allocated()
            .await
            .unwrap()
            .expect_err("expected OplockInvalidated");
        assert_eq!(err, fsysmem2::Error::OplockInvalidated);

        let (track_c, track_s) = zx::EventPair::create();
        init_coll
            .attach_node_tracking(fsysmem2::NodeAttachNodeTrackingRequest {
                server_end: Some(track_s),
                ..Default::default()
            })
            .unwrap();
        // `grp_proxy` was orphaned and marked weak; only `init_coll` remains strong (count == 1).
        assert_eq!(lbc.borrow().tree.strong_node_count(), 1);
        drop(init_coll);
        // Wait for `init_coll`'s node to be torn down; `strong_node_count` must reach 0 (no leak
        // from the orphaned group).
        fasync::OnSignals::new(&track_c, zx::Signals::EVENTPAIR_PEER_CLOSED).await.unwrap();
        assert_eq!(lbc.borrow().tree.strong_node_count(), 0);
        drop(grp_proxy);
    }

    #[fuchsia::test]
    async fn oplock_invalidated_keeps_weak_v2_sibling_open_when_strong_closes() {
        let fake_host = FakeSysmemHost::new();
        let host_dyn = FakeSysmemHost::as_dyn(&fake_host);
        let (tok_c, tok_s) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        let lbc = LogicalBufferCollection::create_v2(Rc::clone(&host_dyn), tok_s, None);
        let tok_proxy = tok_c.into_proxy();
        let (weak_tok_c, weak_tok_s) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        tok_proxy
            .duplicate(fsysmem2::BufferCollectionTokenDuplicateRequest {
                rights_attenuation_mask: Some(zx::Rights::SAME_RIGHTS),
                token_request: Some(weak_tok_s),
                ..Default::default()
            })
            .unwrap();
        let weak_tok = weak_tok_c.into_proxy();
        weak_tok.set_weak().unwrap();
        weak_tok
            .set_weak_ok(fsysmem2::NodeSetWeakOkRequest {
                for_child_nodes_also: Some(true),
                ..Default::default()
            })
            .unwrap();
        weak_tok.sync().await.unwrap();

        let strong_coll = bind_v2_token(&host_dyn, tok_proxy.into_client_end().unwrap());
        let weak_coll = bind_v2_token(&host_dyn, weak_tok.into_client_end().unwrap());
        let (bad_op_c, _bad_op_s) = create_endpoints::<fsysmem2::ConstraintsOplockMarker>();
        strong_coll
            .attach_cached_subtree(fsysmem2::BufferCollectionAttachCachedSubtreeRequest {
                oplock: Some(bad_op_c),
                ..Default::default()
            })
            .unwrap();
        strong_coll
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(basic_image_constraints(
                    1,
                    fimages2::PixelFormat::R8G8B8A8,
                    64,
                    64,
                )),
                ..Default::default()
            })
            .unwrap();
        weak_coll
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(size_independent_participant_constraints(64, None, None)),
                ..Default::default()
            })
            .unwrap();

        let capture = TestLogCapture::start();

        assert_eq!(
            strong_coll.wait_for_all_buffers_allocated().await.unwrap(),
            Err(fsysmem2::Error::OplockInvalidated)
        );
        // Drop the sole strong V2 collection without Release() and let on_strong_node_count_zero run.
        drop(strong_coll);
        for _ in 0..64 {
            if lbc.borrow().tree.strong_node_count() == 0 {
                break;
            }
            yield_now().await;
        }
        yield_now().await;
        assert_eq!(lbc.borrow().tree.strong_node_count(), 0);
        // The surviving weak V2 sibling must still observe OplockInvalidated cleanly.
        assert_eq!(
            weak_coll.wait_for_all_buffers_allocated().await.unwrap(),
            Err(fsysmem2::Error::OplockInvalidated)
        );
        let (track_c, track_s) = zx::EventPair::create();
        weak_coll
            .attach_node_tracking(fsysmem2::NodeAttachNodeTrackingRequest {
                server_end: Some(track_s),
                ..Default::default()
            })
            .unwrap();
        drop(weak_coll);
        fasync::OnSignals::new(&track_c, zx::Signals::EVENTPAIR_PEER_CLOSED).await.unwrap();

        // Normal OplockInvalidated fallback teardown must not emit any log::Level::Error.
        let logs = capture.take();
        assert!(
            !logs.iter().any(|(lvl, _)| *lvl == log::Level::Error),
            "unexpected Error logs during OplockInvalidated teardown: {logs:?}"
        );
    }

    #[fuchsia::test]
    async fn oplock_invalidated_deep_orphaned_chain_does_not_overflow_stack() {
        let fake_host = FakeSysmemHost::new();
        let host_dyn = FakeSysmemHost::as_dyn(&fake_host);
        let (tok_c, tok_s) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        let lbc = LogicalBufferCollection::create_v2(Rc::clone(&host_dyn), tok_s, None);
        let coll = bind_v2_token(&host_dyn, tok_c);

        // Build a 5,000-node deep chain of ready Orphaned nodes under root directly in NodeTree,
        // then trigger AttachCachedSubtree() with an unknown oplock (setting oplock_attach_failed)
        // and verify maybe_allocate() completes without stack overflow and fails with
        // Error::OplockInvalidated.
        {
            let mut lbc_b = lbc.borrow_mut();
            let mut parent_id = lbc_b.tree.root().expect("root exists");
            for _ in 0..5000 {
                parent_id = lbc_b.tree.new_weak_orphaned_child(
                    parent_id,
                    crate::node_properties::LogicalNodeType::Collection,
                    ClientDebugInfo::default(),
                    None,
                );
            }
        }

        let (bad_op_c, _bad_op_s) = create_endpoints::<fsysmem2::ConstraintsOplockMarker>();
        coll.attach_cached_subtree(fsysmem2::BufferCollectionAttachCachedSubtreeRequest {
            oplock: Some(bad_op_c),
            ..Default::default()
        })
        .unwrap();
        coll.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(basic_image_constraints(1, fimages2::PixelFormat::R8G8B8A8, 64, 64)),
            ..Default::default()
        })
        .unwrap();

        assert_eq!(
            coll.wait_for_all_buffers_allocated().await.unwrap(),
            Err(fsysmem2::Error::OplockInvalidated)
        );
    }

    #[fuchsia::test]
    async fn oplock_cross_kind_reuse_fails_with_oplock_invalidated() {
        let fake_host = FakeSysmemHost::new();
        let host_dyn = FakeSysmemHost::as_dyn(&fake_host);

        // 1. Learn a raw-collection oplock with min_size_bytes > 1 (allowed on raw collections).
        let (raw_t_c, raw_t_s) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        let _lbc_raw = LogicalBufferCollection::create_v2(Rc::clone(&host_dyn), raw_t_s, None);
        let raw_t_proxy = raw_t_c.into_proxy();
        let (raw_sub_c, raw_sub_s) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        raw_t_proxy
            .duplicate(fsysmem2::BufferCollectionTokenDuplicateRequest {
                rights_attenuation_mask: Some(zx::Rights::SAME_RIGHTS),
                token_request: Some(raw_sub_s),
                ..Default::default()
            })
            .unwrap();
        let raw_sub = raw_sub_c.into_proxy();
        let (raw_op_c, raw_op_s) = create_endpoints::<fsysmem2::ConstraintsOplockMarker>();
        raw_sub
            .attach_speculative_oplock(
                fsysmem2::BufferCollectionTokenAttachSpeculativeOplockRequest {
                    oplock_request: Some(raw_op_s),
                    ..Default::default()
                },
            )
            .unwrap();
        let (_raw_rev_c, raw_rev_s) = zx::EventPair::create();
        raw_sub
            .opt_in_to_constraints_oplock(fsysmem2::NodeOptInToConstraintsOplockRequest {
                server_end: Some(raw_rev_s),
                ..Default::default()
            })
            .unwrap();
        raw_sub.sync().await.unwrap();
        let raw_init_coll = bind_v2_token(&host_dyn, raw_t_proxy.into_client_end().unwrap());
        let raw_sub_coll = bind_v2_token(&host_dyn, raw_sub.into_client_end().unwrap());
        raw_init_coll
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(fsysmem2::BufferCollectionConstraints {
                    usage: Some(fsysmem2::BufferUsage {
                        cpu: Some(fsysmem2::CPU_USAGE_READ),
                        ..Default::default()
                    }),
                    min_buffer_count: Some(1),
                    buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                        min_size_bytes: Some(4096),
                        cpu_domain_supported: Some(true),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .unwrap();
        raw_sub_coll
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(fsysmem2::BufferCollectionConstraints {
                    usage: Some(fsysmem2::BufferUsage {
                        cpu: Some(fsysmem2::CPU_USAGE_READ),
                        ..Default::default()
                    }),
                    buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                        min_size_bytes: Some(65536),
                        cpu_domain_supported: Some(true),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .unwrap();
        let raw_res = raw_init_coll.wait_for_all_buffers_allocated().await.unwrap();
        assert!(raw_res.is_ok(), "raw learning allocation failed: {raw_res:?}");

        // Attaching that raw-learned oplock to an image collection must fail with
        // Error::OplockInvalidated rather than splicing min_size_bytes = 65536 into an image.
        let (img_t_c, img_t_s) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        let _lbc_img = LogicalBufferCollection::create_v2(Rc::clone(&host_dyn), img_t_s, None);
        let img_coll = bind_v2_token(&host_dyn, img_t_c);
        img_coll
            .attach_cached_subtree(fsysmem2::BufferCollectionAttachCachedSubtreeRequest {
                oplock: Some(raw_op_c),
                ..Default::default()
            })
            .unwrap();
        img_coll
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(basic_image_constraints(
                    1,
                    fimages2::PixelFormat::R8G8B8A8,
                    64,
                    64,
                )),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            img_coll.wait_for_all_buffers_allocated().await.unwrap(),
            Err(fsysmem2::Error::OplockInvalidated)
        );

        // 2. Learn an image-collection oplock whose participant omits local IFCs, then attach it
        //    to a raw collection -> must also fail with Error::OplockInvalidated.
        let (img2_t_c, img2_t_s) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        let _lbc_img2 = LogicalBufferCollection::create_v2(Rc::clone(&host_dyn), img2_t_s, None);
        let img2_t_proxy = img2_t_c.into_proxy();
        let (img2_sub_c, img2_sub_s) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        img2_t_proxy
            .duplicate(fsysmem2::BufferCollectionTokenDuplicateRequest {
                rights_attenuation_mask: Some(zx::Rights::SAME_RIGHTS),
                token_request: Some(img2_sub_s),
                ..Default::default()
            })
            .unwrap();
        let img2_sub = img2_sub_c.into_proxy();
        let (img_op_c, img_op_s) = create_endpoints::<fsysmem2::ConstraintsOplockMarker>();
        img2_sub
            .attach_speculative_oplock(
                fsysmem2::BufferCollectionTokenAttachSpeculativeOplockRequest {
                    oplock_request: Some(img_op_s),
                    ..Default::default()
                },
            )
            .unwrap();
        let (_img_rev_c, img_rev_s) = zx::EventPair::create();
        img2_sub
            .opt_in_to_constraints_oplock(fsysmem2::NodeOptInToConstraintsOplockRequest {
                server_end: Some(img_rev_s),
                ..Default::default()
            })
            .unwrap();
        img2_sub.sync().await.unwrap();
        let img2_init_coll = bind_v2_token(&host_dyn, img2_t_proxy.into_client_end().unwrap());
        let img2_sub_coll = bind_v2_token(&host_dyn, img2_sub.into_client_end().unwrap());
        img2_init_coll
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(basic_image_constraints(
                    1,
                    fimages2::PixelFormat::R8G8B8A8,
                    64,
                    64,
                )),
                ..Default::default()
            })
            .unwrap();
        img2_sub_coll
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(fsysmem2::BufferCollectionConstraints {
                    usage: Some(fsysmem2::BufferUsage {
                        cpu: Some(fsysmem2::CPU_USAGE_READ),
                        ..Default::default()
                    }),
                    buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                        cpu_domain_supported: Some(true),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .unwrap();
        let img2_res = img2_init_coll.wait_for_all_buffers_allocated().await.unwrap();
        assert!(img2_res.is_ok(), "image learning allocation failed: {img2_res:?}");

        let (raw2_t_c, raw2_t_s) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        let _lbc_raw2 = LogicalBufferCollection::create_v2(Rc::clone(&host_dyn), raw2_t_s, None);
        let raw2_coll = bind_v2_token(&host_dyn, raw2_t_c);
        raw2_coll
            .attach_cached_subtree(fsysmem2::BufferCollectionAttachCachedSubtreeRequest {
                oplock: Some(img_op_c),
                ..Default::default()
            })
            .unwrap();
        raw2_coll
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(fsysmem2::BufferCollectionConstraints {
                    usage: Some(fsysmem2::BufferUsage {
                        cpu: Some(fsysmem2::CPU_USAGE_READ),
                        ..Default::default()
                    }),
                    min_buffer_count: Some(1),
                    buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                        min_size_bytes: Some(4096),
                        cpu_domain_supported: Some(true),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            raw2_coll.wait_for_all_buffers_allocated().await.unwrap(),
            Err(fsysmem2::Error::OplockInvalidated)
        );
    }

    #[fuchsia::test]
    async fn oplock_attach_cached_subtree_preserves_call_order_with_pipelined_duplicate() {
        let fake_host = FakeSysmemHost::new();
        let host_dyn = FakeSysmemHost::as_dyn(&fake_host);

        async fn learn_preferred_format_group_oplock(
            host_dyn: &Rc<RefCell<dyn SysmemHost>>,
            pixel_format: fimages2::PixelFormat,
            bytes_per_row_divisor: u32,
        ) -> (ClientEnd<fsysmem2::ConstraintsOplockMarker>, Vec<zx::EventPair>) {
            let (tok_c, tok_s) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
            let _lbc = LogicalBufferCollection::create_v2(Rc::clone(host_dyn), tok_s, None);
            let tok_proxy = tok_c.into_proxy();
            let (hub_c, hub_s) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
            tok_proxy
                .duplicate(fsysmem2::BufferCollectionTokenDuplicateRequest {
                    rights_attenuation_mask: Some(zx::Rights::SAME_RIGHTS),
                    token_request: Some(hub_s),
                    ..Default::default()
                })
                .unwrap();
            let hub_proxy = hub_c.into_proxy();
            let (op_c, op_s) = create_endpoints::<fsysmem2::ConstraintsOplockMarker>();
            hub_proxy
                .attach_speculative_oplock(
                    fsysmem2::BufferCollectionTokenAttachSpeculativeOplockRequest {
                        oplock_request: Some(op_s),
                        ..Default::default()
                    },
                )
                .unwrap();
            tok_proxy.sync().await.unwrap();

            let mut eps = Vec::new();
            let (hub_ep_c, hub_ep_s) = zx::EventPair::create();
            eps.push(hub_ep_c);
            hub_proxy
                .opt_in_to_constraints_oplock(fsysmem2::NodeOptInToConstraintsOplockRequest {
                    server_end: Some(hub_ep_s),
                    ..Default::default()
                })
                .unwrap();

            let (grp_c, grp_s) = create_endpoints::<fsysmem2::BufferCollectionTokenGroupMarker>();
            hub_proxy
                .create_buffer_collection_token_group(
                    fsysmem2::BufferCollectionTokenCreateBufferCollectionTokenGroupRequest {
                        group_request: Some(grp_s),
                        ..Default::default()
                    },
                )
                .unwrap();
            let grp_proxy = grp_c.into_proxy();
            let (grp_ep_c, grp_ep_s) = zx::EventPair::create();
            eps.push(grp_ep_c);
            grp_proxy
                .opt_in_to_constraints_oplock(fsysmem2::NodeOptInToConstraintsOplockRequest {
                    server_end: Some(grp_ep_s),
                    ..Default::default()
                })
                .unwrap();

            let (c0_c, c0_s) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
            grp_proxy
                .create_child(fsysmem2::BufferCollectionTokenGroupCreateChildRequest {
                    token_request: Some(c0_s),
                    rights_attenuation_mask: Some(zx::Rights::SAME_RIGHTS),
                    ..Default::default()
                })
                .unwrap();
            let (c1_c, c1_s) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
            grp_proxy
                .create_child(fsysmem2::BufferCollectionTokenGroupCreateChildRequest {
                    token_request: Some(c1_s),
                    rights_attenuation_mask: Some(zx::Rights::SAME_RIGHTS),
                    ..Default::default()
                })
                .unwrap();
            grp_proxy.all_children_present().unwrap();
            grp_proxy.sync().await.unwrap();
            hub_proxy.release().unwrap();
            drop(hub_proxy);

            let c0_coll = bind_v2_token(host_dyn, c0_c);
            let (c0_ep_c, c0_ep_s) = zx::EventPair::create();
            eps.push(c0_ep_c);
            c0_coll
                .opt_in_to_constraints_oplock(fsysmem2::NodeOptInToConstraintsOplockRequest {
                    server_end: Some(c0_ep_s),
                    ..Default::default()
                })
                .unwrap();
            let mut preferred =
                size_independent_participant_constraints(bytes_per_row_divisor, None, None);
            preferred.image_format_constraints.as_mut().unwrap()[0].pixel_format =
                Some(pixel_format);
            c0_coll
                .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                    constraints: Some(preferred),
                    ..Default::default()
                })
                .unwrap();
            c0_coll.release().unwrap();
            drop(c0_coll);

            let c1_proxy = c1_c.into_proxy();
            let (c1_ep_c, c1_ep_s) = zx::EventPair::create();
            eps.push(c1_ep_c);
            c1_proxy
                .opt_in_to_constraints_oplock(fsysmem2::NodeOptInToConstraintsOplockRequest {
                    server_end: Some(c1_ep_s),
                    ..Default::default()
                })
                .unwrap();
            c1_proxy.release().unwrap();
            drop(c1_proxy);
            grp_proxy.release().unwrap();
            drop(grp_proxy);

            let init_coll = bind_v2_token(host_dyn, tok_proxy.into_client_end().unwrap());
            init_coll
                .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                    constraints: Some(basic_image_constraints(1, pixel_format, 64, 64)),
                    ..Default::default()
                })
                .unwrap();
            init_coll
                .wait_for_all_buffers_allocated()
                .await
                .unwrap()
                .expect("preferred-format TokenGroup learn succeeded");
            (op_c, eps)
        }

        fn dual_format_initiator_constraints() -> fsysmem2::BufferCollectionConstraints {
            let mut c = basic_image_constraints(1, fimages2::PixelFormat::R8G8B8A8, 64, 64);
            let mut bgra = c.image_format_constraints.as_ref().unwrap()[0].clone();
            bgra.pixel_format = Some(fimages2::PixelFormat::B8G8R8A8);
            c.image_format_constraints.as_mut().unwrap().push(bgra);
            c
        }

        let (op_rgba, _eps_rgba) =
            learn_preferred_format_group_oplock(&host_dyn, fimages2::PixelFormat::R8G8B8A8, 256)
                .await;
        let (op_bgra, _eps_bgra) =
            learn_preferred_format_group_oplock(&host_dyn, fimages2::PixelFormat::B8G8R8A8, 512)
                .await;

        // Pre-duplicate `op_bgra` and sync so `op_bgra` has no queued Duplicate() in Round 1.
        let op_bgra_proxy = op_bgra.into_proxy();
        let (op_bgra_2, op_bgra_2_s) = create_endpoints::<fsysmem2::ConstraintsOplockMarker>();
        op_bgra_proxy
            .duplicate(fsysmem2::ConstraintsOplockDuplicateRequest {
                oplock_request: Some(op_bgra_2_s),
                ..Default::default()
            })
            .unwrap();
        op_bgra_proxy.sync().await.unwrap();
        let op_bgra = op_bgra_proxy.into_client_end().unwrap();

        // Round 1: Attach `op_rgba` first WITH a pipelined Duplicate(), then `op_bgra`.
        // First AttachCachedSubtree() call must have higher TokenGroup priority (R8G8B8A8 / 256).
        let (t1_c, t1_s) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        let _lbc1 = LogicalBufferCollection::create_v2(Rc::clone(&host_dyn), t1_s, None);
        let coll1 = bind_v2_token(&host_dyn, t1_c);
        let op_rgba_proxy = op_rgba.into_proxy();
        let (op_rgba_2, op_rgba_2_s) = create_endpoints::<fsysmem2::ConstraintsOplockMarker>();
        op_rgba_proxy
            .duplicate(fsysmem2::ConstraintsOplockDuplicateRequest {
                oplock_request: Some(op_rgba_2_s),
                ..Default::default()
            })
            .unwrap();
        coll1
            .attach_cached_subtree(fsysmem2::BufferCollectionAttachCachedSubtreeRequest {
                oplock: Some(op_rgba_proxy.into_client_end().unwrap()),
                ..Default::default()
            })
            .unwrap();
        coll1
            .attach_cached_subtree(fsysmem2::BufferCollectionAttachCachedSubtreeRequest {
                oplock: Some(op_bgra),
                ..Default::default()
            })
            .unwrap();
        coll1
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(dual_format_initiator_constraints()),
                ..Default::default()
            })
            .unwrap();
        let bci1 = coll1
            .wait_for_all_buffers_allocated()
            .await
            .unwrap()
            .expect("round 1 composed allocation succeeded")
            .buffer_collection_info
            .unwrap();
        let ifc1 = bci1.settings.unwrap().image_format_constraints.unwrap();
        assert_eq!(ifc1.pixel_format, Some(fimages2::PixelFormat::R8G8B8A8));
        assert_eq!(ifc1.bytes_per_row_divisor, Some(256));

        // Round 2: Reverse call order (`op_bgra_2` with pipelined Duplicate() first, `op_rgba_2`
        // second) -> `op_bgra_2` must win (B8G8R8A8 / 512).
        let op_rgba_2_proxy = op_rgba_2.into_proxy();
        let (op_rgba_3, op_rgba_3_s) = create_endpoints::<fsysmem2::ConstraintsOplockMarker>();
        op_rgba_2_proxy
            .duplicate(fsysmem2::ConstraintsOplockDuplicateRequest {
                oplock_request: Some(op_rgba_3_s),
                ..Default::default()
            })
            .unwrap();
        op_rgba_2_proxy.sync().await.unwrap();
        let op_rgba_2 = op_rgba_2_proxy.into_client_end().unwrap();

        let (t2_c, t2_s) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        let _lbc2 = LogicalBufferCollection::create_v2(Rc::clone(&host_dyn), t2_s, None);
        let coll2 = bind_v2_token(&host_dyn, t2_c);
        let op_bgra_2_proxy = op_bgra_2.into_proxy();
        let (op_bgra_3, op_bgra_3_s) = create_endpoints::<fsysmem2::ConstraintsOplockMarker>();
        op_bgra_2_proxy
            .duplicate(fsysmem2::ConstraintsOplockDuplicateRequest {
                oplock_request: Some(op_bgra_3_s),
                ..Default::default()
            })
            .unwrap();
        coll2
            .attach_cached_subtree(fsysmem2::BufferCollectionAttachCachedSubtreeRequest {
                oplock: Some(op_bgra_2_proxy.into_client_end().unwrap()),
                ..Default::default()
            })
            .unwrap();
        coll2
            .attach_cached_subtree(fsysmem2::BufferCollectionAttachCachedSubtreeRequest {
                oplock: Some(op_rgba_2),
                ..Default::default()
            })
            .unwrap();
        coll2
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(dual_format_initiator_constraints()),
                ..Default::default()
            })
            .unwrap();
        let bci2 = coll2
            .wait_for_all_buffers_allocated()
            .await
            .unwrap()
            .expect("round 2 composed allocation succeeded")
            .buffer_collection_info
            .unwrap();
        let ifc2 = bci2.settings.unwrap().image_format_constraints.unwrap();
        assert_eq!(ifc2.pixel_format, Some(fimages2::PixelFormat::B8G8R8A8));
        assert_eq!(ifc2.bytes_per_row_divisor, Some(512));

        // Round 3: Simulate out-of-order async drain completion by reversing `attached_oplocks`
        // before `SetConstraints()` and verifying `call_seq` sorting still picks the first call.
        let (t3_c, t3_s) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        let lbc3 = LogicalBufferCollection::create_v2(Rc::clone(&host_dyn), t3_s, None);
        let coll3 = bind_v2_token(&host_dyn, t3_c);
        let op_rgba_3_proxy = op_rgba_3.into_proxy();
        let (_op_rgba_4, op_rgba_4_s) = create_endpoints::<fsysmem2::ConstraintsOplockMarker>();
        op_rgba_3_proxy
            .duplicate(fsysmem2::ConstraintsOplockDuplicateRequest {
                oplock_request: Some(op_rgba_4_s),
                ..Default::default()
            })
            .unwrap();
        coll3
            .attach_cached_subtree(fsysmem2::BufferCollectionAttachCachedSubtreeRequest {
                oplock: Some(op_rgba_3_proxy.into_client_end().unwrap()),
                ..Default::default()
            })
            .unwrap();
        coll3
            .attach_cached_subtree(fsysmem2::BufferCollectionAttachCachedSubtreeRequest {
                oplock: Some(op_bgra_3),
                ..Default::default()
            })
            .unwrap();
        coll3.sync().await.unwrap();
        for _ in 0..64 {
            if lbc3.borrow().pending_cached_subtree_count == 0
                && lbc3.borrow().attached_oplocks.len() == 2
            {
                break;
            }
            yield_now().await;
        }
        assert_eq!(lbc3.borrow().pending_cached_subtree_count, 0);
        assert_eq!(lbc3.borrow().attached_oplocks.len(), 2);
        {
            let mut lbc_mut = lbc3.borrow_mut();
            lbc_mut.attached_oplocks.sort_by(|a, b| b.call_seq.cmp(&a.call_seq));
            assert!(lbc_mut.attached_oplocks[0].call_seq > lbc_mut.attached_oplocks[1].call_seq);
        }
        coll3
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(dual_format_initiator_constraints()),
                ..Default::default()
            })
            .unwrap();
        let bci3 = coll3
            .wait_for_all_buffers_allocated()
            .await
            .unwrap()
            .expect("round 3 reversed-drain composed allocation succeeded")
            .buffer_collection_info
            .unwrap();
        let ifc3 = bci3.settings.unwrap().image_format_constraints.unwrap();
        assert_eq!(ifc3.pixel_format, Some(fimages2::PixelFormat::R8G8B8A8));
        assert_eq!(ifc3.bytes_per_row_divisor, Some(256));
    }

    #[fuchsia::test]
    async fn oplock_token_group_selected_raw_with_unselected_image_child_closes_synchronously() {
        let fake_host = FakeSysmemHost::new();
        let host_dyn = FakeSysmemHost::as_dyn(&fake_host);

        let (tok_c, tok_s) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        let _lbc = LogicalBufferCollection::create_v2(Rc::clone(&host_dyn), tok_s, None);
        let tok_proxy = tok_c.into_proxy();
        let (hub_c, hub_s) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        tok_proxy
            .duplicate(fsysmem2::BufferCollectionTokenDuplicateRequest {
                rights_attenuation_mask: Some(zx::Rights::SAME_RIGHTS),
                token_request: Some(hub_s),
                ..Default::default()
            })
            .unwrap();
        let hub_proxy = hub_c.into_proxy();
        let (op_c, op_s) = create_endpoints::<fsysmem2::ConstraintsOplockMarker>();
        hub_proxy
            .attach_speculative_oplock(
                fsysmem2::BufferCollectionTokenAttachSpeculativeOplockRequest {
                    oplock_request: Some(op_s),
                    ..Default::default()
                },
            )
            .unwrap();
        tok_proxy.sync().await.unwrap();

        let mut participant_eps = Vec::new();
        let (hub_ep_c, hub_ep_s) = zx::EventPair::create();
        participant_eps.push(hub_ep_c);
        hub_proxy
            .opt_in_to_constraints_oplock(fsysmem2::NodeOptInToConstraintsOplockRequest {
                server_end: Some(hub_ep_s),
                ..Default::default()
            })
            .unwrap();

        let (grp_c, grp_s) = create_endpoints::<fsysmem2::BufferCollectionTokenGroupMarker>();
        hub_proxy
            .create_buffer_collection_token_group(
                fsysmem2::BufferCollectionTokenCreateBufferCollectionTokenGroupRequest {
                    group_request: Some(grp_s),
                    ..Default::default()
                },
            )
            .unwrap();
        let grp_proxy = grp_c.into_proxy();
        let (grp_ep_c, grp_ep_s) = zx::EventPair::create();
        participant_eps.push(grp_ep_c);
        grp_proxy
            .opt_in_to_constraints_oplock(fsysmem2::NodeOptInToConstraintsOplockRequest {
                server_end: Some(grp_ep_s),
                ..Default::default()
            })
            .unwrap();

        // Child 0 (selected): raw buffer constraints (no image_format_constraints).
        let (c0_c, c0_s) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        grp_proxy
            .create_child(fsysmem2::BufferCollectionTokenGroupCreateChildRequest {
                token_request: Some(c0_s),
                rights_attenuation_mask: Some(zx::Rights::SAME_RIGHTS),
                ..Default::default()
            })
            .unwrap();
        // Child 1 (unselected): size-independent image_format_constraints.
        let (c1_c, c1_s) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        grp_proxy
            .create_child(fsysmem2::BufferCollectionTokenGroupCreateChildRequest {
                token_request: Some(c1_s),
                rights_attenuation_mask: Some(zx::Rights::SAME_RIGHTS),
                ..Default::default()
            })
            .unwrap();
        grp_proxy.all_children_present().unwrap();
        grp_proxy.sync().await.unwrap();
        hub_proxy.release().unwrap();
        drop(hub_proxy);

        let c0_coll = bind_v2_token(&host_dyn, c0_c);
        let (c0_ep_c, c0_ep_s) = zx::EventPair::create();
        participant_eps.push(c0_ep_c);
        c0_coll
            .opt_in_to_constraints_oplock(fsysmem2::NodeOptInToConstraintsOplockRequest {
                server_end: Some(c0_ep_s),
                ..Default::default()
            })
            .unwrap();
        c0_coll
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(fsysmem2::BufferCollectionConstraints {
                    usage: Some(fsysmem2::BufferUsage {
                        cpu: Some(fsysmem2::CPU_USAGE_READ),
                        ..Default::default()
                    }),
                    buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                        min_size_bytes: Some(4096),
                        cpu_domain_supported: Some(true),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .unwrap();
        c0_coll.release().unwrap();
        drop(c0_coll);

        let c1_coll = bind_v2_token(&host_dyn, c1_c);
        let (c1_ep_c, c1_ep_s) = zx::EventPair::create();
        participant_eps.push(c1_ep_c);
        c1_coll
            .opt_in_to_constraints_oplock(fsysmem2::NodeOptInToConstraintsOplockRequest {
                server_end: Some(c1_ep_s),
                ..Default::default()
            })
            .unwrap();
        c1_coll
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(size_independent_participant_constraints(256, None, None)),
                ..Default::default()
            })
            .unwrap();
        c1_coll.release().unwrap();
        drop(c1_coll);
        grp_proxy.release().unwrap();
        drop(grp_proxy);

        let init_coll = bind_v2_token(&host_dyn, tok_proxy.into_client_end().unwrap());
        init_coll
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(fsysmem2::BufferCollectionConstraints {
                    usage: Some(fsysmem2::BufferUsage {
                        cpu: Some(fsysmem2::CPU_USAGE_READ),
                        ..Default::default()
                    }),
                    min_buffer_count: Some(1),
                    buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                        min_size_bytes: Some(4096),
                        cpu_domain_supported: Some(true),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .unwrap();
        let bci = init_coll
            .wait_for_all_buffers_allocated()
            .await
            .unwrap()
            .expect("raw allocation with unselected image child succeeded")
            .buffer_collection_info
            .unwrap();
        assert!(bci.settings.unwrap().image_format_constraints.is_none());

        // Speculative oplock must close synchronously at allocation completion with zero active
        // oplocks because the unselected image branch makes the raw-learned snapshot unusable.
        assert_eq!(
            op_c.channel()
                .wait_one(zx::Signals::CHANNEL_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST)
                .to_result(),
            Ok(zx::Signals::CHANNEL_PEER_CLOSED)
        );
        for ep in &participant_eps {
            assert_eq!(
                ep.wait_one(
                    zx::Signals::EVENTPAIR_PEER_CLOSED,
                    zx::MonotonicInstant::INFINITE_PAST
                )
                .to_result(),
                Ok(zx::Signals::EVENTPAIR_PEER_CLOSED)
            );
        }
        assert_eq!(fake_host.borrow().oplock_registry.borrow().active_oplock_count(), 0);
        assert_eq!(fake_host.borrow().oplock_registry.borrow().active_koid_count(), 0);
    }
}
