// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::fuchsia::background::{BackgroundFlushTarget, spawn_volume_background_task};
use crate::fuchsia::errors::map_to_status;
use crate::fuchsia::file::FlushType;
use crate::fuchsia::memory_pressure::MemoryPressureMonitor;
use crate::fuchsia::node::{FxNode, OpenedNode, TryOpenResult};
use crate::fuchsia::paged_object_handle::PagerOwner;
use crate::fuchsia::pager::Pager;
use crate::fuchsia::volume::{
    DirtyCeiling, MemoryPressureConfig, filesystem_info_for_store, get_store_volume_data,
};
use crate::fuchsia::volumes_directory::VolumesDirectory;
use anyhow::{Context, Error, anyhow, bail, ensure};
use async_trait::async_trait;
use event_listener::Event;
use fidl_fuchsia_fxfs as ffxfs;
use fidl_fuchsia_io as fio;
use fs_inspect::{FsInspectVolume, VolumeData};
use fuchsia_async as fasync;
use fuchsia_async::epoch::Epoch;
use fuchsia_sync::Mutex;
use futures::StreamExt;
use futures::channel::oneshot;
use futures::future::{BoxFuture, Either, FutureExt, Shared, select};
use fxfs::drop_event::DropEvent;
use fxfs::errors::FxfsError;
use fxfs::filesystem::{MAX_FILE_SIZE, SyncOptions};
use fxfs::future_with_guard::FutureWithGuard;
use fxfs::log::{error, info, warn};
use fxfs::object_handle::INVALID_OBJECT_ID;
use fxfs::object_store::allocator::Reservation;
use fxfs::object_store::journal::ExtraJournalSpaceGuard;
use fxfs::object_store::object_manager::reserved_space_from_journal_usage;
use fxfs::object_store::object_record::{
    AttributeId, AttributeKey, ExtendedAttributeValue, ObjectItem, ObjectKey, ObjectKeyData,
    ObjectKind, ObjectValue, ProjectProperty,
};
use fxfs::object_store::transaction::{
    LockKey, LockKeys, Mutation, ObjectStoreMutation, Operation, Options, ReservationOptions,
    TRANSACTION_MAX_JOURNAL_USAGE, lock_keys,
};
use fxfs::object_store::{
    FSCRYPT_KEY_ID, HandleOptions, HandleOwner, MAX_XATTR_VALUE_SIZE, ObjectStore,
    RemoteStoreHooks, StoreObjectHandle, VOLUME_DATA_KEY_ID,
};
use fxfs::serialized_types::{ALLOCATED_SIZE_SPLIT_VERSION, Version};
use fxfs_trace::{TraceFutureExt, trace_future_args};
use mapping::fsverity::MAX_FSVERITY_METADATA_SIZE;
use node_cache::{NodeGetResult, PurgingTarget, RemoteNodeCache, RemoteNodePlaceholder, RemoteVmo};
use refaults_vmo::PageFaultCounter;
use rustc_hash::{FxHashMap, FxHashSet};
use std::fmt;
use std::future::Future;
use std::pin::pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use transaction_fifo::{
    FIFO_CLOSED_SIGNAL, FIFO_READABLE_SIGNAL, FifoReader, HEADER_SIZE, ReadBatch,
    TRANSACTION_METADATA_MAX_AMOUNT, WireCommand, WireTransaction, WireTransactionFlags,
};
use vfs::execution_scope::{ActiveGuard, ExecutionScope};

mod flush;
mod node_cache;
#[cfg(test)]
pub(crate) mod tests;

enum ReservedNode<'a> {
    Vmo(OpenedNode<RemoteVmo>),
    Placeholder(RemoteNodePlaceholder<'a>),
}

pub type UnmountFn = Box<dyn FnOnce() -> BoxFuture<'static, Result<(), Error>> + Send>;

static_assertions::const_assert_eq!(MAX_XATTR_VALUE_SIZE, ffxfs::MAX_ATTRIBUTE_VALUE_SIZE as usize);
static_assertions::const_assert!(
    fxfs_crypto::MAX_SYMLINK_LEN <= ffxfs::MAX_ATTRIBUTE_VALUE_SIZE as usize
);

/// Maximum number of object IDs leased to a remote volume at once (across active leases and
/// in-flight `AllocateObjectIds` RPCs).
const MAX_OUTSTANDING_LEASED_IDS: usize = 4096;
static_assertions::const_assert!(
    MAX_OUTSTANDING_LEASED_IDS >= ffxfs::MAX_ALLOCATE_OBJECT_IDS as usize
);

#[derive(Default)]
struct ObjectIdLeaseState {
    closed: bool,
    leased_object_ids: FxHashSet<u64>,
    in_flight_object_id_allocations: usize,
}

pub(crate) const DEFAULT_FIFO_CAPACITY_SLOTS: u32 = 32;
const FIFO_SLOT_SIZE: usize = 4096;
const DEFAULT_INITIAL_METADATA_CREDITS: u64 =
    (DEFAULT_FIFO_CAPACITY_SLOTS as u64) * TRANSACTION_METADATA_MAX_AMOUNT;

/// Minimum on-disk object-store version required to mount a writable remote volume over the
/// transaction FIFO (`ALLOCATED_SIZE_SPLIT_VERSION`, which separates server-owned
/// `AllocatedSize` and `GraveyardTrimEntry` keys from client-owned metadata mutations).
pub(crate) const REMOTE_VOLUME_SUPPORT_MINIMUM_VERSION: Version = ALLOCATED_SIZE_SPLIT_VERSION;
const MAX_PINNED_SUPERSEDED_LAYERS: usize = 32;
static_assertions::const_assert!(FIFO_SLOT_SIZE <= fxfs::filesystem::MIN_BLOCK_SIZE.get() as usize);

macro_rules! integrity_err {
    ($seq:expr, $($arg:tt)+) => {
        anyhow!(FxfsError::IntegrityError)
            .context(format!("seq {}: {}", $seq, format_args!($($arg)+)))
    };
}

/// Allocator reservations and async serialization guard for draining FIFO batches.
///
/// Held across `transaction.commit().await` so at most one [`ReadBatch`] is in flight at a time.
struct DrainReservations {
    borrow_reservation: Reservation,
    target_borrow_reservation: u64,
    credit_reservation: Reservation,
    target_credits: u64,
}

impl DrainReservations {
    fn needs_replenishment(&self) -> bool {
        self.credit_reservation.amount() < self.target_credits
            || self.borrow_reservation.amount() < self.target_borrow_reservation
    }
}

/// Controls how [`FxRemoteVolume::drain_fifo`] handles closing state and post-drain teardown.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DrainMode {
    /// Background FIFO consumer loop; stops cleanly once `closing` is set or the FIFO is closed.
    Consumer,
    /// Synchronous RPC barrier (`drain_all_pending`); drains all currently pending entries and
    /// returns `Err(zx::Status::BAD_STATE)` if the FIFO is closed.
    Barrier,
    /// Per-object RPC barrier (`drain_for_object`); drains currently pending entries if at least
    /// one queued command touches the target object, failing with `Err(zx::Status::BAD_STATE)` if
    /// the FIFO is closed.
    ForObject(u64),
    /// Teardown drain (`stop_consumer_and_drain_inner`); drains all currently pending entries in
    /// a single batch and closes the FIFO, failing with `Err(zx::Status::BAD_STATE)` if the peer
    /// enqueued new entries concurrently during close.
    Close,
}

/// Returns any secondary `object_id` referenced by `item` (e.g. a directory child target or
/// graveyard target object ID).
pub(super) fn item_referenced_object_id(item: &ObjectItem) -> Option<u64> {
    match &item.key.data {
        ObjectKeyData::Child { .. }
        | ObjectKeyData::CasefoldChild { .. }
        | ObjectKeyData::LegacyCasefoldChild(_)
        | ObjectKeyData::EncryptedChild(_)
        | ObjectKeyData::EncryptedCasefoldChild(_) => match &item.value {
            ObjectValue::Child(child) => Some(child.object_id),
            _ => None,
        },
        ObjectKeyData::GraveyardEntry { object_id }
        | ObjectKeyData::GraveyardAttributeEntry { object_id, .. }
        | ObjectKeyData::GraveyardTrimEntry { object_id } => Some(*object_id),
        ObjectKeyData::Object
        | ObjectKeyData::Keys
        | ObjectKeyData::Attribute(..)
        | ObjectKeyData::Project { .. }
        | ObjectKeyData::ExtendedAttribute { .. }
        | ObjectKeyData::PosixOwner { .. }
        | ObjectKeyData::AllocatedSize => None,
    }
}

/// Returns `true` if `cmd` directly mutates, links, or purges `object_id`.
fn command_touches_object(cmd: &WireCommand, object_id: u64) -> bool {
    match cmd {
        WireCommand::Purge { object_id: oid, .. } => *oid == object_id,
        WireCommand::Transaction(tx) => tx.mutations.iter().any(|mutation| match mutation {
            Mutation::ObjectStore(ObjectStoreMutation { item, .. }) => {
                item.key.object_id == object_id
                    || item_referenced_object_id(item) == Some(object_id)
            }
            _ => false,
        }),
    }
}

enum SyncTarget {
    CachedFile(OpenedNode<RemoteVmo>),
    Directory,
    Other,
}

/// Server/client `EventPair` pair tracking client leases on an active persistent layer.
///
/// Retains `client_lease` while the layer is active so repeated layer snapshots can hand out
/// duplicates via `duplicate_handle()` (Zircon cannot mint a client peer from
/// `server_lease`). Dropped once the layer is superseded so `server_lease` observes
/// `EVENTPAIR_PEER_CLOSED` when all client duplicates are gone.
struct LayerLease {
    server_lease: zx::EventPair,
    client_lease: zx::EventPair,
}

impl LayerLease {
    fn new() -> Self {
        let (server_lease, client_lease) = zx::EventPair::create();
        Self { server_lease, client_lease }
    }
}

/// Synchronous FIFO reader and `WatchLayers` hanging-get state.
struct FifoState {
    reader: FifoReader<WireCommand>,
    pending_layer_set: Option<ffxfs::LayerSet>,
    layer_watcher: Option<ffxfs::RemoteVolumeWatchLayersResponder>,
    /// Leases for active persistent layer VMOs handed out to the client, keyed by `object_id`.
    layer_leases: FxHashMap<u64, LayerLease>,
    /// Number of superseded layers currently awaiting lease drop in `layer_reap_scope`.
    pinned_superseded_layers: usize,
}

fn is_quota_usage_key(data: &ObjectKeyData) -> bool {
    matches!(
        data,
        ObjectKeyData::PosixOwner { .. }
            | ObjectKeyData::Project { property: ProjectProperty::Usage, .. }
    )
}

async fn object_has_fscrypt_key(store: &ObjectStore, object_id: u64) -> Result<bool, Error> {
    Ok(matches!(
        store.tree().find_value(&ObjectKey::keys(object_id)).await?,
        Some(ObjectValue::Keys(keys)) if keys.get(FSCRYPT_KEY_ID).is_some()
    ))
}

/// `FxRemoteVolume` manages a remotely served Fxfs volume for in-process co-location (e.g.
/// Starnix). It handles the `fuchsia.fxfs.RemoteVolume` FIDL interface and coordinates with the
/// remote client over a shared memory Transaction FIFO.
pub struct FxRemoteVolume {
    parent: Weak<VolumesDirectory>,
    weak_self: Weak<Self>,
    store: Arc<ObjectStore>,
    pager_scope: ExecutionScope,
    pager: Pager,
    executor: fasync::EHandle,
    fs_id: u64,
    name: String,
    background_task: Mutex<Option<(fasync::Task<()>, oneshot::Sender<()>)>>,
    page_fault_counter: Arc<PageFaultCounter>,
    pager_dirty_byte_count: AtomicU64,
    dirty_ceiling: DirtyCeiling,
    terminate_storage_task: Mutex<Option<Shared<fasync::Task<()>>>>,
    unmount_fn: Mutex<Option<UnmountFn>>,
    scope: fasync::Scope,
    request_scope: fasync::Scope,
    consumer_scope: fasync::Scope,
    layer_reap_scope: fasync::Scope,
    consumer_wake: DropEvent,
    drain_task: Mutex<Option<Shared<fasync::Task<Result<(), zx::Status>>>>>,
    drain_state: futures::lock::Mutex<DrainReservations>,
    needs_credit_replenishment: AtomicBool,
    state: Mutex<FifoState>,
    node_cache: RemoteNodeCache,
    closing: AtomicBool,
    object_id_leases: Mutex<ObjectIdLeaseState>,
    verity_transition_event: Event,
    extra_journal_space: Mutex<Option<ExtraJournalSpaceGuard>>,
}

