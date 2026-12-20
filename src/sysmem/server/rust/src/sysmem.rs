// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Top-level `Sysmem` service: hardware resource setup (BTI, contiguous & protected pools,
//! `RoleManager`), `/sysmem-config` & structured config loading, external `Heap` and `SecureMem`
//! registration, outgoing FIDL service directory, and Inspect/Cobalt diagnostics.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::rc::{Rc, Weak};

use bind_fuchsia_sysmem_heap as sysmem_heap;
use fidl::endpoints::{ClientEnd, Proxy as _, SynchronousProxy as _};
use fidl_fuchsia_hardware_sysmem as fhw_sysmem;
use fidl_fuchsia_kernel as fkernel;
#[allow(deprecated)]
use fidl_fuchsia_sysmem as fsysmem;
use fidl_fuchsia_sysmem2 as fsysmem2;
use fuchsia_async as fasync;
use fuchsia_component::client::connect_to_protocol_sync;
use fuchsia_component::server::ServiceFs;
use fuchsia_inspect as inspect;
use futures::StreamExt as _;
use futures::channel::oneshot;

use crate::allocator;
use crate::contiguous_pooled_memory_allocator::{
    ContiguousPooledConfig, ContiguousPooledMemoryAllocator,
    DEFAULT_UNUSED_PAGE_CHECK_CYCLE_PERIOD, GuardRegionConfig,
};
use crate::external_memory_allocator::ExternalMemoryAllocator;
use crate::logging::IndentTracker;
use crate::logical_buffer_collection::{
    LogicalBufferCollection, SysmemHost, SysmemSettings, TokenRef, VmoKoidEntry,
};
use crate::memory_allocator::{
    ContiguousSystemRamMemoryAllocator, HeapKey, MemoryAllocator, MemoryAllocatorOwner,
    SystemRamMemoryAllocator,
};
use crate::metrics::{SysmemMetrics, UnusedPageCheckMetricDimensionEvent};
use crate::oplock::OplockRegistry;
use crate::protected_ranges::{ProtectedRangesCoreControl, Range};
use crate::snapshot_annotation::SnapshotAnnotationRegister;
use crate::usage_pixel_format_cost::UsagePixelFormatCost;
use crate::utils::{check_round_up_u64, set_thread_role};
use crate::vmo_zeroing_pool::{
    DEFAULT_VMO_ZEROING_WORKERS, VmoCommitCancel, VmoCommitMode, VmoCommitOutcome, VmoZeroingPool,
};

/// Scheduler role applied to sysmem's main loop thread.
const SYSMEM_LOOP_THREAD_ROLE: &str = "fuchsia.sysmem.loop";
/// Scheduler role applied to sysmem's background VMO-zeroing worker threads.
const SYSMEM_VMO_ZEROING_THREAD_ROLE: &str = "fuchsia.sysmem.vmo-zeroing";

const LOG_ALL_COLLECTIONS_PERIODICALLY: bool = false;
const LOG_ALL_COLLECTIONS_INTERVAL: zx::MonotonicDuration = zx::MonotonicDuration::from_seconds(20);

/// Default protected memory pool size when neither structured config nor overrides specify one.
const DEFAULT_PROTECTED_MEMORY_SIZE: i64 = 0;

/// Default contiguous memory pool size: `-5` means 5% of physical RAM.
///
/// Pre-reserving 5% of physical memory avoids relying on `zx_vmo_create_contiguous()` after early
/// boot when physical memory may have fragmented.
const DEFAULT_CONTIGUOUS_MEMORY_SIZE: i64 = -5;

const SYSMEM_CONFIG_FILENAME: &str = "/sysmem-config/config.sysmem_config_persistent_fidl";

const MAX_UNFOUND_TOKEN_COUNT: usize = 8;

/// Arguments controlling which real-system capabilities [`crate::SysmemServer::create`] acquires.
///
/// Production (`main.rs`) enables the four real-system capability flags (leaving
/// `disable_inspect_and_config` `false`); unit tests default boolean flags to `false` and
/// optional overrides to `None`.
#[derive(Clone, Copy, Debug, Default)]
pub struct CreateArgs {
    /// Whether to obtain a real `zx::Bti` from the platform/IOMMU for contiguous and protected
    /// memory pools.
    pub create_bti: bool,
    /// Whether to require component structured configuration (`sysmem_config::Config`) from the
    /// process startup handles rather than using default settings.
    pub expect_structured_config: bool,
    /// Whether to publish Inspect via `fuchsia.inspect.InspectSink` and connect ambient telemetry
    /// services (Cobalt metrics and snapshot annotations). Note: FIDL protocol serving via
    /// `ServiceFs` is controlled separately by [`crate::SysmemServer::serve_outgoing`].
    pub connect_ambient_services: bool,
    /// Whether to apply the production scheduler role profiles to sysmem's main loop thread
    /// (`fuchsia.sysmem.loop`) and background VMO-zeroing worker threads
    /// (`fuchsia.sysmem.vmo-zeroing`).
    pub set_scheduler_profile: bool,
    /// Whether to use a no-op Inspect VMO and skip loading `/sysmem-config` and emitting init logs
    /// (useful for high-frequency in-process fuzzing).
    pub disable_inspect_and_config: bool,
    /// Whether to fail `secure_required` allocations immediately instead of waiting indefinitely
    /// for a `SecureMem` driver to register (useful for in-process fuzzing where no `SecureMem`
    /// driver will ever connect).
    pub fail_secure_required_immediately: bool,
    /// Optional cap on the maximum single-collection allocation size in bytes (defaults to
    /// `u64::MAX` when `None`). Useful for in-process fuzzing so eagerly committed VMOs stay
    /// bounded.
    pub max_allocation_size: Option<u64>,
    /// Optional override for whether non-CPU Vulkan/display System RAM allocations eagerly commit
    /// (when `None`, uses structured config `fuchsia.sysmem.EagerCommitNonCpuGfx`, which defaults
    /// to `false`).
    pub eager_commit_non_cpu_gfx: Option<bool>,
    /// Optional override for the maximum number of background VMO-zeroing worker threads (when
    /// `None`, uses structured config `fuchsia.sysmem.VmoZeroingWorkerCount`, which defaults to
    /// `4`, clamped to `[1, num_cpus]`).
    pub vmo_zeroing_worker_count: Option<u32>,
}

/// Thin newtype implementing [`zx::AsHandleRef`] for `Rc<P>` where `P: SynchronousProxy`,
/// enabling [`fasync::OnSignals`] channel-closure watches without duplicating the channel handle.
struct RcSyncProxyChannel<P: fidl::endpoints::SynchronousProxy>(Rc<P>);

impl<P: fidl::endpoints::SynchronousProxy> zx::AsHandleRef for RcSyncProxyChannel<P> {
    fn as_handle_ref(&self) -> zx::HandleRef<'_> {
        self.0.as_channel().as_handle_ref()
    }
}

/// [`ProtectedRangesCoreControl`] implementation forwarding hardware protection range updates to
/// the registered `fuchsia.sysmem2.SecureMem` driver.
///
/// Uses a `SecureMemSynchronousProxy` held via its own `Rc` (rather than referencing `Sysmem`)
/// because `ProtectedRangesCoreControl` methods are synchronous and execute while `Sysmem` is
/// mutably borrowed via [`MemoryAllocatorOwner::protected_ranges_core_control`]; accordingly,
/// `SecureMemControl` must not borrow `Sysmem`, and the `SecureMem` peer cannot live on this
/// single-threaded executor post-handshake.
struct SecureMemControl {
    heap: fsysmem2::Heap,
    secure_mem: Rc<fsysmem2::SecureMemSynchronousProxy>,
    is_dynamic: bool,
    range_granularity: u64,
    max_range_count: u64,
    has_mod_protected_range: bool,
}

impl ProtectedRangesCoreControl for SecureMemControl {
    // Cached properties queried during `RegisterSecureMem`:

    fn is_dynamic(&self) -> bool {
        self.is_dynamic
    }

    fn max_range_count(&self) -> u64 {
        self.max_range_count
    }

    fn range_granularity(&self) -> u64 {
        self.range_granularity
    }

    fn has_mod_protected_range(&self) -> bool {
        self.has_mod_protected_range
    }

    // Synchronous IPC calls to the `SecureMem` driver:

    fn add_protected_range(&mut self, range: Range) {
        let req = fsysmem2::SecureMemAddSecureHeapPhysicalRangeRequest {
            heap_range: Some(fsysmem2::SecureHeapAndRange {
                heap: Some(self.heap.clone()),
                range: Some(fsysmem2::SecureHeapRange {
                    physical_address: Some(range.begin()),
                    size_bytes: Some(range.length()),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let res =
            self.secure_mem.add_secure_heap_physical_range(&req, zx::MonotonicInstant::INFINITE);
        // If we lose the ability to control protected memory ranges ... reboot.
        assert!(matches!(res, Ok(Ok(()))), "AddSecureHeapPhysicalRange() failed: {res:?}");
    }

    fn del_protected_range(&mut self, range: Range) {
        let req = fsysmem2::SecureMemDeleteSecureHeapPhysicalRangeRequest {
            heap_range: Some(fsysmem2::SecureHeapAndRange {
                heap: Some(self.heap.clone()),
                range: Some(fsysmem2::SecureHeapRange {
                    physical_address: Some(range.begin()),
                    size_bytes: Some(range.length()),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let res =
            self.secure_mem.delete_secure_heap_physical_range(&req, zx::MonotonicInstant::INFINITE);
        // If we lose the ability to control protected memory ranges ... reboot.
        assert!(matches!(res, Ok(Ok(()))), "DeleteSecureHeapPhysicalRange() failed: {res:?}");
    }

    fn mod_protected_range(&mut self, old_range: Range, new_range: Range) {
        if new_range.end() != old_range.end() && new_range.begin() != old_range.begin() {
            log::info!(
                "new_range.end(): {:x} old_range.end(): {:x} new_range.begin(): {:x} \
                 old_range.begin(): {:x}",
                new_range.end(),
                old_range.end(),
                new_range.begin(),
                old_range.begin()
            );
            panic!("INVALID RANGE MODIFICATION");
        }
        let req = fsysmem2::SecureMemModifySecureHeapPhysicalRangeRequest {
            range_modification: Some(fsysmem2::SecureHeapAndRangeModification {
                heap: Some(self.heap.clone()),
                old_range: Some(fsysmem2::SecureHeapRange {
                    physical_address: Some(old_range.begin()),
                    size_bytes: Some(old_range.length()),
                    ..Default::default()
                }),
                new_range: Some(fsysmem2::SecureHeapRange {
                    physical_address: Some(new_range.begin()),
                    size_bytes: Some(new_range.length()),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let res =
            self.secure_mem.modify_secure_heap_physical_range(&req, zx::MonotonicInstant::INFINITE);
        // If we lose the ability to control protected memory ranges ... reboot.
        assert!(matches!(res, Ok(Ok(()))), "ModifySecureHeapPhysicalRange() failed: {res:?}");
    }

    fn zero_protected_sub_range(&mut self, is_covering_range_explicit: bool, range: Range) {
        let req = fsysmem2::SecureMemZeroSubRangeRequest {
            is_covering_range_explicit: Some(is_covering_range_explicit),
            heap_range: Some(fsysmem2::SecureHeapAndRange {
                heap: Some(self.heap.clone()),
                range: Some(fsysmem2::SecureHeapRange {
                    physical_address: Some(range.begin()),
                    size_bytes: Some(range.length()),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let res = self.secure_mem.zero_sub_range(&req, zx::MonotonicInstant::INFINITE);
        // If we lose the ability to control protected memory ranges ... reboot.
        assert!(matches!(res, Ok(Ok(()))), "ZeroSubRange() failed: {res:?}");
    }
}

/// Active `SecureMem` connection state (either async setup in progress or active sync proxy with
/// `CHANNEL_PEER_CLOSED` abort watcher).
///
/// Once allocated, this connection is supposed to stay open unless a reboot/shutdown is about to
/// happen. The server end (the securemem driver) listens for suspend (e.g., calling the secmem TA)
/// so that reboot can succeed; the channel closes from the server end on suspend, but only after
/// `UnregisterSecureMem()`.
struct SecureMemState {
    /// Set to `false` by `UnregisterSecureMem` so expected close during suspend/shutdown does not
    /// trigger a hard reboot panic.
    close_is_abort: Rc<Cell<bool>>,
    /// Async setup task (dropped/cancelled immediately on `UnregisterSecureMem`).
    _setup_task: Option<fasync::Task<()>>,
    /// Post-setup `CHANNEL_PEER_CLOSED` watcher task (dropped on `UnregisterSecureMem`).
    _peer_closed_task: Option<fasync::Task<()>>,
    /// Synchronous proxy retained after async setup finishes (shared with `SecureMemControl`s).
    _sync_proxy: Option<Rc<fsysmem2::SecureMemSynchronousProxy>>,
}

/// Top-level sysmem service instance.
///
/// All FIDL request handling and state mutation run single-threaded on
/// `fuchsia_async::LocalExecutor`. Eager VMO commits are offloaded to a lazily-spawned background
/// `VmoZeroingPool` that [`Sysmem::shutdown`] and `Drop` synchronously join.
pub struct Sysmem {
    // Drop-order invariant: `vmo_zeroing_pool` MUST be declared before `scope` so that even if
    // `Sysmem` is dropped directly without `Sysmem::shutdown()`, all worker threads are stopped
    // and joined (populating every in-flight `oneshot::Receiver`) before `scope` aborts tasks.
    vmo_zeroing_pool: Option<VmoZeroingPool>,
    scope: fasync::Scope,
    // Held to keep the backing Inspect VMO alive for the lifetime of `Sysmem`.
    _inspector: inspect::Inspector,
    _inspect_controller: Option<inspect_runtime::PublishedInspectController>,

    _sysmem_root: inspect::Node,
    heaps_node: inspect::Node,
    collections_node: inspect::Node,

    bti: Option<zx::Bti>,

    /// Maps the server-end channel koid of each live `BufferCollectionToken` to its `TokenRef`.
    tokens_by_koid: HashMap<zx::Koid, TokenRef>,
    /// Registry of active and speculative hierarchical subtree constraints oplocks.
    oplock_registry: Rc<RefCell<OplockRegistry>>,
    /// Bounded ring buffer (at most `MAX_UNFOUND_TOKEN_COUNT` = 8) of recently unfound token
    /// server koids, used to diagnose missing `Sync()` calls when a token is bound before sysmem
    /// has processed its creation.
    unfound_token_koids: VecDeque<zx::Koid>,

    allocators: HashMap<HeapKey, Rc<RefCell<dyn MemoryAllocator>>>,
    /// Subset of `allocators` corresponding to secure heaps. `None` value is only used by unit
    /// tests that pre-register a secure heap slot (`add_secure_allocator_id_for_testing`).
    secure_allocators: HashMap<HeapKey, Option<Rc<RefCell<dyn MemoryAllocator>>>>,
    secure_mem_controls: HashMap<HeapKey, SecureMemControl>,
    /// Connection to the securemem driver, if any. Once allocated this stays open until
    /// reboot/shutdown and only closes from the server end after `UnregisterSecureMem()`.
    secure_mem: Option<SecureMemState>,
    /// Monotonically increasing registration generation used to detect if `UnregisterSecureMem` or
    /// `shutdown` ran across an `.await` point during `run_register_secure_mem`.
    secure_mem_generation: u64,

    contiguous_system_ram_allocator: Option<Rc<RefCell<dyn MemoryAllocator>>>,
    /// Protected pool allocated at startup before `RegisterSecureMem` supplies its `Heap` identity.
    pending_protected_allocator: Option<Rc<RefCell<ContiguousPooledMemoryAllocator>>>,

    logical_buffer_collections: HashMap<u64, Weak<RefCell<LogicalBufferCollection>>>,
    /// A single `LogicalBuffer` can appear in this map multiple times-once per handed-out strong
    /// or weak VMO koid. Entries are removed when the `TrackedParentVmo` parent of the handed-out
    /// VMO sees `ZX_VMO_ZERO_CHILDREN`, which occurs before the `LogicalBuffer` is deleted.
    vmo_koids: HashMap<zx::Koid, VmoKoidEntry>,

    settings: SysmemSettings,
    snapshot_annotation_register: Option<SnapshotAnnotationRegister>,
    metrics: SysmemMetrics,

    protected_ranges_disable_dynamic: bool,
    is_secure_mem_ready: bool,
    was_secure_mem_ready: bool,

    usage_pixel_format_cost: UsagePixelFormatCost,
    _log_collections_task: Option<fasync::Task<()>>,

    #[cfg(test)]
    use_fake_physical_vmo: bool,
}

impl Sysmem {
    /// Creates and initializes a `Sysmem` instance according to `create_args`.
    pub fn create(create_args: CreateArgs) -> Result<Rc<RefCell<Self>>, zx::Status> {
        if !create_args.disable_inspect_and_config {
            log::debug!("Sysmem::create()");
        }

        if create_args.set_scheduler_profile {
            // On the single-threaded Rust `LocalExecutor`, the main thread handles all sysmem
            // event-loop work, so apply the `fuchsia.sysmem.loop` role (which carries the tuned
            // deadline/affinity profile on products with deadline profiles and priority 28 in
            // bringup.profiles).
            if let Err(err) = set_thread_role(SYSMEM_LOOP_THREAD_ROLE) {
                log::error!("failed to set {SYSMEM_LOOP_THREAD_ROLE} role on main loop: {err}");
                return Err(err.status());
            }
        }

        let inspector = if create_args.disable_inspect_and_config {
            inspect::Inspector::new(inspect::InspectorConfig::default().no_op())
        } else {
            inspect::Inspector::default()
        };
        let inspect_controller =
            if create_args.connect_ambient_services && !create_args.disable_inspect_and_config {
                inspect_runtime::publish(&inspector, inspect_runtime::PublishOptions::default())
            } else {
                None
            };

        // Put everything under a child node called "sysmem" (preserving Inspect selector paths).
        let sysmem_root = inspector.root().create_child("sysmem");
        let heaps_node = sysmem_root.create_child("heaps");
        let collections_node = sysmem_root.create_child("collections");

        let bti = if create_args.create_bti {
            match Self::create_bti() {
                Ok(b) => Some(b),
                Err(status) => {
                    log::error!("CreateBti() failed: {status}");
                    return Err(status);
                }
            }
        } else {
            None
        };

        let format_costs = if create_args.disable_inspect_and_config {
            Vec::new()
        } else {
            let mut config_from_file = match Self::get_config_from_file() {
                Ok(cfg) => cfg,
                Err(status) => {
                    log::warn!("sysmem-config - GetConfigFromFile() failed: {status}");
                    fsysmem2::Config::default()
                }
            };
            match config_from_file.format_costs.take() {
                Some(costs) => {
                    log::info!("sysmem-config - format_costs.size(): {}", costs.len());
                    costs
                }
                None => {
                    log::warn!("sysmem-config - missing format_costs");
                    Vec::new()
                }
            }
        };
        let usage_pixel_format_cost = UsagePixelFormatCost::new(format_costs);

        let mut protected_memory_size = DEFAULT_PROTECTED_MEMORY_SIZE;
        let mut contiguous_memory_size = DEFAULT_CONTIGUOUS_MEMORY_SIZE;
        if !create_args.create_bti {
            protected_memory_size = 0;
            contiguous_memory_size = 0;
        }

        let mut protected_ranges_disable_dynamic = false;
        let mut eager_commit_non_cpu_gfx = false;
        let mut vmo_zeroing_worker_count = DEFAULT_VMO_ZEROING_WORKERS;
        let maybe_config = if create_args.expect_structured_config {
            let config = sysmem_config::Config::take_from_startup_handle();
            if config.contiguous_memory_size >= 0 {
                contiguous_memory_size = config.contiguous_memory_size;
            } else if config.contiguous_memory_size_percent >= 0
                && config.contiguous_memory_size_percent <= 99
            {
                // Negation is undone below.
                contiguous_memory_size = -i64::from(config.contiguous_memory_size_percent);
            }
            if config.protected_memory_size >= 0 {
                protected_memory_size = config.protected_memory_size;
            } else if config.protected_memory_size_percent >= 0
                && config.protected_memory_size_percent <= 99
            {
                // Negation is undone below.
                protected_memory_size = -i64::from(config.protected_memory_size_percent);
            }
            protected_ranges_disable_dynamic = config.protected_ranges_disable_dynamic;
            eager_commit_non_cpu_gfx = config.eager_commit_non_cpu_gfx;
            vmo_zeroing_worker_count = config.vmo_zeroing_worker_count as usize;
            Some(config)
        } else {
            None
        };
        if let Some(override_wc) = create_args.eager_commit_non_cpu_gfx {
            eager_commit_non_cpu_gfx = override_wc;
        }
        if let Some(override_workers) = create_args.vmo_zeroing_worker_count {
            vmo_zeroing_worker_count = override_workers as usize;
        }
        let settings = SysmemSettings {
            max_allocation_size: create_args.max_allocation_size.unwrap_or(u64::MAX),
            eager_commit_non_cpu_gfx,
        };

        // Negative values represent a percentage of physical RAM.
        let contiguous_memory_size_u64 = if contiguous_memory_size < 0 {
            let pct = (-contiguous_memory_size) as u64;
            debug_assert!((1..=99).contains(&pct));
            zx::system_get_physmem() * pct / 100
        } else {
            contiguous_memory_size as u64
        };
        let protected_memory_size_u64 = if protected_memory_size < 0 {
            let pct = (-protected_memory_size) as u64;
            debug_assert!((1..=99).contains(&pct));
            zx::system_get_physmem() * pct / 100
        } else {
            protected_memory_size as u64
        };

        let page_size = u64::from(zx::system_get_page_size());
        const MIN_PROTECTED_ALIGNMENT: u64 = 64 * 1024;
        assert_eq!(MIN_PROTECTED_ALIGNMENT % page_size, 0);

        let Some(contiguous_memory_size_aligned) =
            check_round_up_u64(contiguous_memory_size_u64, page_size)
        else {
            log::error!("contiguous_memory_size overflow during alignment");
            return Err(zx::Status::INVALID_ARGS);
        };
        let Some(protected_memory_size_aligned) =
            check_round_up_u64(protected_memory_size_u64, MIN_PROTECTED_ALIGNMENT)
        else {
            log::error!("protected_memory_size overflow during alignment");
            return Err(zx::Status::INVALID_ARGS);
        };

        let mut snapshot_annotation_register = SnapshotAnnotationRegister::new();
        let mut metrics = SysmemMetrics::new();
        if create_args.connect_ambient_services {
            snapshot_annotation_register.connect_from_incoming();
            metrics.connect_from_incoming();
            metrics.log_unused_page_check(UnusedPageCheckMetricDimensionEvent::Connectivity);
        }

        let scope = fasync::Scope::new_with_name("sysmem");
        let vmo_zeroing_pool = Some(VmoZeroingPool::new(
            vmo_zeroing_worker_count,
            create_args.set_scheduler_profile.then_some(SYSMEM_VMO_ZEROING_THREAD_ROLE),
        ));

        let sysmem = Rc::new(RefCell::new(Self {
            vmo_zeroing_pool,
            scope,
            _inspector: inspector,
            _inspect_controller: inspect_controller,
            _sysmem_root: sysmem_root,
            heaps_node,
            collections_node,
            bti,
            tokens_by_koid: HashMap::new(),
            oplock_registry: Rc::new(RefCell::new(OplockRegistry::default())),
            unfound_token_koids: VecDeque::new(),
            allocators: HashMap::new(),
            secure_allocators: HashMap::new(),
            secure_mem_controls: HashMap::new(),
            secure_mem: None,
            secure_mem_generation: 0,
            contiguous_system_ram_allocator: None,
            pending_protected_allocator: None,
            logical_buffer_collections: HashMap::new(),
            vmo_koids: HashMap::new(),
            settings,
            snapshot_annotation_register: Some(snapshot_annotation_register),
            metrics,
            protected_ranges_disable_dynamic,
            is_secure_mem_ready: false,
            was_secure_mem_ready: create_args.fail_secure_required_immediately,
            usage_pixel_format_cost,
            _log_collections_task: None,
            #[cfg(test)]
            use_fake_physical_vmo: false,
        }));

        // Register built-in System RAM allocator.
        let system_ram_alloc: Rc<RefCell<dyn MemoryAllocator>> = {
            let sysmem_ref = sysmem.borrow();
            Rc::new(RefCell::new(SystemRamMemoryAllocator::new(&*sysmem_ref)))
        };
        sysmem
            .borrow_mut()
            .allocators
            .insert(HeapKey::new(sysmem_heap::HEAP_TYPE_SYSTEM_RAM, 0), system_ram_alloc);

        // Set up contiguous System RAM allocator (pooled or direct fallback).
        let owner_weak =
            Rc::downgrade(&(Rc::clone(&sysmem) as Rc<RefCell<dyn MemoryAllocatorOwner>>));
        if contiguous_memory_size_aligned > 0 {
            let pooled = {
                let sysmem_ref = sysmem.borrow();
                ContiguousPooledMemoryAllocator::new(
                    Weak::clone(&owner_weak),
                    &sysmem_ref.heaps_node,
                    ContiguousPooledConfig {
                        heap_name: c"SysmemContiguousPool",
                        heap: Some(sysmem_version::make_heap(sysmem_heap::HEAP_TYPE_SYSTEM_RAM, 0)),
                        size: contiguous_memory_size_aligned,
                        is_always_cpu_accessible: true,
                        is_ever_cpu_accessible: true,
                        is_ever_zircon_accessible: true,
                        is_ready: true,
                        can_be_torn_down: true,
                        enable_async_tasks: true,
                    },
                )
            };
            let init_res = pooled.borrow_mut().init(0);
            if let Err(status) = init_res {
                log::error!("Contiguous system ram allocator initialization failed: {status}");
                drop(pooled);
                Self::shutdown(&sysmem);
                return Err(zx::Status::NO_MEMORY);
            }
            let guard_config = Self::get_contiguous_guard_parameters(maybe_config.as_ref());
            pooled.borrow_mut().init_guard_region(guard_config);
            pooled.borrow_mut().setup_unused_pages();
            sysmem.borrow_mut().contiguous_system_ram_allocator =
                Some(pooled as Rc<RefCell<dyn MemoryAllocator>>);
        } else {
            let direct = Rc::new(RefCell::new(ContiguousSystemRamMemoryAllocator::new(
                Weak::clone(&owner_weak),
            )));
            sysmem.borrow_mut().contiguous_system_ram_allocator =
                Some(direct as Rc<RefCell<dyn MemoryAllocator>>);
        }

        // TODO(https://fxbug.dev/587282662): Separate protected memory allocator into separate driver or library.
        // Set up pending protected memory pool if configured (heap identity arrives later via
        // `RegisterSecureMem`).
        if protected_memory_size_aligned > 0 {
            let protected = {
                let sysmem_ref = sysmem.borrow();
                ContiguousPooledMemoryAllocator::new(
                    Weak::clone(&owner_weak),
                    &sysmem_ref.heaps_node,
                    ContiguousPooledConfig {
                        heap_name: c"SysmemProtectedPool",
                        heap: None,
                        size: protected_memory_size_aligned,
                        is_always_cpu_accessible: false,
                        is_ever_cpu_accessible: true,
                        is_ever_zircon_accessible: true,
                        is_ready: false,
                        // We have no way to tear down secure memory.
                        can_be_torn_down: false,
                        enable_async_tasks: true,
                    },
                )
            };
            // Request 1 MiB alignment because some hardware requires 1 MiB alignment for protected
            // buffers (and >= 64 KiB for protection range boundaries).
            let alignment_log2 = (1024u64 * 1024u64).trailing_zeros();
            let init_res = protected.borrow_mut().init(alignment_log2);
            if let Err(status) = init_res {
                log::error!("Failed to init allocator for protected/secure (DRM) memory: {status}");
                drop(protected);
                Self::shutdown(&sysmem);
                return Err(status);
            }
            sysmem.borrow_mut().pending_protected_allocator = Some(protected);
        }

        if LOG_ALL_COLLECTIONS_PERIODICALLY {
            let weak_sysmem = Rc::downgrade(&sysmem);
            let task = sysmem.borrow().scope.compute_local(async move {
                loop {
                    fasync::Timer::new(fasync::MonotonicInstant::after(
                        LOG_ALL_COLLECTIONS_INTERVAL,
                    ))
                    .await;
                    let Some(s) = weak_sysmem.upgrade() else {
                        break;
                    };
                    s.borrow().log_all_buffer_collections();
                }
            });
            sysmem.borrow_mut()._log_collections_task = Some(task);
        }

        if !create_args.disable_inspect_and_config {
            log::info!("sysmem finished initialization");
        }
        Ok(sysmem)
    }

    /// Runs the component's outgoing `ServiceFs`, accepting incoming connections for
    /// `fuchsia.sysmem.Allocator`, `fuchsia.sysmem2.Allocator`, and
    /// `fuchsia.hardware.sysmem.Sysmem`.
    #[allow(deprecated)]
    pub async fn serve_outgoing(sysmem: Rc<RefCell<Self>>) -> Result<(), zx::Status> {
        enum IncomingService {
            AllocatorV1(fsysmem::AllocatorRequestStream),
            AllocatorV2(fsysmem2::AllocatorRequestStream),
            HardwareSysmem(fhw_sysmem::SysmemRequestStream),
        }

        let mut fs = ServiceFs::new_local();
        fs.dir("svc")
            .add_fidl_service(IncomingService::AllocatorV1)
            .add_fidl_service(IncomingService::AllocatorV2)
            .add_fidl_service(IncomingService::HardwareSysmem);
        fs.take_and_serve_directory_handle().map_err(|err| {
            log::error!("ServiceFs::take_and_serve_directory_handle failed: {err:?}");
            zx::Status::INTERNAL
        })?;

        while let Some(service) = fs.next().await {
            match service {
                IncomingService::AllocatorV1(stream) => {
                    allocator::spawn_allocator_v1(
                        Rc::clone(&sysmem) as Rc<RefCell<dyn SysmemHost>>,
                        stream,
                    );
                }
                IncomingService::AllocatorV2(stream) => {
                    allocator::spawn_allocator_v2(
                        Rc::clone(&sysmem) as Rc<RefCell<dyn SysmemHost>>,
                        stream,
                        None,
                    );
                }
                IncomingService::HardwareSysmem(stream) => {
                    Self::spawn_hardware_sysmem_server(Rc::clone(&sysmem), stream);
                }
            }
        }
        Ok(())
    }

    /// Spawns a local server task for `fuchsia.hardware.sysmem.Sysmem`.
    ///
    /// `fuchsia.hardware.sysmem.Sysmem` is a privileged backend registration protocol used ONLY by
    /// the securemem driver (`RegisterSecureMem` / `UnregisterSecureMem`) and by external heap
    /// drivers such as goldfish (`RegisterHeap` / `RegisterHeapV2`). Normal sysmem clients
    /// (including almost all drivers) use `fuchsia.sysmem2.Allocator` instead.
    ///
    /// Security model: callers with access to `fuchsia.hardware.sysmem.Sysmem` are trusted. Access
    /// control is enforced via Component Framework capability routing (only drivers that
    /// specifically and legitimately need to register a heap or securemem may declare `use` of
    /// `fuchsia.hardware.sysmem.Sysmem` in their component manifest).
    fn spawn_hardware_sysmem_server(
        sysmem: Rc<RefCell<Self>>,
        stream: fhw_sysmem::SysmemRequestStream,
    ) {
        let sysmem_for_task = Rc::clone(&sysmem);
        sysmem.borrow().scope.spawn_local(async move {
            Self::serve_hardware_sysmem(sysmem_for_task, stream).await;
        });
    }

    #[allow(deprecated)]
    async fn serve_hardware_sysmem(
        sysmem: Rc<RefCell<Self>>,
        mut stream: fhw_sysmem::SysmemRequestStream,
    ) {
        while let Some(req_result) = stream.next().await {
            let Ok(req) = req_result else {
                break;
            };
            match req {
                fhw_sysmem::SysmemRequest::RegisterHeap {
                    heap,
                    heap_connection,
                    control_handle,
                } => {
                    // TODO(https://fxbug.dev/316646315): Change RegisterHeap to specify
                    // `fuchsia.sysmem2.Heap`, and remove the conversion here.
                    let Some(v1_heap) = fsysmem::HeapType::from_primitive(heap) else {
                        log::warn!("RegisterHeap unknown V1 HeapType: {heap:#x}");
                        control_handle.shutdown_with_epitaph(zx::Status::INVALID_ARGS);
                        break;
                    };
                    let v2_heap_type = sysmem_version::v2_copy_from_v1_heap_type(v1_heap);
                    let v2_heap = sysmem_version::make_heap(v2_heap_type, 0);
                    if let Err(status) =
                        Self::register_heap_internal(&sysmem, v2_heap, heap_connection)
                    {
                        log::warn!("CommonSysmemRegisterHeap failed: {status}");
                        control_handle.shutdown_with_epitaph(status);
                        break;
                    }
                }
                fhw_sysmem::SysmemRequest::RegisterHeapV2 { payload, control_handle } => {
                    let (Some(heap), Some(heap_connection)) =
                        (payload.heap, payload.heap_connection)
                    else {
                        log::warn!("RegisterHeapV2 requires heap and heap_connection");
                        control_handle.shutdown_with_epitaph(zx::Status::INVALID_ARGS);
                        break;
                    };
                    if let Err(status) =
                        Self::register_heap_internal(&sysmem, heap, heap_connection)
                    {
                        log::warn!("RegisterHeapV2 failed: {status}");
                        control_handle.shutdown_with_epitaph(status);
                        break;
                    }
                }
                fhw_sysmem::SysmemRequest::RegisterSecureMem {
                    secure_mem_connection,
                    control_handle,
                } => {
                    if let Err(status) =
                        Self::register_secure_mem_internal(&sysmem, secure_mem_connection)
                    {
                        control_handle.shutdown_with_epitaph(status);
                        break;
                    }
                }
                fhw_sysmem::SysmemRequest::UnregisterSecureMem { responder } => {
                    let res =
                        Self::unregister_secure_mem_internal(&sysmem).map_err(|s| s.into_raw());
                    let _ = responder.send(res);
                }
            }
        }
    }

    /// Registers an external `fuchsia.hardware.sysmem.Heap` provider for `heap`.
    ///
    /// Denies attempts to replace `SYSTEM_RAM` immediately (`ZX_ERR_ACCESS_DENIED`), and denies
    /// attempts to replace a secure heap once `OnRegister` arrives by tearing down the channel.
    fn register_heap_internal(
        sysmem: &Rc<RefCell<Self>>,
        heap: fsysmem2::Heap,
        heap_connection: ClientEnd<fhw_sysmem::HeapMarker>,
    ) -> Result<(), zx::Status> {
        let Some(heap_key) = HeapKey::try_from_heap(&heap) else {
            log::warn!("RegisterHeapInternal requires heap_type and id");
            return Err(zx::Status::INVALID_ARGS);
        };
        if heap_key.heap_type().is_empty() {
            log::warn!("RegisterHeapInternal requires non-empty heap_type");
            return Err(zx::Status::INVALID_ARGS);
        }
        if heap_key.heap_type() == sysmem_heap::HEAP_TYPE_SYSTEM_RAM {
            log::error!(
                "RegisterHeapInternal attempt to register system ram heap denied: id: {}",
                heap_key.id()
            );
            return Err(zx::Status::ACCESS_DENIED);
        }

        let weak_sysmem = Rc::downgrade(sysmem);
        sysmem.borrow().scope.spawn_local(async move {
            let proxy = heap_connection.into_proxy();
            let mut events = proxy.take_event_stream();
            let properties = match events.next().await {
                Some(Ok(fhw_sysmem::HeapEvent::OnRegister { properties })) => properties,
                Some(Err(err)) => {
                    log::error!("Heap failed before OnRegister: {err:?}");
                    return;
                }
                None => return,
            };
            drop(events);

            let Some(sysmem_rc) = weak_sysmem.upgrade() else {
                return;
            };

            // Reject replacing System RAM or a secure heap once `OnRegister` arrives.
            let denied = {
                let s = sysmem_rc.borrow();
                heap_key.heap_type() == sysmem_heap::HEAP_TYPE_SYSTEM_RAM
                    || s.secure_allocators.contains_key(&heap_key)
            };
            if denied {
                log::error!(
                    "Attempt to register system or secure heap via RegisterHeap denied: \
                     heap_type: {} id: {}",
                    heap_key.heap_type(),
                    heap_key.id()
                );
                // Dropping `proxy` closes the channel immediately.
                drop(proxy);
                return;
            }

            let Ok(async_ch) = proxy.into_channel() else {
                log::error!("Failed to unwrap HeapProxy channel");
                return;
            };
            let sync_proxy =
                Rc::new(fhw_sysmem::HeapSynchronousProxy::from_channel(async_ch.into_zx_channel()));

            let owner_weak =
                Rc::downgrade(&(Rc::clone(&sysmem_rc) as Rc<RefCell<dyn MemoryAllocatorOwner>>));
            let ext_alloc = Rc::new(RefCell::new(ExternalMemoryAllocator::new(
                owner_weak,
                Rc::clone(&sync_proxy),
                properties,
            )));
            let allocator: Rc<RefCell<dyn MemoryAllocator>> =
                Rc::clone(&ext_alloc) as Rc<RefCell<dyn MemoryAllocator>>;
            let weak_allocator = Rc::downgrade(&allocator);
            let heap_key_for_watch = heap_key.clone();

            // Watch for `CHANNEL_PEER_CLOSED` on the heap channel in a task owned by `ext_alloc`
            // (and scoped to `sysmem_rc.scope`) so replacing an existing heap or shutting down the
            // server aborts this watcher task and closes the `Heap` channel promptly instead of
            // leaking it.
            let watcher_task = sysmem_rc.borrow().scope.compute_local(async move {
                let _ = fasync::OnSignals::new(
                    RcSyncProxyChannel(sync_proxy),
                    zx::Signals::CHANNEL_PEER_CLOSED,
                )
                .await;

                let Some(sysmem_rc) = weak_sysmem.upgrade() else {
                    return;
                };
                let removed = {
                    let mut s = sysmem_rc.borrow_mut();
                    let matches = weak_allocator.upgrade().is_some_and(|ours| {
                        s.allocators
                            .get(&heap_key_for_watch)
                            .is_some_and(|cur| Rc::ptr_eq(cur, &ours))
                    });
                    if matches {
                        s.secure_allocators.remove(&heap_key_for_watch);
                        s.allocators.remove(&heap_key_for_watch)
                    } else {
                        None
                    }
                };
                // Drop the removed `ExternalMemoryAllocator` outside `sysmem_rc.borrow_mut()`
                // because dropping it fires its destroy callbacks, which fail dependent
                // `LogicalBufferCollection`s and mutably borrow `Sysmem`.
                drop(removed);
            });
            ext_alloc.borrow_mut().set_peer_closed_watcher(watcher_task);

            // Replaces any previously registered allocator for `heap_key`, avoiding races during
            // external heap restart. Drop any replaced allocator outside `borrow_mut()` so its
            // destroy callbacks can freely borrow `Sysmem`.
            let replaced = sysmem_rc.borrow_mut().allocators.insert(heap_key, allocator);
            drop(replaced);
        });

        Ok(())
    }

    /// Registers a `fuchsia.sysmem2.SecureMem` connection from the securemem driver.
    ///
    /// Returns immediately while running the `GetDynamicSecureHeaps` /
    /// `GetPhysicalSecureHeapProperties` / `GetPhysicalSecureHeaps` handshake asynchronously on the
    /// executor so `UnregisterSecureMem` never deadlocks on a silent peer.
    fn register_secure_mem_internal(
        sysmem: &Rc<RefCell<Self>>,
        secure_mem_connection: ClientEnd<fsysmem2::SecureMemMarker>,
    ) -> Result<(), zx::Status> {
        log::debug!("sysmem RegisterSecureMem begin");

        let close_is_abort = Rc::new(Cell::new(true));
        let close_is_abort_for_task = Rc::clone(&close_is_abort);
        let sysmem_for_task = Rc::clone(sysmem);

        let (reg_gen, old_secure) = {
            let mut s = sysmem.borrow_mut();
            if let Some(prev) = s.secure_mem.as_ref() {
                prev.close_is_abort.set(false);
            }
            s.secure_mem_generation = s.secure_mem_generation.wrapping_add(1);
            (s.secure_mem_generation, s.secure_mem.take())
        };
        drop(old_secure);

        // Ownership invariant: `setup_task` captures a strong `Rc<RefCell<Sysmem>>` while stored
        // inside `Sysmem.secure_mem`, forming a temporary reference cycle until async setup
        // finishes or `unregister_secure_mem_internal()` / `shutdown()` drops `secure_mem`.
        // (Contrast with `register_heap_internal`, which downgrades to `Weak` before awaiting
        // `CHANNEL_PEER_CLOSED`.)
        let setup_task = sysmem.borrow().scope.compute_local(async move {
            Self::run_register_secure_mem(
                sysmem_for_task,
                secure_mem_connection,
                close_is_abort_for_task,
                reg_gen,
            )
            .await;
        });

        sysmem.borrow_mut().secure_mem = Some(SecureMemState {
            close_is_abort,
            _setup_task: Some(setup_task),
            _peer_closed_task: None,
            _sync_proxy: None,
        });

        Ok(())
    }

    fn arm_secure_mem_peer_closed_watcher(
        sysmem: &Rc<RefCell<Self>>,
        reg_gen: u64,
        sync_proxy: Rc<fsysmem2::SecureMemSynchronousProxy>,
        close_is_abort: Rc<Cell<bool>>,
    ) {
        let mut s = sysmem.borrow_mut();
        if s.secure_mem_generation != reg_gen {
            return;
        }
        let close_is_abort_for_watch = Rc::clone(&close_is_abort);
        let sync_for_watch = Rc::clone(&sync_proxy);
        let watcher = s.scope.compute_local(async move {
            let _ = fasync::OnSignals::new(
                RcSyncProxyChannel(sync_for_watch),
                zx::Signals::CHANNEL_PEER_CLOSED,
            )
            .await;
            if close_is_abort_for_watch.get() {
                // The server end of this channel (the securemem driver) is the driver that
                // listens for suspend so that reboot can succeed. If that driver has failed,
                // intentionally force a hard reboot here to get back to a known-good state.
                //
                // TODO(https://fxbug.dev/42180331): When there's any more direct/immediate way
                // to intentionally trigger a hard reboot, switch to that (or just remove this
                // TODO when sysmem terminating directly leads to a hard reboot).
                panic!(
                    "secure_mem_ connection unexpectedly lost; secure mem in unknown state; \
                     hard reboot"
                );
            }
        });
        if let Some(state) = s.secure_mem.as_mut() {
            state._peer_closed_task = Some(watcher);
            state._sync_proxy = Some(sync_proxy);
        }
    }

    fn retain_secure_mem_on_handshake_error(
        sysmem: &Rc<RefCell<Self>>,
        reg_gen: u64,
        proxy: fsysmem2::SecureMemProxy,
        close_is_abort: Rc<Cell<bool>>,
    ) {
        if sysmem.borrow().secure_mem_generation != reg_gen {
            return;
        }
        let Ok(async_ch) = proxy.into_channel() else {
            panic!("SecureMemProxy unexpectedly shared");
        };
        let sync_proxy =
            Rc::new(fsysmem2::SecureMemSynchronousProxy::from_channel(async_ch.into_zx_channel()));
        Self::arm_secure_mem_peer_closed_watcher(sysmem, reg_gen, sync_proxy, close_is_abort);
    }

    async fn run_register_secure_mem(
        sysmem: Rc<RefCell<Self>>,
        secure_mem_connection: ClientEnd<fsysmem2::SecureMemMarker>,
        close_is_abort: Rc<Cell<bool>>,
        reg_gen: u64,
    ) {
        let proxy = secure_mem_connection.into_proxy();

        // 1. If a protected memory pool was allocated at startup (`protected_memory_size != 0`),
        //    `pending_protected_allocator` holds its physically contiguous VMO, which is not yet
        //    HW-protected and whose physical location was determined by VMO allocation rather than
        //    the TEE. Query `GetDynamicSecureHeaps` for its `Heap` identity and register it in
        //    `secure_allocators`.
        let has_pending = sysmem.borrow().pending_protected_allocator.is_some();
        if has_pending {
            let res = proxy.get_dynamic_secure_heaps().await;
            if sysmem.borrow().secure_mem_generation != reg_gen {
                return;
            }
            match res {
                Ok(Ok(dynamic_heaps)) => {
                    let Some(mut heaps) = dynamic_heaps.heaps else {
                        log::warn!("protected_memory_size was set, but missing dynamic heap");
                        Self::retain_secure_mem_on_handshake_error(
                            &sysmem,
                            reg_gen,
                            proxy,
                            close_is_abort,
                        );
                        return;
                    };
                    if heaps.is_empty() {
                        log::warn!("protected_memory_size was set, but missing dynamic heap");
                        Self::retain_secure_mem_on_handshake_error(
                            &sysmem,
                            reg_gen,
                            proxy,
                            close_is_abort,
                        );
                        return;
                    }
                    let heap = heaps.remove(0).heap.expect("DynamicSecureHeap.heap required");
                    let heap_key = HeapKey::try_from_heap(&heap).expect("valid heap");
                    let pending = sysmem
                        .borrow_mut()
                        .pending_protected_allocator
                        .take()
                        .expect("pending_protected_allocator present");
                    pending.borrow_mut().set_heap(heap);
                    let alloc_dyn: Rc<RefCell<dyn MemoryAllocator>> = pending;
                    let mut s = sysmem.borrow_mut();
                    s.secure_allocators.insert(heap_key.clone(), Some(Rc::clone(&alloc_dyn)));
                    s.allocators.insert(heap_key, alloc_dyn);
                }
                Ok(Err(err)) => {
                    log::warn!("GetDynamicSecureHeaps failed: {err:?}");
                    Self::retain_secure_mem_on_handshake_error(
                        &sysmem,
                        reg_gen,
                        proxy,
                        close_is_abort,
                    );
                    return;
                }
                Err(err) => {
                    log::warn!("GetDynamicSecureHeaps FIDL error: {err:?}");
                    assert!(
                        !close_is_abort.get(),
                        "secure_mem_ connection unexpectedly lost; secure mem in unknown state; \
                         hard reboot"
                    );
                    return;
                }
            }
        }

        // 2. Query `GetPhysicalSecureHeapProperties` for each dynamically allocated secure heap.
        let existing_secure: Vec<(HeapKey, Rc<RefCell<dyn MemoryAllocator>>)> = {
            let s = sysmem.borrow();
            s.secure_allocators
                .iter()
                .filter_map(|(k, v)| v.as_ref().map(|a| (k.clone(), Rc::clone(a))))
                .collect()
        };
        let mut pending_controls: Vec<(HeapKey, fsysmem2::SecureHeapProperties)> = Vec::new();
        for (heap_key, allocator) in existing_secure {
            let (phys_base, size_bytes) = match allocator.borrow().get_physical_memory_info() {
                Ok(info) => info,
                Err(status) => {
                    log::warn!("get_physical_memory_info failed: {status}");
                    Self::retain_secure_mem_on_handshake_error(
                        &sysmem,
                        reg_gen,
                        proxy,
                        close_is_abort,
                    );
                    return;
                }
            };
            let req = fsysmem2::SecureMemGetPhysicalSecureHeapPropertiesRequest {
                entire_heap: Some(fsysmem2::SecureHeapAndRange {
                    heap: Some(heap_key.to_heap()),
                    range: Some(fsysmem2::SecureHeapRange {
                        physical_address: Some(phys_base),
                        size_bytes: Some(size_bytes),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            };
            let res = proxy.get_physical_secure_heap_properties(&req).await;
            if sysmem.borrow().secure_mem_generation != reg_gen {
                return;
            }
            match res {
                Ok(Ok(resp)) => {
                    let props = resp.properties.expect("SecureHeapProperties required");
                    assert_eq!(props.heap.as_ref(), Some(heap_key.as_heap()));
                    assert!(props.dynamic_protection_ranges.is_some());
                    assert!(props.protected_range_granularity.is_some());
                    assert!(props.max_protected_range_count.is_some());
                    assert!(props.is_mod_protected_range_available.is_some());
                    pending_controls.push((heap_key, props));
                }
                Ok(Err(err)) => {
                    log::warn!("GetPhysicalSecureHeapProperties() failed: {err:?}");
                    // Don't call `set_ready()` on `secure_allocators` (e.g., this can happen if
                    // the securemem TA is not found), while keeping `proxy` open in `secure_mem`.
                    Self::retain_secure_mem_on_handshake_error(
                        &sysmem,
                        reg_gen,
                        proxy,
                        close_is_abort,
                    );
                    return;
                }
                Err(err) => {
                    // For now this is fatal unless explicitly unregistered, since a FIDL framework
                    // error here is very unexpected and rebooting is the most plausible way to get
                    // back to a working state anyway.
                    assert!(
                        !close_is_abort.get(),
                        "GetPhysicalSecureHeapProperties() framework error: {err:?}"
                    );
                    log::warn!("GetPhysicalSecureHeapProperties() failed: {err:?}");
                    return;
                }
            }
        }

        // 3. Query TEE-configured physical secure heaps via `GetPhysicalSecureHeaps`.
        let heaps_res = proxy.get_physical_secure_heaps().await;
        if sysmem.borrow().secure_mem_generation != reg_gen {
            return;
        }
        let tee_heaps = match heaps_res {
            Ok(Ok(resp)) => {
                let heaps = resp.heaps.expect("GetPhysicalSecureHeaps.heaps required");
                assert!(!heaps.is_empty());
                heaps
            }
            Ok(Err(err)) => {
                log::warn!("GetPhysicalSecureHeaps() failed: {err:?}");
                // Don't call `set_ready()` on `secure_allocators` (e.g., this can happen if the
                // securemem TA is not found), while keeping `proxy` open in `secure_mem`.
                Self::retain_secure_mem_on_handshake_error(&sysmem, reg_gen, proxy, close_is_abort);
                return;
            }
            Err(err) => {
                // For now this is fatal unless explicitly unregistered, since a FIDL framework
                // error here is very unexpected and rebooting is the most plausible way to get
                // back to a working state anyway.
                assert!(!close_is_abort.get(), "GetPhysicalSecureHeaps() framework error: {err:?}");
                log::warn!("GetPhysicalSecureHeaps() failed: {err:?}");
                return;
            }
        };

        // Handshake finished; convert `proxy` into a synchronous proxy for
        // `ProtectedRangesCoreControl` calls and install a `CHANNEL_PEER_CLOSED` abort watcher.
        // Because `ProtectedRangesCoreControl` methods are synchronous and run while `Sysmem` is
        // mutably borrowed via `MemoryAllocatorOwner::protected_ranges_core_control`, the
        // `SecureMem` peer cannot live on this single-threaded executor post-handshake.
        let Ok(async_ch) = proxy.into_channel() else {
            panic!("SecureMemProxy unexpectedly shared");
        };
        let sync_proxy =
            Rc::new(fsysmem2::SecureMemSynchronousProxy::from_channel(async_ch.into_zx_channel()));

        for (heap_key, props) in pending_controls {
            sysmem.borrow_mut().secure_mem_controls.insert(
                heap_key.clone(),
                SecureMemControl {
                    heap: heap_key.to_heap(),
                    secure_mem: Rc::clone(&sync_proxy),
                    is_dynamic: props.dynamic_protection_ranges.unwrap(),
                    range_granularity: u64::from(props.protected_range_granularity.unwrap()),
                    max_range_count: props.max_protected_range_count.unwrap(),
                    has_mod_protected_range: props.is_mod_protected_range_available.unwrap(),
                },
            );
        }

        for heap_entry in tee_heaps {
            let which_heap = heap_entry.heap.expect("SecureHeapAndRanges.heap required");
            let ranges = heap_entry.ranges.expect("SecureHeapAndRanges.ranges required");
            // A TEE-configured heap with multiple ranges can be specified by the protocol, but is
            // not currently supported by sysmem.
            assert_eq!(ranges.len(), 1);
            let heap_range = &ranges[0];
            let phys_addr = heap_range.physical_address.expect("physical_address required");
            let size_bytes = heap_range.size_bytes.expect("size_bytes required");
            let heap_key = HeapKey::try_from_heap(&which_heap).expect("valid heap");

            // For now we assume that all TEE-configured heaps are protected full-time and start
            // fully protected.
            let secure_allocator = {
                let s = sysmem.borrow();
                let owner_weak =
                    Rc::downgrade(&(Rc::clone(&sysmem) as Rc<RefCell<dyn MemoryAllocatorOwner>>));
                ContiguousPooledMemoryAllocator::new(
                    owner_weak,
                    &s.heaps_node,
                    ContiguousPooledConfig {
                        heap_name: c"tee_secure",
                        heap: Some(which_heap.clone()),
                        size: size_bytes,
                        is_always_cpu_accessible: false,
                        is_ever_cpu_accessible: false,
                        is_ever_zircon_accessible: false,
                        is_ready: false,
                        can_be_torn_down: true,
                        enable_async_tasks: true,
                    },
                )
            };
            // Call `init_physical` outside `sysmem.borrow_mut()` because it invokes
            // `MemoryAllocatorOwner::create_physical_vmo`.
            if let Err(status) = secure_allocator.borrow_mut().init_physical(phys_addr) {
                panic!("InitPhysical for TEE secure heap failed: {status}");
            }
            log::debug!(
                "created secure allocator: heap_type: {} heap_id: {} base: {phys_addr:016x} \
                 size: {size_bytes:016x}",
                heap_key.heap_type(),
                heap_key.id()
            );

            let alloc_dyn: Rc<RefCell<dyn MemoryAllocator>> = secure_allocator;
            let mut s = sysmem.borrow_mut();
            // The only usage of `SecureMemControl` for a TEE-configured heap is `ZeroSubRange()`
            // (e.g., VDEC), so the other field values here are intentionally degenerate.
            s.secure_mem_controls.insert(
                heap_key.clone(),
                SecureMemControl {
                    heap: which_heap,
                    secure_mem: Rc::clone(&sync_proxy),
                    is_dynamic: false,
                    range_granularity: 0,
                    max_range_count: 0,
                    has_mod_protected_range: false,
                },
            );
            assert!(!s.secure_allocators.contains_key(&heap_key));
            s.secure_allocators.insert(heap_key.clone(), Some(Rc::clone(&alloc_dyn)));
            assert!(!s.allocators.contains_key(&heap_key));
            s.allocators.insert(heap_key, alloc_dyn);
        }

        // Mark all secure allocators ready (outside `sysmem.borrow_mut()`).
        let all_secure: Vec<Rc<RefCell<dyn MemoryAllocator>>> = sysmem
            .borrow()
            .secure_allocators
            .values()
            .filter_map(|opt| opt.as_ref().map(Rc::clone))
            .collect();
        for alloc in all_secure {
            // The `SecureMem` connection is ready to protect ranges on demand to cover this heap's
            // used ranges. There are no used ranges yet since the heap wasn't ready until now.
            alloc.borrow_mut().set_ready();
        }

        {
            let mut s = sysmem.borrow_mut();
            s.is_secure_mem_ready = true;
            s.was_secure_mem_ready = true;
        }
        Self::arm_secure_mem_peer_closed_watcher(&sysmem, reg_gen, sync_proxy, close_is_abort);

        // Unconditionally wake all `LogicalBufferCollection`s regardless of which (if any) are
        // waiting on secure mem; `maybe_allocate()` is required to be harmless/idempotent for
        // collections not waiting on secure mem. Snapshot into a `Vec` and drop `sysmem.borrow()`
        // first because `maybe_allocate()` borrows `Sysmem` and can mutate
        // `logical_buffer_collections`.
        let live_collections: Vec<Rc<RefCell<LogicalBufferCollection>>> =
            sysmem.borrow().logical_buffer_collections.values().filter_map(Weak::upgrade).collect();
        for lbc in live_collections {
            LogicalBufferCollection::maybe_allocate(&lbc);
        }

        log::debug!("sysmem RegisterSecureMem() done (async)");
    }

    /// Marks the active `SecureMem` connection as cleanly closing (allowing sysmem to distinguish
    /// expected vs. unexpected channel close) and clears `ready` state on all secure allocators.
    ///
    /// By the time this is called, the securemem driver's suspend has already prepared for
    /// shutdown; the server end of the channel hasn't closed yet, but will close shortly after
    /// `UnregisterSecureMem()` returns.
    fn unregister_secure_mem_internal(sysmem: &Rc<RefCell<Self>>) -> Result<(), zx::Status> {
        log::debug!("begin UnregisterSecureMem()");
        let (old_state, old_controls, secure_allocs) = {
            let mut s = sysmem.borrow_mut();
            s.secure_mem_generation = s.secure_mem_generation.wrapping_add(1);
            if let Some(state) = s.secure_mem.as_ref() {
                state.close_is_abort.set(false);
            }
            let old = s.secure_mem.take();
            let old_controls = std::mem::take(&mut s.secure_mem_controls);
            s.is_secure_mem_ready = false;
            let allocs: Vec<Rc<RefCell<dyn MemoryAllocator>>> = s
                .secure_allocators
                .values()
                .filter_map(|opt| opt.as_ref().map(Rc::clone))
                .collect();
            (old, old_controls, allocs)
        };
        // Drop `old_state` (cancelling `SecureMem` tasks/proxy), clear readiness on each ready
        // secure allocator, and then drop `old_controls` (closing any shared `SecureMem` proxy
        // references) outside `sysmem.borrow_mut()` to avoid re-entrant `RefCell` borrows.
        drop(old_state);
        for alloc in secure_allocs {
            let mut a = alloc.borrow_mut();
            if a.is_ready() {
                // SAFETY: `UnregisterSecureMem` is called during clean SecureMem suspend/shutdown
                // after hardware protection ranges have already been torn down by the driver.
                unsafe { a.clear_ready() };
            }
        }
        drop(old_controls);
        log::debug!("end UnregisterSecureMem()");
        Ok(())
    }

    /// Force-fails all active collections, synchronously stops and joins any background
    /// VMO-zeroing worker threads, and aborts all server tasks cleanly (primarily for unit test
    /// teardown).
    pub fn shutdown(sysmem: &Rc<RefCell<Self>>) {
        // Snapshot live collections into a `Vec` and drop `sysmem.borrow()` before iterating
        // because `LogicalBufferCollection::fail` borrows `Sysmem` and can mutate
        // `logical_buffer_collections`.
        let live_collections: Vec<Rc<RefCell<LogicalBufferCollection>>> =
            sysmem.borrow().logical_buffer_collections.values().filter_map(Weak::upgrade).collect();
        for lbc in live_collections {
            LogicalBufferCollection::fail(&lbc);
        }
        let oplock_registry = Rc::clone(&sysmem.borrow().oplock_registry);
        OplockRegistry::shutdown(&oplock_registry);
        let (
            old_scope,
            old_vmo_zeroing_pool,
            old_inspect_controller,
            old_log_collections_task,
            old_metrics,
            old_secure,
            old_controls,
            old_allocs,
            old_secure_allocs,
            old_contig,
            old_pending,
        ) = {
            let mut s = sysmem.borrow_mut();
            s.secure_mem_generation = s.secure_mem_generation.wrapping_add(1);
            if let Some(state) = s.secure_mem.as_ref() {
                state.close_is_abort.set(false);
            }
            s.is_secure_mem_ready = false;
            s.snapshot_annotation_register = None;
            (
                std::mem::replace(&mut s.scope, fasync::Scope::new_with_name("sysmem-shutdown")),
                s.vmo_zeroing_pool.take(),
                s._inspect_controller.take(),
                s._log_collections_task.take(),
                std::mem::replace(&mut s.metrics, SysmemMetrics::new()),
                s.secure_mem.take(),
                std::mem::take(&mut s.secure_mem_controls),
                std::mem::take(&mut s.allocators),
                std::mem::take(&mut s.secure_allocators),
                s.contiguous_system_ram_allocator.take(),
                s.pending_protected_allocator.take(),
            )
        };
        // Stop and join off-thread VMO zeroing workers BEFORE dropping `old_scope` and allocators
        // so no worker thread outlives `Sysmem::shutdown`, and so every in-flight `oneshot`
        // receiver is already populated before `drop(old_scope)` marks scope tasks `ABORTED`.
        // `fuchsia_async::Scope::drop()` aborts tasks asynchronously; `PendingEagerCommitTask::drop`
        // then drains `rx.try_recv()` and returns all pending VMOs to `MemoryAllocator::delete`
        // when the executor drops the aborted task.
        drop(old_vmo_zeroing_pool);
        // Notify allocators of forced server shutdown (quarantining any active protected-range
        // PMTs without unpinning) BEFORE dropping `old_scope`, so any `LogicalBufferCollection`
        // teardown triggered by dropping tasks sees `is_ready == false` and does not dereference
        // the already-emptied `secure_mem_controls`. Everything runs outside `sysmem.borrow_mut()`
        // so destroy callbacks or task drops never hit re-entrant borrows.
        for alloc in old_secure_allocs.values().flatten() {
            alloc.borrow_mut().on_server_shutdown();
        }
        if let Some(alloc) = old_contig.as_ref() {
            alloc.borrow_mut().on_server_shutdown();
        }
        if let Some(alloc) = old_pending.as_ref() {
            alloc.borrow_mut().on_server_shutdown();
        }
        drop(old_log_collections_task);
        drop(old_scope);
        drop(old_inspect_controller);
        drop(old_metrics);
        drop(old_secure);
        drop(old_controls);
        drop(old_secure_allocs);
        drop(old_allocs);
        drop(old_contig);
        drop(old_pending);
    }

    #[cfg(test)]
    pub fn set_settings(&mut self, settings: SysmemSettings) {
        self.settings = settings;
    }

    /// Returns `true` iff secure heaps are expected to exist (regardless of whether any of them
    /// are currently ready), or `false` if no secure heaps are expected.
    ///
    /// This can be based on `pending_protected_allocator.is_some() || !secure_allocators.is_empty()`
    /// because at least one secure allocator is created before any clients can connect iff any
    /// secure heaps will be available. A `true` result does NOT imply that all secure heaps are
    /// already present and ready; use [`SysmemHost::is_secure_mem_ready`] for that.
    pub fn is_secure_mem_expected(&self) -> bool {
        self.pending_protected_allocator.is_some() || !self.secure_allocators.is_empty()
    }

    /// Logs a sorted diagnostic summary of every active `LogicalBufferCollection`.
    pub fn log_all_buffer_collections(&self) {
        let indent = IndentTracker::new(0);
        log::info!("{indent}collections.size: {}", self.logical_buffer_collections.len());
        let mut live: Vec<Rc<RefCell<LogicalBufferCollection>>> =
            self.logical_buffer_collections.values().filter_map(Weak::upgrade).collect();
        // Sort by creation time to make it easier to figure out which VMOs are likely leaks,
        // especially when running with `LOG_ALL_COLLECTIONS_PERIODICALLY` enabled.
        live.sort_by_key(|c| c.borrow().create_time_monotonic());
        for c in live {
            c.borrow().log_summary(indent);
        }
    }

    fn create_bti() -> Result<zx::Bti, zx::Status> {
        let iommu_res_proxy =
            connect_to_protocol_sync::<fkernel::IommuResourceMarker>().map_err(|err| {
                log::error!("connect_to_protocol_sync<IommuResource>() failed: {err:?}");
                zx::Status::INTERNAL
            })?;
        let iommu_resource =
            iommu_res_proxy.get(zx::MonotonicInstant::INFINITE).map_err(|err| {
                log::error!("IommuResource::Get() failed: {err:?}");
                zx::Status::INTERNAL
            })?;
        let iommu = zx::Iommu::create_stub(&iommu_resource, zx::IommuDescStub::default()).map_err(
            |status| {
                log::error!("zx::Iommu::create_stub() failed: {status}");
                status
            },
        )?;
        zx::Bti::create(&iommu, 0).map_err(|status| {
            log::error!("zx::Bti::create() failed: {status}");
            status
        })
    }

    fn get_config_from_file() -> Result<fsysmem2::Config, zx::Status> {
        let bytes = std::fs::read(SYSMEM_CONFIG_FILENAME).map_err(|err| {
            log::warn!("read({SYSMEM_CONFIG_FILENAME}) failed: {err}");
            zx::Status::INTERNAL
        })?;
        let config = fidl::unpersist::<fsysmem2::Config>(&bytes)
            .expect("Could not decode fuchsia.sysmem2.Config FIDL structure");
        Ok(config)
    }

    fn get_contiguous_guard_parameters(
        config: Option<&sysmem_config::Config>,
    ) -> GuardRegionConfig {
        let page_size = u64::from(zx::system_get_page_size());
        let Some(cfg) = config else {
            return GuardRegionConfig {
                guard_region_size: page_size,
                unused_pages_guarded: true,
                unused_guard_pattern_period_bytes: None,
                unused_page_check_cycle_period: DEFAULT_UNUSED_PAGE_CHECK_CYCLE_PERIOD,
                internal_guard_regions: false,
                crash_on_guard_failure: false,
                enable_timers: true,
            };
        };

        let mut guard_region_size = page_size;
        if cfg.contiguous_guard_page_count > 0 {
            log::info!("Overriding guard page count to {}", cfg.contiguous_guard_page_count);
            guard_region_size = page_size.saturating_mul(cfg.contiguous_guard_page_count as u64);
        }

        let mut cycle_period = DEFAULT_UNUSED_PAGE_CHECK_CYCLE_PERIOD;
        if cfg.contiguous_guard_pages_unused_cycle_seconds > 0 {
            log::info!(
                "Overriding unused page check period to {} seconds",
                cfg.contiguous_guard_pages_unused_cycle_seconds
            );
            cycle_period = zx::MonotonicDuration::from_seconds(i64::from(
                cfg.contiguous_guard_pages_unused_cycle_seconds,
            ));
        }

        // If denominator <= 0, pass `None` so `init_guard_region` keeps the default 1/128.
        let period_bytes = i64::from(cfg.contiguous_guard_pages_unused_fraction_denominator)
            .saturating_mul(page_size as i64);
        let unused_guard_pattern_period_bytes = (period_bytes > 0).then_some(period_bytes as u64);

        GuardRegionConfig {
            guard_region_size,
            unused_pages_guarded: cfg.contiguous_guard_pages_unused,
            unused_guard_pattern_period_bytes,
            unused_page_check_cycle_period: cycle_period,
            internal_guard_regions: cfg.contiguous_guard_pages_internal,
            crash_on_guard_failure: cfg.contiguous_guard_pages_fatal,
            enable_timers: true,
        }
    }

    /// Exposes a helper for tests to pre-populate a secure allocator slot without a TEE.
    #[cfg(test)]
    pub fn add_secure_allocator_id_for_testing(&mut self, heap: fsysmem2::Heap) {
        let key = HeapKey::try_from_heap(&heap).expect("valid heap");
        self.secure_allocators.insert(key, None);
    }

    #[cfg(test)]
    pub fn is_allocator_present_for_testing(&self, heap: &fsysmem2::Heap) -> bool {
        HeapKey::get_heap_from_hash(&self.allocators, heap).is_some()
    }

    #[cfg(test)]
    pub fn is_secure_allocator_present_for_testing(&self, heap: &fsysmem2::Heap) -> bool {
        HeapKey::get_heap_from_hash(&self.secure_allocators, heap).is_some()
    }
}

impl MemoryAllocatorOwner for Sysmem {
    fn heap_node(&self) -> &inspect::Node {
        &self.heaps_node
    }

    fn bti(&self) -> Option<&zx::Bti> {
        self.bti.as_ref()
    }

    // Only use when we really can't use `zx::Vmo::create_contiguous()` because a specific physical
    // range must be specified.
    fn create_physical_vmo(&self, base: u64, size: u64) -> Result<zx::Vmo, zx::Status> {
        #[cfg(test)]
        if self.use_fake_physical_vmo {
            return zx::Vmo::create(size);
        }

        // Connect on demand rather than caching the MMIO resource (called rarely, only for TEE
        // fixed physical heaps).
        let mmio_proxy =
            connect_to_protocol_sync::<fkernel::MmioResourceMarker>().map_err(|err| {
                log::error!("Connect<fuchsia.kernel.MmioResource>() failed: {err:?}");
                zx::Status::INTERNAL
            })?;
        let resource = mmio_proxy.get(zx::MonotonicInstant::INFINITE).map_err(|err| {
            log::error!("MmioResource::Get() failed: {err:?}");
            zx::Status::INTERNAL
        })?;

        let mut raw_handle = zx::sys::ZX_HANDLE_INVALID;
        let paddr = usize::try_from(base).map_err(|_| zx::Status::INVALID_ARGS)?;
        let size_usize = usize::try_from(size).map_err(|_| zx::Status::INVALID_ARGS)?;
        // SAFETY: `resource` is a valid Zircon MMIO resource handle obtained from
        // `fuchsia.kernel.MmioResource`, and `raw_handle` is a valid writable out-pointer.
        let status = unsafe {
            zx::sys::zx_vmo_create_physical(
                resource.raw_handle(),
                paddr,
                size_usize,
                &mut raw_handle,
            )
        };
        zx::Status::ok(status)?;
        // SAFETY: `zx_vmo_create_physical` returned `ZX_OK`, transferring ownership of a newly
        // created VMO handle in `raw_handle`.
        let handle = unsafe { zx::NullableHandle::from_raw(raw_handle) };
        Ok(zx::Vmo::from(handle))
    }

    fn snapshot_annotation_register(&mut self) -> Option<&mut SnapshotAnnotationRegister> {
        self.snapshot_annotation_register.as_mut()
    }

    fn metrics(&mut self) -> &mut SysmemMetrics {
        &mut self.metrics
    }

    fn protected_ranges_core_control(
        &mut self,
        heap: &fsysmem2::Heap,
    ) -> &mut dyn ProtectedRangesCoreControl {
        HeapKey::get_heap_mut_from_hash(&mut self.secure_mem_controls, heap)
            .expect("secure_mem_controls entry must exist for secure heap")
    }

    fn protected_ranges_disable_dynamic(&self) -> bool {
        self.protected_ranges_disable_dynamic
    }

    // Intentionally a no-op: pool allocation failure is not necessarily rare or a bug, so we must
    // not block the single-threaded sysmem executor with expensive logging here.
    fn on_allocation_failure(&mut self) {}
}

impl SysmemHost for Sysmem {
    fn scope(&self) -> &fasync::Scope {
        &self.scope
    }

    fn collections_node(&self) -> &inspect::Node {
        &self.collections_node
    }

    fn usage_pixel_format_cost(&self) -> &UsagePixelFormatCost {
        &self.usage_pixel_format_cost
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

    // Returns `false` iff secure mem is expected but not yet ready; returns `true` when secure mem
    // is expected and ready, OR when secure mem is NOT expected (so it is "as ready as it will
    // ever be" and secure allocation requests can try to allocate and fail promptly rather than
    // waiting forever).
    fn is_secure_mem_ready(&self) -> bool {
        if !self.is_secure_mem_expected() {
            // Secure mem is not expected, so it is as ready as it will ever be; attempts to use
            // secure mem can go ahead and fail to allocate.
            return true;
        }
        self.is_secure_mem_ready
    }

    fn was_secure_mem_ready(&self) -> bool {
        if !self.is_secure_mem_expected() {
            return true;
        }
        self.was_secure_mem_ready
    }

    fn foreach_secure_heap(&self, f: &mut dyn FnMut(&fsysmem2::Heap) -> bool) {
        for key in self.secure_allocators.keys() {
            if !f(key.as_heap()) {
                break;
            }
        }
    }

    fn get_allocator(
        &self,
        settings: &fsysmem2::BufferMemorySettings,
    ) -> Option<Rc<RefCell<dyn MemoryAllocator>>> {
        let heap = settings.heap.as_ref()?;
        if heap.heap_type.as_deref() == Some(sysmem_heap::HEAP_TYPE_SYSTEM_RAM)
            && settings.is_physically_contiguous.unwrap_or(false)
        {
            return self.contiguous_system_ram_allocator.clone();
        }
        HeapKey::get_heap_from_hash(&self.allocators, heap).cloned()
    }

    fn get_heap_coherency_domain_support(
        &self,
        heap: &fsysmem2::Heap,
    ) -> Option<fhw_sysmem::CoherencyDomainSupport> {
        HeapKey::get_heap_from_hash(&self.allocators, heap)
            .and_then(|a| a.borrow().heap_properties().coherency_domain_support.clone())
    }

    fn add_logical_buffer_collection(
        &mut self,
        id: u64,
        collection: Weak<RefCell<LogicalBufferCollection>>,
    ) {
        self.logical_buffer_collections.insert(id, collection);
    }

    fn remove_logical_buffer_collection(&mut self, id: u64) {
        self.logical_buffer_collections.remove(&id);
    }

    fn track_token(&mut self, server_koid: zx::Koid, token_ref: TokenRef) -> bool {
        debug_assert_ne!(server_koid.raw_koid(), 0);
        let prev = self.tokens_by_koid.insert(server_koid, token_ref);
        debug_assert!(prev.is_none());
        if let Some(pos) = self.unfound_token_koids.iter().position(|&k| k == server_koid) {
            self.unfound_token_koids.remove(pos);
            return true;
        }
        false
    }

    fn untrack_token(&mut self, server_koid: zx::Koid) {
        self.tokens_by_koid.remove(&server_koid);
    }

    fn find_token_by_server_channel_koid(&mut self, server_koid: zx::Koid) -> Option<TokenRef> {
        if let Some(tr) = self.tokens_by_koid.get(&server_koid).cloned() {
            return Some(tr);
        }
        if server_koid.raw_koid() != 0 {
            self.unfound_token_koids.push_back(server_koid);
            while self.unfound_token_koids.len() > MAX_UNFOUND_TOKEN_COUNT {
                self.unfound_token_koids.pop_front();
            }
        }
        None
    }

    fn add_vmo_koid(&mut self, koid: zx::Koid, entry: VmoKoidEntry) {
        self.vmo_koids.insert(koid, entry);
    }

    fn remove_vmo_koid(&mut self, koid: zx::Koid) {
        // May not be present if cleanup runs in an error path prior to full setup.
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
        if let Some(pool) = &self.vmo_zeroing_pool {
            pool.submit(vmos, size_bytes, mode)
        } else {
            let (reply, rx) = oneshot::channel();
            let _ = reply.send(VmoCommitOutcome { vmos, result: Err(zx::Status::CANCELED) });
            (rx, VmoCommitCancel::noop())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use fake_bti::FakeBti;
    use fidl::encoding::ProxyChannelBox as _;
    use fidl::endpoints::{
        ClientEnd, RequestStream as _, create_endpoints, create_proxy_and_stream,
    };
    use fidl_fuchsia_images2 as fimages2;
    use fidl_fuchsia_math as fmath;
    use fidl_fuchsia_sysmem2_internal as fsysmem2_internal;

    use crate::node::NodeOwner as _;
    use crate::node_properties::ClientDebugInfo;

    struct TestSysmem {
        sysmem: Rc<RefCell<Sysmem>>,
    }

    impl TestSysmem {
        fn new() -> Self {
            let sysmem = Sysmem::create(CreateArgs::default()).expect("Sysmem::create");
            Self { sysmem }
        }

        #[allow(deprecated)]
        fn connect_v1(&self) -> fsysmem::AllocatorProxy {
            let (client, server) = create_endpoints::<fsysmem::AllocatorMarker>();
            allocator::create_owned_v1(
                Rc::clone(&self.sysmem) as Rc<RefCell<dyn SysmemHost>>,
                server,
            );
            client.into_proxy()
        }

        fn connect_v2(&self) -> fsysmem2::AllocatorProxy {
            let (client, server) = create_endpoints::<fsysmem2::AllocatorMarker>();
            allocator::create_owned_v2(
                Rc::clone(&self.sysmem) as Rc<RefCell<dyn SysmemHost>>,
                server,
                None,
            );
            client.into_proxy()
        }

        fn allocate_non_shared(&self) -> fsysmem2::BufferCollectionProxy {
            let alloc = self.connect_v2();
            let (client, server) = create_endpoints::<fsysmem2::BufferCollectionMarker>();
            alloc
                .allocate_non_shared_collection(
                    fsysmem2::AllocatorAllocateNonSharedCollectionRequest {
                        collection_request: Some(server),
                        ..Default::default()
                    },
                )
                .unwrap();
            client.into_proxy()
        }

        fn live_collections(&self) -> Vec<Rc<RefCell<LogicalBufferCollection>>> {
            self.sysmem
                .borrow()
                .logical_buffer_collections
                .values()
                .filter_map(Weak::upgrade)
                .collect()
        }

        fn collection_view_debug_infos(lbc: &LogicalBufferCollection) -> Vec<ClientDebugInfo> {
            let Some(root) = lbc.tree().root() else {
                return Vec::new();
            };
            lbc.tree()
                .breadth_first_all(root)
                .into_iter()
                .filter_map(|nid| {
                    let p = lbc.tree().get(nid)?;
                    p.node_state().as_collection().map(|_| p.client_debug_info.clone())
                })
                .collect()
        }
    }

    impl Drop for TestSysmem {
        fn drop(&mut self) {
            Sysmem::shutdown(&self.sysmem);
        }
    }

    async fn yield_briefly() {
        fasync::Timer::new(fasync::MonotonicInstant::after(zx::MonotonicDuration::from_millis(2)))
            .await;
    }

    #[fuchsia::test]
    async fn lifecycle() {
        // Queue up work on the FIDL server task and tear down immediately to detect any
        // use-after-free or dangling state if a server task outlives `Sysmem`.
        let env = TestSysmem::new();
        let _coll = env.allocate_non_shared();
    }

    #[fuchsia::test]
    async fn stub_secure_mem() {
        let env = TestSysmem::new();
        let (client, server) = create_endpoints::<fsysmem2::SecureMemMarker>();

        Sysmem::register_secure_mem_internal(&env.sysmem, client).unwrap();
        yield_briefly().await;

        // Must not deadlock waiting for a reply on the unanswered `SecureMem` channel.
        Sysmem::unregister_secure_mem_internal(&env.sysmem).unwrap();

        // Closing the server end after `UnregisterSecureMem` must not panic.
        drop(server);
        yield_briefly().await;
    }

    #[fuchsia::test]
    async fn named_token() {
        let env = TestSysmem::new();
        let alloc = env.connect_v2();
        let (tok_client, tok_server) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        alloc
            .allocate_shared_collection(fsysmem2::AllocatorAllocateSharedCollectionRequest {
                token_request: Some(tok_server),
                ..Default::default()
            })
            .unwrap();
        let tok = tok_client.into_proxy();

        // Highest priority ("a", 100) wins.
        tok.set_name(&fsysmem2::NodeSetNameRequest {
            priority: Some(5),
            name: Some("c".to_string()),
            ..Default::default()
        })
        .unwrap();
        tok.set_name(&fsysmem2::NodeSetNameRequest {
            priority: Some(100),
            name: Some("a".to_string()),
            ..Default::default()
        })
        .unwrap();
        tok.set_name(&fsysmem2::NodeSetNameRequest {
            priority: Some(6),
            name: Some("b".to_string()),
            ..Default::default()
        })
        .unwrap();

        let (coll_client, coll_server) = create_endpoints::<fsysmem2::BufferCollectionMarker>();
        alloc
            .bind_shared_collection(fsysmem2::AllocatorBindSharedCollectionRequest {
                token: Some(tok.into_client_end().unwrap()),
                buffer_collection_request: Some(coll_server),
                ..Default::default()
            })
            .unwrap();
        let coll = coll_client.into_proxy();
        coll.sync().await.unwrap();

        let live = env.live_collections();
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].borrow().name(), Some("a"));
        assert_eq!(TestSysmem::collection_view_debug_infos(&live[0].borrow()).len(), 1);
    }

    #[fuchsia::test]
    async fn named_client() {
        let env = TestSysmem::new();
        let coll = env.allocate_non_shared();
        coll.set_debug_client_info(&fsysmem2::NodeSetDebugClientInfoRequest {
            name: Some("a".to_string()),
            id: Some(5),
            ..Default::default()
        })
        .unwrap();
        coll.sync().await.unwrap();

        let live = env.live_collections();
        assert_eq!(live.len(), 1);
        let infos = TestSysmem::collection_view_debug_infos(&live[0].borrow());
        assert_eq!(infos.len(), 1);
        assert_eq!(infos[0].name, "a");
        assert_eq!(infos[0].id, 5);
    }

    #[fuchsia::test]
    async fn named_allocator_token() {
        let env = TestSysmem::new();
        let alloc = env.connect_v2();
        let (tok_client, tok_server) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        alloc
            .allocate_shared_collection(fsysmem2::AllocatorAllocateSharedCollectionRequest {
                token_request: Some(tok_server),
                ..Default::default()
            })
            .unwrap();
        let tok = tok_client.into_proxy();

        const ALPHABET: &str = "abcdefghijklmnopqrstuvwxyz";
        alloc
            .set_debug_client_info(&fsysmem2::AllocatorSetDebugClientInfoRequest {
                name: Some(ALPHABET.to_string()),
                id: Some(5),
                ..Default::default()
            })
            .unwrap();
        // Token debug info sent before bind must be overridden by the allocator's debug info once
        // token messages have drained.
        tok.set_debug_client_info(&fsysmem2::NodeSetDebugClientInfoRequest {
            name: Some("bad".to_string()),
            id: Some(6),
            ..Default::default()
        })
        .unwrap();

        let (coll_client, coll_server) = create_endpoints::<fsysmem2::BufferCollectionMarker>();
        alloc
            .bind_shared_collection(fsysmem2::AllocatorBindSharedCollectionRequest {
                token: Some(tok.into_client_end().unwrap()),
                buffer_collection_request: Some(coll_server),
                ..Default::default()
            })
            .unwrap();
        let coll = coll_client.into_proxy();
        coll.sync().await.unwrap();

        let live = env.live_collections();
        assert_eq!(live.len(), 1);
        let infos = TestSysmem::collection_view_debug_infos(&live[0].borrow());
        assert_eq!(infos.len(), 1);
        assert!(infos[0].name.starts_with(ALPHABET), "got: {}", infos[0].name);
        assert_eq!(infos[0].id, 5);
    }

    #[fuchsia::test]
    async fn max_size() {
        let env = TestSysmem::new();
        let page_size = u64::from(zx::system_get_page_size());
        env.sysmem
            .borrow_mut()
            .set_settings(SysmemSettings { max_allocation_size: page_size, ..Default::default() });

        let coll = env.allocate_non_shared();
        coll.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(fsysmem2::BufferCollectionConstraints {
                min_buffer_count: Some(1),
                usage: Some(fsysmem2::BufferUsage {
                    cpu: Some(fsysmem2::CPU_USAGE_READ),
                    ..Default::default()
                }),
                buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                    min_size_bytes: Some(page_size * 2),
                    cpu_domain_supported: Some(true),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        })
        .unwrap();
        assert!(coll.wait_for_all_buffers_allocated().await.is_err());
    }

    // Verify there are no circular references from a VMO to its `LogicalBufferCollection`, and
    // verify immediate teardown while buffers and collection handles are dropped directly.
    #[fuchsia::test]
    async fn teardown_leak() {
        let env = TestSysmem::new();
        let page_size = u64::from(zx::system_get_page_size());
        let coll = env.allocate_non_shared();
        coll.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(fsysmem2::BufferCollectionConstraints {
                min_buffer_count: Some(1),
                usage: Some(fsysmem2::BufferUsage {
                    cpu: Some(fsysmem2::CPU_USAGE_READ),
                    ..Default::default()
                }),
                buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                    min_size_bytes: Some(page_size),
                    cpu_domain_supported: Some(true),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        })
        .unwrap();
        let _res = coll.wait_for_all_buffers_allocated().await.unwrap().expect("allocated");
        // Drop `coll`, `_res`, and `env` directly without draining/polling first.
    }

    // Verify there are no circular references from a VMO to its `LogicalBufferCollection`.
    #[fuchsia::test]
    async fn teardown_and_buffer_leak() {
        let env = TestSysmem::new();
        let page_size = u64::from(zx::system_get_page_size());
        let coll = env.allocate_non_shared();
        coll.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(fsysmem2::BufferCollectionConstraints {
                min_buffer_count: Some(1),
                usage: Some(fsysmem2::BufferUsage {
                    cpu: Some(fsysmem2::CPU_USAGE_READ),
                    ..Default::default()
                }),
                buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                    min_size_bytes: Some(page_size),
                    cpu_domain_supported: Some(true),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        })
        .unwrap();
        let res = coll.wait_for_all_buffers_allocated().await.unwrap().expect("allocated");
        drop(res);
        drop(coll);

        for _ in 0..50 {
            if env.live_collections().is_empty() {
                break;
            }
            yield_briefly().await;
        }
        assert!(env.live_collections().is_empty());
    }

    #[fuchsia::test]
    async fn buffer_count_overflow_single_participant_failure() {
        let env = TestSysmem::new();
        let page_size = u64::from(zx::system_get_page_size());
        let coll = env.allocate_non_shared();
        // Pick 0x8000_0000 (2^31) and 0x8000_0001 (2^31 + 1) so that when summed in u32 arithmetic
        // without overflow checking, they wrap around to 1
        // (0x8000_0000 + 0x8000_0001 = 0x1_0000_0001 -> 1).
        coll.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(fsysmem2::BufferCollectionConstraints {
                min_buffer_count_for_camping: Some(0x8000_0000),
                min_buffer_count_for_dedicated_slack: Some(0x8000_0001),
                usage: Some(fsysmem2::BufferUsage {
                    cpu: Some(fsysmem2::CPU_USAGE_READ),
                    ..Default::default()
                }),
                buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                    min_size_bytes: Some(page_size),
                    cpu_domain_supported: Some(true),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        })
        .unwrap();
        assert!(coll.wait_for_all_buffers_allocated().await.is_err());
    }

    #[fuchsia::test]
    async fn buffer_count_overflow_multi_participant_failure() {
        let env = TestSysmem::new();
        let page_size = u64::from(zx::system_get_page_size());
        let alloc = env.connect_v2();

        let (t1_c, t1_s) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        alloc
            .allocate_shared_collection(fsysmem2::AllocatorAllocateSharedCollectionRequest {
                token_request: Some(t1_s),
                ..Default::default()
            })
            .unwrap();
        let t1 = t1_c.into_proxy();
        let (t2_c, t2_s) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        t1.duplicate(fsysmem2::BufferCollectionTokenDuplicateRequest {
            rights_attenuation_mask: Some(zx::Rights::SAME_RIGHTS),
            token_request: Some(t2_s),
            ..Default::default()
        })
        .unwrap();
        t1.sync().await.unwrap();

        let (c1_c, c1_s) = create_endpoints::<fsysmem2::BufferCollectionMarker>();
        let (c2_c, c2_s) = create_endpoints::<fsysmem2::BufferCollectionMarker>();
        alloc
            .bind_shared_collection(fsysmem2::AllocatorBindSharedCollectionRequest {
                token: Some(t1.into_client_end().unwrap()),
                buffer_collection_request: Some(c1_s),
                ..Default::default()
            })
            .unwrap();
        alloc
            .bind_shared_collection(fsysmem2::AllocatorBindSharedCollectionRequest {
                token: Some(t2_c),
                buffer_collection_request: Some(c2_s),
                ..Default::default()
            })
            .unwrap();
        let c1 = c1_c.into_proxy();
        let c2 = c2_c.into_proxy();

        // Pick 0x8000_0000 (2^31) for participant 1 and 0x8000_0001 (2^31 + 1) for participant 2
        // for `min_buffer_count_for_camping`. In u32 arithmetic without overflow checking,
        // accumulating these two camping counts would wrap around to 1 (0x8000_0000 + 0x8000_0001
        // -> 1) during constraint aggregation, causing sysmem to incorrectly allocate 1 buffer.
        let mk = |camping: u32| fsysmem2::BufferCollectionConstraints {
            min_buffer_count_for_camping: Some(camping),
            usage: Some(fsysmem2::BufferUsage {
                cpu: Some(fsysmem2::CPU_USAGE_READ),
                ..Default::default()
            }),
            buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                min_size_bytes: Some(page_size),
                cpu_domain_supported: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        };
        c1.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(mk(0x8000_0000)),
            ..Default::default()
        })
        .unwrap();
        c2.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(mk(0x8000_0001)),
            ..Default::default()
        })
        .unwrap();

        assert!(!matches!(c1.wait_for_all_buffers_allocated().await, Ok(Ok(_))));
        assert!(!matches!(c2.wait_for_all_buffers_allocated().await, Ok(Ok(_))));
    }

    #[fuchsia::test]
    async fn register_heap_system_ram_denied() {
        let env = TestSysmem::new();
        let heap = sysmem_version::make_heap(sysmem_heap::HEAP_TYPE_SYSTEM_RAM, 0);
        let (client, _server) = create_endpoints::<fhw_sysmem::HeapMarker>();
        assert_eq!(
            Sysmem::register_heap_internal(&env.sysmem, heap.clone(), client),
            Err(zx::Status::ACCESS_DENIED)
        );
        assert!(env.sysmem.borrow().is_allocator_present_for_testing(&heap));
        assert!(!env.sysmem.borrow().is_secure_allocator_present_for_testing(&heap));
    }

    #[fuchsia::test]
    async fn register_heap_secure_heap_denied() {
        let env = TestSysmem::new();
        let heap = sysmem_version::make_heap("amlogic_secure", 0);
        env.sysmem.borrow_mut().add_secure_allocator_id_for_testing(heap.clone());

        let (client, server) = create_endpoints::<fhw_sysmem::HeapMarker>();
        assert_eq!(Sysmem::register_heap_internal(&env.sysmem, heap.clone(), client), Ok(()));

        let mut stream = server.into_stream();
        stream
            .control_handle()
            .send_on_register(&fhw_sysmem::HeapProperties {
                coherency_domain_support: Some(fhw_sysmem::CoherencyDomainSupport {
                    cpu_supported: Some(false),
                    ram_supported: Some(false),
                    inaccessible_supported: Some(true),
                    ..Default::default()
                }),
                need_clear: Some(false),
                ..Default::default()
            })
            .unwrap();
        // Sysmem must reject and close the channel once `OnRegister` is processed.
        assert!(stream.next().await.is_none());

        assert!(!env.sysmem.borrow().is_allocator_present_for_testing(&heap));
        assert!(env.sysmem.borrow().is_secure_allocator_present_for_testing(&heap));
    }

    #[fuchsia::test]
    async fn pad_beyond_image_size_bytes_overflow_failure() {
        let env = TestSysmem::new();
        let coll = env.allocate_non_shared();
        coll.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(fsysmem2::BufferCollectionConstraints {
                min_buffer_count: Some(1),
                usage: Some(fsysmem2::BufferUsage {
                    cpu: Some(fsysmem2::CPU_USAGE_READ),
                    ..Default::default()
                }),
                buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                    min_size_bytes: Some(0x8000_0000),
                    cpu_domain_supported: Some(true),
                    ..Default::default()
                }),
                image_format_constraints: Some(vec![fsysmem2::ImageFormatConstraints {
                    pixel_format: Some(fimages2::PixelFormat::R8G8B8A8),
                    color_spaces: Some(vec![fimages2::ColorSpace::Srgb]),
                    min_size: Some(fmath::SizeU { width: 1, height: 1 }),
                    max_size: Some(fmath::SizeU { width: 100, height: 100 }),
                    size_alignment: Some(fmath::SizeU { width: 1, height: 1 }),
                    min_bytes_per_row: Some(4),
                    max_bytes_per_row: Some(400),
                    bytes_per_row_divisor: Some(1),
                    max_width_times_height: Some(10_000),
                    // 0x8000_0000 + 0x8000_0000 = 0x1_0000_0000, which overflows u32.
                    pad_beyond_image_size_bytes: Some(0x8000_0000),
                    ..Default::default()
                }]),
                ..Default::default()
            }),
            ..Default::default()
        })
        .unwrap();
        assert!(coll.wait_for_all_buffers_allocated().await.is_err());
    }

    #[fuchsia::test]
    async fn total_size_bytes_overflow_failure() {
        let env = TestSysmem::new();
        let coll = env.allocate_non_shared();
        coll.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(fsysmem2::BufferCollectionConstraints {
                min_buffer_count: Some(2),
                usage: Some(fsysmem2::BufferUsage {
                    cpu: Some(fsysmem2::CPU_USAGE_READ),
                    ..Default::default()
                }),
                buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                    // 0x8000_0000_0000_0000 * 2 = 0 in 64-bit arithmetic.
                    min_size_bytes: Some(0x8000_0000_0000_0000),
                    cpu_domain_supported: Some(true),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        })
        .unwrap();
        assert!(coll.wait_for_all_buffers_allocated().await.is_err());
    }

    #[fuchsia::test]
    async fn zero_bytes_per_row_divisor() {
        let env = TestSysmem::new();
        let page_size = u64::from(zx::system_get_page_size());
        let coll = env.allocate_non_shared();
        coll.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(fsysmem2::BufferCollectionConstraints {
                min_buffer_count: Some(1),
                usage: Some(fsysmem2::BufferUsage {
                    cpu: Some(fsysmem2::CPU_USAGE_READ),
                    ..Default::default()
                }),
                buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                    min_size_bytes: Some(page_size),
                    cpu_domain_supported: Some(true),
                    ..Default::default()
                }),
                image_format_constraints: Some(vec![fsysmem2::ImageFormatConstraints {
                    pixel_format: Some(fimages2::PixelFormat::R8G8B8A8),
                    pixel_format_modifier: Some(fimages2::PixelFormatModifier::Linear),
                    bytes_per_row_divisor: Some(0),
                    ..Default::default()
                }]),
                ..Default::default()
            }),
            ..Default::default()
        })
        .unwrap();
        assert!(coll.wait_for_all_buffers_allocated().await.is_err());
    }

    #[fuchsia::test]
    async fn overflow_pad_for_block_size() {
        let env = TestSysmem::new();
        let page_size = u64::from(zx::system_get_page_size());
        let coll = env.allocate_non_shared();
        coll.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(fsysmem2::BufferCollectionConstraints {
                min_buffer_count: Some(1),
                usage: Some(fsysmem2::BufferUsage {
                    cpu: Some(fsysmem2::CPU_USAGE_READ),
                    ..Default::default()
                }),
                buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                    min_size_bytes: Some(page_size),
                    cpu_domain_supported: Some(true),
                    ..Default::default()
                }),
                image_format_constraints: Some(vec![fsysmem2::ImageFormatConstraints {
                    pixel_format: Some(fimages2::PixelFormat::R8G8B8A8),
                    pixel_format_modifier: Some(fimages2::PixelFormatModifier::Linear),
                    color_spaces: Some(vec![fimages2::ColorSpace::Srgb]),
                    pad_for_block_size: Some(fmath::SizeU { width: 0x4000_0000, height: 1 }),
                    ..Default::default()
                }]),
                ..Default::default()
            }),
            ..Default::default()
        })
        .unwrap();
        assert!(coll.wait_for_all_buffers_allocated().await.is_err());
    }

    #[fuchsia::test]
    async fn overflow_min_size_width_round_up() {
        let env = TestSysmem::new();
        let page_size = u64::from(zx::system_get_page_size());
        let coll = env.allocate_non_shared();
        coll.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(fsysmem2::BufferCollectionConstraints {
                min_buffer_count: Some(1),
                usage: Some(fsysmem2::BufferUsage {
                    cpu: Some(fsysmem2::CPU_USAGE_READ),
                    ..Default::default()
                }),
                buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                    min_size_bytes: Some(page_size),
                    cpu_domain_supported: Some(true),
                    ..Default::default()
                }),
                image_format_constraints: Some(vec![fsysmem2::ImageFormatConstraints {
                    pixel_format: Some(fimages2::PixelFormat::R8G8B8A8),
                    pixel_format_modifier: Some(fimages2::PixelFormatModifier::Linear),
                    min_size: Some(fmath::SizeU { width: u32::MAX, height: 100 }),
                    size_alignment: Some(fmath::SizeU { width: 2, height: 1 }),
                    ..Default::default()
                }]),
                ..Default::default()
            }),
            ..Default::default()
        })
        .unwrap();
        assert!(coll.wait_for_all_buffers_allocated().await.is_err());
    }

    #[fuchsia::test]
    async fn overflow_bytes_per_row_divisor_round_up() {
        let env = TestSysmem::new();
        let page_size = u64::from(zx::system_get_page_size());
        let coll = env.allocate_non_shared();
        coll.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(fsysmem2::BufferCollectionConstraints {
                min_buffer_count: Some(1),
                usage: Some(fsysmem2::BufferUsage {
                    cpu: Some(fsysmem2::CPU_USAGE_READ),
                    ..Default::default()
                }),
                buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                    min_size_bytes: Some(page_size),
                    cpu_domain_supported: Some(true),
                    ..Default::default()
                }),
                image_format_constraints: Some(vec![fsysmem2::ImageFormatConstraints {
                    pixel_format: Some(fimages2::PixelFormat::R8G8B8A8),
                    pixel_format_modifier: Some(fimages2::PixelFormatModifier::Linear),
                    color_spaces: Some(vec![fimages2::ColorSpace::Srgb]),
                    min_bytes_per_row: Some(0xFFFF_FF01),
                    bytes_per_row_divisor: Some(256),
                    ..Default::default()
                }]),
                ..Default::default()
            }),
            ..Default::default()
        })
        .unwrap();
        assert!(coll.wait_for_all_buffers_allocated().await.is_err());
    }

    #[fuchsia::test]
    async fn partial_multi_buffer_allocation_failure() {
        let env = TestSysmem::new();
        let page_size = u64::from(zx::system_get_page_size());
        let heap = sysmem_version::make_heap("test_partial_alloc_heap", 0);
        let (client, server) = create_endpoints::<fhw_sysmem::HeapMarker>();

        // Serve the fake external heap on a background thread because `ExternalMemoryAllocator`
        // invokes `HeapSynchronousProxy` synchronously.
        let heap_thread = std::thread::spawn(move || {
            let mut exec = fasync::LocalExecutor::default();
            exec.run_singlethreaded(async move {
                let mut stream = server.into_stream();
                stream
                    .control_handle()
                    .send_on_register(&fhw_sysmem::HeapProperties {
                        coherency_domain_support: Some(fhw_sysmem::CoherencyDomainSupport {
                            cpu_supported: Some(true),
                            ram_supported: Some(true),
                            inaccessible_supported: Some(true),
                            ..Default::default()
                        }),
                        need_clear: Some(false),
                        need_flush: Some(false),
                        ..Default::default()
                    })
                    .unwrap();
                while let Some(Ok(req)) = stream.next().await {
                    match req {
                        fhw_sysmem::HeapRequest::AllocateVmo {
                            size,
                            buffer_index,
                            responder,
                            ..
                        } => {
                            if buffer_index >= 1 {
                                let _ = responder.send(Err(zx::Status::NO_MEMORY.into_raw()));
                            } else {
                                let vmo = zx::Vmo::create(size).unwrap();
                                let _ = responder.send(Ok(vmo));
                            }
                        }
                        fhw_sysmem::HeapRequest::DeleteVmo { vmo, responder, .. } => {
                            drop(vmo);
                            let _ = responder.send();
                        }
                    }
                }
            });
        });

        Sysmem::register_heap_internal(&env.sysmem, heap.clone(), client).unwrap();
        for _ in 0..100 {
            if env.sysmem.borrow().is_allocator_present_for_testing(&heap) {
                break;
            }
            yield_briefly().await;
        }
        assert!(env.sysmem.borrow().is_allocator_present_for_testing(&heap));

        let coll = env.allocate_non_shared();
        coll.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(fsysmem2::BufferCollectionConstraints {
                min_buffer_count: Some(2),
                usage: Some(fsysmem2::BufferUsage {
                    cpu: Some(fsysmem2::CPU_USAGE_READ),
                    ..Default::default()
                }),
                buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                    min_size_bytes: Some(page_size),
                    cpu_domain_supported: Some(true),
                    permitted_heaps: Some(vec![heap.clone()]),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        })
        .unwrap();
        assert!(coll.wait_for_all_buffers_allocated().await.is_err());

        // Shut down sysmem and yield so cancelled tasks drop their `Heap` channel handle and
        // `heap_thread` observes `PEER_CLOSED` and exits cleanly.
        drop(env);
        yield_briefly().await;
        heap_thread.join().unwrap();
    }

    #[fuchsia::test]
    async fn on_allocation_failure_does_not_block_loop() {
        // Regression test: with 50 collections, a prior 20ms sleep per collection in
        // `log_all_buffer_collections()` blocked the sysmem loop for >= 1000ms. Try up to 50 times
        // to observe a duration well below that threshold so scheduling pauses on shared CI bots
        // cannot cause a flake.
        const COLLECTION_COUNT: usize = 50;
        const MAX_ATTEMPTS: usize = 50;
        let max_allowed = zx::MonotonicDuration::from_millis(500);

        let mut last_elapsed = zx::MonotonicDuration::INFINITE;
        for _ in 0..MAX_ATTEMPTS {
            let env = TestSysmem::new();
            let mut collections = Vec::with_capacity(COLLECTION_COUNT);
            for _ in 0..COLLECTION_COUNT {
                collections.push(env.allocate_non_shared());
            }
            let start = zx::MonotonicInstant::get();
            env.sysmem.borrow_mut().on_allocation_failure();
            last_elapsed = zx::MonotonicInstant::get() - start;
            if last_elapsed < max_allowed {
                return;
            }
        }
        assert!(last_elapsed < max_allowed, "last_elapsed={last_elapsed:?}");
    }

    #[fuchsia::test]
    async fn get_vmo_info_round_trip() {
        let env = TestSysmem::new();
        let page_size = u64::from(zx::system_get_page_size());
        let alloc = env.connect_v2();
        let coll = env.allocate_non_shared();
        coll.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(fsysmem2::BufferCollectionConstraints {
                min_buffer_count: Some(2),
                usage: Some(fsysmem2::BufferUsage {
                    cpu: Some(fsysmem2::CPU_USAGE_READ | fsysmem2::CPU_USAGE_WRITE),
                    ..Default::default()
                }),
                buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                    min_size_bytes: Some(page_size),
                    cpu_domain_supported: Some(true),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        })
        .unwrap();
        let res = coll.wait_for_all_buffers_allocated().await.unwrap().expect("allocated");
        let bci = res.buffer_collection_info.unwrap();
        let expected_id = bci.buffer_collection_id.unwrap();
        let vmo0 = bci.buffers.as_ref().unwrap()[0]
            .vmo
            .as_ref()
            .unwrap()
            .duplicate_handle(zx::Rights::SAME_RIGHTS)
            .unwrap();
        let vmo1 = bci.buffers.as_ref().unwrap()[1]
            .vmo
            .as_ref()
            .unwrap()
            .duplicate_handle(zx::Rights::SAME_RIGHTS)
            .unwrap();

        let info = alloc
            .get_vmo_info(fsysmem2::AllocatorGetVmoInfoRequest {
                vmo: Some(vmo0),
                need_weak: Some(true),
                need_single_buffer_settings: Some(true),
                vmo_settings_to_check: Some(vmo1),
                ..Default::default()
            })
            .await
            .unwrap()
            .expect("get_vmo_info ok");
        assert_eq!(info.buffer_collection_id, Some(expected_id));
        assert_eq!(info.buffer_index, Some(0));
        assert!(info.weak_vmo.is_some());
        assert!(info.close_weak_asap.is_some());
        assert_eq!(info.single_buffer_settings, bci.settings);
        assert_eq!(info.vmo_settings_match, Some(true));

        // Non-sysmem VMO returns NotFound cleanly.
        let random_vmo = zx::Vmo::create(page_size).unwrap();
        let err = alloc
            .get_vmo_info(fsysmem2::AllocatorGetVmoInfoRequest {
                vmo: Some(random_vmo),
                ..Default::default()
            })
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(err, fsysmem2::Error::NotFound);
    }

    #[fuchsia::test]
    #[allow(deprecated)]
    async fn v1_wait_for_buffers_allocated_returns_error_without_panic() {
        let env = TestSysmem::new();
        let alloc = env.connect_v1();
        let (tok1_client, tok1_server) = create_endpoints::<fsysmem::BufferCollectionTokenMarker>();
        alloc.allocate_shared_collection(tok1_server).unwrap();
        let tok1 = tok1_client.into_proxy();
        let (tok2_client, tok2_server) = create_endpoints::<fsysmem::BufferCollectionTokenMarker>();
        tok1.duplicate(zx::Rights::SAME_RIGHTS.bits(), tok2_server).unwrap();
        tok1.sync().await.unwrap();

        let (c1_client, c1_server) = create_endpoints::<fsysmem::BufferCollectionMarker>();
        let (c2_client, c2_server) = create_endpoints::<fsysmem::BufferCollectionMarker>();
        alloc.bind_shared_collection(tok1.into_client_end().unwrap(), c1_server).unwrap();
        alloc.bind_shared_collection(tok2_client, c2_server).unwrap();
        let c1 = c1_client.into_proxy();
        let c2 = c2_client.into_proxy();

        let constraints1 = sysmem_version::v1_copy_from_v2_buffer_collection_constraints(
            &fsysmem2::BufferCollectionConstraints {
                min_buffer_count: Some(1),
                max_buffer_count: Some(1),
                usage: Some(fsysmem2::BufferUsage {
                    cpu: Some(fsysmem2::CPU_USAGE_READ),
                    ..Default::default()
                }),
                buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                    min_size_bytes: Some(4096),
                    max_size_bytes: Some(4096),
                    cpu_domain_supported: Some(true),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
        let constraints2 = sysmem_version::v1_copy_from_v2_buffer_collection_constraints(
            &fsysmem2::BufferCollectionConstraints {
                min_buffer_count: Some(2),
                max_buffer_count: Some(2),
                usage: Some(fsysmem2::BufferUsage {
                    cpu: Some(fsysmem2::CPU_USAGE_READ),
                    ..Default::default()
                }),
                buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                    min_size_bytes: Some(4096),
                    max_size_bytes: Some(4096),
                    cpu_domain_supported: Some(true),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();

        c1.set_constraints(true, &constraints1).unwrap();
        // Queue a V1 wait before allocation fails so `maybe_complete_wait_for_buffers_allocated`
        // takes the error reply path.
        let wait_fut = c1.wait_for_buffers_allocated();
        c2.set_constraints(true, &constraints2).unwrap();

        let (status, info) = wait_fut.await.expect("V1 error reply without panic");
        assert_ne!(status, zx::sys::ZX_OK);
        assert_eq!(info.buffer_count, 0);
    }

    #[fuchsia::test]
    async fn raw_u32_rights_attenuation_masks_accepted() {
        let env = TestSysmem::new();
        let page_size = u64::from(zx::system_get_page_size());
        let alloc = env.connect_v2();

        // Test `0xFFFFFFFF` and `0xFFFFFFFF & !ZX_RIGHT_WRITE` on `CreateChildrenSync` and
        // `AttachToken` (wire-identical to C++ clients setting `zx_rights_t`).
        let (tok_client, tok_server) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        alloc
            .allocate_shared_collection(fsysmem2::AllocatorAllocateSharedCollectionRequest {
                token_request: Some(tok_server),
                ..Default::default()
            })
            .unwrap();
        let tok = tok_client.into_proxy();

        let (grp_client, grp_server) =
            create_endpoints::<fsysmem2::BufferCollectionTokenGroupMarker>();
        tok.create_buffer_collection_token_group(
            fsysmem2::BufferCollectionTokenCreateBufferCollectionTokenGroupRequest {
                group_request: Some(grp_server),
                ..Default::default()
            },
        )
        .unwrap();
        let raw_grp =
            ClientEnd::<fsysmem2_internal::ServerBufferCollectionTokenGroupV2Marker>::new(
                grp_client.into_channel(),
            )
            .into_proxy();
        let children = raw_grp
            .create_children_sync(
                &fsysmem2_internal::ServerBufferCollectionTokenGroupV2CreateChildrenSyncRequest {
                    rights_attenuation_masks: Some(vec![
                        0xFFFF_FFFF & !zx::Rights::WRITE.bits(),
                        0xFFFF_FFFF,
                    ]),
                    ..Default::default()
                },
            )
            .await
            .expect("CreateChildrenSync accepts raw u32 masks");
        let mut child_tokens = children.tokens.unwrap();
        assert_eq!(child_tokens.len(), 2);
        raw_grp.all_children_present().unwrap();

        let (c_root_client, c_root_server) = create_endpoints::<fsysmem2::BufferCollectionMarker>();
        alloc
            .bind_shared_collection(fsysmem2::AllocatorBindSharedCollectionRequest {
                token: Some(tok.into_client_end().unwrap()),
                buffer_collection_request: Some(c_root_server),
                ..Default::default()
            })
            .unwrap();
        let raw_root = ClientEnd::<fsysmem2_internal::ServerBufferCollectionV2Marker>::new(
            c_root_client.into_channel(),
        )
        .into_proxy();

        let (attached_client, attached_server) =
            create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        raw_root
            .attach_token(fsysmem2_internal::ServerBufferCollectionV2AttachTokenRequest {
                rights_attenuation_mask: Some(u32::MAX),
                token_request: Some(attached_server),
                ..Default::default()
            })
            .unwrap();
        raw_root.sync().await.expect("AttachToken(0xFFFFFFFF) succeeds");
        drop(attached_client);

        // Bind first child (with WRITE attenuated via `0xFFFFFFFF & !WRITE`) and verify VMO
        // rights lack WRITE.
        let child0 = child_tokens.remove(0);
        let child1 = child_tokens.remove(0);
        let (c0_client, c0_server) = create_endpoints::<fsysmem2::BufferCollectionMarker>();
        let (c1_client, c1_server) = create_endpoints::<fsysmem2::BufferCollectionMarker>();
        alloc
            .bind_shared_collection(fsysmem2::AllocatorBindSharedCollectionRequest {
                token: Some(child0),
                buffer_collection_request: Some(c0_server),
                ..Default::default()
            })
            .unwrap();
        alloc
            .bind_shared_collection(fsysmem2::AllocatorBindSharedCollectionRequest {
                token: Some(child1),
                buffer_collection_request: Some(c1_server),
                ..Default::default()
            })
            .unwrap();
        let c0 = c0_client.into_proxy();
        let c1 = c1_client.into_proxy();

        let make_constraints = || fsysmem2::BufferCollectionConstraints {
            min_buffer_count: Some(1),
            usage: Some(fsysmem2::BufferUsage {
                cpu: Some(fsysmem2::CPU_USAGE_READ | fsysmem2::CPU_USAGE_WRITE),
                ..Default::default()
            }),
            buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                min_size_bytes: Some(page_size),
                cpu_domain_supported: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        };
        raw_root
            .set_constraints(fsysmem2_internal::ServerBufferCollectionV2SetConstraintsRequest {
                constraints: Some(make_constraints()),
                ..Default::default()
            })
            .unwrap();
        c0.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(make_constraints()),
            ..Default::default()
        })
        .unwrap();
        c1.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(make_constraints()),
            ..Default::default()
        })
        .unwrap();

        let info0 = c0
            .wait_for_all_buffers_allocated()
            .await
            .unwrap()
            .expect("child 0 allocated")
            .buffer_collection_info
            .unwrap();
        let vmo0 = info0.buffers.unwrap()[0].vmo.as_ref().unwrap().basic_info().unwrap();
        assert!(!vmo0.rights.contains(zx::Rights::WRITE));
        assert!(vmo0.rights.contains(zx::Rights::READ));
    }

    #[fuchsia::test]
    async fn vmo_name_truncates_at_embedded_nul() {
        let env = TestSysmem::new();
        let page_size = u64::from(zx::system_get_page_size());
        let coll = env.allocate_non_shared();
        coll.set_name(&fsysmem2::NodeSetNameRequest {
            priority: Some(2_000_000),
            name: Some("abcdefghijkl\0mnopqrstuvwxyz".to_string()),
            ..Default::default()
        })
        .unwrap();
        coll.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(fsysmem2::BufferCollectionConstraints {
                min_buffer_count: Some(1),
                usage: Some(fsysmem2::BufferUsage {
                    cpu: Some(fsysmem2::CPU_USAGE_READ),
                    ..Default::default()
                }),
                buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                    min_size_bytes: Some(page_size),
                    cpu_domain_supported: Some(true),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        })
        .unwrap();
        let info = coll
            .wait_for_all_buffers_allocated()
            .await
            .unwrap()
            .expect("allocated")
            .buffer_collection_info
            .unwrap();
        let buffers = info.buffers.unwrap();
        let vmo = buffers[0].vmo.as_ref().unwrap();
        assert_eq!(vmo.get_name().unwrap().as_bstr(), "abcdefghijkl:0");
    }

    #[fuchsia::test]
    async fn contiguous_allocation_without_bti_fails_cleanly_with_no_memory() {
        let env = TestSysmem::new();
        let page_size = u64::from(zx::system_get_page_size());
        let alloc = env.connect_v2();

        let (t1_c, t1_s) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        alloc
            .allocate_shared_collection(fsysmem2::AllocatorAllocateSharedCollectionRequest {
                token_request: Some(t1_s),
                ..Default::default()
            })
            .unwrap();
        let t1 = t1_c.into_proxy();
        let (t2_c, t2_s) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        t1.duplicate(fsysmem2::BufferCollectionTokenDuplicateRequest {
            rights_attenuation_mask: Some(zx::Rights::SAME_RIGHTS),
            token_request: Some(t2_s),
            ..Default::default()
        })
        .unwrap();
        t1.sync().await.unwrap();

        let (c1_c, c1_s) = create_endpoints::<fsysmem2::BufferCollectionMarker>();
        let (c2_c, c2_s) = create_endpoints::<fsysmem2::BufferCollectionMarker>();
        alloc
            .bind_shared_collection(fsysmem2::AllocatorBindSharedCollectionRequest {
                token: Some(t1.into_client_end().unwrap()),
                buffer_collection_request: Some(c1_s),
                ..Default::default()
            })
            .unwrap();
        alloc
            .bind_shared_collection(fsysmem2::AllocatorBindSharedCollectionRequest {
                token: Some(t2_c),
                buffer_collection_request: Some(c2_s),
                ..Default::default()
            })
            .unwrap();
        let c1 = c1_c.into_proxy();
        let c2 = c2_c.into_proxy();

        c1.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(fsysmem2::BufferCollectionConstraints {
                min_buffer_count: Some(1),
                usage: Some(fsysmem2::BufferUsage {
                    cpu: Some(fsysmem2::CPU_USAGE_READ),
                    ..Default::default()
                }),
                buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                    min_size_bytes: Some(page_size),
                    physically_contiguous_required: Some(true),
                    cpu_domain_supported: Some(true),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        })
        .unwrap();
        let wait_fut = c1.wait_for_all_buffers_allocated();
        c1.sync().await.unwrap();

        c2.set_constraints(Default::default()).unwrap();
        let res = wait_fut.await.unwrap();
        assert_eq!(res.unwrap_err(), fsysmem2::Error::NoMemory);
    }

    #[fuchsia::test]
    async fn single_participant_pad_for_block_size_succeeds() {
        let env = TestSysmem::new();
        let coll = env.allocate_non_shared();
        coll.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(fsysmem2::BufferCollectionConstraints {
                min_buffer_count: Some(1),
                usage: Some(fsysmem2::BufferUsage {
                    cpu: Some(fsysmem2::CPU_USAGE_READ | fsysmem2::CPU_USAGE_WRITE),
                    ..Default::default()
                }),
                image_format_constraints: Some(vec![fsysmem2::ImageFormatConstraints {
                    pixel_format: Some(fimages2::PixelFormat::R8G8B8A8),
                    pixel_format_modifier: Some(fimages2::PixelFormatModifier::Linear),
                    color_spaces: Some(vec![fimages2::ColorSpace::Srgb]),
                    min_size: Some(fmath::SizeU { width: 17, height: 5 }),
                    max_size: Some(fmath::SizeU { width: 128, height: 64 }),
                    pad_for_block_size: Some(fmath::SizeU { width: 16, height: 4 }),
                    ..Default::default()
                }]),
                ..Default::default()
            }),
            ..Default::default()
        })
        .unwrap();

