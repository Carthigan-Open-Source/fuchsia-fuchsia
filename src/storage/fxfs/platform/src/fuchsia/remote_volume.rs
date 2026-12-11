// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::fuchsia::background::{BackgroundFlushTarget, spawn_volume_background_task};
use crate::fuchsia::errors::map_to_status;
use crate::fuchsia::file::FlushType;
use crate::fuchsia::memory_pressure::MemoryPressureMonitor;
use crate::fuchsia::node::{FxNode, OpenedNode};
use crate::fuchsia::paged_object_handle::PagerOwner;
use crate::fuchsia::pager::Pager;
use crate::fuchsia::volume::{
    DirtyCeiling, MemoryPressureConfig, filesystem_info_for_store, get_store_volume_data,
};
use crate::fuchsia::volumes_directory::VolumesDirectory;
use anyhow::{Error, anyhow};
use async_trait::async_trait;
use fidl_fuchsia_fxfs as ffxfs;
use fidl_fuchsia_io as fio;
use fs_inspect::{FsInspectVolume, VolumeData};
use fuchsia_async as fasync;
use fuchsia_async::epoch::Epoch;
use fuchsia_sync::Mutex;
use futures::channel::oneshot;
use futures::future::BoxFuture;
use futures::{FutureExt, StreamExt};
use fxfs::errors::FxfsError;
use fxfs::filesystem::{MAX_FILE_SIZE, SyncOptions};
use fxfs::future_with_guard::FutureWithGuard;
use fxfs::log::{error, warn};
use fxfs::object_handle::INVALID_OBJECT_ID;
use fxfs::object_store::object_record::{
    AttributeId, AttributeKey, ObjectKey, ObjectKind, ObjectValue,
};
use fxfs::object_store::transaction::{LockKey, Options, lock_keys};
use fxfs::object_store::{
    FSCRYPT_KEY_ID, HandleOptions, HandleOwner, MAX_XATTR_VALUE_SIZE, ObjectStore,
    StoreObjectHandle, VOLUME_DATA_KEY_ID,
};
use fxfs_trace::{TraceFutureExt, trace_future_args};
use refaults_vmo::PageFaultCounter;
use rustc_hash::FxHashSet;
use std::fmt;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use vfs::execution_scope::{ActiveGuard, ExecutionScope};

mod node_cache;
#[cfg(test)]
mod tests;

use node_cache::{NodeGetResult, RemoteNodeCache, RemoteVmo};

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

async fn object_has_fscrypt_key(store: &ObjectStore, object_id: u64) -> Result<bool, Error> {
    Ok(matches!(
        store.tree().find_value(&ObjectKey::keys(object_id)).await?,
        Some(ObjectValue::Keys(keys)) if keys.get(FSCRYPT_KEY_ID).is_some()
    ))
}

/// `FxRemoteVolume` manages a remotely served Fxfs volume for in-process co-location (e.g.
/// Starnix). It handles the `fuchsia.fxfs.RemoteVolume` FIDL interface and coordinates stateless
/// interactions with objects.
pub struct FxRemoteVolume {
    parent: Weak<VolumesDirectory>,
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
    terminate_storage_task: Mutex<Option<futures::future::Shared<fasync::Task<()>>>>,
    unmount_fn: Mutex<Option<UnmountFn>>,
    scope: fasync::Scope,
    request_scope: fasync::Scope,
    node_cache: RemoteNodeCache,
    closing: AtomicBool,
    object_id_leases: Mutex<ObjectIdLeaseState>,
}