impl fmt::Debug for FxRemoteVolume {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (capacity_slots, closed) = {
            let state = self.state.lock();
            (state.reader.capacity_slots(), state.reader.is_closed())
        };
        f.debug_struct("FxRemoteVolume")
            .field("store_object_id", &self.store.store_object_id())
            .field("fifo_capacity_slots", &capacity_slots)
            .field("closed", &closed)
            .field("closing", &self.closing.load(Ordering::Relaxed))
            .finish()
    }
}

#[fxfs_trace::trace]
impl FxRemoteVolume {
    fn store_handle(&self, object_id: u64) -> StoreObjectHandle<ObjectStore> {
        StoreObjectHandle::new(
            self.store.clone(),
            object_id,
            HandleOptions::default(),
            /* trace: */ false,
        )
    }

    pub(super) fn new_for_mount(
        parent: Weak<VolumesDirectory>,
        store: Arc<ObjectStore>,
        fs_id: u64,
        name: String,
        page_fault_counter: Arc<PageFaultCounter>,
        memory_pressure_config: MemoryPressureConfig,
        unmount_fn: Option<UnmountFn>,
    ) -> Result<Arc<Self>, Error> {
        Self::new_inner(
            parent,
            store,
            fs_id,
            name,
            page_fault_counter,
            memory_pressure_config,
            unmount_fn,
            DEFAULT_FIFO_CAPACITY_SLOTS,
            DEFAULT_INITIAL_METADATA_CREDITS,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn new_inner(
        parent: Weak<VolumesDirectory>,
        store: Arc<ObjectStore>,
        fs_id: u64,
        name: String,
        page_fault_counter: Arc<PageFaultCounter>,
        memory_pressure_config: MemoryPressureConfig,
        unmount_fn: Option<UnmountFn>,
        capacity_slots: u32,
        initial_metadata_credits: u64,
    ) -> Result<Arc<Self>, Error> {
        let vmo_size = HEADER_SIZE as u64 + (capacity_slots as u64) * (FIFO_SLOT_SIZE as u64);
        let vmo = zx::Vmo::create(vmo_size)?;
        let reader = FifoReader::<WireCommand>::new(vmo, capacity_slots)?;
        ensure!(store.store_info().is_some(), FxfsError::Unavailable);
        let read_only = store.filesystem().options().read_only;
        ensure!(
            read_only
                || store.tree().get_earliest_version() >= REMOTE_VOLUME_SUPPORT_MINIMUM_VERSION,
            FxfsError::Unavailable
        );

        let (target_borrow_reservation, target_credits, extra_journal_space) = if read_only {
            (0, 0, None)
        } else {
            // Target enough headroom across `C` nominal `BORROW_METADATA` slots plus one
            // `TRANSACTION_METADATA_MAX_AMOUNT` hold (`apply_wire_transaction` falls back to
            // `ReservationOptions::Borrowed` if many small mutations exceed nominal overhead).
            let prior_slots_space = (capacity_slots.saturating_sub(1) as u64)
                * reserved_space_from_journal_usage(TRANSACTION_MAX_JOURNAL_USAGE);
            // TODO(https://fxbug.dev/599438011): Support mounting writable remote volumes when
            // extra journal space is short (for full-disk recovery).
            let extra_journal_space =
                store.filesystem().ensure_local().journal().reserve_extra_journal_space(
                    (capacity_slots as u64) * TRANSACTION_MAX_JOURNAL_USAGE,
                )?;
            (
                prior_slots_space + TRANSACTION_METADATA_MAX_AMOUNT,
                initial_metadata_credits,
                Some(extra_journal_space),
            )
        };

        let allocator = store.filesystem().ensure_local().allocator();
        let borrow_reservation = allocator.clone().reserve_with(None, |_| 0);
        let credit_reservation = allocator.reserve_with(Some(store.store_object_id()), |_| 0);

        let pager_scope = ExecutionScope::new();
        let pager = Pager::new(pager_scope.clone())?;
        let node_cache = RemoteNodeCache::new(store.clone());

        let this = Arc::new_cyclic(|weak| Self {
            parent,
            weak_self: weak.clone(),
            store,
            pager,
            pager_scope,
            executor: fasync::EHandle::local(),
            fs_id,
            name,
            background_task: Mutex::new(None),
            page_fault_counter,
            pager_dirty_byte_count: AtomicU64::new(0),
            dirty_ceiling: DirtyCeiling::new(memory_pressure_config.mem_normal.dirty_bytes_limit),
            terminate_storage_task: Mutex::new(None),
            unmount_fn: Mutex::new(unmount_fn),
            scope: fasync::Scope::new_with_name("fxfs-remote-vol"),
            request_scope: fasync::Scope::new_with_name("fxfs-remote-vol-requests"),
            consumer_scope: fasync::Scope::new_with_name("fxfs-remote-vol-consumer"),
            layer_reap_scope: fasync::Scope::new_with_name("fxfs-remote-vol-layer-reap"),
            consumer_wake: DropEvent::new(),
            drain_task: Mutex::new(None),
            drain_state: futures::lock::Mutex::new(DrainReservations {
                borrow_reservation,
                target_borrow_reservation,
                credit_reservation,
                target_credits,
            }),
            needs_credit_replenishment: AtomicBool::new(false),
            state: Mutex::new(FifoState {
                reader,
                pending_layer_set: None,
                layer_watcher: None,
                layer_leases: FxHashMap::default(),
                pinned_superseded_layers: 0,
            }),
            node_cache,
            closing: AtomicBool::new(false),
            object_id_leases: Mutex::new(ObjectIdLeaseState::default()),
            verity_transition_event: Event::new(),
            extra_journal_space: Mutex::new(extra_journal_space),
        });

        {
            let mut drain = this.drain_state.try_lock().unwrap();
            this.replenish_credits_locked(&mut drain)
                .context("Failed to replenish initial FIFO credits")?;
            info!(
                store_id = this.store.store_object_id(),
                capacity_slots,
                target_borrow_reservation,
                target_credits,
                borrow_reserved = drain.borrow_reservation.amount(),
                credits_reserved = drain.credit_reservation.amount();
                "Initialized remote volume FIFO"
            );
        }

        this.store
            .set_remote_store_hooks(Some(Arc::downgrade(&this) as Weak<dyn RemoteStoreHooks>));
        Ok(this)
    }

    pub fn new(store: Arc<ObjectStore>, unmount_fn: Option<UnmountFn>) -> Result<Arc<Self>, Error> {
        Self::new_for_mount(
            Weak::new(),
            store,
            zx::Event::create().koid()?.raw_koid(),
            "remote".to_string(),
            Arc::new(PageFaultCounter::new()?),
            MemoryPressureConfig::default(),
            unmount_fn,
        )
    }

    #[cfg(test)]
    fn new_with_fifo(
        store: Arc<ObjectStore>,
        unmount_fn: Option<UnmountFn>,
        capacity_slots: u32,
        initial_metadata_credits: u64,
    ) -> Result<Arc<Self>, Error> {
        Self::new_inner(
            Weak::new(),
            store,
            zx::Event::create().koid()?.raw_koid(),
            "remote".to_string(),
            Arc::new(PageFaultCounter::new()?),
            MemoryPressureConfig::default(),
            unmount_fn,
            capacity_slots,
            initial_metadata_credits,
        )
    }

    pub fn store(&self) -> &Arc<ObjectStore> {
        &self.store
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn id(&self) -> u64 {
        self.fs_id
    }

    /// Reports the filesystem info, but if the volume has a space limit applied then the space
    /// available and space used are reported based on the volume instead.
    pub fn filesystem_info_for_volume(&self) -> fio::FilesystemInfo {
        filesystem_info_for_store(&self.store, self.id())
    }

    pub fn pager(&self) -> &Pager {
        &self.pager
    }

    pub fn pager_scope(&self) -> &ExecutionScope {
        &self.pager_scope
    }

    pub fn page_fault_counter(&self) -> &Arc<PageFaultCounter> {
        &self.page_fault_counter
    }

    pub(super) fn notify_verity_transition(&self) {
        self.verity_transition_event.notify(usize::MAX);
    }

    async fn wait_for_verity_transition(&self, vmo: Arc<RemoteVmo>) {
        let listener = self.verity_transition_event.listen();
        let still_transitioning = !self.node_cache.is_purging(vmo.object_id())
            && vmo.is_verity_transition()
            && self.node_cache.is_cached(vmo.as_ref());
        drop(vmo);
        if still_transitioning {
            listener.await;
        }
    }

    async fn reserve_node_waiting_for_verity(
        &self,
        object_id: u64,
    ) -> Result<ReservedNode<'_>, zx::Status> {
        loop {
            match self.node_cache.get_or_reserve(object_id).await? {
                NodeGetResult::Vmo(vmo) => return Ok(ReservedNode::Vmo(vmo)),
                NodeGetResult::Placeholder(placeholder) => {
                    return Ok(ReservedNode::Placeholder(placeholder));
                }
                NodeGetResult::VerityTransition(vmo) => {
                    self.wait_for_verity_transition(vmo).await;
                }
            }
        }
    }

    /// Spawns a short-term task for this remote volume with a guard that delays storage
    /// termination until completion.
    pub fn spawn(&self, task: impl Future<Output = ()> + Send + 'static) {
        if let Some(guard) = self.pager_scope.try_active_guard() {
            self.executor.spawn_detached(FutureWithGuard::new(guard, task));
        }
    }

    /// Reports that `byte_count` bytes are about to be dirtied in a pager-backed VMO.
    pub fn report_pager_dirty(
        self: Arc<Self>,
        byte_count: u64,
        mark_dirty: impl FnOnce() + Send + 'static,
    ) {
        let this = self.clone();
        let callback = move || {
            let prev = this.pager_dirty_byte_count.fetch_add(byte_count, Ordering::Relaxed);
            mark_dirty();
            fxfs_trace::counter!("dirty-bytes", 0, this.name => prev.saturating_add(byte_count));
            this.dirty_ceiling.maybe_request_flush(&this.parent);
        };
        if let Some(parent) = self.parent.upgrade() {
            parent.report_pager_dirty(byte_count, &self.pager_scope, &self.executor, callback);
        } else {
            callback();
        }
    }

    /// Returns the number of dirty pager bytes currently tracked for this volume.
    pub(crate) fn pager_dirty_bytes(&self) -> u64 {
        self.pager_dirty_byte_count.load(Ordering::Relaxed)
    }

    /// Latches a background dirty-flush request on this volume. Called by `VolumesDirectory` when
    /// global dirty bytes cross the soft ceiling.
    pub(crate) fn request_dirty_flush(&self) {
        self.dirty_ceiling.request_flush();
    }

    /// Reports that `byte_count` bytes have been cleaned in a pager-backed VMO.
    pub fn report_pager_clean(&self, byte_count: u64) {
        if let Some(parent) = self.parent.upgrade() {
            parent.report_pager_clean(byte_count);
        }
        let prev = self
            .pager_dirty_byte_count
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
                Some(cur.saturating_sub(byte_count))
            })
            .unwrap_or_else(|prev| prev);
        // TODO(https://fxbug.dev/452935329): Turn this into a real assert.
        debug_assert!(prev >= byte_count, "Underflowed remote volume dirty bytes.");
        fxfs_trace::counter!("dirty-bytes", 0, self.name => prev.saturating_sub(byte_count));
    }