        let info = coll
            .wait_for_all_buffers_allocated()
            .await
            .unwrap()
            .expect("single-participant pad_for_block_size succeeds")
            .buffer_collection_info
            .unwrap();
        let ifc = info.settings.unwrap().image_format_constraints.unwrap();
        // 16 pixels * 4 bytes/pixel = 64-byte row alignment.
        assert_eq!(ifc.bytes_per_row_divisor, Some(64));
    }

    #[fuchsia::test]
    async fn single_participant_pad_for_block_size_height_only_aligns_b8g8r8() {
        let env = TestSysmem::new();
        let coll = env.allocate_non_shared();
        coll.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(fsysmem2::BufferCollectionConstraints {
                min_buffer_count: Some(1),
                usage: Some(fsysmem2::BufferUsage {
                    cpu: Some(fsysmem2::CPU_USAGE_READ | fsysmem2::CPU_USAGE_WRITE),
                    ..Default::default()
                }),
                image_format_constraints: Some(vec![fsysmem2::ImageFormatConstraints {
                    pixel_format: Some(fimages2::PixelFormat::B8G8R8),
                    pixel_format_modifier: Some(fimages2::PixelFormatModifier::Linear),
                    color_spaces: Some(vec![fimages2::ColorSpace::Srgb]),
                    min_size: Some(fmath::SizeU { width: 17, height: 5 }),
                    max_size: Some(fmath::SizeU { width: 128, height: 64 }),
                    pad_for_block_size: Some(fmath::SizeU { width: 1, height: 4 }),
                    ..Default::default()
                }]),
                ..Default::default()
            }),
            ..Default::default()
        })
        .unwrap();

        let info = coll
            .wait_for_all_buffers_allocated()
            .await
            .unwrap()
            .expect("single-participant B8G8R8 pad_for_block_size {1, 4} succeeds")
            .buffer_collection_info
            .unwrap();
        let ifc = info.settings.unwrap().image_format_constraints.unwrap();
        // `height > 1` activates block-size alignment even when `width == 1`:
        // 1 pixel * 3 bytes/pixel = 3-byte row alignment.
        assert_eq!(ifc.bytes_per_row_divisor, Some(3));
    }

    #[fuchsia::test]
    async fn pad_for_block_size_height_one_with_unset_max_width_succeeds() {
        let env = TestSysmem::new();
        let page_size_u32 = zx::system_get_page_size();
        let page_size = u64::from(page_size_u32);
        let coll = env.allocate_non_shared();
        coll.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(fsysmem2::BufferCollectionConstraints {
                min_buffer_count: Some(1),
                usage: Some(fsysmem2::BufferUsage {
                    cpu: Some(fsysmem2::CPU_USAGE_READ | fsysmem2::CPU_USAGE_WRITE),
                    ..Default::default()
                }),
                image_format_constraints: Some(vec![fsysmem2::ImageFormatConstraints {
                    pixel_format: Some(fimages2::PixelFormat::R8G8B8A8),
                    pixel_format_modifier: Some(fimages2::PixelFormatModifier::Linear),
                    color_spaces: Some(vec![fimages2::ColorSpace::Srgb]),
                    // 17 pixels * 4 bytes rounded up to 64 = 128 bytes/row, so
                    // `page_size / 128` rows lands on an exact page boundary.
                    min_size: Some(fmath::SizeU { width: 17, height: page_size_u32 / 128 }),
                    // Intentionally leave `max_size` unset (`u32::MAX`) while `height == 1`.
                    pad_for_block_size: Some(fmath::SizeU { width: 16, height: 1 }),
                    ..Default::default()
                }]),
                ..Default::default()
            }),
            ..Default::default()
        })
        .unwrap();

        let info = coll
            .wait_for_all_buffers_allocated()
            .await
            .unwrap()
            .expect("pad_for_block_size height=1 with unset max_size.width succeeds")
            .buffer_collection_info
            .unwrap();
        let settings = info.settings.unwrap();
        let ifc = settings.image_format_constraints.unwrap();
        let buffer_settings = settings.buffer_settings.unwrap();
        let buffers = info.buffers.unwrap();
        let vmo = buffers[0].vmo.as_ref().unwrap();
        assert_eq!(ifc.bytes_per_row_divisor, Some(64));
        // Logical `size_bytes` is finalized before `pad_for_block_size`, while `raw_vmo_size` and
        // the allocated VMO size include any trailing block padding. Because the logical size hits
        // an exact page boundary, any extra vertical padding for `height == 1` would push
        // `raw_vmo_size` and the VMO size above `page_size`.
        assert_eq!(buffer_settings.size_bytes, Some(page_size));
        assert_eq!(buffer_settings.raw_vmo_size, Some(page_size));
        assert_eq!(vmo.get_size().unwrap(), page_size);
    }

    #[fuchsia::test]
    async fn single_participant_pad_for_block_size_lcm_divisor() {
        let env = TestSysmem::new();
        let coll = env.allocate_non_shared();
        coll.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(fsysmem2::BufferCollectionConstraints {
                min_buffer_count: Some(1),
                usage: Some(fsysmem2::BufferUsage {
                    cpu: Some(fsysmem2::CPU_USAGE_READ | fsysmem2::CPU_USAGE_WRITE),
                    ..Default::default()
                }),
                image_format_constraints: Some(vec![fsysmem2::ImageFormatConstraints {
                    pixel_format: Some(fimages2::PixelFormat::R8G8B8A8),
                    pixel_format_modifier: Some(fimages2::PixelFormatModifier::Linear),
                    color_spaces: Some(vec![fimages2::ColorSpace::Srgb]),
                    min_size: Some(fmath::SizeU { width: 17, height: 5 }),
                    max_size: Some(fmath::SizeU { width: 128, height: 64 }),
                    bytes_per_row_divisor: Some(96),
                    pad_for_block_size: Some(fmath::SizeU { width: 16, height: 4 }),
                    ..Default::default()
                }]),
                ..Default::default()
            }),
            ..Default::default()
        })
        .unwrap();

        let info = coll
            .wait_for_all_buffers_allocated()
            .await
            .unwrap()
            .expect("single-participant pad_for_block_size LCM succeeds")
            .buffer_collection_info
            .unwrap();
        let ifc = info.settings.unwrap().image_format_constraints.unwrap();
        // lcm(96, 16 * 4) = lcm(96, 64) = 192.
        assert_eq!(ifc.bytes_per_row_divisor, Some(192));
    }

    #[fuchsia::test]
    async fn single_participant_pad_for_block_size_lcm_overflow_fails() {
        let env = TestSysmem::new();
        let coll = env.allocate_non_shared();
        coll.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(fsysmem2::BufferCollectionConstraints {
                min_buffer_count: Some(1),
                usage: Some(fsysmem2::BufferUsage {
                    cpu: Some(fsysmem2::CPU_USAGE_READ | fsysmem2::CPU_USAGE_WRITE),
                    ..Default::default()
                }),
                image_format_constraints: Some(vec![fsysmem2::ImageFormatConstraints {
                    pixel_format: Some(fimages2::PixelFormat::R8G8B8A8),
                    pixel_format_modifier: Some(fimages2::PixelFormatModifier::Linear),
                    color_spaces: Some(vec![fimages2::ColorSpace::Srgb]),
                    min_size: Some(fmath::SizeU { width: 17, height: 5 }),
                    bytes_per_row_divisor: Some(3),
                    // 4 * 0x2000_0000 = 0x8000_0000 passes `checked_mul`, then
                    // `checked_lcm_u32(lcm(3, 4) = 12, 0x8000_0000)` overflows `u32`.
                    pad_for_block_size: Some(fmath::SizeU { width: 0x2000_0000, height: 1 }),
                    ..Default::default()
                }]),
                ..Default::default()
            }),
            ..Default::default()
        })
        .unwrap();

        assert!(coll.wait_for_all_buffers_allocated().await.is_err());
    }

    #[fuchsia::test]
    async fn single_participant_pad_for_block_size_tight_max_bytes_per_row_rejects_collection() {
        let env = TestSysmem::new();
        let coll = env.allocate_non_shared();
        coll.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(fsysmem2::BufferCollectionConstraints {
                min_buffer_count: Some(1),
                usage: Some(fsysmem2::BufferUsage {
                    cpu: Some(fsysmem2::CPU_USAGE_READ | fsysmem2::CPU_USAGE_WRITE),
                    ..Default::default()
                }),
                image_format_constraints: Some(vec![
                    // `pad_for_block_size.width = 16` raises `bytes_per_row_divisor` to 64 before
                    // `max_bytes_per_row` (96 -> rounded down to 64) and `minimum_row_bytes`
                    // (17 * 4 = 68 -> rounded up to 128 > 64) validation, so entry 0 must fail
                    // `NotAggregated` sanitization rather than being pruned in `Aggregated` in
                    // favor of entry 1.
                    fsysmem2::ImageFormatConstraints {
                        pixel_format: Some(fimages2::PixelFormat::R8G8B8A8),
                        pixel_format_modifier: Some(fimages2::PixelFormatModifier::Linear),
                        color_spaces: Some(vec![fimages2::ColorSpace::Srgb]),
                        min_size: Some(fmath::SizeU { width: 17, height: 5 }),
                        max_bytes_per_row: Some(96),
                        pad_for_block_size: Some(fmath::SizeU { width: 16, height: 1 }),
                        ..Default::default()
                    },
                    fsysmem2::ImageFormatConstraints {
                        pixel_format: Some(fimages2::PixelFormat::B8G8R8A8),
                        pixel_format_modifier: Some(fimages2::PixelFormatModifier::Linear),
                        color_spaces: Some(vec![fimages2::ColorSpace::Srgb]),
                        min_size: Some(fmath::SizeU { width: 17, height: 5 }),
                        ..Default::default()
                    },
                ]),
                ..Default::default()
            }),
            ..Default::default()
        })
        .unwrap();

        assert!(coll.wait_for_all_buffers_allocated().await.is_err());
    }

    #[fuchsia::test]
    async fn unregister_secure_mem_mid_handshake_and_after_domain_error() {
        let env = TestSysmem::new();

        // 1. Mid-handshake `UnregisterSecureMem` must not panic and must close the `SecureMem`
        //    channel so the server end observes `ZX_CHANNEL_PEER_CLOSED`.
        let (client1, server1) = create_endpoints::<fsysmem2::SecureMemMarker>();
        Sysmem::register_secure_mem_internal(&env.sysmem, client1).unwrap();
        yield_briefly().await;

        Sysmem::unregister_secure_mem_internal(&env.sysmem).unwrap();
        let sigs1 = fasync::OnSignals::new(server1.channel(), zx::Signals::CHANNEL_PEER_CLOSED)
            .await
            .unwrap();
        assert!(sigs1.contains(zx::Signals::CHANNEL_PEER_CLOSED));

        // 2. Non-fatal domain error (e.g. missing TA on `GetPhysicalSecureHeaps`) must keep the
        //    `SecureMem` connection open until `UnregisterSecureMem`, and `UnregisterSecureMem`
        //    must then close the channel without panicking.
        let (client2, server2) = create_endpoints::<fsysmem2::SecureMemMarker>();
        Sysmem::register_secure_mem_internal(&env.sysmem, client2).unwrap();
        let mut stream2 = server2.into_stream();
        match stream2.next().await {
            Some(Ok(fsysmem2::SecureMemRequest::GetPhysicalSecureHeaps { responder })) => {
                responder.send(Err(fsysmem2::Error::NotFound)).unwrap();
            }
            other => panic!("expected GetPhysicalSecureHeaps, got {other:?}"),
        }
        yield_briefly().await;

        let (serve_inner, _) = stream2.into_inner();
        let server2_ch = serve_inner.channel();
        assert!(
            !server2_ch.is_closed(),
            "SecureMem channel must stay open after domain error until UnregisterSecureMem"
        );

        Sysmem::unregister_secure_mem_internal(&env.sysmem).unwrap();
        let sigs2 = server2_ch.on_closed().await.unwrap();
        assert!(sigs2.contains(zx::Signals::CHANNEL_PEER_CLOSED));
    }

    #[fuchsia::test]
    async fn shutdown_with_active_protected_range_and_live_allocation_does_not_panic() {
        let env = TestSysmem::new();
        let granularity = 64 * 1024u64;
        let fake_bti = fake_bti::FakeBti::create().unwrap();
        let secure_heap = sysmem_version::make_heap("HEAP_TYPE.TEST_PROTECTED_SHUTDOWN", 0);
        let secure_key = HeapKey::try_from_heap(&secure_heap).unwrap();

        // Run a mock SecureMem server on a background thread so `SecureMemControl`'s synchronous
        // `AddProtectedRange` / `ZeroSubRange` calls do not deadlock on our `LocalExecutor`.
        let (sec_client, sec_server) = create_endpoints::<fsysmem2::SecureMemMarker>();
        let sec_thread = std::thread::spawn(move || {
            let mut exec = fasync::LocalExecutor::default();
            exec.run_singlethreaded(async move {
                let mut stream = sec_server.into_stream();
                while let Some(Ok(req)) = stream.next().await {
                    match req {
                        fsysmem2::SecureMemRequest::AddSecureHeapPhysicalRange {
                            responder,
                            ..
                        } => {
                            let _ = responder.send(Ok(()));
                        }
                        fsysmem2::SecureMemRequest::DeleteSecureHeapPhysicalRange {
                            responder,
                            ..
                        } => {
                            let _ = responder.send(Ok(()));
                        }
                        fsysmem2::SecureMemRequest::ModifySecureHeapPhysicalRange {
                            responder,
                            ..
                        } => {
                            let _ = responder.send(Ok(()));
                        }
                        fsysmem2::SecureMemRequest::ZeroSubRange { responder, .. } => {
                            let _ = responder.send(Ok(()));
                        }
                        _ => {}
                    }
                }
            });
        });

        let sync_sec =
            Rc::new(fsysmem2::SecureMemSynchronousProxy::from_channel(sec_client.into_channel()));
        let protected_alloc = {
            let mut s = env.sysmem.borrow_mut();
            s.bti = Some(fake_bti.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap());
            s.secure_mem_controls.insert(
                secure_key.clone(),
                SecureMemControl {
                    heap: secure_heap.clone(),
                    secure_mem: Rc::clone(&sync_sec),
                    is_dynamic: true,
                    range_granularity: granularity,
                    max_range_count: 16,
                    has_mod_protected_range: true,
                },
            );
            let owner_weak =
                Rc::downgrade(&(Rc::clone(&env.sysmem) as Rc<RefCell<dyn MemoryAllocatorOwner>>));
            ContiguousPooledMemoryAllocator::new(
                owner_weak,
                &s.heaps_node,
                ContiguousPooledConfig {
                    heap_name: c"TestProtectedShutdownPool",
                    heap: Some(secure_heap.clone()),
                    size: granularity * 4,
                    is_always_cpu_accessible: false,
                    is_ever_cpu_accessible: true,
                    is_ever_zircon_accessible: true,
                    is_ready: false,
                    can_be_torn_down: false,
                    enable_async_tasks: true,
                },
            )
        };
        protected_alloc.borrow_mut().init(granularity.trailing_zeros()).unwrap();
        protected_alloc.borrow_mut().set_ready();

        let settings = fsysmem2::SingleBufferSettings {
            buffer_settings: Some(fsysmem2::BufferMemorySettings {
                raw_vmo_size: Some(granularity),
                size_bytes: Some(granularity),
                ..Default::default()
            }),
            ..Default::default()
        };
        let live_vmo = protected_alloc
            .borrow_mut()
            .allocate(granularity, None, &settings, Some("live-protected"), 1, 0)
            .unwrap();

        {
            let alloc_dyn: Rc<RefCell<dyn MemoryAllocator>> = protected_alloc;
            let mut s = env.sysmem.borrow_mut();
            s.secure_allocators.insert(secure_key.clone(), Some(Rc::clone(&alloc_dyn)));
            s.allocators.insert(secure_key, alloc_dyn);
            s.is_secure_mem_ready = true;
            s.was_secure_mem_ready = true;
        }
        drop(sync_sec);

        // Also allocate a buffer through `LogicalBufferCollection` and keep the client VMO open
        // across `Sysmem::shutdown()`, verifying that dropping `old_scope` after
        // `on_server_shutdown()` does not panic on the emptied `secure_mem_controls` or hit
        // `debug_assert!` in `ContiguousPooledMemoryAllocator::delete()`.
        let coll_proxy = env.allocate_non_shared();
        coll_proxy
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(fsysmem2::BufferCollectionConstraints {
                    usage: Some(fsysmem2::BufferUsage {
                        video: Some(fsysmem2::VIDEO_USAGE_HW_DECODER),
                        ..Default::default()
                    }),
                    min_buffer_count: Some(1),
                    buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                        min_size_bytes: Some(granularity),
                        physically_contiguous_required: Some(true),
                        secure_required: Some(true),
                        inaccessible_domain_supported: Some(true),
                        permitted_heaps: Some(vec![secure_heap.clone()]),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .unwrap();
        let alloc_resp = coll_proxy.wait_for_all_buffers_allocated().await.unwrap().unwrap();
        let client_vmo = alloc_resp
            .buffer_collection_info
            .unwrap()
            .buffers
            .unwrap()
            .into_iter()
            .next()
            .unwrap()
            .vmo
            .unwrap();

        // `Sysmem::shutdown` must safely quarantine the active protected-range PMT via
        // `on_server_shutdown()` without calling `zx_pmt_unpin` (in `FakeBti`, `pmo_count` only
        // decrements on `zx_pmt_unpin`) or panicking on live allocations.
        let pmo_count_before = fake_bti.info().unwrap().pmo_count;
        assert!(pmo_count_before > 0);
        Sysmem::shutdown(&env.sysmem);
        assert_eq!(
            fake_bti.info().unwrap().pmo_count,
            pmo_count_before,
            "Sysmem::shutdown must quarantine active protected-range PMTs instead of unpinning"
        );
        drop(client_vmo);
        drop(coll_proxy);
        drop(env);
        drop(live_vmo);
        sec_thread.join().unwrap();
    }

    #[fuchsia::test]
    async fn hardware_sysmem_unknown_v1_heap_type_closes_with_invalid_args() {
        let env = TestSysmem::new();
        let (hw_proxy, hw_stream) = create_proxy_and_stream::<fhw_sysmem::SysmemMarker>();
        Sysmem::spawn_hardware_sysmem_server(Rc::clone(&env.sysmem), hw_stream);

        let (heap_client, _heap_server) = create_endpoints::<fhw_sysmem::HeapMarker>();
        hw_proxy.register_heap(0xDEAD_BEEF_u64, heap_client).unwrap();

        let mut events = hw_proxy.take_event_stream();
        match events.next().await {
            Some(Err(fidl::Error::ClientChannelClosed {
                epitaph: fidl::Epitaph::Explicit(Err(status)),
                ..
            })) => {
                assert_eq!(status, zx::Status::INVALID_ARGS);
            }
            other => panic!("expected INVALID_ARGS epitaph, got {other:?}"),
        }
    }

    #[fuchsia::test]
    async fn hardware_sysmem_register_and_unregister_secure_mem_wakes_waiting_collection() {
        let env = TestSysmem::new();
        let fake_bti = FakeBti::create().expect("FakeBti::create failed");
        let granularity = 64 * 1024u64;
        let secure_heap = sysmem_version::make_heap("HEAP_TYPE.AMLOGIC_SECURE", 0);
        let tee_heap = sysmem_version::make_heap("HEAP_TYPE.AMLOGIC_SECURE_VDEC", 0);

        // Set up `bti` and `pending_protected_allocator` so `is_secure_mem_expected() == true`
        // while `is_secure_mem_ready == false`. Drop the `env.sysmem` borrow before calling
        // `init()`, which borrows `owner_rc()` to access `bti`.
        let pending = {
            let mut s = env.sysmem.borrow_mut();
            s.use_fake_physical_vmo = true;
            s.bti = Some(fake_bti.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap());
            let owner_weak =
                Rc::downgrade(&(Rc::clone(&env.sysmem) as Rc<RefCell<dyn MemoryAllocatorOwner>>));
            ContiguousPooledMemoryAllocator::new(
                owner_weak,
                &s.heaps_node,
                ContiguousPooledConfig {
                    heap_name: c"TestPendingProtected",
                    heap: None,
                    size: granularity * 4,
                    is_always_cpu_accessible: false,
                    is_ever_cpu_accessible: true,
                    is_ever_zircon_accessible: true,
                    is_ready: false,
                    can_be_torn_down: false,
                    enable_async_tasks: false,
                },
            )
        };
        pending.borrow_mut().init(granularity.trailing_zeros()).unwrap();
        env.sysmem.borrow_mut().pending_protected_allocator = Some(pending);

        // Start a protected collection BEFORE `RegisterSecureMem`; it must wait for secure mem.
        let coll_proxy = env.allocate_non_shared();
        coll_proxy
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(fsysmem2::BufferCollectionConstraints {
                    usage: Some(fsysmem2::BufferUsage {
                        video: Some(fsysmem2::VIDEO_USAGE_HW_DECODER),
                        ..Default::default()
                    }),
                    min_buffer_count: Some(1),
                    buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                        min_size_bytes: Some(granularity),
                        physically_contiguous_required: Some(true),
                        secure_required: Some(true),
                        inaccessible_domain_supported: Some(true),
                        permitted_heaps: Some(vec![secure_heap.clone()]),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .unwrap();
        let wait_fut = coll_proxy.wait_for_all_buffers_allocated();

        // Serve mock `SecureMem` on a dedicated thread so synchronous `AddProtectedRange` /
        // `ZeroSubRange` calls from `ContiguousPooledMemoryAllocator` do not deadlock.
        let (sec_client, sec_server) = create_endpoints::<fsysmem2::SecureMemMarker>();
        let secure_heap_for_thread = secure_heap.clone();
        let tee_heap_for_thread = tee_heap.clone();
        let sec_thread = std::thread::spawn(move || {
            let mut exec = fasync::LocalExecutor::default();
            exec.run_singlethreaded(async move {
                let mut stream = sec_server.into_stream();
                while let Some(Ok(req)) = stream.next().await {
                    match req {
                        fsysmem2::SecureMemRequest::GetDynamicSecureHeaps { responder } => {
                            let _ = responder.send(Ok(
                                &fsysmem2::SecureMemGetDynamicSecureHeapsResponse {
                                    heaps: Some(vec![fsysmem2::DynamicSecureHeap {
                                        heap: Some(secure_heap_for_thread.clone()),
                                        ..Default::default()
                                    }]),
                                    ..Default::default()
                                },
                            ));
                        }
                        fsysmem2::SecureMemRequest::GetPhysicalSecureHeapProperties {
                            responder,
                            ..
                        } => {
                            let _ = responder.send(Ok(
                                &fsysmem2::SecureMemGetPhysicalSecureHeapPropertiesResponse {
                                    properties: Some(fsysmem2::SecureHeapProperties {
                                        heap: Some(secure_heap_for_thread.clone()),
                                        dynamic_protection_ranges: Some(true),
                                        protected_range_granularity: Some(granularity as u32),
                                        max_protected_range_count: Some(16),
                                        is_mod_protected_range_available: Some(true),
                                        ..Default::default()
                                    }),
                                    ..Default::default()
                                },
                            ));
                        }
                        fsysmem2::SecureMemRequest::GetPhysicalSecureHeaps { responder } => {
                            let _ = responder.send(Ok(
                                &fsysmem2::SecureMemGetPhysicalSecureHeapsResponse {
                                    heaps: Some(vec![fsysmem2::SecureHeapAndRanges {
                                        heap: Some(tee_heap_for_thread.clone()),
                                        ranges: Some(vec![fsysmem2::SecureHeapRange {
                                            physical_address: Some(0x1000_0000),
                                            size_bytes: Some(granularity * 2),
                                            ..Default::default()
                                        }]),
                                        ..Default::default()
                                    }]),
                                    ..Default::default()
                                },
                            ));
                        }
                        fsysmem2::SecureMemRequest::AddSecureHeapPhysicalRange {
                            responder,
                            ..
                        } => {
                            let _ = responder.send(Ok(()));
                        }
                        fsysmem2::SecureMemRequest::DeleteSecureHeapPhysicalRange {
                            responder,
                            ..
                        } => {
                            let _ = responder.send(Ok(()));
                        }
                        fsysmem2::SecureMemRequest::ModifySecureHeapPhysicalRange {
                            responder,
                            ..
                        } => {
                            let _ = responder.send(Ok(()));
                        }
                        fsysmem2::SecureMemRequest::ZeroSubRange { responder, .. } => {
                            let _ = responder.send(Ok(()));
                        }
                        _ => {}
                    }
                }
            });
        });

        let (hw_proxy, hw_stream) = create_proxy_and_stream::<fhw_sysmem::SysmemMarker>();
        Sysmem::spawn_hardware_sysmem_server(Rc::clone(&env.sysmem), hw_stream);
        hw_proxy.register_secure_mem(sec_client).unwrap();

        // The waiting protected collection must now wake up and allocate.
        let resp = wait_fut.await.unwrap().unwrap();
        assert_eq!(resp.buffer_collection_info.unwrap().buffers.unwrap().len(), 1);
        assert!(env.sysmem.borrow().is_secure_mem_ready);

        // `UnregisterSecureMem` must succeed and clear readiness.
        hw_proxy.unregister_secure_mem().await.unwrap().unwrap();
        assert!(!env.sysmem.borrow().is_secure_mem_ready);

        drop(coll_proxy);
        drop(hw_proxy);
        drop(env);
        sec_thread.join().unwrap();
    }

    #[fuchsia::test]
    async fn hardware_sysmem_replacing_external_heap_ignores_stale_channel_close() {
        let env = TestSysmem::new();
        let (hw_proxy, hw_stream) = create_proxy_and_stream::<fhw_sysmem::SysmemMarker>();
        Sysmem::spawn_hardware_sysmem_server(Rc::clone(&env.sysmem), hw_stream);

        let heap_v1 = fsysmem::HeapType::GoldfishDeviceLocal;
        let heap_v2 =
            sysmem_version::make_heap(sysmem_version::v2_copy_from_v1_heap_type(heap_v1), 0);
        let heap_key = HeapKey::try_from_heap(&heap_v2).unwrap();

        let (heap1_client, heap1_server) = create_endpoints::<fhw_sysmem::HeapMarker>();
        let (_heap1_stream, heap1_control) = heap1_server.into_stream_and_control_handle();
        let props1 = fhw_sysmem::HeapProperties {
            coherency_domain_support: Some(fhw_sysmem::CoherencyDomainSupport {
                cpu_supported: Some(true),
                ram_supported: Some(false),
                inaccessible_supported: Some(false),
                ..Default::default()
            }),
            need_clear: Some(false),
            ..Default::default()
        };
        heap1_control.send_on_register(&props1).unwrap();
        hw_proxy.register_heap(heap_v1.into_primitive(), heap1_client).unwrap();

        // Wait until heap1 is registered.
        while !env.sysmem.borrow().allocators.contains_key(&heap_key) {
            fasync::Timer::new(fasync::MonotonicInstant::after(
                zx::MonotonicDuration::from_millis(1),
            ))
            .await;
        }
        let alloc1_ptr = Rc::clone(env.sysmem.borrow().allocators.get(&heap_key).unwrap());

        // Replace with heap2.
        let (heap2_client, heap2_server) = create_endpoints::<fhw_sysmem::HeapMarker>();
        let (_heap2_stream, heap2_control) = heap2_server.into_stream_and_control_handle();
        let props2 = fhw_sysmem::HeapProperties {
            coherency_domain_support: Some(fhw_sysmem::CoherencyDomainSupport {
                cpu_supported: Some(false),
                ram_supported: Some(true),
                inaccessible_supported: Some(false),
                ..Default::default()
            }),
            need_clear: Some(false),
            ..Default::default()
        };
        heap2_control.send_on_register(&props2).unwrap();
        hw_proxy.register_heap(heap_v1.into_primitive(), heap2_client).unwrap();

        // Wait until heap2 replaces heap1.
        while Rc::ptr_eq(env.sysmem.borrow().allocators.get(&heap_key).unwrap(), &alloc1_ptr) {
            fasync::Timer::new(fasync::MonotonicInstant::after(
                zx::MonotonicDuration::from_millis(1),
            ))
            .await;
        }
        let alloc2_ptr = Rc::clone(env.sysmem.borrow().allocators.get(&heap_key).unwrap());

        // Close stale heap1 channel; the `Rc::ptr_eq` guard must keep heap2 registered!
        drop(heap1_control);
        drop(_heap1_stream);
        // Yield to let the peer-closed watcher task run.
        fasync::Timer::new(fasync::MonotonicInstant::after(zx::MonotonicDuration::from_millis(5)))
            .await;
        assert!(
            env.sysmem
                .borrow()
                .allocators
                .get(&heap_key)
                .is_some_and(|a| Rc::ptr_eq(a, &alloc2_ptr)),
            "closing stale heap1 channel must not evict replacement heap2"
        );
    }

    #[fuchsia::test]
    async fn hardware_sysmem_register_heap_v2_custom_heap_type_allocates() {
        const MAX_POLL_ATTEMPTS: usize = 500;

        let env = TestSysmem::new();
        let (hw_proxy, hw_stream) = create_proxy_and_stream::<fhw_sysmem::SysmemMarker>();
        Sysmem::spawn_hardware_sysmem_server(Rc::clone(&env.sysmem), hw_stream);

        // A bind-string heap type with no `fuchsia.sysmem/HeapType` equivalent.
        let heap = sysmem_version::make_heap("fuchsia.test.heap.v2", 7);
        let heap_key = HeapKey::try_from_heap(&heap).unwrap();
        let (heap_client, heap_server) = create_endpoints::<fhw_sysmem::HeapMarker>();
        let deleted = Arc::new(AtomicBool::new(false));
        let deleted_clone = Arc::clone(&deleted);

        // Serve mock `Heap` on a dedicated thread because `ExternalMemoryAllocator` uses
        // synchronous FIDL calls on sysmem's single-threaded `LocalExecutor`.
        let heap_thread = std::thread::spawn(move || {
            let mut exec = fasync::LocalExecutor::default();
            exec.run_singlethreaded(async move {
                let (mut stream, control) = heap_server.into_stream_and_control_handle();
                let props = fhw_sysmem::HeapProperties {
                    coherency_domain_support: Some(fhw_sysmem::CoherencyDomainSupport {
                        cpu_supported: Some(false),
                        ram_supported: Some(true),
                        inaccessible_supported: Some(false),
                        ..Default::default()
                    }),
                    need_clear: Some(false),
                    need_flush: Some(false),
                    ..Default::default()
                };
                control.send_on_register(&props).unwrap();
                while let Some(Ok(req)) = stream.next().await {
                    match req {
                        fhw_sysmem::HeapRequest::AllocateVmo { size, responder, .. } => {
                            let vmo = zx::Vmo::create(size).unwrap();
                            responder.send(Ok(vmo)).unwrap();
                        }
                        fhw_sysmem::HeapRequest::DeleteVmo { vmo, responder, .. } => {
                            drop(vmo);
                            responder.send().unwrap();
                            deleted_clone.store(true, Ordering::Release);
                        }
                    }
                }
            });
        });

        hw_proxy
            .register_heap_v2(fhw_sysmem::SysmemRegisterHeapV2Request {
                heap: Some(heap.clone()),
                heap_connection: Some(heap_client),
                ..Default::default()
            })
            .unwrap();

        // Wait until `OnRegister` is processed and the external allocator is installed.
        for _ in 0..MAX_POLL_ATTEMPTS {
            if env.sysmem.borrow().allocators.contains_key(&heap_key) {
                break;
            }
            yield_briefly().await;
        }
        assert!(
            env.sysmem.borrow().allocators.contains_key(&heap_key),
            "expected RegisterHeapV2 external allocator to be installed"
        );

        {
            let coll_proxy = env.allocate_non_shared();
            coll_proxy
                .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                    constraints: Some(fsysmem2::BufferCollectionConstraints {
                        min_buffer_count: Some(1),
                        usage: Some(fsysmem2::BufferUsage {
                            cpu: Some(fsysmem2::CPU_USAGE_READ),
                            ..Default::default()
                        }),
                        buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                            min_size_bytes: Some(u64::from(zx::system_get_page_size())),
                            cpu_domain_supported: Some(false),
                            ram_domain_supported: Some(true),
                            permitted_heaps: Some(vec![heap.clone()]),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }),
                    ..Default::default()
                })
                .unwrap();

            let resp = coll_proxy.wait_for_all_buffers_allocated().await.unwrap().unwrap();
            let info = resp.buffer_collection_info.unwrap();
            assert_eq!(info.buffers.as_ref().unwrap().len(), 1);
            assert_eq!(
                info.settings.as_ref().unwrap().buffer_settings.as_ref().unwrap().heap.as_ref(),
                Some(&heap)
            );

            coll_proxy.release().unwrap();
        }

        // Sysmem deletes the buffer via `Heap.DeleteVmo` once the collection and VMO handles drop.
        for _ in 0..MAX_POLL_ATTEMPTS {
            if deleted.load(Ordering::Acquire) {
                break;
            }
            yield_briefly().await;
        }
        assert!(
            deleted.load(Ordering::Acquire),
            "expected Heap.DeleteVmo to be called after buffer release"
        );

        drop(hw_proxy);
        drop(env);
        // Yield so the local executor drops the cancelled peer-closed watcher task that holds the
        // `Heap` client channel, allowing `heap_thread` to observe peer closure and exit.
        yield_briefly().await;
        heap_thread.join().unwrap();
    }

    #[fuchsia::test]
    async fn hardware_sysmem_register_heap_v2_rejects_invalid_requests() {
        let cases: &[(&str, Option<fsysmem2::Heap>, bool, zx::Status)] = &[
            ("missing heap", None, true, zx::Status::INVALID_ARGS),
            (
                "missing heap_connection",
                Some(sysmem_version::make_heap("fuchsia.test.heap.v2", 7)),
                false,
                zx::Status::INVALID_ARGS,
            ),
            (
                "missing id",
                Some(fsysmem2::Heap {
                    heap_type: Some("fuchsia.test.heap.v2".to_string()),
                    ..Default::default()
                }),
                true,
                zx::Status::INVALID_ARGS,
            ),
            (
                "missing heap_type",
                Some(fsysmem2::Heap { id: Some(0), ..Default::default() }),
                true,
                zx::Status::INVALID_ARGS,
            ),
            (
                "empty heap_type",
                Some(sysmem_version::make_heap("", 0)),
                true,
                zx::Status::INVALID_ARGS,
            ),
            (
                "system ram heap",
                Some(sysmem_version::make_heap(sysmem_heap::HEAP_TYPE_SYSTEM_RAM, 0)),
                true,
                zx::Status::ACCESS_DENIED,
            ),
        ];

        for &(label, ref heap, include_connection, expected_status) in cases {
            let env = TestSysmem::new();
            let (hw_proxy, hw_stream) = create_proxy_and_stream::<fhw_sysmem::SysmemMarker>();
            Sysmem::spawn_hardware_sysmem_server(Rc::clone(&env.sysmem), hw_stream);

            let (_heap_server, heap_connection) = if include_connection {
                let (client, server) = create_endpoints::<fhw_sysmem::HeapMarker>();
                (Some(server), Some(client))
            } else {
                (None, None)
            };

            hw_proxy
                .register_heap_v2(fhw_sysmem::SysmemRegisterHeapV2Request {
                    heap: heap.clone(),
                    heap_connection,
                    ..Default::default()
                })
                .unwrap();

            let mut events = hw_proxy.take_event_stream();
            match events.next().await {
                Some(Err(fidl::Error::ClientChannelClosed {
                    epitaph: fidl::Epitaph::Explicit(Err(status)),
                    ..
                })) => {
                    assert_eq!(status, expected_status, "case '{label}'");
                }
                other => {
                    panic!("case '{label}': expected {expected_status} epitaph, got {other:?}")
                }
            }
        }
    }

    #[fuchsia::test]
    async fn hardware_sysmem_register_heap_v2_secure_heap_denied() {
        let env = TestSysmem::new();
        let heap = sysmem_version::make_heap("amlogic_secure", 0);
        env.sysmem.borrow_mut().add_secure_allocator_id_for_testing(heap.clone());

        let (hw_proxy, hw_stream) = create_proxy_and_stream::<fhw_sysmem::SysmemMarker>();
        Sysmem::spawn_hardware_sysmem_server(Rc::clone(&env.sysmem), hw_stream);

        let (heap_client, heap_server) = create_endpoints::<fhw_sysmem::HeapMarker>();
        hw_proxy
            .register_heap_v2(fhw_sysmem::SysmemRegisterHeapV2Request {
                heap: Some(heap.clone()),
                heap_connection: Some(heap_client),
                ..Default::default()
            })
            .unwrap();

        let mut stream = heap_server.into_stream();
        stream
            .control_handle()
            .send_on_register(&fhw_sysmem::HeapProperties {
                coherency_domain_support: Some(fhw_sysmem::CoherencyDomainSupport {
                    cpu_supported: Some(false),
                    ram_supported: Some(false),
                    inaccessible_supported: Some(true),
                    ..Default::default()
                }),
                need_clear: Some(false),
                ..Default::default()
            })
            .unwrap();
        // Sysmem must reject and close the Heap channel once `OnRegister` is processed, while
        // leaving the `Sysmem` channel open.
        assert!(stream.next().await.is_none());
        assert!(!hw_proxy.is_closed());
        assert!(!env.sysmem.borrow().is_allocator_present_for_testing(&heap));
        assert!(env.sysmem.borrow().is_secure_allocator_present_for_testing(&heap));
    }

    #[fuchsia::test]
    async fn create_args_max_allocation_size_caps_allocations() {
        let page_size = u64::from(zx::system_get_page_size());
        let sysmem = Sysmem::create(CreateArgs {
            max_allocation_size: Some(page_size),
            ..Default::default()
        })
        .expect("Sysmem::create");
        let env = TestSysmem { sysmem };
        let coll = env.allocate_non_shared();
        let wait_fut = coll.wait_for_all_buffers_allocated();
        coll.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(fsysmem2::BufferCollectionConstraints {
                min_buffer_count: Some(1),
                usage: Some(fsysmem2::BufferUsage {
                    cpu: Some(fsysmem2::CPU_USAGE_READ),
                    ..Default::default()
                }),
                buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                    min_size_bytes: Some(page_size * 2),
                    cpu_domain_supported: Some(true),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        })
        .unwrap();
        let res = wait_fut.await;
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
    }

    #[fuchsia::test]
    async fn real_vmo_zeroing_pool_eager_commit_and_shutdown() {
        let page_size = u64::from(zx::system_get_page_size());
        // Independent kernel probe (decoupled from production `SUPPORTS_NON_CONTIGUOUS_WC_SLICE`).
        let kernel_supports_wc_slice = zx::Vmo::create(page_size).is_ok_and(|v| {
            v.set_cache_policy(zx::CachePolicy::WriteCombining).is_ok()
                && v.create_child(zx::VmoChildOptions::SLICE, 0, page_size).is_ok()
        });
        let expected_policy = if kernel_supports_wc_slice {
            zx::CachePolicy::WriteCombining
        } else {
            zx::CachePolicy::Cached
        };

        let sysmem = Sysmem::create(CreateArgs {
            eager_commit_non_cpu_gfx: Some(true),
            ..Default::default()
        })
        .expect("Sysmem::create");
        let expected_default_workers =
            DEFAULT_VMO_ZEROING_WORKERS.clamp(1, (zx::system_get_num_cpus() as usize).max(1));
        assert_eq!(
            sysmem.borrow().vmo_zeroing_pool.as_ref().unwrap().max_workers(),
            expected_default_workers
        );
        let env = TestSysmem { sysmem };

        // 1. 1-buffer and multi-buffer non-CPU display+vulkan allocations through real
        //    `VmoZeroingPool` (exercising both `count < workers` and fan-out).
        for buffer_count in [1u32, 4u32] {
            let coll = env.allocate_non_shared();
            coll.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(fsysmem2::BufferCollectionConstraints {
                    min_buffer_count: Some(buffer_count),
                    usage: Some(fsysmem2::BufferUsage {
                        display: Some(fsysmem2::DISPLAY_USAGE_LAYER),
                        vulkan: Some(fsysmem2::VULKAN_IMAGE_USAGE_COLOR_ATTACHMENT),
                        ..Default::default()
                    }),
                    buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                        min_size_bytes: Some(page_size * 2),
                        ram_domain_supported: Some(true),
                        cpu_domain_supported: Some(true),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .unwrap();
            let resp =
                coll.wait_for_all_buffers_allocated().await.unwrap().expect("alloc succeeded");
            let bci = resp.buffer_collection_info.unwrap();
            let bs = bci.settings.as_ref().unwrap().buffer_settings.as_ref().unwrap();
            assert_eq!(bs.coherency_domain, Some(fsysmem2::CoherencyDomain::Ram));
            let buffers = bci.buffers.unwrap();
            assert_eq!(buffers.len(), buffer_count as usize);
            let lbc = env
                .sysmem
                .borrow()
                .logical_buffer_collections
                .values()
                .filter_map(Weak::upgrade)
                .find(|lbc| {
                    let b = lbc.borrow();
                    b.parent_vmo_info(buffer_count - 1).is_some()
                        && b.parent_vmo_info(buffer_count).is_none()
                })
                .expect("live LogicalBufferCollection for current buffer_count");
            for (i, buf) in buffers.into_iter().enumerate() {
                let info = buf.vmo.unwrap().info().unwrap();
                assert_eq!(info.cache_policy(), expected_policy);
                assert!(info.size_bytes >= page_size * 2);
                let parent_info = lbc.borrow().parent_vmo_info(i as u32).unwrap();
                assert_eq!(parent_info.populated_bytes, parent_info.size_bytes);
                assert!(parent_info.size_bytes >= page_size * 2);
            }
            drop(lbc);
        }

        // Verify explicit `vmo_zeroing_worker_count` override (clamped to `[1, num_cpus]`).
        {
            let custom_sysmem = Sysmem::create(CreateArgs {
                vmo_zeroing_worker_count: Some(2),
                ..Default::default()
            })
            .expect("Sysmem::create");
            let expected_custom = 2usize.clamp(1, (zx::system_get_num_cpus() as usize).max(1));
            assert_eq!(
                custom_sysmem.borrow().vmo_zeroing_pool.as_ref().unwrap().max_workers(),
                expected_custom
            );
            Sysmem::shutdown(&custom_sysmem);
        }

        // 2. Calling `Sysmem::commit_vmos()` after `Sysmem::shutdown()` returns every VMO with
        //    `Err(zx::Status::CANCELED)`.
        Sysmem::shutdown(&env.sysmem);
        let vmos: Vec<zx::Vmo> = (0..2).map(|_| zx::Vmo::create(page_size).unwrap()).collect();
        let expected_koids: Vec<zx::Koid> = vmos.iter().map(|v| v.koid().unwrap()).collect();
        let (rx, _cancel) =
            env.sysmem.borrow().commit_vmos(vmos, page_size, VmoCommitMode::WriteCombining);
        let outcome = rx.await.unwrap();
        assert_eq!(outcome.result, Err(zx::Status::CANCELED));
        let actual_koids: Vec<zx::Koid> = outcome.vmos.iter().map(|v| v.koid().unwrap()).collect();
        assert_eq!(actual_koids, expected_koids);

        // 3. `Sysmem::shutdown()` right after starting an eager commit with a counting allocator
        //    must return every allocated VMO to `MemoryAllocator::delete()`.
        struct CountingRamAlloc {
            inner: SystemRamMemoryAllocator,
            alloc_count: Rc<std::cell::Cell<usize>>,
            delete_count: Rc<std::cell::Cell<usize>>,
        }
        impl MemoryAllocator for CountingRamAlloc {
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
                self.alloc_count.set(self.alloc_count.get() + 1);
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

        let sysmem2 = Sysmem::create(CreateArgs {
            eager_commit_non_cpu_gfx: Some(true),
            ..Default::default()
        })
        .expect("Sysmem::create");
        let alloc_count = Rc::new(std::cell::Cell::new(0));
        let delete_count = Rc::new(std::cell::Cell::new(0));
        {
            let mut s = sysmem2.borrow_mut();
            let counting: Rc<RefCell<dyn MemoryAllocator>> =
                Rc::new(RefCell::new(CountingRamAlloc {
                    inner: SystemRamMemoryAllocator::new(&*s),
                    alloc_count: Rc::clone(&alloc_count),
                    delete_count: Rc::clone(&delete_count),
                }));
            s.allocators.insert(HeapKey::new(sysmem_heap::HEAP_TYPE_SYSTEM_RAM, 0), counting);
            // Use a 0-worker pool so the submitted eager-commit batch stays queued deterministically
            // until `Sysmem::shutdown()` drains it (avoiding a race where real workers finish and
            // `PendingEagerCommit::finish()` moves the VMOs into `TrackedParentVmo` before
            // `coll2.sync().await` returns).
            s.vmo_zeroing_pool = Some(VmoZeroingPool::new_with_worker_count_for_testing(
                0, /*thread_role=*/ None,
            ));
        }
        let env2 = TestSysmem { sysmem: sysmem2 };
        let coll2 = env2.allocate_non_shared();
        coll2
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(fsysmem2::BufferCollectionConstraints {
                    min_buffer_count: Some(4),
                    usage: Some(fsysmem2::BufferUsage {
                        display: Some(fsysmem2::DISPLAY_USAGE_LAYER),
                        vulkan: Some(fsysmem2::VULKAN_IMAGE_USAGE_COLOR_ATTACHMENT),
                        ..Default::default()
                    }),
                    buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                        min_size_bytes: Some(page_size * 16),
                        ram_domain_supported: Some(true),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .unwrap();
        // Sync guarantees `SetConstraints` has been processed and raw VMOs were allocated and
        // submitted to `VmoZeroingPool` before we invoke `Sysmem::shutdown()`.
        coll2.sync().await.unwrap();
        assert_eq!(alloc_count.get(), 4);
        assert_eq!(delete_count.get(), 0);
        Sysmem::shutdown(&env2.sysmem);
        drop(coll2);
        // Yield so the executor drops any asynchronously aborted `old_scope` tasks (which runs
        // `PendingEagerCommitTask::drop()` -> `MemoryAllocator::delete()`).
        for _ in 0..100 {
            if delete_count.get() == 4 {
                break;
            }
            let mut yielded = false;
            std::future::poll_fn(|cx| {
                if yielded {
                    std::task::Poll::Ready(())
                } else {
                    yielded = true;
                    cx.waker().wake_by_ref();
                    std::task::Poll::Pending
                }
            })
            .await;
        }
        assert_eq!(delete_count.get(), 4);
    }

    #[fuchsia::test]
    async fn get_vmo_info_vmo_settings_to_check_distinguishes_write_combining() {
        let page_size = u64::from(zx::system_get_page_size());
        let sysmem = Sysmem::create(CreateArgs {
            eager_commit_non_cpu_gfx: Some(true),
            ..Default::default()
        })
        .expect("Sysmem::create");
        let env = TestSysmem { sysmem };
        let alloc = env.connect_v2();

        // Collection A: display + CPU -> Ram domain, Cached (`is_write_combining == false`).
        let coll_a = env.allocate_non_shared();
        coll_a
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(fsysmem2::BufferCollectionConstraints {
                    min_buffer_count: Some(1),
                    usage: Some(fsysmem2::BufferUsage {
                        display: Some(fsysmem2::DISPLAY_USAGE_LAYER),
                        cpu: Some(fsysmem2::CPU_USAGE_READ),
                        ..Default::default()
                    }),
                    buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                        min_size_bytes: Some(page_size),
                        ram_domain_supported: Some(true),
                        cpu_domain_supported: Some(true),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .unwrap();
        let bci_a = coll_a
            .wait_for_all_buffers_allocated()
            .await
            .unwrap()
            .unwrap()
            .buffer_collection_info
            .unwrap();
        let vmo_a = bci_a.buffers.unwrap().into_iter().next().unwrap().vmo.unwrap();

        // Collection B: display + Vulkan (cpu == 0) -> identical `SingleBufferSettings` (Ram
        // domain, same size), but `WriteCombining`.
        let coll_b = env.allocate_non_shared();
        coll_b
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(fsysmem2::BufferCollectionConstraints {
                    min_buffer_count: Some(1),
                    usage: Some(fsysmem2::BufferUsage {
                        display: Some(fsysmem2::DISPLAY_USAGE_LAYER),
                        vulkan: Some(fsysmem2::VULKAN_IMAGE_USAGE_COLOR_ATTACHMENT),
                        ..Default::default()
                    }),
                    buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                        min_size_bytes: Some(page_size),
                        ram_domain_supported: Some(true),
                        cpu_domain_supported: Some(true),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .unwrap();
        let bci_b = coll_b
            .wait_for_all_buffers_allocated()
            .await
            .unwrap()
            .unwrap()
            .buffer_collection_info
            .unwrap();
        assert_eq!(bci_a.settings, bci_b.settings);
        let vmo_b = bci_b.buffers.unwrap().into_iter().next().unwrap().vmo.unwrap();

        // Ensure collection B has `is_write_combining == true` even on pre-Zircon-slice kernels so
        // this test is deterministic across kernel versions.
        let b_koid = vmo_b.koid().unwrap();
        let b_entry = env.sysmem.borrow().find_vmo_koid(b_koid).unwrap();
        b_entry.collection.upgrade().unwrap().borrow_mut().set_is_write_combining_for_testing(true);

        // Comparing `vmo_a` against itself matches, while comparing `vmo_a` (Cached) against
        // `vmo_b` (WriteCombining) must return `vmo_settings_match == Some(false)`.
        let self_resp = alloc
            .get_vmo_info(fsysmem2::AllocatorGetVmoInfoRequest {
                vmo: Some(vmo_a.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap()),
                vmo_settings_to_check: Some(
                    vmo_a.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
                ),
                ..Default::default()
            })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(self_resp.vmo_settings_match, Some(true));

        let diff_resp = alloc
            .get_vmo_info(fsysmem2::AllocatorGetVmoInfoRequest {
                vmo: Some(vmo_a),
                vmo_settings_to_check: Some(vmo_b),
                ..Default::default()
            })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(diff_resp.vmo_settings_match, Some(false));
    }

    #[fuchsia::test]
    #[allow(deprecated)]
    async fn allocator_v1_and_v2_distinct_oplock_quota_buckets_and_shutdown() {
        let env = TestSysmem::new();
        // Per-allocator cap = 1, global cap = 4 so two distinct Allocator connections must NOT
        // evict each other's oplocks.
        env.sysmem.borrow_mut().oplock_registry = Rc::new(RefCell::new(OplockRegistry::new(1, 4)));

        async fn learn_raw_oplock_from_token(
            tok: fsysmem2::BufferCollectionTokenProxy,
            alloc_v2_for_bind: &fsysmem2::AllocatorProxy,
            expect_msg: &str,
        ) -> (fidl::endpoints::ClientEnd<fsysmem2::ConstraintsOplockMarker>, zx::EventPair)
        {
            let (op_c, op_s) = create_endpoints::<fsysmem2::ConstraintsOplockMarker>();
            tok.attach_speculative_oplock(
                fsysmem2::BufferCollectionTokenAttachSpeculativeOplockRequest {
                    oplock_request: Some(op_s),
                    ..Default::default()
                },
            )
            .unwrap();
            let (ep_c, ep_s) = zx::EventPair::create();
            tok.opt_in_to_constraints_oplock(fsysmem2::NodeOptInToConstraintsOplockRequest {
                server_end: Some(ep_s),
                ..Default::default()
            })
            .unwrap();
            tok.sync().await.unwrap();
            let (coll_c, coll_s) = create_endpoints::<fsysmem2::BufferCollectionMarker>();
            alloc_v2_for_bind
                .bind_shared_collection(fsysmem2::AllocatorBindSharedCollectionRequest {
                    token: Some(tok.into_client_end().unwrap()),
                    buffer_collection_request: Some(coll_s),
                    ..Default::default()
                })
                .unwrap();
            let coll = coll_c.into_proxy();
            coll.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(fsysmem2::BufferCollectionConstraints {
                    usage: Some(fsysmem2::BufferUsage {
                        cpu: Some(fsysmem2::CPU_USAGE_READ),
                        ..Default::default()
                    }),
                    min_buffer_count: Some(1),
                    buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
                        min_size_bytes: Some(4096),
                        cpu_domain_supported: Some(true),
                        ram_domain_supported: Some(true),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .unwrap();
            coll.wait_for_all_buffers_allocated().await.unwrap().expect(expect_msg);
            (op_c, ep_c)
        }

        // Helper to learn a minimal raw-buffer oplock on a V2 Allocator connection.
        async fn learn_v2_raw_oplock(
            alloc: &fsysmem2::AllocatorProxy,
        ) -> (fidl::endpoints::ClientEnd<fsysmem2::ConstraintsOplockMarker>, zx::EventPair)
        {
            let (tok_c, tok_s) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
            alloc
                .allocate_shared_collection(fsysmem2::AllocatorAllocateSharedCollectionRequest {
                    token_request: Some(tok_s),
                    ..Default::default()
                })
                .unwrap();
            learn_raw_oplock_from_token(tok_c.into_proxy(), alloc, "v2 alloc ok").await
        }

        // Helper to learn an oplock via a V1 Allocator connection (V1 token accepts V2
        // AttachSpeculativeOplock via CombinedBufferCollectionToken).
        async fn learn_v1_raw_oplock(
            alloc_v1: &fsysmem::AllocatorProxy,
            alloc_v2_for_bind: &fsysmem2::AllocatorProxy,
        ) -> (fidl::endpoints::ClientEnd<fsysmem2::ConstraintsOplockMarker>, zx::EventPair)
        {
            let (v1_tok_c, v1_tok_s) = create_endpoints::<fsysmem::BufferCollectionTokenMarker>();
            alloc_v1.allocate_shared_collection(v1_tok_s).unwrap();
            let v2_tok = fidl::endpoints::ClientEnd::<fsysmem2::BufferCollectionTokenMarker>::new(
                v1_tok_c.into_channel(),
            )
            .into_proxy();
            learn_raw_oplock_from_token(v2_tok, alloc_v2_for_bind, "v1 alloc ok").await
        }

        // Two V2 Allocator connections must receive distinct quota buckets.
        let v2_a = env.connect_v2();
        let v2_b = env.connect_v2();
        let (o_v2a, _p_v2a) = learn_v2_raw_oplock(&v2_a).await;
        let (o_v2b, _p_v2b) = learn_v2_raw_oplock(&v2_b).await;
        assert_eq!(
            o_v2a
                .channel()
                .wait_one(zx::Signals::CHANNEL_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST)
                .to_result(),
            Err(zx::Status::TIMED_OUT)
        );
        assert_eq!(
            o_v2b
                .channel()
                .wait_one(zx::Signals::CHANNEL_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST)
                .to_result(),
            Err(zx::Status::TIMED_OUT)
        );

        // Two V1 Allocator connections must ALSO receive distinct quota buckets.
        let v1_a = env.connect_v1();
        let v1_b = env.connect_v1();
        let (o_v1a, _p_v1a) = learn_v1_raw_oplock(&v1_a, &v2_a).await;
        let (o_v1b, _p_v1b) = learn_v1_raw_oplock(&v1_b, &v2_a).await;
        assert_eq!(
            o_v1a
                .channel()
                .wait_one(zx::Signals::CHANNEL_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST)
                .to_result(),
            Err(zx::Status::TIMED_OUT)
        );
        assert_eq!(
            o_v1b
                .channel()
                .wait_one(zx::Signals::CHANNEL_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST)
                .to_result(),
            Err(zx::Status::TIMED_OUT)
        );
        assert_eq!(env.sysmem.borrow().oplock_registry.borrow().active_oplock_count(), 4);

        // A V2 Allocator opened via ConnectToSysmem2Allocator inherits its parent V1 quota bucket,
        // so learning an oplock on it evicts o_v1a rather than creating a fresh bucket.
        let (v2_from_v1a_c, v2_from_v1a_s) =
            fidl::endpoints::create_proxy::<fsysmem2::AllocatorMarker>();
        v1_a.connect_to_sysmem2_allocator(v2_from_v1a_s).unwrap();
        let (o_v2_from_v1a, _p_v2_from_v1a) = learn_v2_raw_oplock(&v2_from_v1a_c).await;
        assert_eq!(
            o_v1a
                .channel()
                .wait_one(zx::Signals::CHANNEL_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST)
                .to_result(),
            Ok(zx::Signals::CHANNEL_PEER_CLOSED)
        );
        for ch in [o_v2a.channel(), o_v2b.channel(), o_v1b.channel(), o_v2_from_v1a.channel()] {
            assert_eq!(
                ch.wait_one(zx::Signals::CHANNEL_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST)
                    .to_result(),
                Err(zx::Status::TIMED_OUT)
            );
        }
        assert_eq!(env.sysmem.borrow().oplock_registry.borrow().active_oplock_count(), 4);

        // Sysmem::shutdown() must call OplockRegistry::shutdown() and close all oplocks.
        Sysmem::shutdown(&env.sysmem);
        for ch in [o_v2a.channel(), o_v2b.channel(), o_v1b.channel(), o_v2_from_v1a.channel()] {
            assert_eq!(
                ch.wait_one(zx::Signals::CHANNEL_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST)
                    .to_result(),
                Ok(zx::Signals::CHANNEL_PEER_CLOSED)
            );
        }
        assert_eq!(env.sysmem.borrow().oplock_registry.borrow().active_oplock_count(), 0);
        assert_eq!(env.sysmem.borrow().oplock_registry.borrow().active_koid_count(), 0);
    }
}