impl fmt::Debug for FxRemoteVolume {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FxRemoteVolume")
            .field("store_object_id", &self.store.store_object_id())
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
        let pager_scope = ExecutionScope::new();
        Ok(Arc::new(Self {
            parent,
            node_cache: RemoteNodeCache::new(store.clone()),
            store,
            pager: Pager::new(pager_scope.clone())?,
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
            closing: AtomicBool::new(false),
            object_id_leases: Mutex::new(ObjectIdLeaseState::default()),
        }))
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
                let dirty = node.handle.dirty_bytes();
                (dirty > 0).then_some((dirty, node))
            })
            .collect();
        nodes.sort_unstable_by_key(|(dirty, _)| std::cmp::Reverse(*dirty));

        for (_, node) in nodes {
            if parent.pager_dirty_bytes() <= drain_target {
                break;
            }
            if let Err(e) = node.handle.minimize_memory().await {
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

    pub fn serve(self: &Arc<Self>, stream: ffxfs::RemoteVolumeRequestStream) {
        let request_this = self.clone();
        self.scope.spawn(async move {
            request_this.handle_requests(stream).await;
        });
    }

    fn shutdown(&self) {
        self.closing.store(true, Ordering::Release);
        let _ = self.scope.to_handle().cancel();
    }

    pub async fn wait(&self) {
        self.scope.on_no_tasks().await;
        self.request_scope.on_no_tasks().await;
        let terminate_storage_task = self.terminate_storage_task.lock().clone();
        if let Some(task) = terminate_storage_task {
            task.await;
        }
    }

    /// Cleanly terminates the remote volume without aborting in-flight RPCs:
    /// 1. Marks `closing` and cancels `self.scope` (`handle_requests`) so no new RPCs start and
    ///    any `Close` awaiting `VolumesDirectory` unmounting cannot deadlock with `unmount` /
    ///    `terminate`.
    /// 2. Awaits in-flight stateless RPC tasks on `self.request_scope`.
    /// 3. Terminates storage (stops background task, shuts down `pager_scope`, terminates cached
    ///    VMO zero-children watchers, flushes dirty VMOs, locks encrypted stores, and syncs).
    #[trace]
    pub async fn terminate(self: &Arc<Self>) {
        self.shutdown();
        self.scope.on_no_tasks().await;
        self.request_scope.on_no_tasks().await;
        self.terminate_storage().await;
    }

    /// Returns the persistent layers from the ObjectStore's LSM tree as read-only VMOs.
    #[trace]
    pub fn get_layer_set(&self) -> Result<ffxfs::LayerSet, Error> {
        let layer_set = self.store.tree().immutable_layer_set();
        let mut layer_files = Vec::with_capacity(layer_set.layers.len());
        let rights =
            zx::Rights::BASIC | zx::Rights::READ | zx::Rights::MAP | zx::Rights::GET_PROPERTY;
        for layer in layer_set.layers.iter() {
            let handle = layer.handle().ok_or_else(|| {
                anyhow!(FxfsError::Inconsistent)
                    .context("immutable layer missing backing ReadObjectHandle")
            })?;
            let object_id = handle.object_id();
            let vmo = handle
                .get_vmo()
                .ok_or_else(|| {
                    anyhow!(FxfsError::NotSupported)
                        .context("remote volumes require VMO-backed layers")
                })?
                .duplicate_handle(rights)?;
            layer_files.push(ffxfs::LayerFile { object_id, vmo });
        }
        Ok(ffxfs::LayerSet { layers: layer_files })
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

    /// Looks up or loads `object_id`'s `AttributeId::DATA` VMO into `self.node_cache`, returning an
    /// `OpenedNode<RemoteVmo>` (with `open_count >= 1`).
    ///
    /// Caller MUST hold `read_lock` on `(store_id, object_id)`.
    async fn get_or_load_vmo_locked(
        self: &Arc<Self>,
        object_id: u64,
    ) -> Result<OpenedNode<RemoteVmo>, zx::Status> {
        match self.node_cache.get_or_reserve(object_id).await? {
            NodeGetResult::Vmo(opened) => Ok(opened),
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
                let vmo = RemoteVmo::new(handle);
                placeholder.commit(&vmo);
                Ok(vmo)
            }
        }
    }

    /// Opens `object_id`'s cached data VMO for a mutating RPC (`Truncate`, `Allocate`,
    /// `EnableVerity`), returning an `ActiveGuard` on `self.pager_scope` that the caller must hold
    /// across the mutation and `OpenedNode<RemoteVmo>` drop.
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
    ) -> Result<(ActiveGuard, OpenedNode<RemoteVmo>), zx::Status> {
        if self.store.filesystem().options().read_only {
            return Err(zx::Status::ACCESS_DENIED);
        }
        self.validate_remote_object_id(object_id)?;
        let scope_guard = self.pager_scope.try_active_guard().ok_or(zx::Status::BAD_STATE)?;

        let fs = self.store.filesystem();
        let _read_lock = fs
            .lock_manager()
            .read_lock(lock_keys![LockKey::object(self.store.store_object_id(), object_id)])
            .await;
        let vmo = self.get_or_load_vmo_locked(object_id).await?;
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

        let Some(_scope_guard) = self.pager_scope.try_active_guard() else {
            return Err(zx::Status::BAD_STATE);
        };
        let fs = self.store.filesystem();
        let read_lock = fs
            .clone()
            .lock_manager()
            .read_lock(lock_keys![LockKey::object(self.store.store_object_id(), object_id)])
            .await
            .into_owned(fs);

        let vmo = self.get_or_load_vmo_locked(object_id).await?;
        let child_vmo = vmo.get_child_vmo(flags)?;

        if flags.intersects(fio::VmoFlags::READ | fio::VmoFlags::WRITE) {
            if let Some(fut) = vmo.handle.pre_fetch_keys() {
                self.pager_scope.spawn(
                    FutureWithGuard::new(read_lock, fut)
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
        let _scope_guard = self.pager_scope.try_active_guard().ok_or(zx::Status::BAD_STATE)?;

        let store_id = self.store.store_object_id();
        let mut transaction = self
            .store
            .new_transaction(lock_keys![LockKey::object(store_id, object_id)], Options::default())
            .await
            .map_err(map_to_status)?;

        let is_file = match self
            .store
            .tree()
            .find_value(&ObjectKey::object(object_id))
            .await
            .map_err(map_to_status)?
        {
            Some(ObjectValue::Object { kind: ObjectKind::File { .. }, .. }) => true,
            Some(ObjectValue::Object {
                kind:
                    ObjectKind::Directory { .. }
                    | ObjectKind::Symlink { .. }
                    | ObjectKind::EncryptedSymlink { .. }
                    | ObjectKind::NonInlineSymlink { .. },
                ..
            }) => false,
            _ => return Err(zx::Status::NOT_FOUND),
        };
        let attr_id = if is_file {
            match self.node_cache.get_or_reserve(object_id).await? {
                NodeGetResult::Vmo(vmo) => {
                    vmo.handle
                        .uncached_handle()
                        .create_graveyarded_extended_attribute(&mut transaction, value, |_| true)
                        .await
                }
                NodeGetResult::Placeholder(_placeholder) => {
                    self.store_handle(object_id)
                        .create_graveyarded_extended_attribute(&mut transaction, value, |_| true)
                        .await
                }
            }
            .map_err(map_to_status)?
        } else {
            self.store_handle(object_id)
                .create_graveyarded_extended_attribute(&mut transaction, value, |_| true)
                .await
                .map_err(map_to_status)?
        };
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
        let _scope_guard = self.pager_scope.try_active_guard().ok_or(zx::Status::BAD_STATE)?;

        let store_id = self.store.store_object_id();
        let keys = lock_keys![
            LockKey::object(store_id, object_id),
            LockKey::object(store_id, self.store.graveyard_directory_object_id()),
        ];
        let mut transaction =
            self.store.new_transaction(keys, Options::default()).await.map_err(map_to_status)?;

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
        let _scope_guard = self.pager_scope.try_active_guard().ok_or(zx::Status::BAD_STATE)?;

        let fs = self.store.filesystem();
        let _read_lock = fs
            .lock_manager()
            .read_lock(lock_keys![LockKey::object(self.store.store_object_id(), object_id)])
            .await;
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
            let buf = match self.node_cache.get_or_reserve(object_id).await? {
                NodeGetResult::Vmo(vmo) => vmo.handle.uncached_handle().read_attr(attr_id).await,
                NodeGetResult::Placeholder(_placeholder) => {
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
        let (_scope_guard, vmo) = self.open_data_vmo_for_mutation(object_id).await?;
        let res = vmo.handle.truncate(length).await.map_err(map_to_status);
        drop(vmo);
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
        let (_scope_guard, vmo) = self.open_data_vmo_for_mutation(object_id).await?;
        let res = vmo.handle.allocate(offset..end).await.map_err(map_to_status);
        drop(vmo);
        res
    }

    #[trace("oid" => object_id)]
    async fn handle_sync(&self, object_id: u64) -> Result<(), zx::Status> {
        self.validate_remote_object_id(object_id)?;
        let _scope_guard = self.pager_scope.try_active_guard().ok_or(zx::Status::BAD_STATE)?;

        let read_only = self.store.filesystem().options().read_only;
        let cached_vmo = {
            let fs = self.store.filesystem();
            let _read_lock = fs
                .lock_manager()
                .read_lock(lock_keys![LockKey::object(self.store.store_object_id(), object_id)])
                .await;
            let cached = self.node_cache.get_if_cached(object_id);
            if cached.is_none()
                && !matches!(
                    self.store
                        .tree()
                        .find_value(&ObjectKey::object(object_id))
                        .await
                        .map_err(map_to_status)?,
                    Some(ObjectValue::Object { .. })
                )
            {
                return Err(zx::Status::NOT_FOUND);
            }
            cached
        };

        // Succeed as a no-op on read-only mounts (after verifying `object_id` exists) to match
        // POSIX `fsync`/`syncfs`/`sync` and `FxFile::sync`. Read-only mounts have no dirty pages,
        // and `FxFilesystem` does not spawn a journal flush task when opened `read_only` (matching
        // `FxFilesystem::close`).
        if !read_only {
            if let Some(vmo) = cached_vmo {
                vmo.handle.flush(FlushType::Sync).await.map_err(map_to_status)?;
            }
            self.store.filesystem().sync(SyncOptions::default()).await.map_err(map_to_status)?;
        }
        Ok(())
    }

    #[trace("oid" => object_id)]
    async fn handle_enable_verity(
        self: &Arc<Self>,
        object_id: u64,
        options: fio::VerificationOptions,
    ) -> Result<(), zx::Status> {
        let (_scope_guard, vmo) = self.open_data_vmo_for_mutation(object_id).await?;
        let res = vmo.handle.enable_verity(options).await.map_err(map_to_status);
        drop(vmo);
        res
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

    async fn finish_and_unmount(self: &Arc<Self>) -> Result<(), Error> {
        self.closing.store(true, Ordering::Release);
        self.request_scope.on_no_tasks().await;
        self.unmount().await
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
                Ok(ffxfs::RemoteVolumeRequest::Sync { object_id, responder }) => {
                    self.spawn_rpc(
                        move |res| {
                            let _ = responder.send(res);
                        },
                        move |this| async move { this.handle_sync(object_id).await },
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
                Ok(ffxfs::RemoteVolumeRequest::QueryFilesystem { responder }) => {
                    let info = self.filesystem_info_for_volume();
                    let _ = responder.send(Ok(&info));
                }
                Ok(ffxfs::RemoteVolumeRequest::Close { responder }) => {
                    let res = self.finish_and_unmount().await;
                    let _ = responder.send(res.map_err(|e| map_to_status(e).into_raw()));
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
            if let Err(e) = self.finish_and_unmount().await {
                warn!(
                    error:? = e,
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
        self.flush_all_files(FlushType::Sync).await;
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