    pub fn start_background_task(
        self: &Arc<Self>,
        config: MemoryPressureConfig,
        mem_monitor: Option<&MemoryPressureMonitor>,
    ) {
        let mut background_task = self.background_task.lock();
        if background_task.is_none() {
            *background_task =
                Some(spawn_volume_background_task(self.clone(), config, mem_monitor));
        }
    }

    #[trace]
    pub async fn flush_all_files(&self, flush_type: FlushType) {
        self.node_cache.flush_all(flush_type).await;
        if flush_type != FlushType::LastChance {
            self.try_replenish_credits().await;
        }
    }

    #[trace]
    pub async fn minimize_memory(&self) {
        self.node_cache.minimize_memory().await;
    }

    /// Flushes cached remote VMOs with the most dirty bytes first until global dirty bytes drop to
    /// `drain_target` or no dirty VMOs remain on this volume.
    #[trace]
    async fn flush_top_dirty_files(&self, drain_target: u64) {
        let Some(parent) = self.parent.upgrade() else {
            return;
        };
        if parent.pager_dirty_bytes() <= drain_target {
            return;
        }
        let mut nodes: Vec<_> = self
            .node_cache
            .open_cached_vmos()
            .into_iter()
            .filter_map(|node| {
                let dirty = node.paged_handle()?.dirty_bytes();
                (dirty > 0).then_some((dirty, node))
            })
            .collect();
        nodes.sort_unstable_by_key(|(dirty, _)| std::cmp::Reverse(*dirty));

        for (_, node) in nodes {
            if parent.pager_dirty_bytes() <= drain_target {
                break;
            }
            if let Some(handle) = node.paged_handle()
                && let Err(e) = handle.minimize_memory().await
            {
                warn!(
                    store_id = self.store.store_object_id(),
                    oid = node.object_id(),
                    error:? = e;
                    "Failed to flush dirty remote VMO",
                );
            }
        }
    }

    pub fn clear_caches(&self) {
        self.store.clear_caches();
    }

    pub(super) async fn terminate_storage(self: &Arc<Self>) {
        let task = {
            let mut guard = self.terminate_storage_task.lock();
            guard
                .get_or_insert_with(|| {
                    let this = self.clone();
                    fasync::Task::spawn(async move { this.terminate_storage_inner().await })
                        .shared()
                })
                .clone()
        };
        task.await;
    }

    async fn terminate_storage_inner(&self) {
        let task = std::mem::replace(&mut *self.background_task.lock(), None);
        if let Some((task, terminate)) = task {
            let _ = terminate.send(());
            task.await;
        }

        // Shutdown `pager_scope` (distinct from `self.scope` so `Close` can finish replying), wait
        // for any in-flight pager/storage tasks, and then break cached VMO zero-children cycles so
        // no concurrent `get_child_vmo` can re-arm a watch after cache teardown.
        self.pager_scope.shutdown();
        self.pager_scope.wait().await;
        self.node_cache.terminate();
        self.release_object_id_leases();

        Epoch::global().barrier().await;

        if self.store.filesystem().options().read_only {
            if self.store.is_unlocked() {
                self.store.lock_read_only();
            }
            return;
        }

        self.flush_all_files(FlushType::LastChance).await;
        // Wait for any in-flight flush to finish after detaching hooks so no new reap tasks can be
        // spawned, then drain deferred reap tasks before flushing the graveyard so superseded
        // layers are tombstoned during unmount.
        self.closing.store(true, Ordering::Release);
        self.consumer_wake.notify(usize::MAX);
        self.store.set_remote_store_hooks(None);
        let fs = self.store.filesystem();
        let _flush_guard = fs
            .ensure_local()
            .lock_manager()
            .read_lock(lock_keys![LockKey::flush(self.store.store_object_id())])
            .await;
        drop(_flush_guard);
        self.layer_reap_scope.on_no_tasks().await;
        let extra_journal_space = self.extra_journal_space.lock().take();
        drop(extra_journal_space);
        self.store.filesystem().ensure_local().graveyard().flush().await;
        if self.store.crypt().is_some() {
            if let Err(e) = self.store.lock().await {
                warn!(error:? = e; "Locking store error");
            }
        }
        let sync_status = self
            .store
            .filesystem()
            .sync(SyncOptions { flush_device: true, ..Default::default() })
            .await;
        if let Err(e) = sync_status {
            error!(error:? = e; "Failed to sync filesystem; data may be lost");
        }
    }

    /// Builds [`ffxfs::VolumeInfo`] for this volume, duplicating the shared FIFO VMO with
    /// `ZX_RIGHT_SET_PROPERTY` stripped so an untrusted peer cannot resize or alter VMO properties.
    pub(crate) fn volume_info(&self) -> Result<ffxfs::VolumeInfo, Error> {
        let rights = zx::Rights::BASIC
            | zx::Rights::READ
            | zx::Rights::WRITE
            | zx::Rights::MAP
            | zx::Rights::GET_PROPERTY
            | zx::Rights::SIGNAL;
        let (fifo, fifo_capacity_slots) = {
            let state = self.state.lock();
            let fifo =
                state.reader.vmo().duplicate_handle(rights).map_err(|_| FxfsError::Internal)?;
            (fifo, state.reader.capacity_slots())
        };
        Ok(ffxfs::VolumeInfo {
            store_object_id: self.store.store_object_id(),
            root_directory_object_id: self.store.root_directory_object_id(),
            graveyard_directory_object_id: self.store.graveyard_directory_object_id(),
            block_size: self.store.filesystem().block_size().get(),
            fifo,
            fifo_capacity_slots,
        })
    }

    #[cfg(test)]
    pub(super) async fn pin_object_for_test(&self, object_id: u64) -> impl Send + '_ {
        self.node_cache.get_or_reserve(object_id).await.unwrap()
    }

    #[cfg(test)]
    pub(super) fn has_placeholder_waiter_for_test(&self, object_id: u64) -> bool {
        self.node_cache.has_placeholder_waiter(object_id)
    }

    fn is_closed(&self) -> bool {
        self.state.lock().reader.is_closed()
    }

    fn close_fifo_locked(&self, drain: &mut DrainReservations) {
        // Close the lease table before `state.reader.close()` signals `FIFO_CLOSED_SIGNAL` so any
        // `AllocateObjectIds` call made after observing the closed signal sees `leases.closed`.
        self.release_object_id_leases();
        let layer_watcher = {
            let mut state = self.state.lock();
            state.reader.close();
            state.pending_layer_set = None;
            state.layer_leases.clear();
            state.layer_watcher.take()
        };
        self.consumer_wake.notify(usize::MAX);
        for res in [&drain.borrow_reservation, &drain.credit_reservation] {
            let amount = res.amount();
            if amount > 0 {
                res.give_back(amount);
            }
        }
        self.needs_credit_replenishment.store(false, Ordering::Release);
        if let Some(layer_watcher) = layer_watcher {
            let _ = layer_watcher.send(Err(zx::Status::BAD_STATE.into_raw()));
        }
    }

    async fn close_fifo(&self) {
        let mut drain = self.drain_state.lock().await;
        self.close_fifo_locked(&mut drain);
    }

    pub fn serve(self: &Arc<Self>, stream: ffxfs::RemoteVolumeRequestStream) {
        let consumer_this = self.clone();
        self.consumer_scope.spawn(async move {
            consumer_this.fifo_consumer_loop().await;
        });
        let request_this = self.clone();
        self.scope.spawn(async move {
            request_this.handle_requests(stream).await;
        });
    }

    fn shutdown(&self) {
        self.closing.store(true, Ordering::Release);
        self.consumer_wake.notify(usize::MAX);
        let _ = self.scope.to_handle().cancel();
    }

    pub async fn wait(&self) {
        self.scope.on_no_tasks().await;
        self.request_scope.on_no_tasks().await;
        self.consumer_scope.on_no_tasks().await;
        let drain_task = self.drain_task.lock().clone();
        if let Some(drain_task) = drain_task {
            let _ = drain_task.await;
        }
        let terminate_storage_task = self.terminate_storage_task.lock().clone();
        if let Some(task) = terminate_storage_task {
            task.await;
        }
        self.layer_reap_scope.on_no_tasks().await;
    }

    /// Cleanly terminates the remote volume without aborting in-flight RPCs mid-drain:
    /// 1. Marks `closing` and cancels `self.scope` (`handle_requests`) so no new RPCs start and
    ///    any `Close` awaiting `VolumesDirectory` unmounting cannot deadlock with `unmount` /
    ///    `terminate`.
    /// 2. Awaits in-flight stateless RPC tasks on `self.request_scope` so any active
    ///    `ReadBatch` completes `commit_batch` cleanly.
    /// 3. Stops the consumer loop, drains remaining FIFO commands, and closes the FIFO.
    /// 4. Terminates storage (stops background task, shuts down `pager_scope`, terminates cached
    ///    VMO zero-children watchers, flushes dirty VMOs, locks encrypted stores, and syncs).
    #[trace]
    pub async fn terminate(self: &Arc<Self>) {
        self.shutdown();
        self.scope.on_no_tasks().await;
        self.request_scope.on_no_tasks().await;
        let _ = self.stop_consumer_and_drain().await;
        self.terminate_storage().await;
    }

    /// Stops the background FIFO consumer task, drains and commits any remaining valid FIFO
    /// transactions, and marks the FIFO closed (`FIFO_CLOSED_SIGNAL`).
    ///
    /// Runs at most once across concurrent `Close`, channel EOF, `unmount`, or `terminate` calls,
    /// and executes outside `self.scope` so cancelling `self.scope` never aborts an in-flight
    /// batch mid-commit.
    #[trace]
    async fn stop_consumer_and_drain(self: &Arc<Self>) -> Result<(), zx::Status> {
        let task = {
            let mut guard = self.drain_task.lock();
            guard
                .get_or_insert_with(|| {
                    let this = self.clone();
                    fasync::Task::spawn(async move { this.stop_consumer_and_drain_inner().await })
                        .shared()
                })
                .clone()
        };
        task.await
    }

    async fn stop_consumer_and_drain_inner(&self) -> Result<(), zx::Status> {
        let _detach_store_hooks = scopeguard::guard((), |()| {
            self.store.set_remote_store_hooks(None);
        });
        // `Ordering::Release` pairs with `Ordering::Acquire` loads in `fifo_consumer_loop` before
        // notifying `consumer_wake`.
        self.closing.store(true, Ordering::Release);
        self.consumer_wake.notify(usize::MAX);
        self.consumer_scope.on_no_tasks().await;

        self.drain_fifo(DrainMode::Close).await
    }

    fn replenish_credits_locked(&self, drain: &mut DrainReservations) -> Result<(), Error> {
        let fs = self.store.filesystem();
        if fs.options().read_only {
            return Ok(());
        }
        let allocator = fs.ensure_local().allocator();

        // Publish `true` before attempting allocator reservation so a concurrent
        // `did_tombstone_object` freeing space after a failed reserve cannot miss it.
        if drain.needs_replenishment() {
            self.needs_credit_replenishment.store(true, Ordering::SeqCst);
        }

        // Funded commits transfer consumed metadata space out of `credit_reservation` into
        // `ObjectManager::metadata_reservation`; refill it before `borrow_reservation` so funded
        // FIFO writes unblock as soon as space is available.
        let credit_needed = drain.target_credits.saturating_sub(drain.credit_reservation.amount());
        if credit_needed > 0 {
            let res = allocator
                .clone()
                .reserve_with(Some(self.store.store_object_id()), |avail| avail.min(credit_needed));
            let amount = res.amount();
            if amount > 0 {
                drain.credit_reservation.add(res.forget());
                self.state.lock().reader.add_available_metadata_space(amount)?;
            }
        }

        let borrow_needed =
            drain.target_borrow_reservation.saturating_sub(drain.borrow_reservation.amount());
        if borrow_needed > 0 {
            let res = allocator.reserve_with(None, |avail| avail.min(borrow_needed));
            if res.amount() > 0 {
                drain.borrow_reservation.add(res.forget());
            }
        }
        self.needs_credit_replenishment.store(drain.needs_replenishment(), Ordering::Release);
        Ok(())
    }

    /// Opportunistically tops up FIFO metadata credits and borrowed-metadata headroom after
    /// server-side operations (`Truncate`, `Sync`, `flush_all_files`) that may have freed
    /// allocator space while the client was blocked on `FifoError::NoSpace`.
    ///
    /// No-ops if the volume is closing/closed or reservations are already at target; closes the
    /// FIFO if updating shared-memory credits fails (e.g. peer tampering).
    async fn try_replenish_credits(&self) {
        if !self.needs_credit_replenishment.load(Ordering::SeqCst) {
            return;
        }
        let mut drain = self.drain_state.lock().await;
        if self.closing.load(Ordering::Acquire) || self.is_closed() || !drain.needs_replenishment()
        {
            self.needs_credit_replenishment.store(false, Ordering::Release);
            return;
        }
        if let Err(e) = self.replenish_credits_locked(&mut drain) {
            error!(
                e:?,
                store_id = self.store.store_object_id();
                "replenish_credits_locked failed; closing FIFO"
            );
            self.close_fifo_locked(&mut drain);
        }
    }

    // TODO(https://fxbug.dev/581829884): Add full semantic validation for FIFO mutations. Planned
    // checks include:
    //  - Non-growth of borrowed metadata (`BORROW_METADATA`) and bounded metadata credit
    //    accounting.
    //  - Object ID ordering, leased-ID consumption, POSIX mode, and reserved-store-object guards.
    //  - `ObjectKind`, `project_id`, and `AttributeId::DATA` state transition invariants.
    //  - Extended attribute and `NonInlineSymlink` creation/tombstone lifecycles.
    //  - Encryption key validation (wrapping key IDs, `Lblk32`/`Lblk64` invariants) and
    //    graveyard/tombstone isolation plus root-directory quota key scoping.
    async fn apply_wire_transaction(
        &self,
        drain: &mut DrainReservations,
        seq: u16,
        tx: WireTransaction,
    ) -> Result<(), Error> {
        let fs = self.store.filesystem();
        ensure!(
            tx.flags.difference(WireTransactionFlags::all()).is_empty(),
            integrity_err!(seq, "unknown WireTransactionFlags {:?}", tx.flags)
        );
        ensure!(!tx.mutations.is_empty(), integrity_err!(seq, "empty WireTransaction"));
        for mutation in &tx.mutations {
            ensure!(
                mutation.accept_from_remote_volume(),
                integrity_err!(seq, "mutation rejected by accept_from_remote_volume")
            );
        }
        if let Some(target) = self.node_cache.first_purging_mutation(
            tx.mutations.iter().flat_map(|m| {
                let Mutation::ObjectStore(ObjectStoreMutation { item, .. }) = m else {
                    unreachable!("accept_from_remote_volume guarantees Mutation::ObjectStore");
                };
                let referenced_oid = match (&item.key.data, &item.value) {
                    (
                        ObjectKeyData::Child { .. }
                        | ObjectKeyData::CasefoldChild { .. }
                        | ObjectKeyData::LegacyCasefoldChild(_)
                        | ObjectKeyData::EncryptedChild(_)
                        | ObjectKeyData::EncryptedCasefoldChild(_),
                        ObjectValue::Child(child),
                    ) => Some(child.object_id),
                    (
                        ObjectKeyData::GraveyardEntry { object_id }
                        | ObjectKeyData::GraveyardAttributeEntry { object_id, .. },
                        _,
                    ) => Some(*object_id),
                    _ => None,
                };
                [Some(item.key.object_id), referenced_oid].into_iter().flatten()
            }),
            tx.mutations.iter().filter_map(|m| {
                let Mutation::ObjectStore(ObjectStoreMutation { item, .. }) = m else {
                    unreachable!("accept_from_remote_volume guarantees Mutation::ObjectStore");
                };
                match (&item.key.data, &item.value) {
                    (ObjectKeyData::Attribute(attr_id, _), _) => {
                        Some((item.key.object_id, *attr_id))
                    }
                    (ObjectKeyData::GraveyardAttributeEntry { object_id, attribute_id }, _) => {
                        Some((*object_id, *attribute_id))
                    }
                    (
                        ObjectKeyData::ExtendedAttribute { .. },
                        ObjectValue::ExtendedAttribute(ExtendedAttributeValue::AttributeId(
                            attr_id,
                        )),
                    ) => Some((item.key.object_id, *attr_id)),
                    _ => None,
                }
            }),
        ) {
            match target {
                PurgingTarget::Object(purging_oid) => {
                    bail!(integrity_err!(
                        seq,
                        "cannot mutate or reference purging object {purging_oid}"
                    ));
                }
                PurgingTarget::Attribute(purging_oid, purging_attr) => {
                    bail!(integrity_err!(
                        seq,
                        "cannot mutate or reference purging attribute ({purging_oid}, {purging_attr:?})"
                    ));
                }
            }
        }

        let store_id = self.store.store_object_id();
        let before_res = drain.credit_reservation.amount();
        let borrow = tx.borrow_metadata_space();
        let reservation = if borrow {
            if drain.borrow_reservation.amount() >= TRANSACTION_METADATA_MAX_AMOUNT {
                ReservationOptions::Hold(&drain.borrow_reservation)
            } else {
                ReservationOptions::Borrowed
            }
        } else {
            ReservationOptions::Hold(&drain.credit_reservation)
        };
        // `drain_fifo()` awaits `journal.check_journal_space()` before acquiring
        // `self.drain_state`, bounding normal chunk sizes by `journal.available_journal_space()`.
        // Skipping journal checks while holding `self.drain_state` avoids deadlocking compactions
        // behind FIFO draining; full-FIFO drains in `begin_flush` and `Close`, as well as
        // `BORROW_METADATA` fallback to `ReservationOptions::Borrowed` on a full disk, are
        // covered by `extra_journal_space` across both compaction windows.
        // The client serializes FIFO mutations and holds its own metadata locks, so server-side
        // object locks are skipped via `skip_lock_checks: true`.
        let options = Options {
            skip_journal_checks: true,
            skip_lock_checks: true,
            reservation,
            ..Default::default()
        };
        let mut transaction = fs.new_transaction(LockKeys::None, options).await?;
        let mut updated_keys_oids = Vec::new();
        let mut inserted_object_ids = Vec::new();

        for mutation in tx.mutations {
            let Mutation::ObjectStore(ObjectStoreMutation { item, op }) = mutation else {
                unreachable!("accept_from_remote_volume guarantees Mutation::ObjectStore");
            };
            if matches!(op, Operation::Merge) && is_quota_usage_key(&item.key.data) {
                let ObjectValue::BytesAndNodes(delta) = item.value else {
                    bail!(integrity_err!(seq, "expected BytesAndNodes for quota usage Merge"));
                };
                transaction.merge_bytes_and_nodes(store_id, item.key, delta);
                continue;
            }
            let inserted_oid = (matches!(op, Operation::Insert)
                && matches!(item.key.data, ObjectKeyData::Object))
            .then_some(item.key.object_id);
            if let Some(oid) = inserted_oid {
                ensure!(
                    self.object_id_leases.lock().leased_object_ids.contains(&oid),
                    integrity_err!(seq, "remote object_id {oid} lease missing")
                );
            }
            if matches!(item.key.data, ObjectKeyData::Keys) {
                updated_keys_oids.push(item.key.object_id);
            }
            let existing =
                transaction.add(store_id, Mutation::ObjectStore(ObjectStoreMutation { item, op }));
            ensure!(existing.is_none(), integrity_err!(seq, "duplicate key in WireTransaction"));
            if let Some(oid) = inserted_oid {
                inserted_object_ids.push(oid);
            }
        }

        if updated_keys_oids.is_empty() {
            transaction.commit().await?;
        } else {
            transaction
                .commit_with_callback(|_| {
                    for oid in &updated_keys_oids {
                        let _ = self.store.key_manager().remove(*oid);
                    }
                })
                .await?;
        }
        if !inserted_object_ids.is_empty() {
            let mut leases = self.object_id_leases.lock();
            for oid in inserted_object_ids {
                leases.leased_object_ids.remove(&oid);
            }
        }

        if !borrow {
            let after_res = drain.credit_reservation.amount();
            let consumed = before_res.saturating_sub(after_res);
            let unused = TRANSACTION_METADATA_MAX_AMOUNT.saturating_sub(consumed);
            if unused > 0 {
                self.state.lock().reader.add_available_metadata_space(unused)?;
            }
        }
        Ok(())
    }

    #[trace("oid" => object_id)]
    async fn handle_wire_purge(
        &self,
        seq: u16,
        object_id: u64,
        attribute_id: Option<AttributeId>,
    ) -> Result<(), Error> {
        ensure!(
            self.validate_remote_object_id(object_id).is_ok(),
            integrity_err!(seq, "Purge for invalid or reserved object {object_id}")
        );
        ensure!(
            !self.node_cache.is_purging(object_id),
            integrity_err!(seq, "Purge for already-purging object {object_id}")
        );
        ensure!(
            self.store.tree().exists(&ObjectKey::object(object_id)).await?,
            integrity_err!(seq, "Purge for missing or tombstoned object {object_id}")
        );

        let Some(attr_id) = attribute_id else {
            ensure!(
                object_id != self.store.root_directory_object_id(),
                integrity_err!(seq, "Purge for root directory object {object_id}")
            );
            let graveyard_key =
                ObjectKey::graveyard_entry(self.store.graveyard_directory_object_id(), object_id);
            ensure!(
                self.store.tree().find_value(&graveyard_key).await? == Some(ObjectValue::Some),
                integrity_err!(seq, "Purge for object {object_id} not in graveyard")
            );
            self.node_cache.mark_purging(object_id);
            // Wake any callers parked on a concurrent verity transition so they observe the purge.
            self.notify_verity_transition();
            return Ok(());
        };

        ensure!(
            attr_id.is_xattr(),
            integrity_err!(seq, "Purge for non-xattr attribute ({object_id}, {attr_id:?})")
        );
        let attr_key = ObjectKey::attribute(object_id, attr_id, AttributeKey::Attribute);
        ensure!(
            matches!(
                self.store.tree().find_value(&attr_key).await?,
                Some(ObjectValue::Attribute { .. })
            ),
            integrity_err!(
                seq,
                "Purge for missing or invalid attribute ({object_id}, {attr_id:?})"
            )
        );
        let graveyard_key = ObjectKey::graveyard_attribute_entry(
            self.store.graveyard_directory_object_id(),
            object_id,
            attr_id,
        );
        ensure!(
            self.store.tree().find_value(&graveyard_key).await? == Some(ObjectValue::Some),
            integrity_err!(seq, "Purge for attribute ({object_id}, {attr_id:?}) not in graveyard")
        );
        ensure!(
            self.node_cache.mark_attribute_purging(object_id, attr_id),
            integrity_err!(seq, "duplicate Purge for attribute ({object_id}, {attr_id:?})")
        );
        Ok(())
    }

    async fn handle_wire_command(
        &self,
        drain: &mut DrainReservations,
        seq: u16,
        cmd: WireCommand,
    ) -> Result<(), Error> {
        let fs = self.store.filesystem();
        if fs.ensure_local().journal().is_terminated() {
            bail!(zx::Status::BAD_STATE);
        }
        if fs.options().read_only {
            bail!(zx::Status::ACCESS_DENIED);
        }
        match cmd {
            WireCommand::Transaction(tx) => self.apply_wire_transaction(drain, seq, tx).await,
            WireCommand::Purge { object_id, attribute_id } => {
                self.handle_wire_purge(seq, object_id, attribute_id).await
            }
        }
    }

    #[trace]
    async fn apply_batch_and_commit_locked(
        &self,
        drain: &mut DrainReservations,
        mut batch: ReadBatch<WireCommand>,
    ) -> Result<(), Error> {
        for (seq, cmd) in batch.drain() {
            self.handle_wire_command(drain, seq, cmd).await?;
        }
        self.replenish_credits_locked(drain)?;
        self.state.lock().reader.commit_batch(batch)?;
        Ok(())
    }

    #[trace]
    async fn drain_fifo(&self, mode: DrainMode) -> Result<(), zx::Status> {
        let is_consumer = mode == DrainMode::Consumer;
        let fs = self.store.filesystem();
        let read_only = fs.options().read_only;
        let journal = fs.ensure_local().journal();
        let mut remaining_barrier = None;

        loop {
            let mut drain = loop {
                if self.is_closed() {
                    return if is_consumer { Ok(()) } else { Err(zx::Status::BAD_STATE) };
                }
                if is_consumer && self.closing.load(Ordering::Acquire) {
                    return Ok(());
                }
                if journal.is_terminated() {
                    self.close_fifo().await;
                    return Err(zx::Status::BAD_STATE);
                }
                let checked_journal_space =
                    !read_only && self.state.lock().reader.pending_transactions_count() > 0;
                if checked_journal_space && let Err(e) = journal.check_journal_space().await {
                    error!(
                        e:?,
                        store_id = self.store.store_object_id();
                        "Journal space check failed while draining remote volume FIFO; closing FIFO"
                    );
                    self.close_fifo().await;
                    return Err(map_to_status(e));
                }

                let mut drain = self.drain_state.lock().await;
                if self.is_closed() {
                    return if is_consumer { Ok(()) } else { Err(zx::Status::BAD_STATE) };
                }
                if is_consumer && self.closing.load(Ordering::Acquire) {
                    return Ok(());
                }
                if journal.is_terminated() {
                    self.close_fifo_locked(&mut drain);
                    return Err(zx::Status::BAD_STATE);
                }
                if !read_only
                    && !checked_journal_space
                    && self.state.lock().reader.pending_transactions_count() > 0
                {
                    drop(drain);
                    continue;
                }
                break drain;
            };

            let chunk_cap =
                usize::try_from(journal.available_journal_space() / TRANSACTION_MAX_JOURNAL_USAGE)
                    .unwrap_or(usize::MAX)
                    .max(1);
            let max_items = match mode {
                DrainMode::Close => usize::MAX,
                DrainMode::Consumer => chunk_cap,
                DrainMode::Barrier | DrainMode::ForObject(_) => {
                    let rem = *remaining_barrier.get_or_insert_with(|| {
                        self.state.lock().reader.pending_transactions_count()
                    });
                    chunk_cap.min(rem)
                }
            };

            let drain_res: Result<usize, Error> = async {
                let batch = match mode {
                    DrainMode::ForObject(object_id) => {
                        self.state.lock().reader.drain_batch_if_any_match(max_items, |cmd| {
                            command_touches_object(cmd, object_id)
                        })?
                    }
                    _ => self.state.lock().reader.drain_batch(max_items)?,
                };
                match batch {
                    Some(batch) => {
                        let count = batch.len();
                        self.apply_batch_and_commit_locked(&mut drain, batch).await?;
                        Ok(count)
                    }
                    None => {
                        if mode != DrainMode::Close && drain.needs_replenishment() {
                            self.replenish_credits_locked(&mut drain)?;
                        }
                        Ok(0)
                    }
                }
            }
            .await;
            let drained_count = match drain_res {
                Ok(count) => count,
                Err(e) => {
                    error!(
                        e:?,
                        store_id = self.store.store_object_id();
                        "Error draining remote volume FIFO transactions; closing FIFO"
                    );
                    self.close_fifo_locked(&mut drain);
                    return Err(map_to_status(e));
                }
            };

            if mode == DrainMode::Close {
                let pending = self.state.lock().reader.pending_transactions_count();
                self.close_fifo_locked(&mut drain);
                if pending > 0 {
                    warn!(
                        store_id = self.store.store_object_id(),
                        pending;
                        "Remote volume FIFO still had pending entries after close drain; closing"
                    );
                    return Err(zx::Status::BAD_STATE);
                }
                break;
            }

            if let Some(rem) = &mut remaining_barrier {
                *rem = rem.saturating_sub(drained_count);
                if drained_count == 0 || *rem == 0 {
                    break;
                }
            } else {
                break;
            }
        }
        Ok(())
    }

    /// Drains all pending FIFO entries currently visible across the volume.
    async fn drain_all_pending(&self) -> Result<(), zx::Status> {
        self.drain_fifo(DrainMode::Barrier).await
    }

    /// Drains pending FIFO entries if at least one currently queued command touches `object_id`.
    async fn drain_for_object(&self, object_id: u64) -> Result<(), zx::Status> {
        self.drain_fifo(DrainMode::ForObject(object_id)).await
    }

    async fn fifo_consumer_loop(self: Arc<Self>) {
        let dup_res = self.state.lock().reader.vmo().duplicate_handle(zx::Rights::SAME_RIGHTS);
        let fifo_vmo = match dup_res {
            Ok(vmo) => vmo,
            Err(status) => {
                error!(
                    status:?,
                    store_id = self.store.store_object_id();
                    "Failed to duplicate FIFO VMO handle in consumer loop; closing FIFO"
                );
                self.close_fifo().await;
                return;
            }
        };
        loop {
            if self.closing.load(Ordering::Acquire) || self.is_closed() {
                break;
            }
            if self.state.lock().reader.pending_transactions_count() == 0 {
                // Register our host-controlled listener *before* clearing `FIFO_READABLE_SIGNAL`
                // and checking `closing` / `is_closed` so a peer clearing VMO signals on
                // `fifo_vmo` can never hang `shutdown()`, `terminate()`, or `unmount()`.
                let wake = self.consumer_wake.listen();
                let _ = fifo_vmo.signal(FIFO_READABLE_SIGNAL, zx::Signals::empty());
                if self.closing.load(Ordering::Acquire) || self.is_closed() {
                    break;
                }
                if self.state.lock().reader.pending_transactions_count() == 0 {
                    match select(
                        pin!(fasync::OnSignals::new(
                            &fifo_vmo,
                            FIFO_READABLE_SIGNAL | FIFO_CLOSED_SIGNAL,
                        )),
                        pin!(wake),
                    )
                    .await
                    {
                        Either::Left((Err(status), _)) => {
                            error!(
                                status:?,
                                store_id = self.store.store_object_id();
                                "FIFO VMO signal wait failed in consumer loop; closing FIFO"
                            );
                            self.close_fifo().await;
                            break;
                        }
                        Either::Left((Ok(_), _)) | Either::Right(((), _)) => {}
                    }
                }
            }
            if self.drain_fifo(DrainMode::Consumer).await.is_err() {
                break;
            }
        }
    }

    /// Rejects object IDs that are invalid or belong to internal Fxfs directories.
    ///
    /// `FxRemoteVolume` treats the remote peer as untrusted for object IDs sent over FIDL, so we
    /// validate before touching store metadata to ensure a buggy or malicious peer cannot target
    /// `INVALID_OBJECT_ID` or internal metadata directories (`graveyard` / `internal`).
    fn validate_remote_object_id(&self, object_id: u64) -> Result<(), zx::Status> {
        if object_id == INVALID_OBJECT_ID
            || object_id == self.store.graveyard_directory_object_id()
            || object_id == self.store.internal_directory_object_id()
        {
            return Err(zx::Status::INVALID_ARGS);
        }
        Ok(())
    }

    #[cfg(test)]
    async fn get_or_load_vmo_locked(
        self: &Arc<Self>,
        object_id: u64,
    ) -> Result<OpenedNode<RemoteVmo>, zx::Status> {
        match self.try_get_or_load_vmo_locked_inner(object_id, None).await? {
            TryOpenResult::Opened(vmo) => Ok(vmo),
            TryOpenResult::VerityTransition(_) => Err(zx::Status::SHOULD_WAIT),
        }
    }

    /// Looks up or loads `object_id`'s `AttributeId::DATA` VMO into `self.node_cache`.
    ///
    /// When `reject_verity` is `Some(status)`, verified files fail with `status` without calling
    /// `RemoteVmo::open_verity` or inserting a cache entry.
    async fn try_get_or_load_vmo_locked_inner(
        self: &Arc<Self>,
        object_id: u64,
        reject_verity: Option<zx::Status>,
    ) -> Result<TryOpenResult<RemoteVmo>, zx::Status> {
        match self.node_cache.get_or_reserve(object_id).await? {
            NodeGetResult::Vmo(opened) => {
                if let Some(status) = reject_verity
                    && opened.is_verity()
                {
                    return Err(status);
                }
                Ok(TryOpenResult::Opened(opened))
            }
            NodeGetResult::VerityTransition(vmo) => Ok(TryOpenResult::VerityTransition(vmo)),
            NodeGetResult::Placeholder(placeholder) => {
                let Some(ObjectValue::Object { kind, .. }) = self
                    .store
                    .tree()
                    .find_value(&ObjectKey::object(object_id))
                    .await
                    .map_err(map_to_status)?
                else {
                    return Err(zx::Status::NOT_FOUND);
                };
                if !matches!(kind, ObjectKind::File { .. }) {
                    return Err(zx::Status::NOT_SUPPORTED);
                }
                let handle = ObjectStore::open_object(self, object_id, HandleOptions::default())
                    .await
                    .map_err(map_to_status)?;
                let vmo = if handle.is_verified_file() {
                    if let Some(status) = reject_verity {
                        return Err(status);
                    }
                    if handle
                        .supports_driver_fsverity(MAX_FSVERITY_METADATA_SIZE)
                        .await
                        .map_err(map_to_status)?
                    {
                        RemoteVmo::open_verity(handle).await.map_err(map_to_status)?
                    } else {
                        RemoteVmo::new(handle)
                    }
                } else {
                    RemoteVmo::new(handle)
                };
                let vmo = placeholder.commit(vmo)?;
                Ok(TryOpenResult::Opened(vmo))
            }
        }
    }

    /// Opens `object_id`'s cached data VMO for a mutating RPC (`Truncate`, `Allocate`,
    /// `EnableVerity`), returning an `ActiveGuard` on `self.pager_scope` that the caller must hold
    /// across the mutation and `OpenedNode<RemoteVmo>` drop.
    ///
    /// Rejects already-verified files with `verity_error` without registering them with the driver
    /// pager.
    ///
    /// Stateless RPCs run on `self.request_scope`, whereas `terminate_storage` (e.g. via
    /// `unmount`) shuts down and awaits `self.pager_scope` before performing the `LastChance`
    /// flush, locking encrypted stores, and syncing. Holding `ActiveGuard` ensures mutations fail
    /// with `ZX_ERR_BAD_STATE` once storage termination begins, prevents `terminate_storage` from
    /// racing with in-flight mutations, and keeps `pager_scope` alive while `vmo.set_stream_size`
    /// synchronously dispatches kernel pager requests.
    async fn open_data_vmo_for_mutation(
        self: &Arc<Self>,
        object_id: u64,
        verity_error: zx::Status,
    ) -> Result<(ActiveGuard, OpenedNode<RemoteVmo>), zx::Status> {
        if self.store.filesystem().options().read_only {
            return Err(zx::Status::ACCESS_DENIED);
        }
        self.validate_remote_object_id(object_id)?;
        self.drain_for_object(object_id).await?;
        let scope_guard = self.pager_scope.try_active_guard().ok_or(zx::Status::BAD_STATE)?;
        let vmo = loop {
            match self.try_get_or_load_vmo_locked_inner(object_id, Some(verity_error)).await? {
                TryOpenResult::Opened(vmo) => break vmo,
                TryOpenResult::VerityTransition(transitioning) => {
                    self.wait_for_verity_transition(transitioning).await;
                }
            }
        };
        Ok((scope_guard, vmo))
    }

    fn release_object_id_leases(&self) {
        let dropped_leases = {
            let mut leases = self.object_id_leases.lock();
            leases.closed = true;
            std::mem::take(&mut leases.leased_object_ids)
        };
        // Release unconsumed leases outside `self.object_id_leases.lock()` since
        // `unreserve_object_ids` acquires `self.store.last_object_id.lock()`.
        if !dropped_leases.is_empty() {
            self.store.unreserve_object_ids(dropped_leases);
        }
    }

    #[trace("count" => count)]
    async fn handle_allocate_object_ids(&self, count: u32) -> Result<Vec<u64>, zx::Status> {
        if count == 0 || count > ffxfs::MAX_ALLOCATE_OBJECT_IDS {
            return Err(zx::Status::INVALID_ARGS);
        }
        if self.store.filesystem().options().read_only {
            return Err(zx::Status::ACCESS_DENIED);
        }
        if self.store.filesystem().ensure_local().journal().is_terminated() {
            return Err(zx::Status::BAD_STATE);
        }
        let _scope_guard = self.pager_scope.try_active_guard().ok_or(zx::Status::BAD_STATE)?;

        let to_allocate = {
            let mut leases = self.object_id_leases.lock();
            if leases.closed || self.closing.load(Ordering::Acquire) {
                return Err(zx::Status::BAD_STATE);
            }
            let reserved = leases
                .leased_object_ids
                .len()
                .saturating_add(leases.in_flight_object_id_allocations);
            let available = MAX_OUTSTANDING_LEASED_IDS.saturating_sub(reserved);
            if available == 0 {
                return Err(zx::Status::NO_RESOURCES);
            }
            let to_allocate = (count as usize).min(available);
            leases.in_flight_object_id_allocations += to_allocate;
            to_allocate
        };
        let in_flight_guard = scopeguard::guard((), |_| {
            self.object_id_leases.lock().in_flight_object_id_allocations -= to_allocate;
        });

        let allocated = self.store.allocate_object_ids(to_allocate).await.map_err(map_to_status)?;

        let mut leases = self.object_id_leases.lock();
        scopeguard::ScopeGuard::into_inner(in_flight_guard);
        leases.in_flight_object_id_allocations -= to_allocate;
        if leases.closed || self.closing.load(Ordering::Acquire) {
            // Drop `ReservedIds` outside `self.object_id_leases.lock()` since `ReservedIds::drop`
            // acquires `self.store.last_object_id.lock()`.
            drop(leases);
            drop(allocated);
            return Err(zx::Status::BAD_STATE);
        }

        let raw_ids = allocated.release();
        for &oid in &raw_ids {
            assert!(leases.leased_object_ids.insert(oid));
        }
        Ok(raw_ids)
    }

    #[trace("oid" => object_id)]
    async fn handle_get_backing_memory(
        self: &Arc<Self>,
        object_id: u64,
        flags: fio::VmoFlags,
    ) -> Result<zx::Vmo, zx::Status> {
        self.validate_remote_object_id(object_id)?;
        self.drain_for_object(object_id).await?;

        let Some(_scope_guard) = self.pager_scope.try_active_guard() else {
            return Err(zx::Status::BAD_STATE);
        };
        let reject_verity = if flags.contains(fio::VmoFlags::EXECUTE) {
            Some(zx::Status::NOT_SUPPORTED)
        } else if flags.contains(fio::VmoFlags::PRIVATE_CLONE | fio::VmoFlags::SHARED_BUFFER) {
            Some(zx::Status::INVALID_ARGS)
        } else if flags.contains(fio::VmoFlags::WRITE)
            && !flags.contains(fio::VmoFlags::PRIVATE_CLONE)
        {
            Some(zx::Status::ACCESS_DENIED)
        } else {
            None
        };
        let (vmo, child_vmo) = loop {
            let vmo = match self.try_get_or_load_vmo_locked_inner(object_id, reject_verity).await? {
                TryOpenResult::Opened(vmo) => vmo,
                TryOpenResult::VerityTransition(transitioning) => {
                    self.wait_for_verity_transition(transitioning).await;
                    continue;
                }
            };
            if vmo.is_verity_transition() {
                let transitioning = (*vmo).clone();
                drop(vmo);
                self.wait_for_verity_transition(transitioning).await;
                continue;
            }
            let child_vmo = match vmo.get_child_vmo(flags) {
                Ok(child_vmo) => child_vmo,
                Err(zx::Status::ACCESS_DENIED | zx::Status::BAD_STATE)
                    if vmo.is_verity_transition() =>
                {
                    // `enable_verity` may have set `read_only` or detached the VMO after the check
                    // above; wait for the transition so a rollback does not surface a spurious
                    // error.
                    let transitioning = (*vmo).clone();
                    drop(vmo);
                    self.wait_for_verity_transition(transitioning).await;
                    continue;
                }
                Err(status) => return Err(status),
            };
            // Re-check `is_verity_transition()` after creating the child VMO to close the TOCTOU
            // window with `enable_verity` (which transitions `verity_transition` before checking
            // `vmo.info()?.num_children > 0`). Today in Zircon, both `zx_vmo_create_child` and
            // `zx_object_get_info` serialize on the kernel's internal `VmObject::ChildListLock`
            // (an implementation detail rather than a syscall contract), so either `enable_verity`
            // observes the new child and fails with `UNAVAILABLE`, or this check observes
            // `verity_transition`, drops `child_vmo`, and retries on the replacement VMO. (Under a
            // concurrent race, both may observe the other, causing `enable_verity` to fail
            // spuriously with `UNAVAILABLE` while this call retries.)
            if vmo.is_verity_transition() {
                drop(child_vmo);
                let transitioning = (*vmo).clone();
                drop(vmo);
                self.wait_for_verity_transition(transitioning).await;
                continue;
            }
            break (vmo, child_vmo);
        };

        if flags.intersects(fio::VmoFlags::READ | fio::VmoFlags::WRITE) {
            if let Some(fut) = vmo.paged_handle().and_then(|h| h.pre_fetch_keys()) {
                let opened = OpenedNode::new((*vmo).clone());
                self.pager_scope.spawn(
                    FutureWithGuard::new(opened, fut)
                        .trace(trace_future_args!("RemoteVmo::pre_fetch_keys")),
                );
            }
        }
        Ok(child_vmo)
    }

    #[trace("oid" => object_id, "len" => value.len())]
    async fn handle_write_attribute(
        &self,
        object_id: u64,
        target: ffxfs::AttributeTarget,
        value: Vec<u8>,
    ) -> Result<u64, zx::Status> {
        if self.store.filesystem().options().read_only {
            return Err(zx::Status::ACCESS_DENIED);
        }
        self.validate_remote_object_id(object_id)?;
        match target {
            ffxfs::AttributeTarget::NewExtendedAttribute => {
                self.handle_write_new_extended_attribute(object_id, &value).await
            }
            ffxfs::AttributeTarget::Data => self.handle_write_symlink_data(object_id, &value).await,
        }
    }

    /// Allocates and writes a graveyard-staged extended attribute on `object_id`.
    async fn handle_write_new_extended_attribute(
        &self,
        object_id: u64,
        value: &[u8],
    ) -> Result<u64, zx::Status> {
        if value.len() > MAX_XATTR_VALUE_SIZE {
            return Err(map_to_status(FxfsError::TooBig.into()));
        }
        self.drain_for_object(object_id).await?;
        let _scope_guard = self.pager_scope.try_active_guard().ok_or(zx::Status::BAD_STATE)?;
        let reserved = self.reserve_node_waiting_for_verity(object_id).await?;

        let store_id = self.store.store_object_id();
        let mut transaction = self
            .store
            .new_transaction(lock_keys![LockKey::object(store_id, object_id)], Options::default())
            .await
            .map_err(map_to_status)?;
        if self.node_cache.is_purging(object_id) {
            return Err(zx::Status::NOT_FOUND);
        }

        let attr_id = match &reserved {
            ReservedNode::Vmo(vmo) => {
                vmo.store_handle()
                    .create_graveyarded_extended_attribute(&mut transaction, value, |attr_id| {
                        !self.node_cache.is_attribute_purging(object_id, attr_id)
                    })
                    .await
            }
            ReservedNode::Placeholder(_placeholder) => {
                match self
                    .store
                    .tree()
                    .find_value(&ObjectKey::object(object_id))
                    .await
                    .map_err(map_to_status)?
                {
                    Some(ObjectValue::Object {
                        kind:
                            ObjectKind::File { .. }
                            | ObjectKind::Directory { .. }
                            | ObjectKind::Symlink { .. }
                            | ObjectKind::EncryptedSymlink { .. }
                            | ObjectKind::NonInlineSymlink { .. },
                        ..
                    }) => {}
                    _ => return Err(zx::Status::NOT_FOUND),
                }
                self.store_handle(object_id)
                    .create_graveyarded_extended_attribute(&mut transaction, value, |attr_id| {
                        !self.node_cache.is_attribute_purging(object_id, attr_id)
                    })
                    .await
            }
        }
        .map_err(map_to_status)?;
        transaction.commit().await.map_err(map_to_status)?;
        Ok(attr_id.raw())
    }

    /// Populates `AttributeId::DATA` once on a graveyard-staged `NonInlineSymlink`.
    ///
    /// Spilled symlinks (`> MAX_INLINE_SYMLINK_SIZE`) are created via the FIFO unlinked with a
    /// `GraveyardEntry` so a crash before directory linking reaps them. While staged in the
    /// graveyard, the client calls `WriteAttribute(Data)` once to write the target before linking
    /// the symlink and removing its `GraveyardEntry`.
    async fn handle_write_symlink_data(
        &self,
        object_id: u64,
        value: &[u8],
    ) -> Result<u64, zx::Status> {
        if value.is_empty() {
            return Err(zx::Status::INVALID_ARGS);
        }
        if value.len() > fxfs_crypto::MAX_SYMLINK_LEN {
            return Err(map_to_status(FxfsError::BadPath.into()));
        }
        self.drain_for_object(object_id).await?;
        let _scope_guard = self.pager_scope.try_active_guard().ok_or(zx::Status::BAD_STATE)?;
        let _reserved = self.reserve_node_waiting_for_verity(object_id).await?;

        let store_id = self.store.store_object_id();
        let keys = lock_keys![
            LockKey::object(store_id, object_id),
            LockKey::object(store_id, self.store.graveyard_directory_object_id()),
        ];
        let mut transaction =
            self.store.new_transaction(keys, Options::default()).await.map_err(map_to_status)?;
        if self.node_cache.is_purging(object_id) {
            return Err(zx::Status::NOT_FOUND);
        }

        // 1. Verify the target exists and is a `NonInlineSymlink`.
        match self
            .store
            .tree()
            .find_value(&ObjectKey::object(object_id))
            .await
            .map_err(map_to_status)?
        {
            None | Some(ObjectValue::None) => return Err(zx::Status::NOT_FOUND),
            Some(ObjectValue::Object { kind: ObjectKind::NonInlineSymlink { .. }, .. }) => {}
            _ => return Err(zx::Status::NOT_SUPPORTED),
        }
        // 2. Verify it is still staged in the graveyard (writes after linking are rejected).
        match self
            .store
            .tree()
            .find_value(&ObjectKey::graveyard_entry(
                self.store.graveyard_directory_object_id(),
                object_id,
            ))
            .await
            .map_err(map_to_status)?
        {
            Some(ObjectValue::Some) => {}
            _ => return Err(zx::Status::BAD_STATE),
        }
        // 3. Enforce write-once: reject if `AttributeId::DATA` already has non-zero size.
        // (`NonInlineSymlink` objects cannot acquire extents via VMO or FIFO mutations.)
        match self
            .store
            .tree()
            .find_value(&ObjectKey::attribute(
                object_id,
                AttributeId::DATA,
                AttributeKey::Attribute,
            ))
            .await
            .map_err(map_to_status)?
        {
            None | Some(ObjectValue::None) | Some(ObjectValue::Attribute { size: 0, .. }) => {}
            _ => return Err(zx::Status::ALREADY_EXISTS),
        }
        // 4. Write the target bytes: fscrypt symlinks arrive pre-encrypted by the client under
        // `FSCRYPT_KEY_ID` (matching inline `EncryptedSymlink`), whereas unencrypted and
        // volume-encrypted symlinks are encrypted here using `VOLUME_DATA_KEY_ID`.
        let is_fscrypt =
            object_has_fscrypt_key(&self.store, object_id).await.map_err(map_to_status)?;
        let (key_id, encrypt) =
            if is_fscrypt { (FSCRYPT_KEY_ID, false) } else { (VOLUME_DATA_KEY_ID, true) };
        self.store_handle(object_id)
            .write_new_attr_in_txn(&mut transaction, AttributeId::DATA, value, key_id, encrypt)
            .await
            .map_err(map_to_status)?;
        transaction.commit().await.map_err(map_to_status)?;
        Ok(AttributeId::DATA.raw())
    }

    #[trace("oid" => object_id, "attr_id" => attribute_id)]
    async fn handle_read_attribute(
        &self,
        object_id: u64,
        attribute_id: u64,
    ) -> Result<Vec<u8>, zx::Status> {
        self.validate_remote_object_id(object_id)?;
        let attr_id = AttributeId(attribute_id);
        if attr_id != AttributeId::DATA && !attr_id.is_xattr() {
            return Err(zx::Status::INVALID_ARGS);
        }
        self.drain_for_object(object_id).await?;
        let _scope_guard = self.pager_scope.try_active_guard().ok_or(zx::Status::BAD_STATE)?;
        let reserved = self.reserve_node_waiting_for_verity(object_id).await?;

        let fs = self.store.filesystem();
        let _read_lock = fs
            .lock_manager()
            .read_lock(lock_keys![LockKey::object(self.store.store_object_id(), object_id)])
            .await;
        if self.node_cache.is_purging(object_id)
            || (attr_id.is_xattr() && self.node_cache.is_attribute_purging(object_id, attr_id))
        {
            return Err(zx::Status::NOT_FOUND);
        }
        if attr_id == AttributeId::DATA {
            match self
                .store
                .tree()
                .find_value(&ObjectKey::object(object_id))
                .await
                .map_err(map_to_status)?
            {
                None | Some(ObjectValue::None) => return Err(zx::Status::NOT_FOUND),
                Some(ObjectValue::Object { kind: ObjectKind::NonInlineSymlink { .. }, .. }) => {}
                _ => return Err(zx::Status::NOT_SUPPORTED),
            }
            let is_fscrypt =
                object_has_fscrypt_key(&self.store, object_id).await.map_err(map_to_status)?;
            let buf = if is_fscrypt {
                self.store_handle(object_id).read_raw_attr(AttributeId::DATA).await
            } else {
                self.store_handle(object_id).read_attr(AttributeId::DATA).await
            }
            .map_err(map_to_status)?
            .ok_or(zx::Status::NOT_FOUND)?;
            if buf.len() > fxfs_crypto::MAX_SYMLINK_LEN {
                return Err(zx::Status::IO_DATA_INTEGRITY);
            }
            Ok(buf.into_vec())
        } else {
            let buf = match reserved {
                ReservedNode::Vmo(vmo) => vmo.store_handle().read_attr(attr_id).await,
                ReservedNode::Placeholder(_placeholder) => {
                    self.store_handle(object_id).read_attr(attr_id).await
                }
            }
            .map_err(map_to_status)?
            .ok_or(zx::Status::NOT_FOUND)?;
            if buf.len() > MAX_XATTR_VALUE_SIZE {
                return Err(zx::Status::IO_DATA_INTEGRITY);
            }
            Ok(buf.into_vec())
        }
    }

    #[trace("oid" => object_id, "length" => length)]
    async fn handle_truncate(
        self: &Arc<Self>,
        object_id: u64,
        length: u64,
    ) -> Result<(), zx::Status> {
        if length > MAX_FILE_SIZE {
            return Err(zx::Status::INVALID_ARGS);
        }
        let (scope_guard, vmo) =
            self.open_data_vmo_for_mutation(object_id, zx::Status::ACCESS_DENIED).await?;
        let res = match vmo.paged_handle() {
            Some(handle) => {
                let res = handle.truncate(length).await.map_err(map_to_status);
                if res.is_ok() {
                    // `Truncate` expects the caller to update `mtime`/`ctime` on success, so clear
                    // any kernel `modified` flag raised by `set_stream_size` (and any prior flag
                    // covered by that timestamp update).
                    let _ = handle.take_modified();
                }
                res
            }
            None => Err(zx::Status::ACCESS_DENIED),
        };
        drop(vmo);
        drop(scope_guard);
        if res.is_ok() {
            self.try_replenish_credits().await;
        }
        res
    }

    #[trace("oid" => object_id, "offset" => offset, "length" => length)]
    async fn handle_allocate(
        self: &Arc<Self>,
        object_id: u64,
        offset: u64,
        length: u64,
        mode: fio::AllocateMode,
    ) -> Result<(), zx::Status> {
        if !mode.is_empty() {
            return Err(zx::Status::NOT_SUPPORTED);
        }
        if length == 0 {
            return Err(zx::Status::INVALID_ARGS);
        }
        let end = offset.checked_add(length).ok_or(zx::Status::FILE_BIG)?;
        if end > MAX_FILE_SIZE {
            return Err(zx::Status::FILE_BIG);
        }
        let (_scope_guard, vmo) =
            self.open_data_vmo_for_mutation(object_id, zx::Status::ACCESS_DENIED).await?;
        let res = match vmo.paged_handle() {
            Some(handle) => match handle.allocate(offset..end).await.map_err(map_to_status) {
                Ok(extended) => {
                    if extended {
                        // Extending the file expects the caller to update `mtime`/`ctime`, so
                        // clear any kernel `modified` flag raised by `set_stream_size`.
                        let _ = handle.take_modified();
                    }
                    Ok(())
                }
                Err(status) => Err(status),
            },
            None => Err(zx::Status::ACCESS_DENIED),
        };
        drop(vmo);
        res
    }

    /// Best-effort flush of all cached non-verity files for directory `Sync` (`syncfs`), waiting
    /// for any in-flight `EnableVerity` transitions and re-flushing those files afterward so dirty
    /// pages are persisted before `Sync` returns even if `EnableVerity` is still flushing or aborts
    /// with dirty pages remaining in memory.
    #[trace]
    async fn sync_all_cached_files(&self) {
        let (nodes, transitioning) = self.node_cache.snapshot_cached_vmos();
        for node in nodes {
            if let Some(handle) = node.paged_handle()
                && let Err(e) = handle.flush(FlushType::Sync).await
            {
                warn!(
                    store_id = self.store.store_object_id(),
                    oid = node.object_id(),
                    error:? = e;
                    "Failed to flush remote VMO",
                );
            }
        }
        for vmo in transitioning {
            let oid = vmo.object_id();
            self.wait_for_verity_transition(vmo).await;
            loop {
                match self.node_cache.get_if_cached(oid) {
                    Ok(Some(TryOpenResult::Opened(node))) => {
                        if let Some(handle) = node.paged_handle()
                            && let Err(e) = handle.flush(FlushType::Sync).await
                        {
                            warn!(
                                store_id = self.store.store_object_id(),
                                oid,
                                error:? = e;
                                "Failed to flush remote VMO after verity transition",
                            );
                        }
                        break;
                    }
                    Ok(Some(TryOpenResult::VerityTransition(next))) => {
                        self.wait_for_verity_transition(next).await;
                    }
                    Ok(None) | Err(_) => break,
                }
            }
        }
    }

    #[trace("oid" => object_id)]
    async fn handle_sync(&self, object_id: u64, mode: ffxfs::SyncMode) -> Result<(), zx::Status> {
        self.validate_remote_object_id(object_id)?;
        self.drain_for_object(object_id).await?;
        let scope_guard = self.pager_scope.try_active_guard().ok_or(zx::Status::BAD_STATE)?;
        let target = loop {
            match self.node_cache.get_if_cached(object_id)? {
                Some(TryOpenResult::Opened(vmo)) => break SyncTarget::CachedFile(vmo),
                Some(TryOpenResult::VerityTransition(transitioning)) => {
                    self.wait_for_verity_transition(transitioning).await;
                }
                None => {
                    break self
                        .store
                        .tree()
                        .find_map(&ObjectKey::object(object_id), |item| match item.value {
                            ObjectValue::Object { kind: ObjectKind::Directory { .. }, .. } => {
                                Some(SyncTarget::Directory)
                            }
                            ObjectValue::Object { .. } => Some(SyncTarget::Other),
                            _ => None,
                        })
                        .await
                        .map_err(map_to_status)?
                        .flatten()
                        .ok_or(zx::Status::NOT_FOUND)?;
                }
            }
        };

        // Succeed as a no-op on read-only mounts (after verifying `object_id` exists) to match
        // POSIX `fsync`/`syncfs`/`sync` and `FxFile::sync`. Read-only mounts have no dirty pages,
        // and `FxFilesystem` does not spawn a journal flush task when opened `read_only` (matching
        // `FxFilesystem::close`).
        if self.store.filesystem().options().read_only {
            return Ok(());
        }
        let flush_device = match target {
            SyncTarget::Directory => {
                // `syncfs` must drain all pending FIFO mutations volume-wide before flushing.
                self.drain_all_pending().await?;
                if self.node_cache.is_purging(object_id) {
                    return Err(zx::Status::NOT_FOUND);
                }
                self.sync_all_cached_files().await;
                true
            }
            SyncTarget::CachedFile(vmo) => {
                if let Some(handle) = vmo.paged_handle() {
                    handle.flush(FlushType::Sync).await.map_err(map_to_status)?;
                }
                false
            }
            SyncTarget::Other => false,
        };
        if mode == ffxfs::SyncMode::Full {
            self.store
                .filesystem()
                .sync(SyncOptions {
                    flush_device,
                    defer_padding: !flush_device,
                    ..Default::default()
                })
                .await
                .map_err(map_to_status)?;
            drop(scope_guard);
            self.try_replenish_credits().await;
        }
        Ok(())
    }

    #[trace("oid" => object_id)]
    async fn handle_take_modified(&self, object_id: u64) -> Result<bool, zx::Status> {
        self.validate_remote_object_id(object_id)?;
        self.drain_for_object(object_id).await?;
        let _scope_guard = self.pager_scope.try_active_guard().ok_or(zx::Status::BAD_STATE)?;
        let read_only = self.store.filesystem().options().read_only;
        loop {
            match self.node_cache.get_if_cached(object_id)? {
                Some(TryOpenResult::Opened(vmo)) => {
                    if read_only || vmo.is_verity() {
                        return Ok(false);
                    }
                    let Some(handle) = vmo.paged_handle() else {
                        return Ok(false);
                    };
                    return match handle.take_modified() {
                        Ok(modified) => Ok(modified),
                        Err(_) if vmo.is_verity() || vmo.is_verity_transition() => Ok(false),
                        Err(status) => Err(status),
                    };
                }
                Some(TryOpenResult::VerityTransition(vmo)) => {
                    self.wait_for_verity_transition(vmo).await;
                }
                None => {
                    self.store
                        .tree()
                        .find_map(&ObjectKey::object(object_id), |item| {
                            matches!(item.value, ObjectValue::Object { .. }).then_some(())
                        })
                        .await
                        .map_err(map_to_status)?
                        .flatten()
                        .ok_or(zx::Status::NOT_FOUND)?;
                    return Ok(false);
                }
            }
        }
    }

    #[trace("oid" => object_id)]
    async fn handle_enable_verity(
        self: &Arc<Self>,
        object_id: u64,
        options: fio::VerificationOptions,
    ) -> Result<(), zx::Status> {
        let (_scope_guard, vmo) =
            self.open_data_vmo_for_mutation(object_id, zx::Status::ALREADY_EXISTS).await?;
        let res = vmo.enable_verity_inner(options).await.map(|_opened_verity| ());
        drop(vmo);
        res
    }

    #[trace("oid" => object_id)]
    async fn handle_get_verity_descriptor(
        self: &Arc<Self>,
        object_id: u64,
    ) -> Result<(fio::VerificationOptions, Vec<u8>), zx::Status> {
        self.validate_remote_object_id(object_id)?;
        self.drain_for_object(object_id).await?;
        let _scope_guard = self.pager_scope.try_active_guard().ok_or(zx::Status::BAD_STATE)?;
        let reserved = self.reserve_node_waiting_for_verity(object_id).await?;

        let fs = self.store.filesystem();
        let read_lock = fs
            .lock_manager()
            .read_lock(lock_keys![LockKey::object(self.store.store_object_id(), object_id)])
            .await;
        if self.node_cache.is_purging(object_id) {
            return Err(zx::Status::NOT_FOUND);
        }

        match reserved {
            ReservedNode::Vmo(vmo) => {
                // `OpenedNode<RemoteVmo>` already pins the node against purge/tombstoning. Drop
                // `LockKey::Object` before reading `FSVERITY_MERKLE` (which acquires
                // `LockKey::ObjectAttribute`) to preserve Fxfs's lock ordering.
                drop(read_lock);
                vmo.get_verity_descriptor()
                    .await
                    .map_err(map_to_status)?
                    .ok_or(zx::Status::NOT_SUPPORTED)
            }
            ReservedNode::Placeholder(_placeholder) => {
                // Keep uncached files uncached (and unregistered from the driver pager) by reading
                // via a transient handle without committing `_placeholder`.
                self.store
                    .tree()
                    .find_map(&ObjectKey::object(object_id), |item| match item.value {
                        ObjectValue::Object { kind: ObjectKind::File { .. }, .. } => Ok(()),
                        ObjectValue::Object { .. } => Err(zx::Status::NOT_SUPPORTED),
                        _ => Err(zx::Status::NOT_FOUND),
                    })
                    .await
                    .map_err(map_to_status)?
                    .unwrap_or(Err(zx::Status::NOT_FOUND))?;
                let handle = ObjectStore::open_object(self, object_id, HandleOptions::default())
                    .await
                    .map_err(map_to_status)?;
                if !handle.is_verified_file() {
                    return Err(zx::Status::NOT_SUPPORTED);
                }
                // Drop `LockKey::Object` before `get_descriptor()` acquires
                // `LockKey::ObjectAttribute(FSVERITY_MERKLE)` so we preserve canonical lock order
                // (`node_cache` -> `LockKey::ObjectAttribute` -> `LockKey::Object`). A verified
                // file's descriptor and Merkle attribute are immutable, and `_placeholder` defers
                // any concurrent `Purge`.
                drop(read_lock);
                handle
                    .get_descriptor()
                    .await
                    .map_err(map_to_status)?
                    .ok_or(zx::Status::NOT_SUPPORTED)
            }
        }
    }

    async fn unmount(self: &Arc<Self>) -> Result<(), Error> {
        let unmount_fn = self.unmount_fn.lock().take();
        let res = match unmount_fn {
            Some(unmount_fn) => unmount_fn().await,
            None => Ok(()),
        };
        self.terminate_storage().await;
        res
    }

    async fn finish_and_unmount(self: &Arc<Self>) -> Result<(), zx::Status> {
        self.closing.store(true, Ordering::Release);
        self.request_scope.on_no_tasks().await;
        let drain_res = self.stop_consumer_and_drain().await;
        let unmount_res = self.unmount().await.map_err(map_to_status);
        drain_res.and(unmount_res)
    }

    fn spawn_rpc<T, F, Fut>(
        self: &Arc<Self>,
        respond: impl FnOnce(Result<T, i32>) + Send + 'static,
        f: F,
    ) where
        T: Send + 'static,
        F: FnOnce(Arc<Self>) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = Result<T, zx::Status>> + Send + 'static,
    {
        if self.closing.load(Ordering::Acquire) {
            respond(Err(zx::Status::BAD_STATE.into_raw()));
            return;
        }
        let this = self.clone();
        self.request_scope.spawn(async move {
            respond(f(this).await.map_err(zx::Status::into_raw));
        });
    }

    /// Dispatches FIDL requests for `fuchsia.fxfs.RemoteVolume`.
    pub async fn handle_requests(self: Arc<Self>, mut stream: ffxfs::RemoteVolumeRequestStream) {
        let mut unmounted = false;
        while let Some(request) = stream.next().await {
            match request {
                Ok(ffxfs::RemoteVolumeRequest::AllocateObjectIds { count, responder }) => {
                    self.spawn_rpc(
                        move |res: Result<Vec<u64>, i32>| {
                            let _ = responder.send(res.as_deref().map_err(|&e| e));
                        },
                        move |this| async move { this.handle_allocate_object_ids(count).await },
                    );
                }
                Ok(ffxfs::RemoteVolumeRequest::WatchLayers { responder }) => {
                    let reply = {
                        let mut state = self.state.lock();
                        if state.reader.is_closed() || self.closing.load(Ordering::Acquire) {
                            Some((responder, Err(zx::Status::BAD_STATE.into_raw())))
                        } else if state.layer_watcher.is_some() {
                            Some((responder, Err(zx::Status::ALREADY_BOUND.into_raw())))
                        } else if let Some(layers) = state.pending_layer_set.take() {
                            Some((responder, Ok(layers)))
                        } else {
                            state.layer_watcher = Some(responder);
                            None
                        }
                    };
                    if let Some((responder, reply)) = reply {
                        let _ = responder.send(reply);
                    }
                }
                Ok(ffxfs::RemoteVolumeRequest::GetBackingMemory {
                    object_id,
                    flags,
                    responder,
                }) => {
                    self.spawn_rpc(
                        move |res| {
                            let _ = responder.send(res);
                        },
                        move |this| async move {
                            this.handle_get_backing_memory(object_id, flags).await
                        },
                    );
                }
                Ok(ffxfs::RemoteVolumeRequest::WriteAttribute {
                    object_id,
                    target,
                    value,
                    responder,
                }) => {
                    self.spawn_rpc(
                        move |res| {
                            let _ = responder.send(res);
                        },
                        move |this| async move {
                            this.handle_write_attribute(object_id, target, value).await
                        },
                    );
                }
                Ok(ffxfs::RemoteVolumeRequest::ReadAttribute {
                    object_id,
                    attribute_id,
                    responder,
                }) => {
                    self.spawn_rpc(
                        move |res: Result<Vec<u8>, i32>| {
                            let _ = responder.send(res.as_deref().map_err(|&e| e));
                        },
                        move |this| async move {
                            this.handle_read_attribute(object_id, attribute_id).await
                        },
                    );
                }
                Ok(ffxfs::RemoteVolumeRequest::Truncate { object_id, length, responder }) => {
                    self.spawn_rpc(
                        move |res| {
                            let _ = responder.send(res);
                        },
                        move |this| async move { this.handle_truncate(object_id, length).await },
                    );
                }
                Ok(ffxfs::RemoteVolumeRequest::Allocate {
                    object_id,
                    offset,
                    length,
                    mode,
                    responder,
                }) => {
                    self.spawn_rpc(
                        move |res| {
                            let _ = responder.send(res);
                        },
                        move |this| async move {
                            this.handle_allocate(object_id, offset, length, mode).await
                        },
                    );
                }
                Ok(ffxfs::RemoteVolumeRequest::Sync { object_id, mode, responder }) => {
                    self.spawn_rpc(
                        move |res| {
                            let _ = responder.send(res);
                        },
                        move |this| async move { this.handle_sync(object_id, mode).await },
                    );
                }
                Ok(ffxfs::RemoteVolumeRequest::TakeModified { object_id, responder }) => {
                    self.spawn_rpc(
                        move |res| {
                            let _ = responder.send(res);
                        },
                        move |this| async move { this.handle_take_modified(object_id).await },
                    );
                }
                Ok(ffxfs::RemoteVolumeRequest::EnableVerity { object_id, options, responder }) => {
                    self.spawn_rpc(
                        move |res| {
                            let _ = responder.send(res);
                        },
                        move |this| async move {
                            this.handle_enable_verity(object_id, options).await
                        },
                    );
                }
                Ok(ffxfs::RemoteVolumeRequest::GetVerityDescriptor { object_id, responder }) => {
                    self.spawn_rpc(
                        move |res: Result<(fio::VerificationOptions, Vec<u8>), i32>| {
                            let _ = match res {
                                Ok((ref options, ref root_hash)) => {
                                    responder.send(Ok((options, root_hash.as_slice())))
                                }
                                Err(e) => responder.send(Err(e)),
                            };
                        },
                        move |this| async move {
                            this.handle_get_verity_descriptor(object_id).await
                        },
                    );
                }
                Ok(ffxfs::RemoteVolumeRequest::QueryFilesystem { responder }) => {
                    let info = self.filesystem_info_for_volume();
                    let _ = responder.send(Ok(&info));
                }
                Ok(ffxfs::RemoteVolumeRequest::Close { responder }) => {
                    let res = self.finish_and_unmount().await;
                    let _ = responder.send(res.map_err(zx::Status::into_raw));
                    self.shutdown();
                    unmounted = true;
                    break;
                }
                Err(e) => {
                    error!(
                        e:?,
                        store_id = self.store.store_object_id();
                        "RemoteVolume request stream error"
                    );
                    break;
                }
            }
        }
        if !unmounted {
            if let Err(status) = self.finish_and_unmount().await {
                warn!(
                    status:?,
                    store_id = self.store.store_object_id();
                    "Failed to finish and unmount RemoteVolume on stream close"
                );
            }
            self.shutdown();
        }
    }
}

impl Drop for FxRemoteVolume {
    fn drop(&mut self) {
        self.release_object_id_leases();
    }
}

impl HandleOwner for FxRemoteVolume {
    type Store = ObjectStore;

    fn store(&self) -> &ObjectStore {
        &self.store
    }
}

impl PagerOwner for FxRemoteVolume {
    const MANAGE_TIMESTAMPS: bool = false;

    fn pager(&self) -> &Pager {
        &self.pager
    }

    fn report_pager_clean(&self, byte_count: u64) {
        FxRemoteVolume::report_pager_clean(self, byte_count);
    }

    fn page_fault_counter(&self) -> &PageFaultCounter {
        &self.page_fault_counter
    }
}

impl BackgroundFlushTarget for FxRemoteVolume {
    fn store(&self) -> &Arc<ObjectStore> {
        &self.store
    }

    async fn flush_periodic(&self) {
        self.flush_all_files(FlushType::Periodic).await;
    }

    async fn minimize_memory(&self) {
        self.minimize_memory().await;
    }

    fn set_dirty_bytes_limit(&self, limit: u64) {
        self.dirty_ceiling.set_limit(limit);
        self.dirty_ceiling.maybe_request_flush(&self.parent);
    }

    async fn wait_dirty_flush_request(&self) {
        self.dirty_ceiling.wait_flush_request().await;
    }

    async fn flush_dirty_if_needed(&self) {
        self.flush_top_dirty_files(self.dirty_ceiling.drain_target()).await;
    }
}

#[async_trait]
impl FsInspectVolume for FxRemoteVolume {
    async fn get_volume_data(&self) -> Option<VolumeData> {
        get_store_volume_data(&self.pager_scope, &self.store)
    }
}
