// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::fuchsia::background::{BackgroundFlushTarget, spawn_volume_background_task};
use crate::fuchsia::directory::FxDirectory;
use crate::fuchsia::errors::map_to_status;
use crate::fuchsia::file::FlushType;
use crate::fuchsia::memory_pressure::MemoryPressureMonitor;
use crate::fuchsia::node::{FxNode, OpenedNode};
use crate::fuchsia::paged_object_handle::{
    BACKGROUND_FLUSH_THRESHOLD, PagedObjectHandle, PagerOwner,
};
use crate::fuchsia::pager::{
    MarkDirtyRange, PageInRange, Pager, PagerBacked, PagerPacketReceiverRegistration,
    create_child_vmo, default_page_in,
};
use crate::fuchsia::volume::{
    DirtyCeiling, MemoryPressureConfig, READ_AHEAD_SIZE, filesystem_info_for_store,
    get_store_volume_data,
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
use futures::future::{BoxFuture, poll_fn};
use futures::{FutureExt, StreamExt};
use fxfs::errors::FxfsError;
use fxfs::filesystem::{MAX_FILE_SIZE, SyncOptions};
use fxfs::future_with_guard::FutureWithGuard;
use fxfs::log::{error, warn};
use fxfs::object_handle::{INVALID_OBJECT_ID, ObjectHandle as _, ReadObjectHandle as _};
use fxfs::object_store::object_record::{
    AttributeId, AttributeKey, ObjectKey, ObjectKind, ObjectValue,
};
use fxfs::object_store::transaction::{LockKey, Options, lock_keys};
use fxfs::object_store::{
    DataObjectHandle, FSCRYPT_KEY_ID, HandleOptions, HandleOwner, KeyManager, MAX_XATTR_VALUE_SIZE,
    ObjectDescriptor, ObjectStore, StoreObjectHandle, VOLUME_DATA_KEY_ID,
};
use fxfs_macros::ToWeakNode;
use fxfs_trace::{TraceFutureExt, trace_future_args};
use refaults_vmo::PageFaultCounter;
use rustc_hash::{FxHashMap, FxHashSet};
use std::collections::hash_map::Entry as HashEntry;
use std::fmt;
use std::future::Future;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::task::{Poll, Waker};
use storage_device::buffer;
use vfs::execution_scope::{ActiveGuard, ExecutionScope};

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

/// A cached pager-backed VMO for a regular file's primary data attribute (`AttributeId::DATA`) on a
/// remote volume.
///
/// Writable unless fs-verity is enabled or the filesystem is read-only. Evicted automatically on
/// `VMO_ZERO_CHILDREN` once clean.
#[derive(ToWeakNode)]
struct RemoteVmo {
    handle: PagedObjectHandle<FxRemoteVolume>,
    open_count: AtomicU64,
    pager_packet_receiver_registration: PagerPacketReceiverRegistration<Self>,
    background_flush_running: AtomicBool,
}

#[fxfs_trace::trace]
impl RemoteVmo {
    /// Creates a new `RemoteVmo` wrapped in an `OpenedNode` with initial `open_count == 1`.
    fn new(handle: DataObjectHandle<FxRemoteVolume>) -> OpenedNode<Self> {
        let size = handle.get_size();
        OpenedNode(Arc::new_cyclic(|weak| {
            let (vmo, pager_packet_receiver_registration) = handle
                .owner()
                .pager()
                .create_vmo(
                    weak.clone(),
                    size,
                    zx::VmoOptions::UNBOUNDED | zx::VmoOptions::TRAP_DIRTY,
                )
                .unwrap();
            vmo.set_name(&zx::Name::new("fxfs-remote-file").unwrap()).unwrap();
            Self {
                handle: PagedObjectHandle::new(handle, vmo),
                open_count: AtomicU64::new(1),
                pager_packet_receiver_registration,
                background_flush_running: AtomicBool::new(false),
            }
        }))
    }

    fn open_count(&self) -> u64 {
        self.open_count.load(Ordering::Acquire)
    }

    fn is_read_only(&self) -> bool {
        self.handle.uncached_handle().is_verified_file()
            || self.handle.is_read_only()
            || self.handle.store().filesystem().options().read_only
    }

    fn get_child_vmo(&self, flags: fio::VmoFlags) -> Result<zx::Vmo, zx::Status> {
        create_child_vmo(self, flags, self.is_read_only())
    }
}

impl Drop for RemoteVmo {
    fn drop(&mut self) {
        self.handle.owner().node_cache.remove(self);
    }
}

// Required by `PagerBacked` (along with `OpenedNode`).
impl FxNode for RemoteVmo {
    fn object_id(&self) -> u64 {
        self.handle.object_id()
    }

    fn parent(&self) -> Option<Arc<FxDirectory>> {
        unreachable!()
    }

    fn set_parent(&self, _parent: Arc<FxDirectory>) {
        unreachable!()
    }

    fn open_count_add_one(&self) {
        let prev = self.open_count.fetch_add(1, Ordering::AcqRel);
        assert!(prev < u64::MAX);
    }

    fn open_count_sub_one(self: Arc<Self>) {
        let prev = self.open_count.fetch_sub(1, Ordering::AcqRel);
        debug_assert!(prev > 0);
        if prev == 1 {
            let owner = self.handle.owner().clone();
            owner.node_cache.on_open_count_zero(self);
        }
    }

    fn object_descriptor(&self) -> ObjectDescriptor {
        ObjectDescriptor::File
    }

    fn terminate(&self) {
        self.pager_packet_receiver_registration.stop_watching_for_zero_children();
    }
}

#[fxfs_trace::trace]
impl PagerBacked for RemoteVmo {
    fn try_keep_open(self: Arc<Self>) -> Result<OpenedNode<Self>, Arc<Self>> {
        let mut old = self.open_count();
        loop {
            if old == 0 {
                return Err(self);
            }
            assert!(old < u64::MAX);
            match self.open_count.compare_exchange_weak(
                old,
                old + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Ok(OpenedNode(self)),
                Err(new_value) => old = new_value,
            }
        }
    }

    fn pager(&self) -> &Pager {
        self.handle.owner().pager()
    }

    fn pager_packet_receiver_registration(&self) -> &PagerPacketReceiverRegistration<Self> {
        &self.pager_packet_receiver_registration
    }

    fn vmo(&self) -> &zx::Vmo {
        self.handle.vmo()
    }

    fn page_in(self: Arc<Self>, range: PageInRange<Self>) {
        default_page_in(self, range, READ_AHEAD_SIZE);
    }

    #[trace]
    fn mark_dirty(self: Arc<Self>, range: MarkDirtyRange<Self>) {
        let (valid_pages, invalid_pages) = range.split(MAX_FILE_SIZE);
        if let Some(invalid_pages) = invalid_pages {
            invalid_pages.report_failure(zx::Status::FILE_BIG);
        }
        let Some(range) = valid_pages else {
            return;
        };

        let byte_count = range.len();
        self.handle.owner().clone().report_pager_dirty(byte_count, move || {
            match self.handle.mark_dirty(range) {
                Ok(dirty_bytes) => {
                    if dirty_bytes > BACKGROUND_FLUSH_THRESHOLD
                        && !self.background_flush_running.swap(true, Ordering::AcqRel)
                    {
                        let opened = scopeguard::guard(OpenedNode::new(self.clone()), |opened| {
                            opened.background_flush_running.store(false, Ordering::Release);
                        });
                        let owner = self.handle.owner().clone();
                        owner.spawn(async move {
                            let _ = opened.handle.flush(FlushType::Background).await;
                        });
                    }
                }
                Err(_) => {
                    self.handle.owner().report_pager_clean(byte_count);
                }
            }
        });
    }

    fn on_zero_children(self: Arc<Self>) {
        self.open_count_sub_one();
    }

    fn byte_size(&self) -> u64 {
        self.handle.uncached_size()
    }

    #[trace("len" => (range.end - range.start))]
    async fn aligned_read(&self, range: Range<u64>) -> Result<buffer::Buffer<'_>, Error> {
        self.handle.read_uncached(range).await
    }

    fn on_page_in(&self, read_range: Range<u64>, fault_range: Range<u64>) {
        self.handle.record_page_fault_metric(&read_range, &fault_range);
    }
}

enum CacheSlot {
    Placeholder(Vec<Waker>),
    Entry { weak: Weak<RemoteVmo>, dirty: Option<Arc<RemoteVmo>> },
}

struct RemoteNodeCacheInner {
    map: FxHashMap<u64, CacheSlot>,
}

struct RemoteNodePlaceholder<'a> {
    object_id: u64,
    committed: bool,
    cache: &'a RemoteNodeCache,
}

impl RemoteNodePlaceholder<'_> {
    fn commit(mut self, vmo: &Arc<RemoteVmo>) {
        self.committed = true;
        let prev =
            self.cache.inner.lock().map.insert(
                self.object_id,
                CacheSlot::Entry { weak: Arc::downgrade(vmo), dirty: None },
            );
        let Some(CacheSlot::Placeholder(wakers)) = prev else {
            unreachable!("placeholder slot unexpectedly replaced");
        };
        for waker in wakers {
            waker.wake();
        }
    }
}

impl Drop for RemoteNodePlaceholder<'_> {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        let prev = self.cache.inner.lock().map.remove(&self.object_id);
        let Some(CacheSlot::Placeholder(wakers)) = prev else {
            unreachable!("placeholder slot unexpectedly missing");
        };
        for waker in wakers {
            waker.wake();
        }
    }
}

enum NodeGetResult<'a> {
    Vmo(OpenedNode<RemoteVmo>),
    Placeholder(RemoteNodePlaceholder<'a>),
}

/// Coordinates node lifecycle, cached `AttributeId::DATA` VMOs, and in-flight reservations per
/// `object_id` for a remote volume.
///
/// Lock ordering:
/// - Never drop an `Arc<RemoteVmo>` while holding `self.inner` (its `Drop` acquires `self.inner`).
/// - Never acquire `PagerPacketReceiver::file` while holding `self.inner` (`on_zero_children`
///   acquires `self.inner` while `PagerPacketReceiver::file` is held).
struct RemoteNodeCache {
    store: Arc<ObjectStore>,
    key_manager: Option<KeyManager>,
    inner: Mutex<RemoteNodeCacheInner>,
}

#[fxfs_trace::trace]
impl RemoteNodeCache {
    fn new(store: Arc<ObjectStore>) -> Self {
        let key_manager = store.is_encrypted().then(|| store.key_manager().clone());
        Self {
            store,
            key_manager,
            inner: Mutex::new(RemoteNodeCacheInner { map: FxHashMap::default() }),
        }
    }

    async fn get_or_reserve(&self, object_id: u64) -> Result<NodeGetResult<'_>, zx::Status> {
        poll_fn(|cx| {
            let mut inner = self.inner.lock();
            if let Some(slot) = inner.map.get_mut(&object_id) {
                match slot {
                    CacheSlot::Placeholder(wakers) => {
                        if !wakers.iter().any(|w| w.will_wake(cx.waker())) {
                            wakers.push(cx.waker().clone());
                        }
                        return Poll::Pending;
                    }
                    CacheSlot::Entry { weak, .. } => {
                        if let Some(vmo) = weak.upgrade() {
                            return Poll::Ready(Ok(NodeGetResult::Vmo(OpenedNode::new(vmo))));
                        }
                    }
                }
            }
            inner.map.insert(object_id, CacheSlot::Placeholder(Vec::new()));
            Poll::Ready(Ok(NodeGetResult::Placeholder(RemoteNodePlaceholder {
                object_id,
                committed: false,
                cache: self,
            })))
        })
        .await
    }

    fn get_if_cached(&self, object_id: u64) -> Option<OpenedNode<RemoteVmo>> {
        match self.inner.lock().map.get(&object_id) {
            Some(CacheSlot::Entry { weak, .. }) => weak.upgrade().map(OpenedNode::new),
            _ => None,
        }
    }

    #[cfg(test)]
    fn contains_key(&self, object_id: u64) -> bool {
        match self.inner.lock().map.get(&object_id) {
            Some(CacheSlot::Placeholder(_)) => true,
            Some(CacheSlot::Entry { weak, dirty, .. }) => {
                dirty.is_some() || weak.strong_count() > 0
            }
            None => false,
        }
    }

    #[cfg(test)]
    fn is_dirty_retained(&self, object_id: u64) -> bool {
        matches!(
            self.inner.lock().map.get(&object_id),
            Some(CacheSlot::Entry { dirty: Some(vmo), .. }) if vmo.open_count() == 0
        )
    }

    #[cfg(test)]
    fn has_placeholder_waiter(&self, object_id: u64) -> bool {
        matches!(
            self.inner.lock().map.get(&object_id),
            Some(CacheSlot::Placeholder(wakers)) if !wakers.is_empty()
        )
    }

    fn on_open_count_zero(&self, vmo: Arc<RemoteVmo>) {
        let mut drop_dirty: Option<Arc<RemoteVmo>> = None;
        {
            let mut inner = self.inner.lock();
            if vmo.open_count() == 0 {
                if let Some(CacheSlot::Entry { weak, dirty }) = inner.map.get_mut(&vmo.object_id())
                    && weak.as_ptr() == Arc::as_ptr(&vmo)
                {
                    // Checking `needs_flush()` under `inner.lock()` prevents an ABA race with
                    // concurrent reopen/dirty/close.
                    if vmo.handle.needs_flush() {
                        dirty.get_or_insert_with(|| vmo.clone());
                    } else {
                        drop_dirty = dirty.take();
                    }
                }
            }
        }
        drop(drop_dirty);
        drop(vmo);
    }

    fn force_clean(&self, vmo: &Arc<RemoteVmo>) {
        let drop_dirty = {
            let mut inner = self.inner.lock();
            let object_id = vmo.object_id();
            if let HashEntry::Occupied(o) = inner.map.entry(object_id)
                && matches!(
                    o.get(),
                    CacheSlot::Entry { weak, .. } if weak.as_ptr() == Arc::as_ptr(vmo)
                )
            {
                let removed = o.remove();
                if let Some(key_manager) = &self.key_manager {
                    key_manager.evict(object_id);
                }
                match removed {
                    CacheSlot::Entry { dirty, .. } => dirty,
                    CacheSlot::Placeholder(_) => None,
                }
            } else {
                None
            }
        };
        if vmo.handle.needs_flush() {
            warn!(
                oid = vmo.object_id();
                "Remote VMO was forcibly marked clean; data may be lost",
            );
            vmo.handle.forget_dirty_pages();
        }
        drop(drop_dirty);
    }

    fn remove(&self, vmo: &RemoteVmo) {
        let mut inner = self.inner.lock();
        let object_id = vmo.object_id();
        if let HashEntry::Occupied(o) = inner.map.entry(object_id)
            && matches!(o.get(), CacheSlot::Entry { weak, .. } if std::ptr::eq(weak.as_ptr(), vmo))
        {
            o.remove();
            if let Some(key_manager) = &self.key_manager {
                key_manager.evict(object_id);
            }
        }
    }

    fn open_cached_vmos(&self) -> Vec<OpenedNode<RemoteVmo>> {
        self.inner
            .lock()
            .map
            .values()
            .filter_map(|slot| match slot {
                CacheSlot::Entry { weak, .. } => weak.upgrade().map(OpenedNode::new),
                CacheSlot::Placeholder(_) => None,
            })
            .collect()
    }

    #[trace]
    async fn flush_all(&self, flush_type: FlushType) {
        let nodes = self.open_cached_vmos();
        for node in nodes {
            if let Err(e) = node.handle.flush(flush_type).await {
                warn!(
                    store_id = self.store.store_object_id(),
                    oid = node.object_id(),
                    error:? = e;
                    "Failed to flush remote VMO",
                );
            }
            if flush_type == FlushType::LastChance {
                let vmo = (*node).clone();
                drop(node);
                self.force_clean(&vmo);
            }
        }
    }

    #[trace]
    async fn minimize_memory(&self) {
        for node in self.open_cached_vmos() {
            if let Err(e) = node.handle.minimize_memory().await {
                warn!(
                    store_id = self.store.store_object_id(),
                    oid = node.object_id(),
                    error:? = e;
                    "Failed to minimize memory for remote VMO",
                );
            }
        }
    }

    fn terminate(&self) {
        // Collect live VMOs under `self.inner` and drop the lock before calling `vmo.terminate()`,
        // which acquires `PagerPacketReceiver::file` and calls `on_zero_children` -> `self.inner`.
        let vmos: Vec<Arc<RemoteVmo>> = {
            let inner = self.inner.lock();
            inner
                .map
                .values()
                .filter_map(|slot| match slot {
                    CacheSlot::Entry { weak, .. } => weak.upgrade(),
                    CacheSlot::Placeholder(_) => None,
                })
                .collect()
        };
        for vmo in vmos {
            vmo.terminate();
        }
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fuchsia::driver_pager::TestVmoDriverPager;
    use fidl::endpoints::create_proxy;
    use fxfs::filesystem::{FxFilesystemBuilder, OpenFxFilesystem};
    use fxfs::fsck;
    use fxfs::lsm_tree::persistent_layer::SyncPersistentLayer;
    use fxfs::lsm_tree::types::{Layer, LayerIterator};
    use fxfs::object_handle::{LayerObject, ObjectHandle, WriteObjectHandle};
    use fxfs::object_store::object_record::EncryptionKey;
    use fxfs::object_store::transaction::{LockKeys, Mutation, Options};
    use fxfs::object_store::volume::root_volume;
    use fxfs::object_store::{
        DirType, Directory, HandleOptions, MAX_INLINE_XATTR_SIZE, NewChildStoreOptions,
        StoreOptions, Timestamp,
    };
    use fxfs_crypt_common::CryptBase;
    use fxfs_crypto::{Crypt, ObjectType, key_to_cipher};
    use fxfs_insecure_crypto::new_insecure_crypt;
    use std::ops::Bound;
    use storage_device::DeviceHolder;
    use storage_device::fake_device::{FakeDevice, Op};
    use vmo_layer::VmoLayerObject;

    fn new_test_fs_builder() -> FxFilesystemBuilder {
        FxFilesystemBuilder::new().driver_pager(Some(TestVmoDriverPager::new()))
    }

    #[fuchsia::test]
    async fn test_remote_volume_layer_set() {
        let device = DeviceHolder::new(FakeDevice::new(16384, 512));
        let fs = new_test_fs_builder().format(device).await.unwrap();
        let root_vol = root_volume(fs.clone()).await.unwrap();
        let store = root_vol.new_volume("test_remote_vol", Default::default()).await.unwrap();

        let mut transaction =
            store.new_transaction(LockKeys::default(), Options::default()).await.unwrap();
        let _file =
            ObjectStore::create_object(&store, &mut transaction, HandleOptions::default(), None)
                .await
                .unwrap();
        transaction.commit().await.unwrap();
        store.flush().await.expect("flush failed");

        let remote_vol = FxRemoteVolume::new(store.clone(), None).unwrap();
        let layer_set = remote_vol.get_layer_set().expect("get_layer_set failed");
        assert!(!layer_set.layers.is_empty());

        remote_vol.terminate().await;
        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_remote_volume_close_fidl() {
        let device = DeviceHolder::new(FakeDevice::new(16384, 512));
        let fs = new_test_fs_builder().format(device).await.unwrap();
        let root_vol = root_volume(fs.clone()).await.unwrap();
        let store = root_vol.new_volume("test_remote_vol", Default::default()).await.unwrap();

        let unmounted = Arc::new(AtomicBool::new(false));
        let unmounted_clone = unmounted.clone();
        let unmount_fn: UnmountFn = Box::new(move || {
            Box::pin(async move {
                unmounted_clone.store(true, Ordering::Relaxed);
                Ok(())
            })
        });

        let remote_vol = FxRemoteVolume::new(store.clone(), Some(unmount_fn)).unwrap();

        let (proxy, server_end) = create_proxy::<ffxfs::RemoteVolumeMarker>();
        remote_vol.serve(server_end.into_stream());

        assert!(!unmounted.load(Ordering::Relaxed));

        // Call Close FIDL method.
        let close_res = proxy.close().await.expect("close FIDL call failed");
        assert!(close_res.is_ok());

        // Verify unmount callback was invoked.
        assert!(unmounted.load(Ordering::Relaxed));

        remote_vol.terminate().await;
        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_remote_volume_query_filesystem() {
        let device = DeviceHolder::new(FakeDevice::new(16384, 512));
        let fs = new_test_fs_builder().format(device).await.unwrap();
        let root_vol = root_volume(fs.clone()).await.unwrap();
        let store = root_vol.new_volume("test_remote_vol", Default::default()).await.unwrap();

        let remote_vol = FxRemoteVolume::new(store.clone(), None).unwrap();
        let (proxy, server_end) = create_proxy::<ffxfs::RemoteVolumeMarker>();
        remote_vol.serve(server_end.into_stream());

        let info = proxy
            .query_filesystem()
            .await
            .expect("query_filesystem FIDL failed")
            .map_err(zx::Status::err_from_raw)
            .expect("query_filesystem failed");
        assert_eq!(info, remote_vol.filesystem_info_for_volume());
        assert_eq!(info.fs_id, remote_vol.id());
        assert_eq!(info.block_size, store.block_size().get() as u32);

        drop(proxy);
        remote_vol.terminate().await;
        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_terminate_storage_cancellation_and_concurrency() {
        use std::time::Duration;

        let device = DeviceHolder::new(FakeDevice::new(16384, 512));
        let crypt = Arc::new(new_insecure_crypt());
        let (file_id, device) = {
            let fs = new_test_fs_builder().format(device).await.unwrap();
            let root_vol = root_volume(fs.clone()).await.unwrap();
            let store = root_vol
                .new_volume(
                    "enc_vol",
                    fxfs::object_store::NewChildStoreOptions {
                        options: fxfs::object_store::StoreOptions {
                            crypt: Some(crypt.clone()),
                            ..Default::default()
                        },
                        ..Default::default()
                    },
                )
                .await
                .unwrap();

            let mut transaction = store
                .new_transaction(
                    fxfs::object_store::transaction::LockKeys::default(),
                    Options::default(),
                )
                .await
                .unwrap();
            let file = ObjectStore::create_object(
                &store,
                &mut transaction,
                HandleOptions::default(),
                None,
            )
            .await
            .unwrap();
            let file_id = file.object_id();
            transaction.commit().await.unwrap();
            drop(file);

            let remote_vol = FxRemoteVolume::new(store.clone(), None).unwrap();
            let (proxy, server_end) = create_proxy::<ffxfs::RemoteVolumeMarker>();
            remote_vol.serve(server_end.into_stream());

            // Dirty the VMO through a child handle, then drop the child handle so dirty bytes stay
            // pinned in `node_cache` until `terminate_storage` flushes them.
            {
                let vmo = remote_vol.get_or_load_vmo_locked(file_id).await.unwrap();
                vmo.handle.truncate(4096).await.unwrap();
                vmo.handle.flush(FlushType::Sync).await.unwrap();
                let child = vmo.get_child_vmo(fio::VmoFlags::READ | fio::VmoFlags::WRITE).unwrap();
                fasync::unblock(move || {
                    child.write(b"survives cancellation", 0).unwrap();
                })
                .await;
            }
            while remote_vol.pager_dirty_byte_count.load(Ordering::Relaxed) == 0 {
                fasync::Timer::new(Duration::from_millis(1)).await;
            }

            // Hold an active guard on `pager_scope` so `terminate_storage` pauses mid-teardown.
            let hold_guard = remote_vol.pager_scope().try_active_guard().unwrap();

            // Dropping the FIDL client triggers `handle_requests -> unmount -> terminate_storage()`
            // inside `self.scope`.
            drop(proxy);
            while remote_vol.terminate_storage_task.lock().is_none() {
                fasync::Timer::new(Duration::from_millis(1)).await;
            }

            // Calling `terminate()` cancels `self.scope` while `handle_requests` is suspended
            // inside `terminate_storage()`. Both `terminate()` and a concurrent
            // `terminate_storage()` call must stay pending until teardown completes rather than
            // returning early.
            {
                let mut term_fut = std::pin::pin!(remote_vol.terminate());
                let mut concurrent_term_fut = std::pin::pin!(remote_vol.terminate_storage());
                assert!(futures::poll!(term_fut.as_mut()).is_pending());
                assert!(futures::poll!(concurrent_term_fut.as_mut()).is_pending());
                assert!(store.is_unlocked());

                drop(hold_guard);
                futures::join!(term_fut, concurrent_term_fut);
            }

            assert!(!store.is_unlocked());
            assert_eq!(remote_vol.pager_dirty_byte_count.load(Ordering::Relaxed), 0);
            drop(remote_vol);
            drop(store);
            drop(root_vol);
            fs.close().await.expect("close failed");
            (file_id, fs.take_device().await)
        };

        device.reopen(false);
        let fs = fxfs::filesystem::FxFilesystem::open(device).await.unwrap();
        let root_vol = root_volume(fs.clone()).await.unwrap();
        let store = root_vol
            .volume(
                "enc_vol",
                fxfs::object_store::StoreOptions { crypt: Some(crypt), ..Default::default() },
            )
            .await
            .unwrap();
        let handle =
            ObjectStore::open_object(&store, file_id, HandleOptions::default()).await.unwrap();
        assert_eq!(handle.get_size(), 4096);
        let contents = handle.contents(4096).await.unwrap();
        assert_eq!(&contents[..21], b"survives cancellation");
        drop(handle);
        store.lock().await.unwrap();
        fs.close().await.expect("close failed");
    }

    #[fuchsia::test(threads = 4)]
    async fn test_child_vmo_flags_private_clone_and_zero_children() {
        use std::time::Duration;

        let device = DeviceHolder::new(FakeDevice::new(16384, 512));
        let fs = new_test_fs_builder().format(device).await.unwrap();
        let root_vol = root_volume(fs.clone()).await.unwrap();
        let store = root_vol.new_volume("child_vmo_vol", Default::default()).await.unwrap();

        let mut transaction = store
            .new_transaction(
                fxfs::object_store::transaction::LockKeys::default(),
                Options::default(),
            )
            .await
            .unwrap();
        let file =
            ObjectStore::create_object(&store, &mut transaction, HandleOptions::default(), None)
                .await
                .unwrap();
        let file_id = file.object_id();
        transaction.commit().await.unwrap();
        {
            let payload = b"base-bytes!";
            let mut buf = file.allocate_buffer(payload.len()).await;
            buf.as_mut_ptr_slice().copy_from_slice(payload);
            file.write_or_append(Some(0), buf.as_ref()).await.unwrap();
        }
        drop(file);

        let remote_vol = FxRemoteVolume::new(store.clone(), None).unwrap();
        let child_ref = {
            let vmo = remote_vol.get_or_load_vmo_locked(file_id).await.unwrap();
            assert_eq!(vmo.get_child_vmo(fio::VmoFlags::EXECUTE), Err(zx::Status::NOT_SUPPORTED));
            assert_eq!(
                vmo.get_child_vmo(fio::VmoFlags::PRIVATE_CLONE | fio::VmoFlags::SHARED_BUFFER),
                Err(zx::Status::INVALID_ARGS)
            );

            // Writable PRIVATE_CLONE isolates writes and resize without mutating the backing file.
            let cow = vmo
                .get_child_vmo(
                    fio::VmoFlags::READ | fio::VmoFlags::WRITE | fio::VmoFlags::PRIVATE_CLONE,
                )
                .unwrap();
            fasync::unblock(move || {
                let mut out = [0u8; 11];
                cow.read(&mut out, 0).unwrap();
                assert_eq!(&out, b"base-bytes!");
                cow.set_size(8192).unwrap();
                cow.write(b"cow-only!!!", 0).unwrap();
            })
            .await;

            // Read-only PRIVATE_CLONE grants SET_PROPERTY (for name) without WRITE/RESIZE.
            let ro_cow =
                vmo.get_child_vmo(fio::VmoFlags::READ | fio::VmoFlags::PRIVATE_CLONE).unwrap();
            ro_cow.set_name(&zx::Name::new("ro-cow").unwrap()).unwrap();
            assert_eq!(ro_cow.set_size(8192), Err(zx::Status::ACCESS_DENIED));
            assert_eq!(ro_cow.set_content_size(&4), Err(zx::Status::ACCESS_DENIED));
            assert_eq!(ro_cow.write(b"x", 0), Err(zx::Status::ACCESS_DENIED));
            drop(ro_cow);

            vmo.get_child_vmo(fio::VmoFlags::READ).unwrap()
        };

        // Backing file contents remain unchanged; child reference keeps `RemoteVmo` cached.
        assert_eq!(remote_vol.pager_dirty_byte_count.load(Ordering::Relaxed), 0);
        assert!(remote_vol.node_cache.inner.lock().map.contains_key(&file_id));

        // Dropping the last child triggers `VMO_ZERO_CHILDREN` and evicts the clean entry.
        drop(child_ref);
        while remote_vol.node_cache.inner.lock().map.contains_key(&file_id) {
            fasync::Timer::new(Duration::from_millis(1)).await;
        }

        // Re-arm a child watch, then verify `terminate()` tears down `pager_scope` and cache
        // cleanly without leaking `RemoteVmo -> FxRemoteVolume`.
        let leaked_ref = remote_vol
            .get_or_load_vmo_locked(file_id)
            .await
            .unwrap()
            .get_child_vmo(fio::VmoFlags::READ)
            .unwrap();
        remote_vol.terminate().await;
        assert!(remote_vol.node_cache.inner.lock().map.is_empty());
        drop(leaked_ref);
        assert_eq!(Arc::strong_count(&remote_vol), 1);

        let check_handle =
            ObjectStore::open_object(&store, file_id, HandleOptions::default()).await.unwrap();
        assert_eq!(check_handle.get_size(), 11);
        assert_eq!(&*check_handle.contents(11).await.unwrap(), b"base-bytes!");
        drop(check_handle);

        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_dirty_pinning_flush_and_remount() {
        use std::time::Duration;

        let device = DeviceHolder::new(FakeDevice::new(16384, 512));
        let (file_id, device) = {
            let fs = new_test_fs_builder().format(device).await.unwrap();
            let root_vol = root_volume(fs.clone()).await.unwrap();
            let store = root_vol.new_volume("dirty_pin_vol", Default::default()).await.unwrap();

            let mut transaction = store
                .new_transaction(
                    fxfs::object_store::transaction::LockKeys::default(),
                    Options::default(),
                )
                .await
                .unwrap();
            let file = ObjectStore::create_object(
                &store,
                &mut transaction,
                HandleOptions::default(),
                None,
            )
            .await
            .unwrap();
            let file_id = file.object_id();
            transaction.commit().await.unwrap();
            drop(file);

            let remote_vol = FxRemoteVolume::new(store.clone(), None).unwrap();
            {
                let vmo = remote_vol.get_or_load_vmo_locked(file_id).await.unwrap();
                vmo.handle.truncate(4096).await.unwrap();
                vmo.handle.flush(FlushType::Sync).await.unwrap();
                let child = vmo.get_child_vmo(fio::VmoFlags::READ | fio::VmoFlags::WRITE).unwrap();
                fasync::unblock(move || {
                    child.write(b"dirty-pinned", 0).unwrap();
                })
                .await;
            }

            // Wait for `VMO_ZERO_CHILDREN` to run; `open_count` drops to 0 while `dirty` stays
            // Some.
            loop {
                let pinned = {
                    let inner = remote_vol.node_cache.inner.lock();
                    match inner.map.get(&file_id) {
                        Some(CacheSlot::Entry { weak, dirty }) => {
                            dirty.as_ref().is_some_and(|v| v.open_count() == 0)
                                && weak.strong_count() > 0
                        }
                        _ => false,
                    }
                };
                if pinned {
                    break;
                }
                fasync::Timer::new(Duration::from_millis(1)).await;
            }
            assert!(remote_vol.pager_dirty_byte_count.load(Ordering::Relaxed) > 0);

            // Flushing all files persists the dirty pages and unpins/evicts the clean entry.
            remote_vol.flush_all_files(FlushType::Sync).await;
            assert_eq!(remote_vol.pager_dirty_byte_count.load(Ordering::Relaxed), 0);
            assert!(!remote_vol.node_cache.inner.lock().map.contains_key(&file_id));

            remote_vol.terminate().await;
            drop(remote_vol);
            drop(store);
            drop(root_vol);
            fs.close().await.expect("close failed");
            (file_id, fs.take_device().await)
        };

        device.reopen(false);
        let fs = fxfs::filesystem::FxFilesystem::open(device).await.unwrap();
        let root_vol = root_volume(fs.clone()).await.unwrap();
        let store = root_vol.volume("dirty_pin_vol", Default::default()).await.unwrap();
        let handle =
            ObjectStore::open_object(&store, file_id, HandleOptions::default()).await.unwrap();
        let contents = handle.contents(4096).await.unwrap();
        assert_eq!(&contents[..12], b"dirty-pinned");
        drop(handle);
        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_failed_last_chance_flush_force_clean() {
        use std::time::Duration;
        use storage_device::fake_device::Op;

        let fail_writes = Arc::new(AtomicBool::new(false));
        let fail_writes_cb = fail_writes.clone();
        let mut fake_device = FakeDevice::new(16384, 512);
        fake_device.set_op_callback(move |op| match op {
            Op::Write if fail_writes_cb.load(Ordering::Relaxed) => {
                Err(anyhow::anyhow!("injected write failure"))
            }
            _ => Ok(()),
        });
        let fs = new_test_fs_builder().format(DeviceHolder::new(fake_device)).await.unwrap();
        let root_vol = root_volume(fs.clone()).await.unwrap();
        let store = root_vol.new_volume("force_clean_vol", Default::default()).await.unwrap();

        let mut transaction = store
            .new_transaction(
                fxfs::object_store::transaction::LockKeys::default(),
                Options::default(),
            )
            .await
            .unwrap();
        let file =
            ObjectStore::create_object(&store, &mut transaction, HandleOptions::default(), None)
                .await
                .unwrap();
        let file_id = file.object_id();
        transaction.commit().await.unwrap();
        drop(file);

        let remote_vol = FxRemoteVolume::new(store.clone(), None).unwrap();
        {
            let vmo = remote_vol.get_or_load_vmo_locked(file_id).await.unwrap();
            vmo.handle.truncate(4096).await.unwrap();
            vmo.handle.flush(FlushType::Sync).await.unwrap();
            let child = vmo.get_child_vmo(fio::VmoFlags::READ | fio::VmoFlags::WRITE).unwrap();
            fasync::unblock(move || {
                child.write(b"lost-on-error", 0).unwrap();
            })
            .await;
        }
        loop {
            let pinned = {
                let inner = remote_vol.node_cache.inner.lock();
                match inner.map.get(&file_id) {
                    Some(CacheSlot::Entry { weak, dirty }) => {
                        dirty.as_ref().is_some_and(|v| v.open_count() == 0)
                            && weak.strong_count() > 0
                    }
                    _ => false,
                }
            };
            if pinned {
                break;
            }
            fasync::Timer::new(Duration::from_millis(1)).await;
        }
        assert!(remote_vol.pager_dirty_byte_count.load(Ordering::Relaxed) > 0);

        // Fail device writes during `FlushType::LastChance` flush; `force_clean` must discard dirty
        // pages, clear the dirty pin, and return `pager_dirty_byte_count` to 0 without panicking
        // on `PagedObjectHandle::drop`.
        fail_writes.store(true, Ordering::Relaxed);
        remote_vol.flush_all_files(FlushType::LastChance).await;
        fail_writes.store(false, Ordering::Relaxed);

        assert_eq!(remote_vol.pager_dirty_byte_count.load(Ordering::Relaxed), 0);
        assert!(!remote_vol.node_cache.inner.lock().map.contains_key(&file_id));

        remote_vol.terminate().await;
        let _ = fs.close().await;
    }

    #[fuchsia::test]
    async fn test_node_cache_placeholder_contention() {
        let device = DeviceHolder::new(FakeDevice::new(16384, 512));
        let fs = new_test_fs_builder().format(device).await.unwrap();
        let root_vol = root_volume(fs.clone()).await.unwrap();
        let store = root_vol.new_volume("placeholder_vol", Default::default()).await.unwrap();

        let mut transaction = store
            .new_transaction(
                fxfs::object_store::transaction::LockKeys::default(),
                Options::default(),
            )
            .await
            .unwrap();
        let file =
            ObjectStore::create_object(&store, &mut transaction, HandleOptions::default(), None)
                .await
                .unwrap();
        let file_id = file.object_id();
        transaction.commit().await.unwrap();
        drop(file);

        let remote_vol = FxRemoteVolume::new(store.clone(), None).unwrap();

        let p1 = match remote_vol.node_cache.get_or_reserve(file_id).await.unwrap() {
            NodeGetResult::Placeholder(p) => p,
            NodeGetResult::Vmo(_) => panic!("expected placeholder"),
        };

        let mut waiter_a = std::pin::pin!(remote_vol.node_cache.get_or_reserve(file_id));
        let mut waiter_b = std::pin::pin!(remote_vol.node_cache.get_or_reserve(file_id));
        assert!(futures::poll!(waiter_a.as_mut()).is_pending());
        assert!(futures::poll!(waiter_b.as_mut()).is_pending());

        // Dropping `p1` without committing wakes waiters so one acquires the replacement
        // placeholder.
        drop(p1);
        let p2 = match waiter_a.await.unwrap() {
            NodeGetResult::Placeholder(p) => p,
            NodeGetResult::Vmo(_) => panic!("expected replacement placeholder after drop"),
        };
        assert!(futures::poll!(waiter_b.as_mut()).is_pending());

        let handle =
            ObjectStore::open_object(&remote_vol, file_id, HandleOptions::default()).await.unwrap();
        let vmo = RemoteVmo::new(handle);
        p2.commit(&vmo);

        // Committing `p2` wakes `waiter_b` with a handle to the committed `RemoteVmo`.
        let vmo_b = match waiter_b.await.unwrap() {
            NodeGetResult::Vmo(opened) => opened,
            NodeGetResult::Placeholder(_) => panic!("expected committed VMO"),
        };
        assert!(Arc::ptr_eq(&*vmo, &*vmo_b));

        drop((vmo, vmo_b));
        remote_vol.terminate().await;
        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_node_cache_evicts_key_unless_superseded() {
        let device = DeviceHolder::new(FakeDevice::new(16384, 512));
        let fs = new_test_fs_builder().format(device).await.unwrap();
        let root_vol = root_volume(fs.clone()).await.unwrap();
        let crypt = Arc::new(new_insecure_crypt());
        let store = root_vol
            .new_volume(
                "vmo_evict_vol",
                fxfs::object_store::NewChildStoreOptions {
                    options: fxfs::object_store::StoreOptions {
                        crypt: Some(crypt),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let mut transaction = store
            .new_transaction(
                fxfs::object_store::transaction::LockKeys::default(),
                Options::default(),
            )
            .await
            .unwrap();
        let file =
            ObjectStore::create_object(&store, &mut transaction, HandleOptions::default(), None)
                .await
                .unwrap();
        let file_id = file.object_id();
        transaction.commit().await.unwrap();
        drop(file);
        store.clear_caches();
        assert!(store.key_manager().get(file_id).await.unwrap().is_none());

        let remote_vol = FxRemoteVolume::new(store.clone(), None).unwrap();

        // Dropping a committed `RemoteVmo` removes its cache slot and evicts its cached key.
        let p0 = match remote_vol.node_cache.get_or_reserve(file_id).await.unwrap() {
            NodeGetResult::Placeholder(p) => p,
            NodeGetResult::Vmo(_) => panic!("expected placeholder"),
        };
        let handle0 =
            ObjectStore::open_object(&remote_vol, file_id, HandleOptions::default()).await.unwrap();
        let vmo0 = RemoteVmo::new(handle0);
        p0.commit(&vmo0);
        let _ = vmo0.handle.uncached_handle().get_key(None).await.unwrap();
        assert!(store.key_manager().get(file_id).await.unwrap().is_some());
        drop(vmo0);
        assert!(!remote_vol.node_cache.inner.lock().map.contains_key(&file_id));
        assert!(store.key_manager().get(file_id).await.unwrap().is_none());

        // A dead weak entry in `node_cache` does not block `get_or_reserve`, and dropping an
        // uncached/superseded `RemoteVmo` does not evict a live replacement's entry or key.
        let dead_handle =
            ObjectStore::open_object(&remote_vol, file_id, HandleOptions::default()).await.unwrap();
        let dead_vmo = RemoteVmo::new(dead_handle);
        let dead_weak = Arc::downgrade(&*dead_vmo);
        drop(dead_vmo);
        assert_eq!(dead_weak.strong_count(), 0);
        remote_vol
            .node_cache
            .inner
            .lock()
            .map
            .insert(file_id, CacheSlot::Entry { weak: dead_weak, dirty: None });

        let p1 = match remote_vol.node_cache.get_or_reserve(file_id).await.unwrap() {
            NodeGetResult::Placeholder(p) => p,
            NodeGetResult::Vmo(_) => panic!("expected placeholder over dead weak entry"),
        };
        let stale_handle =
            ObjectStore::open_object(&remote_vol, file_id, HandleOptions::default()).await.unwrap();
        let stale_vmo = RemoteVmo::new(stale_handle);
        let live_handle =
            ObjectStore::open_object(&remote_vol, file_id, HandleOptions::default()).await.unwrap();
        let live_vmo = RemoteVmo::new(live_handle);
        p1.commit(&live_vmo);
        let _ = live_vmo.handle.uncached_handle().get_key(None).await.unwrap();
        assert!(store.key_manager().get(file_id).await.unwrap().is_some());

        drop(stale_vmo);
        assert!(matches!(
            remote_vol.node_cache.inner.lock().map.get(&file_id),
            Some(CacheSlot::Entry { weak, .. })
                if std::ptr::eq(weak.as_ptr(), Arc::as_ptr(&*live_vmo))
        ));
        assert!(store.key_manager().get(file_id).await.unwrap().is_some());

        drop(live_vmo);
        assert!(!remote_vol.node_cache.inner.lock().map.contains_key(&file_id));
        assert!(store.key_manager().get(file_id).await.unwrap().is_none());

        // Dropping a `RemoteVmo` after `terminate()` locks the encrypted store (clearing
        // `store_info`) must not panic in `RemoteNodeCache::remove`.
        let p2 = match remote_vol.node_cache.get_or_reserve(file_id).await.unwrap() {
            NodeGetResult::Placeholder(p) => p,
            NodeGetResult::Vmo(_) => panic!("expected placeholder"),
        };
        let after_lock_handle =
            ObjectStore::open_object(&remote_vol, file_id, HandleOptions::default()).await.unwrap();
        let after_lock_vmo = RemoteVmo::new(after_lock_handle);
        p2.commit(&after_lock_vmo);
        let _ = after_lock_vmo.handle.uncached_handle().get_key(None).await.unwrap();
        let after_lock_arc = (*after_lock_vmo).clone();
        drop(after_lock_vmo);

        remote_vol.terminate().await;
        assert!(!store.is_unlocked());
        drop(after_lock_arc);
        assert!(!remote_vol.node_cache.inner.lock().map.contains_key(&file_id));

        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_fs_inspect_volume_data() {
        let device = DeviceHolder::new(FakeDevice::new(16384, 512));
        let fs = new_test_fs_builder().format(device).await.unwrap();
        let root_vol = root_volume(fs.clone()).await.unwrap();
        let store = root_vol.new_volume("inspect_vol", Default::default()).await.unwrap();

        let remote_vol = FxRemoteVolume::new(store.clone(), None).unwrap();
        assert!(remote_vol.get_volume_data().await.is_some());

        remote_vol.terminate().await;
        assert!(remote_vol.get_volume_data().await.is_none());
        fs.close().await.expect("close failed");
    }

    #[fuchsia::test(threads = 4)]
    async fn test_remote_volume_get_backing_memory_and_stream_io() {
        let env = StatelessTestEnv::new_encrypted().await;
        let mut txn =
            env.store.new_transaction(LockKeys::default(), Options::default()).await.unwrap();
        let fscrypt_file = ObjectStore::create_object(
            &env.store,
            &mut txn,
            HandleOptions::default(),
            Some([0u8; 16].into()),
        )
        .await
        .unwrap();
        let fscrypt_file_id = fscrypt_file.object_id();
        txn.commit().await.unwrap();

        let payload = b"encrypted file read test";
        {
            let mut buf = fscrypt_file.allocate_buffer(payload.len()).await;
            buf.as_mut_ptr_slice().copy_from_slice(payload);
            fscrypt_file.write_or_append(Some(0), buf.as_ref()).await.unwrap();
        }
        // Drop the creation handle before `get_backing_memory` opens the cached `RemoteVmo`.
        drop(fscrypt_file);

        let vmo_1 = env
            .get_vmo(fscrypt_file_id, fio::VmoFlags::READ)
            .await
            .expect("get_backing_memory #1 failed");
        let vmo_2 = env
            .get_vmo(fscrypt_file_id, fio::VmoFlags::READ)
            .await
            .expect("get_backing_memory #2 failed");
        assert_eq!(stream_read(&vmo_1, 0, payload.len()).await, payload);
        assert_eq!(vmo_1.write(&[0], 0), Err(zx::Status::ACCESS_DENIED));

        // Dropping the first child VMO preserves the shared `RemoteVmo` and key for the second.
        drop(vmo_1);
        assert_eq!(stream_read(&vmo_2, 0, payload.len()).await, payload);
        drop(vmo_2);

        assert_eq!(
            env.get_vmo(fscrypt_file_id, fio::VmoFlags::EXECUTE).await,
            Err(zx::Status::NOT_SUPPORTED)
        );
        assert_eq!(
            env.get_vmo(env.store.root_directory_object_id(), fio::VmoFlags::READ).await,
            Err(zx::Status::NOT_SUPPORTED)
        );
        assert_eq!(env.get_vmo(999_999, fio::VmoFlags::READ).await, Err(zx::Status::NOT_FOUND));

        env.close().await;
    }

    async fn wait_until<F, Fut>(mut predicate: F)
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = bool>,
    {
        while !predicate().await {
            fasync::Timer::new(fasync::MonotonicInstant::after(
                zx::MonotonicDuration::from_millis(5),
            ))
            .await;
        }
    }

    async fn stream_write(vmo: &zx::Vmo, offset: u64, data: &[u8]) {
        let stream = zx::Stream::create(
            zx::StreamOptions::MODE_READ | zx::StreamOptions::MODE_WRITE,
            vmo,
            0,
        )
        .unwrap();
        let bytes = data.to_vec();
        fuchsia_async::unblock(move || {
            stream.write_at(zx::StreamWriteOptions::empty(), offset, &bytes).unwrap();
        })
        .await;
    }

    async fn stream_read(vmo: &zx::Vmo, offset: u64, len: usize) -> Vec<u8> {
        let stream = zx::Stream::create(zx::StreamOptions::MODE_READ, vmo, 0).unwrap();
        fuchsia_async::unblock(move || {
            stream.read_at_to_vec(zx::StreamReadOptions::empty(), offset, len).unwrap()
        })
        .await
    }

    struct StatelessTestEnv {
        fs: OpenFxFilesystem,
        store: Arc<ObjectStore>,
        root_dir: Directory<ObjectStore>,
        remote_vol: Arc<FxRemoteVolume>,
        proxy: ffxfs::RemoteVolumeProxy,
        crypt: Option<Arc<CryptBase>>,
    }

    impl StatelessTestEnv {
        async fn new() -> Self {
            Self::create(None).await
        }

        async fn new_encrypted() -> Self {
            Self::create(Some(Arc::new(new_insecure_crypt()))).await
        }

        async fn create(crypt: Option<Arc<CryptBase>>) -> Self {
            let device = DeviceHolder::new(FakeDevice::new(32768, 512));
            let fs = new_test_fs_builder().format(device).await.unwrap();
            let root_vol = root_volume(fs.clone()).await.unwrap();
            let store_opts = match &crypt {
                Some(crypt) => NewChildStoreOptions {
                    options: StoreOptions {
                        crypt: Some(crypt.clone() as Arc<dyn Crypt>),
                        ..Default::default()
                    },
                    ..Default::default()
                },
                None => NewChildStoreOptions::default(),
            };
            let store = root_vol.new_volume("remote_test_vol", store_opts).await.unwrap();
            Self::from_store(fs, store, crypt).await
        }

        async fn from_store(
            fs: OpenFxFilesystem,
            store: Arc<ObjectStore>,
            crypt: Option<Arc<CryptBase>>,
        ) -> Self {
            let root_dir = Directory::open(&store, store.root_directory_object_id()).await.unwrap();
            let remote_vol = FxRemoteVolume::new(store.clone(), None).unwrap();
            let (proxy, server_end) = create_proxy::<ffxfs::RemoteVolumeMarker>();
            remote_vol.serve(server_end.into_stream());
            Self { fs, store, root_dir, remote_vol, proxy, crypt }
        }

        async fn root_txn(&self) -> fxfs::object_store::transaction::Transaction<'_> {
            self.store
                .new_transaction(
                    lock_keys![LockKey::object(
                        self.store.store_object_id(),
                        self.root_dir.object_id(),
                    )],
                    Options::default(),
                )
                .await
                .unwrap()
        }

        async fn create_file(&self, name: &str) -> u64 {
            let mut txn = self.root_txn().await;
            let oid = self.root_dir.create_child_file(&mut txn, name).await.unwrap().object_id();
            txn.commit().await.unwrap();
            oid
        }

        async fn create_dir(&self, name: &str) -> u64 {
            let mut txn = self.root_txn().await;
            let oid = self.root_dir.create_child_dir(&mut txn, name).await.unwrap().object_id();
            txn.commit().await.unwrap();
            oid
        }

        async fn create_symlink(&self, name: &str, target: &[u8]) -> u64 {
            let mut txn = self.root_txn().await;
            let oid = self.root_dir.create_symlink(&mut txn, target, name).await.unwrap();
            txn.commit().await.unwrap();
            oid
        }

        /// Stages a graveyarded `NonInlineSymlink` with an empty `AttributeId::DATA`. If
        /// `fscrypt_wrapping_key_id` is `Some`, creates and attaches an `FSCRYPT_KEY_ID` symlink
        /// key and returns its cipher so callers can encrypt a target payload.
        async fn stage_non_inline_symlink(
            &self,
            fscrypt_wrapping_key_id: Option<[u8; 16]>,
        ) -> (u64, Option<Arc<dyn fxfs_crypto::Cipher>>) {
            let oid = {
                let mut dummy_txn = self.root_txn().await;
                self.root_dir.create_symlink(&mut dummy_txn, b"x", "__alloc_id").await.unwrap()
            };
            let store_id = self.store.store_object_id();
            let graveyard_dir_id = self.store.graveyard_directory_object_id();
            let mut txn = self
                .store
                .new_transaction(
                    lock_keys![LockKey::object(store_id, graveyard_dir_id)],
                    Options::default(),
                )
                .await
                .unwrap();
            let now = Timestamp::now();
            txn.add(
                store_id,
                Mutation::insert_object(
                    ObjectKey::object(oid),
                    ObjectValue::non_inline_symlink(now, now, None),
                ),
            );
            txn.add(
                store_id,
                Mutation::replace_or_insert_object(
                    ObjectKey::attribute(oid, AttributeId::DATA, AttributeKey::Attribute),
                    ObjectValue::attribute(0, false),
                ),
            );
            txn.add(
                store_id,
                Mutation::replace_or_insert_object(
                    ObjectKey::graveyard_entry(graveyard_dir_id, oid),
                    ObjectValue::Some,
                ),
            );
            let cipher = if let Some(wrapping_key_id) = fscrypt_wrapping_key_id {
                let crypt = self.crypt.as_ref().expect("fscrypt requires encrypted store");
                let (key, unwrapped) = <_ as Crypt>::create_key_with_id(
                    &**crypt,
                    oid,
                    wrapping_key_id,
                    ObjectType::Symlink,
                    fio::FscryptPolicyFlags::empty(),
                )
                .await
                .unwrap();
                let cipher = key_to_cipher(&key, &unwrapped).unwrap();
                txn.add(
                    store_id,
                    Mutation::insert_object(
                        ObjectKey::keys(oid),
                        ObjectValue::keys(vec![(FSCRYPT_KEY_ID, key)].into()),
                    ),
                );
                Some(cipher)
            } else {
                None
            };
            txn.commit().await.unwrap();
            (oid, cipher)
        }

        async fn get_vmo(
            &self,
            object_id: u64,
            flags: fio::VmoFlags,
        ) -> Result<zx::Vmo, zx::Status> {
            self.proxy
                .get_backing_memory(object_id, flags)
                .await
                .expect("get_backing_memory FIDL")
                .map_err(zx::Status::err_from_raw)
        }

        async fn write_xattr(
            &self,
            object_id: u64,
            value: &[u8],
        ) -> Result<AttributeId, zx::Status> {
            self.proxy
                .write_attribute(object_id, ffxfs::AttributeTarget::NewExtendedAttribute, value)
                .await
                .expect("write_attribute FIDL")
                .map(AttributeId)
                .map_err(zx::Status::err_from_raw)
        }

        async fn write_symlink_data(
            &self,
            object_id: u64,
            value: &[u8],
        ) -> Result<AttributeId, zx::Status> {
            self.proxy
                .write_attribute(object_id, ffxfs::AttributeTarget::Data, value)
                .await
                .expect("write_attribute FIDL")
                .map(AttributeId)
                .map_err(zx::Status::err_from_raw)
        }

        async fn read_attr(
            &self,
            object_id: u64,
            attribute_id: AttributeId,
        ) -> Result<Vec<u8>, zx::Status> {
            self.proxy
                .read_attribute(object_id, attribute_id.raw())
                .await
                .expect("read_attribute FIDL")
                .map_err(zx::Status::err_from_raw)
        }

        async fn sync(&self, object_id: u64) -> Result<(), zx::Status> {
            self.proxy.sync(object_id).await.expect("sync FIDL").map_err(zx::Status::err_from_raw)
        }

        async fn write_file_bytes(&self, object_id: u64, data: &[u8]) {
            let vmo =
                self.get_vmo(object_id, fio::VmoFlags::READ | fio::VmoFlags::WRITE).await.unwrap();
            stream_write(&vmo, 0, data).await;
        }

        async fn close(self) {
            let _ = self.proxy.close().await;
            self.remote_vol.wait().await;
            let _ = self.fs.close().await;
        }

        async fn close_and_fsck(self) {
            let _ = self.proxy.close().await;
            self.remote_vol.wait().await;
            let opts = fsck::FsckOptions { fail_on_warning: true, ..Default::default() };
            fsck::fsck_with_options(self.fs.clone(), &opts).await.expect("fsck failed");
            fsck::fsck_volume_with_options(
                &self.fs,
                &opts,
                self.store.store_object_id(),
                self.crypt.map(|c| c as Arc<dyn Crypt>),
            )
            .await
            .expect("fsck_volume failed");
            self.fs.close().await.unwrap();
        }

        async fn close_and_take_device(self) -> (DeviceHolder, u64, Option<Arc<dyn Crypt>>) {
            let store_id = self.store.store_object_id();
            self.proxy.close().await.unwrap().unwrap();
            self.remote_vol.wait().await;
            let Self { fs, store, root_dir, remote_vol, proxy, crypt } = self;
            drop((proxy, remote_vol, root_dir, store));
            fs.close().await.unwrap();
            (fs.take_device().await, store_id, crypt.map(|c| c as Arc<dyn Crypt>))
        }
    }

    #[fuchsia::test]
    async fn test_get_layer_set_requires_vmo_backed_layers_and_rejects_missing_handle() {
        // Without a `DriverPager`, persistent layers have no backing VMO and `get_layer_set` fails
        // with `FxfsError::NotSupported`.
        {
            let device = DeviceHolder::new(FakeDevice::new(16384, 512));
            let fs = FxFilesystemBuilder::new().format(device).await.unwrap();
            let root_vol = root_volume(fs.clone()).await.unwrap();
            let store = root_vol.new_volume("no_pager_vol", Default::default()).await.unwrap();
            store.flush().await.expect("flush failed");

            let remote_vol = FxRemoteVolume::new(store.clone(), None).unwrap();
            let err = remote_vol.get_layer_set().expect_err("expected NotSupported error");
            assert!(FxfsError::NotSupported.matches(&err), "unexpected error: {err:?}");

            remote_vol.terminate().await;
            drop((remote_vol, store, root_vol));
            fs.close().await.unwrap();
        }

        let device = DeviceHolder::new(FakeDevice::new(16384, 512));
        let fs = new_test_fs_builder().format(device).await.unwrap();
        let root_vol = root_volume(fs.clone()).await.unwrap();
        let store = root_vol.new_volume("paged_layers_vol", Default::default()).await.unwrap();
        let oid = store.root_directory_object_id();

        let key = ObjectKey::extended_attribute(oid, b"user.test".to_vec());
        let expected_value = b"hello_layer_vmo".to_vec();
        let mut txn = store
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), oid)],
                Options::default(),
            )
            .await
            .unwrap();
        txn.add(
            store.store_object_id(),
            Mutation::replace_or_insert_object(
                key.clone(),
                ObjectValue::inline_extended_attribute(expected_value.clone()),
            ),
        );
        txn.commit().await.unwrap();
        store.flush().await.expect("flush failed");

        let remote_vol = FxRemoteVolume::new(store.clone(), None).unwrap();
        let layer_set = remote_vol.get_layer_set().expect("get_layer_set failed");
        assert_eq!(layer_set.layers.len(), 1);
        let layer_file = layer_set.layers.into_iter().next().unwrap();

        let rights = layer_file.vmo.basic_info().unwrap().rights;
        assert!(!rights.contains(zx::Rights::WRITE));
        assert!(!rights.contains(zx::Rights::SIGNAL));
        assert!(rights.contains(zx::Rights::WAIT));

        let vmo_obj = Arc::new(
            // SAFETY: `get_layer_set` returns read-only handles to immutable persistent layer
            // files whose contents are never mutated while mapped.
            unsafe { VmoLayerObject::new(layer_file.vmo, layer_file.object_id, fs.block_size()) }
                .unwrap(),
        );
        let persistent_layer: Arc<SyncPersistentLayer<ObjectKey, ObjectValue>> =
            SyncPersistentLayer::open(vmo_obj.clone()).expect("SyncPersistentLayer::open failed");
        let iter = persistent_layer.seek(Bound::Included(&key)).await.unwrap();
        let item = iter.get().expect("missing xattr in layer VMO");
        assert_eq!(item.key, &key);
        assert_eq!(item.value, &ObjectValue::inline_extended_attribute(expected_value));

        // Verify mapper I/O error signals (`USER_0`) on the backing layer VMO remain visible on
        // the duplicated handle returned by `get_layer_set`.
        assert!(!vmo_obj.has_io_error());
        let backing_layers = store.tree().immutable_layer_set();
        let backing_vmo = backing_layers
            .layers
            .first()
            .and_then(|layer| layer.handle())
            .and_then(|handle| handle.get_vmo())
            .expect("missing backing layer VMO");
        backing_vmo.signal(zx::Signals::empty(), zx::Signals::USER_0).unwrap();
        assert!(vmo_obj.has_io_error());

        // An in-memory `SkipListLayer` (`handle() == None`) in `immutable_layer_set()` fails with
        // `FxfsError::Inconsistent`.
        store.tree().seal();
        let err = remote_vol.get_layer_set().expect_err("expected Inconsistent error");
        assert!(FxfsError::Inconsistent.matches(&err), "unexpected error: {err:?}");

        remote_vol.terminate().await;
        fs.close().await.unwrap();
    }

    #[fuchsia::test(threads = 4)]
    async fn test_attribute_rpcs_and_validation() {
        // Part A: Unencrypted volume - WriteAttribute & ReadAttribute across out-of-line xattrs
        // (File, Directory, root_dir, Symlink, NonInlineSymlink) and NonInlineSymlink DATA +
        // input validation.
        {
            let env = StatelessTestEnv::new().await;
            let file_id = env.create_file("xattr_file").await;
            let dir_id = env.create_dir("xattr_dir").await;
            let sym_id = env.create_symlink("xattr_sym", b"target").await;
            let non_inline_sym_id = env.create_symlink("non_inline_sym", &[b'x'; 1024]).await;
            let root_dir_id = env.store.root_directory_object_id();

            for (idx, oid) in
                [file_id, dir_id, root_dir_id, sym_id, non_inline_sym_id].into_iter().enumerate()
            {
                let payload: Vec<u8> = (0..(MAX_INLINE_XATTR_SIZE + 5123))
                    .map(|i| ((i + idx * 17) & 0xff) as u8)
                    .collect();
                let attr_id = env
                    .write_xattr(oid, &payload)
                    .await
                    .expect("write_attribute(NewExtendedAttribute) must succeed");
                assert!(attr_id.is_xattr());
                assert_eq!(
                    env.read_attr(oid, attr_id).await.expect("read_attribute must succeed"),
                    payload
                );

                // A second staged attribute on the same object allocates a distinct xattr ID.
                let attr_id2 = env
                    .write_xattr(oid, &[])
                    .await
                    .expect("empty write_attribute(NewExtendedAttribute) must succeed");
                assert!(attr_id2.is_xattr());
                assert_ne!(attr_id2, attr_id);
                assert_eq!(env.read_attr(oid, attr_id2).await.unwrap(), Vec::<u8>::new());
            }

            // Maximum-size extended attribute payload succeeds and round-trips cleanly.
            let max_payload = vec![0x5c; MAX_XATTR_VALUE_SIZE];
            let max_attr_id = env
                .write_xattr(file_id, &max_payload)
                .await
                .expect("max-size write_attribute(NewExtendedAttribute) must succeed");
            assert_eq!(env.read_attr(file_id, max_attr_id).await.unwrap(), max_payload);

            // Unencrypted NonInlineSymlink: stage -> WriteAttribute(Data) -> ReadAttribute(DATA)
            // + read_symlink + write-once + link -> BAD_STATE.
            let (staged_sym_id, _) = env.stage_non_inline_symlink(None).await;
            assert_eq!(
                env.write_symlink_data(staged_sym_id, &[]).await,
                Err(zx::Status::INVALID_ARGS)
            );
            assert_eq!(
                env.write_symlink_data(
                    staged_sym_id,
                    &vec![b'a'; fxfs_crypto::MAX_SYMLINK_LEN + 1]
                )
                .await,
                Err(zx::Status::BAD_PATH)
            );
            let max_sym_target = vec![b's'; fxfs_crypto::MAX_SYMLINK_LEN];
            assert_eq!(
                env.write_symlink_data(staged_sym_id, &max_sym_target)
                    .await
                    .expect("write_attribute(Data) on staged NonInlineSymlink must succeed"),
                AttributeId::DATA
            );
            assert_eq!(
                env.read_attr(staged_sym_id, AttributeId::DATA).await.unwrap(),
                max_sym_target
            );
            assert_eq!(env.store.read_symlink(staged_sym_id).await.unwrap(), max_sym_target);
            // Second write to an already-populated staged NonInlineSymlink fails.
            assert_eq!(
                env.write_symlink_data(staged_sym_id, b"overwrite").await,
                Err(zx::Status::ALREADY_EXISTS)
            );
            // Link the symlink and clear GraveyardEntry; ReadAttribute still works, WriteAttribute
            // fails with BAD_STATE.
            {
                let store_id = env.store.store_object_id();
                let graveyard_dir_id = env.store.graveyard_directory_object_id();
                let mut txn = env
                    .store
                    .new_transaction(
                        lock_keys![
                            LockKey::object(store_id, root_dir_id),
                            LockKey::object(store_id, graveyard_dir_id),
                            LockKey::object(store_id, staged_sym_id),
                        ],
                        Options::default(),
                    )
                    .await
                    .unwrap();
                txn.add(
                    store_id,
                    Mutation::replace_or_insert_object(
                        ObjectKey::child(root_dir_id, "staged_max_sym", DirType::Normal),
                        ObjectValue::child(staged_sym_id, ObjectDescriptor::Symlink),
                    ),
                );
                txn.add(
                    store_id,
                    Mutation::replace_or_insert_object(
                        ObjectKey::graveyard_entry(graveyard_dir_id, staged_sym_id),
                        ObjectValue::None,
                    ),
                );
                txn.commit().await.unwrap();
            }
            assert_eq!(
                env.write_symlink_data(staged_sym_id, b"after_link").await,
                Err(zx::Status::BAD_STATE)
            );
            assert_eq!(
                env.read_attr(staged_sym_id, AttributeId::DATA).await.unwrap(),
                max_sym_target
            );

            // Already-linked NonInlineSymlink allows ReadAttribute(DATA) and rejects
            // WriteAttribute(Data).
            assert_eq!(
                env.read_attr(non_inline_sym_id, AttributeId::DATA).await.unwrap(),
                vec![b'x'; 1024]
            );
            assert_eq!(
                env.write_symlink_data(non_inline_sym_id, b"nope").await,
                Err(zx::Status::BAD_STATE)
            );

            // Non-NonInlineSymlink objects reject both WriteAttribute(Data) and
            // ReadAttribute(DATA).
            for non_spilled_oid in [file_id, dir_id, root_dir_id, sym_id] {
                assert_eq!(
                    env.write_symlink_data(non_spilled_oid, b"bad").await,
                    Err(zx::Status::NOT_SUPPORTED)
                );
                assert_eq!(
                    env.read_attr(non_spilled_oid, AttributeId::DATA).await,
                    Err(zx::Status::NOT_SUPPORTED)
                );
            }

            // Invalid attribute IDs are rejected by ReadAttribute.
            for bad_attr in [
                AttributeId(1),
                AttributeId::FSVERITY_MERKLE,
                AttributeId::PROFILE_RECORDING,
                AttributeId::XATTR_RANGE_END,
                AttributeId(u64::MAX),
            ] {
                assert_eq!(env.read_attr(file_id, bad_attr).await, Err(zx::Status::INVALID_ARGS));
            }
            // Non-existent xattr attribute ID on an existing object returns NOT_FOUND.
            assert_eq!(
                env.read_attr(file_id, AttributeId(AttributeId::XATTR_RANGE_END.raw() - 1)).await,
                Err(zx::Status::NOT_FOUND)
            );

            // Non-file objects reject GetBackingMemory, Truncate, Allocate, and EnableVerity.
            for non_file_oid in [dir_id, sym_id, non_inline_sym_id] {
                assert_eq!(
                    env.get_vmo(non_file_oid, fio::VmoFlags::READ).await,
                    Err(zx::Status::NOT_SUPPORTED)
                );
                assert_eq!(
                    env.proxy.truncate(non_file_oid, 0).await.unwrap(),
                    Err(zx::Status::NOT_SUPPORTED.into_raw())
                );
                assert_eq!(
                    env.proxy
                        .allocate(non_file_oid, 0, 4096, fio::AllocateMode::empty())
                        .await
                        .unwrap(),
                    Err(zx::Status::NOT_SUPPORTED.into_raw())
                );
                assert_eq!(
                    env.proxy
                        .enable_verity(non_file_oid, &fio::VerificationOptions::default())
                        .await
                        .unwrap(),
                    Err(zx::Status::NOT_SUPPORTED.into_raw())
                );
            }
            let internal_dir_id = env.store.get_or_create_internal_directory_id().await.unwrap();
            let graveyard_dir_id = env.store.graveyard_directory_object_id();
            for bad_oid in [INVALID_OBJECT_ID, graveyard_dir_id, internal_dir_id] {
                assert_eq!(
                    env.get_vmo(bad_oid, fio::VmoFlags::READ).await,
                    Err(zx::Status::INVALID_ARGS)
                );
                assert_eq!(env.write_xattr(bad_oid, b"bad").await, Err(zx::Status::INVALID_ARGS));
                assert_eq!(
                    env.write_symlink_data(bad_oid, b"bad").await,
                    Err(zx::Status::INVALID_ARGS)
                );
                assert_eq!(
                    env.read_attr(bad_oid, AttributeId::XATTR_RANGE_START).await,
                    Err(zx::Status::INVALID_ARGS)
                );
                assert_eq!(
                    env.read_attr(bad_oid, AttributeId::DATA).await,
                    Err(zx::Status::INVALID_ARGS)
                );
                assert_eq!(
                    env.proxy.truncate(bad_oid, 0).await.unwrap(),
                    Err(zx::Status::INVALID_ARGS.into_raw())
                );
                assert_eq!(
                    env.proxy.allocate(bad_oid, 0, 4096, fio::AllocateMode::empty()).await.unwrap(),
                    Err(zx::Status::INVALID_ARGS.into_raw())
                );
                assert_eq!(
                    env.proxy
                        .enable_verity(bad_oid, &fio::VerificationOptions::default())
                        .await
                        .unwrap(),
                    Err(zx::Status::INVALID_ARGS.into_raw())
                );
                assert_eq!(env.sync(bad_oid).await, Err(zx::Status::INVALID_ARGS));
            }
            for (bad_flags, expected) in [
                (
                    fio::VmoFlags::PRIVATE_CLONE | fio::VmoFlags::SHARED_BUFFER,
                    zx::Status::INVALID_ARGS,
                ),
                (fio::VmoFlags::READ | fio::VmoFlags::EXECUTE, zx::Status::NOT_SUPPORTED),
            ] {
                assert_eq!(env.get_vmo(file_id, bad_flags).await, Err(expected));
            }
            assert!(matches!(
                env.proxy
                    .get_backing_memory(file_id, fio::VmoFlags::from_bits_retain(1 << 31))
                    .await,
                Err(fidl::Error::InvalidBitsValue)
            ));
            let missing_oid = 999_999;
            assert_eq!(
                env.get_vmo(missing_oid, fio::VmoFlags::READ).await,
                Err(zx::Status::NOT_FOUND)
            );
            assert_eq!(env.write_xattr(missing_oid, b"missing").await, Err(zx::Status::NOT_FOUND));
            assert_eq!(
                env.write_symlink_data(missing_oid, b"missing").await,
                Err(zx::Status::NOT_FOUND)
            );
            assert_eq!(
                env.read_attr(missing_oid, AttributeId::XATTR_RANGE_START).await,
                Err(zx::Status::NOT_FOUND)
            );
            assert_eq!(
                env.read_attr(missing_oid, AttributeId::DATA).await,
                Err(zx::Status::NOT_FOUND)
            );
            assert_eq!(
                env.proxy.truncate(missing_oid, 0).await.unwrap(),
                Err(zx::Status::NOT_FOUND.into_raw())
            );
            assert_eq!(
                env.proxy.allocate(missing_oid, 0, 4096, fio::AllocateMode::empty()).await.unwrap(),
                Err(zx::Status::NOT_FOUND.into_raw())
            );
            assert_eq!(env.sync(missing_oid).await, Err(zx::Status::NOT_FOUND));
            assert_eq!(
                env.proxy
                    .enable_verity(missing_oid, &fio::VerificationOptions::default())
                    .await
                    .unwrap(),
                Err(zx::Status::NOT_FOUND.into_raw())
            );
            env.sync(dir_id).await.expect("Sync on directory must succeed");
            // Staged graveyarded xattrs and NonInlineSymlinks must pass strict fsck_volume.
            env.close_and_fsck().await;
        }

        // Part B: Encrypted volume - out-of-line xattr RPCs while DATA VMO is open, plus both
        // VOLUME_DATA_KEY_ID and FSCRYPT_KEY_ID NonInlineSymlink WriteAttribute/ReadAttribute.
        {
            let env = StatelessTestEnv::new_encrypted().await;
            let enc_file_id = env.create_file("enc_f").await;
            let root_dir_id = env.store.root_directory_object_id();

            let data_vmo = env
                .get_vmo(enc_file_id, fio::VmoFlags::READ | fio::VmoFlags::WRITE)
                .await
                .expect("encrypted DATA VMO open must succeed");
            stream_write(&data_vmo, 0, &[0x31; 4096]).await;

            for (idx, oid) in [enc_file_id, root_dir_id].into_iter().enumerate() {
                let payload = vec![(0xa0 + idx) as u8; MAX_INLINE_XATTR_SIZE + 4096];
                let attr_id = env
                    .write_xattr(oid, &payload)
                    .await
                    .expect("encrypted write_attribute(NewExtendedAttribute) must succeed");
                assert_eq!(
                    env.read_attr(oid, attr_id)
                        .await
                        .expect("encrypted read_attribute must succeed"),
                    payload
                );
            }

            // Standard encrypted (VOLUME_DATA_KEY_ID) NonInlineSymlink.
            let (vol_sym_id, _) = env.stage_non_inline_symlink(None).await;
            let vol_sym_target = vec![b'v'; 512];
            assert_eq!(
                env.write_symlink_data(vol_sym_id, &vol_sym_target)
                    .await
                    .expect("encrypted VOLUME_DATA_KEY_ID WriteAttribute(Data) must succeed"),
                AttributeId::DATA
            );
            assert_eq!(env.read_attr(vol_sym_id, AttributeId::DATA).await.unwrap(), vol_sym_target);
            assert_eq!(env.store.read_symlink(vol_sym_id).await.unwrap(), vol_sym_target);
            // Verify on-disk payload was actually encrypted with VOLUME_DATA_KEY_ID.
            let raw_vol_bytes = StoreObjectHandle::new(
                env.store.clone(),
                vol_sym_id,
                HandleOptions::default(),
                /* trace: */ false,
            )
            .read_raw_attr(AttributeId::DATA)
            .await
            .unwrap()
            .unwrap();
            assert_eq!(raw_vol_bytes.len(), vol_sym_target.len());
            assert_ne!(raw_vol_bytes.as_ref(), vol_sym_target.as_slice());

            // Fscrypt (FSCRYPT_KEY_ID) NonInlineSymlink: WriteAttribute stores raw ciphertext and
            // ReadAttribute returns raw ciphertext (even when the wrapping key is locked), while
            // ObjectStore::read_symlink decrypts it back to the original plaintext.
            const FSCRYPT_WRAPPING_KEY_ID: [u8; 16] = [0x42; 16];
            const FSCRYPT_RAW_KEY: [u8; 32] = [0xab; 32];
            env.crypt
                .as_ref()
                .unwrap()
                .add_wrapping_key(FSCRYPT_WRAPPING_KEY_ID, FSCRYPT_RAW_KEY)
                .unwrap();
            let (fscrypt_sym_id, fscrypt_cipher) =
                env.stage_non_inline_symlink(Some(FSCRYPT_WRAPPING_KEY_ID)).await;
            let fscrypt_plaintext = vec![b'f'; 600];
            let mut fscrypt_ciphertext = fscrypt_plaintext.clone();
            fscrypt_cipher
                .unwrap()
                .encrypt_symlink(fscrypt_sym_id, &mut fscrypt_ciphertext)
                .unwrap();
            assert_ne!(fscrypt_ciphertext, fscrypt_plaintext);
            assert_eq!(
                env.write_symlink_data(fscrypt_sym_id, &fscrypt_ciphertext)
                    .await
                    .expect("fscrypt WriteAttribute(Data) must succeed"),
                AttributeId::DATA
            );
            assert_eq!(
                env.read_attr(fscrypt_sym_id, AttributeId::DATA).await.unwrap(),
                fscrypt_ciphertext
            );
            assert_eq!(env.store.read_symlink(fscrypt_sym_id).await.unwrap(), fscrypt_plaintext);
            // Locking the fscrypt wrapping key must not prevent ReadAttribute from returning the
            // raw ciphertext.
            env.crypt.as_ref().unwrap().forget_wrapping_key(&FSCRYPT_WRAPPING_KEY_ID).unwrap();
            assert_eq!(
                env.read_attr(fscrypt_sym_id, AttributeId::DATA).await.unwrap(),
                fscrypt_ciphertext
            );
            // Re-add wrapping key for strict fsck_volume.
            env.crypt
                .as_ref()
                .unwrap()
                .add_wrapping_key(FSCRYPT_WRAPPING_KEY_ID, FSCRYPT_RAW_KEY)
                .unwrap();

            // Encrypted DATA VMO writes and reads remain intact after xattr handle drops.
            stream_write(&data_vmo, 4096, &[0x62; 4096]).await;
            drop(data_vmo);
            env.sync(enc_file_id).await.unwrap();
            let verify_vmo = env.get_vmo(enc_file_id, fio::VmoFlags::READ).await.unwrap();
            assert_eq!(stream_read(&verify_vmo, 0, 4096).await, vec![0x31; 4096]);
            assert_eq!(stream_read(&verify_vmo, 4096, 4096).await, vec![0x62; 4096]);
            drop(verify_vmo);

            env.close_and_fsck().await;
        }
    }

    #[fuchsia::test(threads = 4)]
    async fn test_stateless_truncate_allocate_sync_and_dirty_vmo_retention() {
        let (device, store_id, file1_id, file2_id, file2_xattr_id) = {
            let env = StatelessTestEnv::new().await;
            let (file1_id, file2_id) = (env.create_file("f1").await, env.create_file("f2").await);

            // 1. Write 8 KiB to `file1`, drop VMO without `Sync` -> retained dirty; `Truncate` +
            // `Sync` flushes and evicts cleanly.
            env.write_file_bytes(file1_id, &[0x33; 8192]).await;
            wait_until(|| async { env.remote_vol.node_cache.is_dirty_retained(file1_id) }).await;

            env.proxy.truncate(file1_id, 3000).await.unwrap().expect("truncate failed");
            env.sync(file1_id).await.expect("sync failed");
            assert!(!env.remote_vol.node_cache.contains_key(file1_id));
            {
                let vmo = env.get_vmo(file1_id, fio::VmoFlags::READ).await.unwrap();
                assert_eq!(vmo.get_stream_size().unwrap(), 3000);
                assert_eq!(stream_read(&vmo, 0, 4096).await, vec![0x33; 3000]);
            }

            // 2. `Allocate` rejects unsupported modes and oversized ranges without growing `file2`,
            // then valid `Allocate` grows stream size to 4096.
            for unsupported_mode in [
                fio::AllocateMode::KEEP_SIZE,
                fio::AllocateMode::PUNCH_HOLE | fio::AllocateMode::KEEP_SIZE,
                fio::AllocateMode::from_bits_retain(1 << 31),
            ] {
                assert_eq!(
                    env.proxy.allocate(file2_id, 0, 4096, unsupported_mode).await.unwrap(),
                    Err(zx::Status::NOT_SUPPORTED.into_raw())
                );
            }
            assert_eq!(
                env.proxy.allocate(file2_id, 0, 0, fio::AllocateMode::empty()).await.unwrap(),
                Err(zx::Status::INVALID_ARGS.into_raw())
            );
            assert_eq!(
                env.proxy.truncate(file2_id, MAX_FILE_SIZE + 1).await.unwrap(),
                Err(zx::Status::INVALID_ARGS.into_raw())
            );
            for (offset, length) in [(MAX_FILE_SIZE, 4096u64), (MAX_FILE_SIZE - 4096, 8192u64)] {
                assert_eq!(
                    env.proxy
                        .allocate(file2_id, offset, length, fio::AllocateMode::empty())
                        .await
                        .unwrap(),
                    Err(zx::Status::FILE_BIG.into_raw())
                );
            }
            let vmo2 = env.get_vmo(file2_id, fio::VmoFlags::READ).await.unwrap();
            assert_eq!(vmo2.get_stream_size().unwrap(), 0);
            env.proxy
                .allocate(file2_id, 0, 4096, fio::AllocateMode::empty())
                .await
                .unwrap()
                .expect("empty AllocateMode within MAX_FILE_SIZE must succeed");
            assert_eq!(vmo2.get_stream_size().unwrap(), 4096);
            drop(vmo2);
            env.sync(file2_id).await.unwrap();

            // 3. `FxRemoteVolume::minimize_memory()` flushes dirty remote VMOs so closed entries
            // evict.
            {
                let fresh_id = env.create_file("f_min").await;
                env.write_file_bytes(fresh_id, &[0x55; 4096]).await;
                wait_until(|| async { env.remote_vol.node_cache.is_dirty_retained(fresh_id) })
                    .await;
                env.remote_vol.minimize_memory().await;
                assert!(!env.remote_vol.node_cache.contains_key(fresh_id));
            }

            // 4. Write dirty data to `file2` without `Sync`, stage and adopt an xattr so it
            // survives the read-write remount, and verify clean `Close` flushes it.
            let file2_xattr_id = env.write_xattr(file2_id, &[0x99; 512]).await.unwrap();
            {
                let store_id = env.store.store_object_id();
                let mut tx = env
                    .store
                    .new_transaction(
                        lock_keys![LockKey::object(store_id, file2_id)],
                        Options::default(),
                    )
                    .await
                    .unwrap();
                tx.add(
                    store_id,
                    Mutation::replace_or_insert_object(
                        ObjectKey::extended_attribute(file2_id, b"user.ro".to_vec()),
                        ObjectValue::extended_attribute(file2_xattr_id),
                    ),
                );
                tx.add(
                    store_id,
                    Mutation::replace_or_insert_object(
                        ObjectKey::graveyard_attribute_entry(
                            env.store.graveyard_directory_object_id(),
                            file2_id,
                            file2_xattr_id,
                        ),
                        ObjectValue::None,
                    ),
                );
                tx.commit().await.unwrap();
            }
            env.write_file_bytes(file2_id, &[0x77; 4096]).await;
            wait_until(|| async { env.remote_vol.node_cache.is_dirty_retained(file2_id) }).await;

            let (device, store_id, _) = env.close_and_take_device().await;
            (device, store_id, file1_id, file2_id, file2_xattr_id)
        };

        device.reopen(false);
        let fs = new_test_fs_builder().open(device).await.expect("reopen failed");
        let root_vol = root_volume(fs.clone()).await.unwrap();
        let store = root_vol.volume("remote_test_vol", StoreOptions::default()).await.unwrap();
        let f1 =
            ObjectStore::open_object(&store, file1_id, HandleOptions::default()).await.unwrap();
        assert_eq!(f1.get_size(), 3000);
        assert_eq!(&*f1.read_bytes(0..3000).await.unwrap(), &[0x33; 3000][..]);
        let f2 =
            ObjectStore::open_object(&store, file2_id, HandleOptions::default()).await.unwrap();
        assert_eq!(f2.get_size(), 4096);
        assert_eq!(&*f2.read_bytes(0..4096).await.unwrap(), &[0x77; 4096][..]);
        drop((f1, f2, store, root_vol));
        fsck::fsck(fs.clone()).await.expect("fsck failed");
        fsck::fsck_volume(&fs, store_id, None).await.expect("fsck_volume failed");
        fs.close().await.unwrap();

        // 5. Reopen read-only and verify mutating RPCs fail with `ACCESS_DENIED` while read-only
        // opens, `ReadAttribute`, and `Sync` succeed.
        let device = fs.take_device().await;
        device.reopen(true);
        let ro_fs = new_test_fs_builder().read_only(true).open(device).await.unwrap();
        let ro_store = {
            let ro_root = root_volume(ro_fs.clone()).await.unwrap();
            ro_root.volume("remote_test_vol", StoreOptions::default()).await.unwrap()
        };
        let ro_env = StatelessTestEnv::from_store(ro_fs, ro_store, None).await;

        assert_eq!(
            ro_env.get_vmo(file2_id, fio::VmoFlags::READ | fio::VmoFlags::WRITE).await,
            Err(zx::Status::ACCESS_DENIED)
        );
        assert_eq!(
            ro_env.write_xattr(file2_id, &[0x11; 300]).await,
            Err(zx::Status::ACCESS_DENIED)
        );
        assert_eq!(
            ro_env.write_symlink_data(file2_id, b"target").await,
            Err(zx::Status::ACCESS_DENIED)
        );
        assert_eq!(
            ro_env.proxy.truncate(file2_id, 0).await.unwrap(),
            Err(zx::Status::ACCESS_DENIED.into_raw())
        );
        assert_eq!(
            ro_env.proxy.allocate(file2_id, 0, 4096, fio::AllocateMode::empty()).await.unwrap(),
            Err(zx::Status::ACCESS_DENIED.into_raw())
        );
        assert_eq!(
            ro_env
                .proxy
                .enable_verity(
                    file2_id,
                    &fio::VerificationOptions {
                        hash_algorithm: Some(fio::HashAlgorithm::Sha256),
                        salt: Some(vec![0; 8]),
                        ..Default::default()
                    },
                )
                .await
                .unwrap(),
            Err(zx::Status::ACCESS_DENIED.into_raw())
        );
        let ro_vmo = ro_env
            .get_vmo(file2_id, fio::VmoFlags::READ)
            .await
            .expect("read-only VMO on read-only FS must succeed");
        assert_eq!(stream_read(&ro_vmo, 0, 4096).await, vec![0x77; 4096]);
        drop(ro_vmo);
        assert_eq!(
            ro_env
                .read_attr(file2_id, file2_xattr_id)
                .await
                .expect("ReadAttribute on read-only FS must succeed"),
            vec![0x99; 512]
        );
        ro_env.sync(file2_id).await.expect("Sync on read-only FS must succeed");
        ro_env.proxy.close().await.unwrap().unwrap();
        ro_env.close().await;
    }

    #[fuchsia::test(threads = 4)]
    async fn test_fsverity_verified_file_is_read_only_across_stateless_rpcs() {
        let env = StatelessTestEnv::new().await;
        let file_id = env.create_file("verity_file").await;

        let expected_data = vec![0x5a_u8; 4096];
        env.write_file_bytes(file_id, &expected_data).await;
        let verity_opts = fio::VerificationOptions {
            hash_algorithm: Some(fio::HashAlgorithm::Sha256),
            salt: Some(vec![0x11; 8]),
            ..Default::default()
        };
        env.proxy
            .enable_verity(file_id, &verity_opts)
            .await
            .unwrap()
            .expect("enable_verity failed");
        assert_eq!(
            env.proxy.enable_verity(file_id, &verity_opts).await.unwrap(),
            Err(zx::Status::ALREADY_EXISTS.into_raw())
        );

        assert_eq!(
            env.get_vmo(file_id, fio::VmoFlags::READ | fio::VmoFlags::WRITE).await,
            Err(zx::Status::ACCESS_DENIED)
        );
        assert_eq!(
            env.proxy.truncate(file_id, 0).await.unwrap(),
            Err(zx::Status::ACCESS_DENIED.into_raw())
        );
        assert_eq!(
            env.proxy.allocate(file_id, 0, 4096, fio::AllocateMode::empty()).await.unwrap(),
            Err(zx::Status::ACCESS_DENIED.into_raw())
        );

        let ro_vmo = env
            .get_vmo(file_id, fio::VmoFlags::READ)
            .await
            .expect("read-only get_backing_memory on verified file must succeed");
        assert_eq!(
            zx::Stream::create(zx::StreamOptions::MODE_WRITE, &ro_vmo, 0),
            Err(zx::Status::ACCESS_DENIED)
        );
        assert_eq!(stream_read(&ro_vmo, 0, expected_data.len()).await, expected_data);

        let clone_vmo = env
            .get_vmo(
                file_id,
                fio::VmoFlags::READ | fio::VmoFlags::WRITE | fio::VmoFlags::PRIVATE_CLONE,
            )
            .await
            .expect("PRIVATE_CLONE on verified file must succeed");
        clone_vmo.write(b"cow_local", 0).unwrap();
        assert_eq!(ro_vmo.read_to_vec::<u8>(0, 9).unwrap(), expected_data[..9]);

        drop((clone_vmo, ro_vmo));
        env.close().await;
    }

    #[fuchsia::test]
    async fn test_concurrent_fidl_requests_do_not_head_of_line_block() {
        let env = StatelessTestEnv::new().await;
        let (slow_id, fast_id) =
            (env.create_file("slow_file").await, env.create_file("fast_file").await);

        let placeholder = match env.remote_vol.node_cache.get_or_reserve(slow_id).await.unwrap() {
            NodeGetResult::Placeholder(p) => p,
            NodeGetResult::Vmo(_) => panic!("expected placeholder for slow_id"),
        };

        let mut slow_fut =
            std::pin::pin!(env.proxy.get_backing_memory(slow_id, fio::VmoFlags::READ));
        assert!(futures::poll!(&mut slow_fut).is_pending());

        let fast_vmo = env
            .get_vmo(fast_id, fio::VmoFlags::READ)
            .await
            .expect("concurrent GetBackingMemory must not head-of-line block behind slow RPC");
        assert!(futures::poll!(&mut slow_fut).is_pending());
        drop(fast_vmo);

        drop(placeholder);
        let slow_vmo = slow_fut.await.unwrap().expect("slow GetBackingMemory should complete");
        drop(slow_vmo);
        env.close().await;
    }

    #[fuchsia::test(threads = 4)]
    async fn test_close_and_terminate_drain_in_flight_rpcs() {
        // 1. `Close()` marks closing, stops admitting new RPCs, and waits for `request_scope` to
        // drain before triggering `unmount` / `terminate_storage`.
        {
            let env = StatelessTestEnv::new().await;
            let file_id = env.create_file("close_drain").await;
            let placeholder = match env.remote_vol.node_cache.get_or_reserve(file_id).await.unwrap()
            {
                NodeGetResult::Placeholder(p) => p,
                NodeGetResult::Vmo(_) => panic!("expected placeholder"),
            };

            let mut trunc_fut = std::pin::pin!(env.proxy.truncate(file_id, 1234));
            wait_until(|| async { env.remote_vol.node_cache.has_placeholder_waiter(file_id) })
                .await;

            let mut close_fut = std::pin::pin!(env.proxy.close());
            wait_until(|| async { env.remote_vol.closing.load(Ordering::Acquire) }).await;
            fasync::Timer::new(fasync::MonotonicInstant::after(
                zx::MonotonicDuration::from_millis(20),
            ))
            .await;

            assert!(futures::poll!(&mut close_fut).is_pending());
            assert!(futures::poll!(&mut trunc_fut).is_pending());
            assert!(env.remote_vol.terminate_storage_task.lock().is_none());

            drop(placeholder);
            trunc_fut.await.unwrap().expect("in-flight truncate must finish before Close");
            close_fut.await.unwrap().expect("Close must succeed once in-flight RPC drains");
            env.remote_vol.wait().await;

            let obj = ObjectStore::open_object(&env.store, file_id, HandleOptions::default())
                .await
                .unwrap();
            assert_eq!(obj.get_size(), 1234);
            drop(obj);
            env.close_and_fsck().await;
        }

        // 2. `terminate()` cancels the FIDL request stream (`scope`) and still awaits in-flight
        // `request_scope` RPCs before calling `terminate_storage`.
        {
            let env = StatelessTestEnv::new().await;
            let file_id = env.create_file("terminate_drain").await;
            let placeholder = match env.remote_vol.node_cache.get_or_reserve(file_id).await.unwrap()
            {
                NodeGetResult::Placeholder(p) => p,
                NodeGetResult::Vmo(_) => panic!("expected placeholder"),
            };

            let mut trunc_fut = std::pin::pin!(env.proxy.truncate(file_id, 2345));
            wait_until(|| async { env.remote_vol.node_cache.has_placeholder_waiter(file_id) })
                .await;

            let terminate_done = Arc::new(AtomicBool::new(false));
            let terminate_done_cb = terminate_done.clone();
            let remote_vol = env.remote_vol.clone();
            let term_task = fasync::Task::spawn(async move {
                remote_vol.terminate().await;
                terminate_done_cb.store(true, Ordering::Release);
            });

            wait_until(|| async { env.remote_vol.closing.load(Ordering::Acquire) }).await;
            env.remote_vol.scope.on_no_tasks().await;
            fasync::Timer::new(fasync::MonotonicInstant::after(
                zx::MonotonicDuration::from_millis(20),
            ))
            .await;

            assert!(!terminate_done.load(Ordering::Acquire));
            assert!(env.remote_vol.terminate_storage_task.lock().is_none());
            assert!(futures::poll!(&mut trunc_fut).is_pending());

            drop(placeholder);
            trunc_fut.await.unwrap().expect("in-flight truncate must finish before terminate");
            term_task.await;
            assert!(terminate_done.load(Ordering::Acquire));

            let obj = ObjectStore::open_object(&env.store, file_id, HandleOptions::default())
                .await
                .unwrap();
            assert_eq!(obj.get_size(), 2345);
            drop(obj);
            env.close_and_fsck().await;
        }
    }

    #[fuchsia::test(threads = 4)]
    async fn test_failed_last_chance_flush_force_cleans_dirty_vmos() {
        let mut fake_device = FakeDevice::new(32768, 512);
        let fail_writes = Arc::new(AtomicBool::new(false));
        let fail_writes_cb = fail_writes.clone();
        fake_device.set_op_callback(move |op| {
            if matches!(op, Op::Write) && fail_writes_cb.load(Ordering::Acquire) {
                Err(zx::Status::IO.into())
            } else {
                Ok(())
            }
        });
        let fs = new_test_fs_builder().format(DeviceHolder::new(fake_device)).await.unwrap();
        let store = {
            let root_vol = root_volume(fs.clone()).await.unwrap();
            root_vol.new_volume("io_err_vol", Default::default()).await.unwrap()
        };
        let env = StatelessTestEnv::from_store(fs, store, None).await;

        let closed_oid = env.create_file("closed").await;
        let open_oid = env.create_file("open").await;

        // `closed_oid`: dirty and closed (`open_count == 0`, `dirty.is_some()`).
        let closed_vmo =
            env.get_vmo(closed_oid, fio::VmoFlags::READ | fio::VmoFlags::WRITE).await.unwrap();
        stream_write(&closed_vmo, 0, &[0xaa; 8192]).await;
        env.proxy.truncate(closed_oid, 4096).await.unwrap().unwrap();
        drop(closed_vmo);
        wait_until(|| async { env.remote_vol.node_cache.is_dirty_retained(closed_oid) }).await;

        // `open_oid`: dirty with client VMO still open (`open_count > 0`, `dirty.is_none()`) and
        // `PendingShrink::ShrinkTo`, so `LastChance` flush fails before `FlushState` takes pages.
        let open_vmo =
            env.get_vmo(open_oid, fio::VmoFlags::READ | fio::VmoFlags::WRITE).await.unwrap();
        stream_write(&open_vmo, 0, &[0xbb; 8192]).await;
        env.proxy.truncate(open_oid, 4096).await.unwrap().unwrap();

        // Flush setup transactions cleanly, then fail subsequent device writes and commit a small
        // transaction + `flush_device` sync so the journal deterministically terminates before
        // `Close()` runs `LastChance` flush.
        env.fs.sync(SyncOptions { flush_device: true, ..Default::default() }).await.unwrap();
        fail_writes.store(true, Ordering::Release);
        let _ = env.create_file("trigger_err").await;
        env.fs
            .sync(SyncOptions { flush_device: true, ..Default::default() })
            .await
            .expect_err("sync must fail and terminate journal once device writes fail");

        env.proxy.close().await.unwrap().unwrap();
        env.remote_vol.wait().await;
        // `force_clean` removes cache entries so dropping a still-open handle cannot re-pin a
        // dirty strong reference cycle in `node_cache`.
        assert!(!env.remote_vol.node_cache.contains_key(closed_oid));
        assert!(!env.remote_vol.node_cache.contains_key(open_oid));
        drop(open_vmo);
        assert!(!env.remote_vol.node_cache.contains_key(open_oid));
        let StatelessTestEnv { fs, store, root_dir, remote_vol, proxy, .. } = env;
        drop((proxy, remote_vol, root_dir, store));
        let _ = fs.close().await;
    }

    struct CountingCrypt {
        delegate: Arc<dyn Crypt>,
        unwrap_counts: Mutex<FxHashMap<u64, u64>>,
    }

    impl CountingCrypt {
        fn new(delegate: Arc<dyn Crypt>) -> Self {
            Self { delegate, unwrap_counts: Mutex::new(FxHashMap::default()) }
        }

        fn unwrap_count(&self, owner: u64) -> u64 {
            self.unwrap_counts.lock().get(&owner).copied().unwrap_or(0)
        }
    }

    #[async_trait]
    impl Crypt for CountingCrypt {
        async fn create_key(
            &self,
            owner: u64,
            purpose: fxfs_crypto::KeyPurpose,
        ) -> Result<(fxfs_crypto::FxfsKey, fxfs_crypto::UnwrappedKey), zx::Status> {
            self.delegate.create_key(owner, purpose).await
        }

        async fn create_key_with_id(
            &self,
            owner: u64,
            wrapping_key_id: fxfs_crypto::WrappingKeyId,
            object_type: ObjectType,
            flags: fio::FscryptPolicyFlags,
        ) -> Result<(EncryptionKey, fxfs_crypto::UnwrappedKey), zx::Status> {
            self.delegate.create_key_with_id(owner, wrapping_key_id, object_type, flags).await
        }

        async fn unwrap_key(
            &self,
            wrapped_key: &fxfs_crypto::WrappedKey,
            owner: u64,
        ) -> Result<fxfs_crypto::UnwrappedKey, zx::Status> {
            *self.unwrap_counts.lock().entry(owner).or_default() += 1;
            self.delegate.unwrap_key(wrapped_key, owner).await
        }
    }

    #[fuchsia::test(threads = 4)]
    async fn test_remote_xattr_preserves_keys_and_avoids_vmo_materialization() {
        let base_crypt = Arc::new(new_insecure_crypt());
        let crypt = Arc::new(CountingCrypt::new(base_crypt.clone()));
        let device = DeviceHolder::new(FakeDevice::new(32768, 512));
        let fs = new_test_fs_builder().format(device).await.unwrap();
        let store = {
            let root_vol = root_volume(fs.clone()).await.unwrap();
            root_vol
                .new_volume(
                    "counting_crypt_vol",
                    NewChildStoreOptions {
                        options: StoreOptions {
                            crypt: Some(crypt.clone() as Arc<dyn Crypt>),
                            ..Default::default()
                        },
                        ..Default::default()
                    },
                )
                .await
                .unwrap()
        };
        let env = StatelessTestEnv::from_store(fs, store, Some(base_crypt)).await;

        // 1. Open `RemoteVmo` on an encrypted file: `WriteAttribute` and `ReadAttribute` reuse its
        // cached handle without evicting `KeyManager` or triggering extra `unwrap_key` calls.
        let open_file_id = env.create_file("open_f").await;
        let data_vmo =
            env.get_vmo(open_file_id, fio::VmoFlags::READ | fio::VmoFlags::WRITE).await.unwrap();
        wait_until(|| async { env.store.key_manager().get(open_file_id).await.unwrap().is_some() })
            .await;
        let unwraps_after_open = crypt.unwrap_count(open_file_id);

        let payload_a = vec![0xaa; MAX_INLINE_XATTR_SIZE + 1024];
        let xattr_a = env.write_xattr(open_file_id, &payload_a).await.unwrap();
        assert_eq!(env.read_attr(open_file_id, xattr_a).await.unwrap(), payload_a);
        assert!(env.store.key_manager().get(open_file_id).await.unwrap().is_some());
        assert_eq!(crypt.unwrap_count(open_file_id), unwraps_after_open);

        stream_write(&data_vmo, 0, &[0x11; 4096]).await;
        drop(data_vmo);
        env.sync(open_file_id).await.unwrap();
        assert_eq!(crypt.unwrap_count(open_file_id), unwraps_after_open);
        let verify_vmo = env.get_vmo(open_file_id, fio::VmoFlags::READ).await.unwrap();
        assert_eq!(stream_read(&verify_vmo, 0, 4096).await, vec![0x11; 4096]);
        drop(verify_vmo);
        env.sync(open_file_id).await.unwrap();

        // 2. Unopened encrypted file: `WriteAttribute` and `ReadAttribute` use stateless helpers,
        // avoid materializing a `RemoteVmo`, and keep the key in `KeyManager`'s timed cache.
        let unopened_file_id = env.create_file("unopened_f").await;
        env.store.clear_caches();
        assert_eq!(crypt.unwrap_count(unopened_file_id), 0);

        let payload_b = vec![0xbb; MAX_INLINE_XATTR_SIZE + 512];
        let xattr_b = env.write_xattr(unopened_file_id, &payload_b).await.unwrap();
        assert!(!env.remote_vol.node_cache.contains_key(unopened_file_id));
        assert!(env.store.key_manager().get(unopened_file_id).await.unwrap().is_some());
        assert_eq!(crypt.unwrap_count(unopened_file_id), 1);

        assert_eq!(env.read_attr(unopened_file_id, xattr_b).await.unwrap(), payload_b);
        assert!(!env.remote_vol.node_cache.contains_key(unopened_file_id));
        assert_eq!(crypt.unwrap_count(unopened_file_id), 1);

        // 3. Encrypted directory and symlink xattrs succeed statelessly without inserting into
        // `node_cache`.
        let dir_id = env.create_dir("xattr_dir").await;
        let sym_id = env.create_symlink("xattr_sym", b"target").await;
        for (oid, expected) in
            [(dir_id, vec![0xcc; MAX_INLINE_XATTR_SIZE + 256]), (sym_id, vec![0xdd; 4096])]
        {
            let attr_id = env.write_xattr(oid, &expected).await.unwrap();
            assert_eq!(env.read_attr(oid, attr_id).await.unwrap(), expected);
            assert!(!env.remote_vol.node_cache.contains_key(oid));
        }

        env.close_and_fsck().await;
    }

    #[fuchsia::test(threads = 4)]
    async fn test_remote_vmo_operations_preserve_timestamps() {
        let crtime = Timestamp::from_nanos(1_000_000);
        let mtime = Timestamp::from_nanos(2_000_000);
        let ctime = Timestamp::from_nanos(3_000_000);

        async fn create_file_with_timestamps(
            store: &Arc<ObjectStore>,
            root_dir: &Directory<ObjectStore>,
            name: &str,
            initial: &[u8],
            crtime: Timestamp,
            mtime: Timestamp,
            ctime: Timestamp,
        ) -> u64 {
            let store_id = store.store_object_id();
            let mut txn = store
                .new_transaction(
                    lock_keys![LockKey::object(store_id, root_dir.object_id())],
                    Options::default(),
                )
                .await
                .unwrap();
            let handle = root_dir.create_child_file(&mut txn, name).await.unwrap();
            let oid = handle.object_id();
            txn.commit().await.unwrap();

            if !initial.is_empty() {
                let mut buf = handle.allocate_buffer(initial.len()).await;
                buf.as_mut_ptr_slice().copy_from_slice(initial);
                handle.write_or_append(Some(0), buf.as_ref()).await.unwrap();
            }
            drop(handle);

            let mut txn = store
                .new_transaction(lock_keys![LockKey::object(store_id, oid)], Options::default())
                .await
                .unwrap();
            let attrs = fio::MutableNodeAttributes {
                creation_time: Some(crtime.as_nanos()),
                modification_time: Some(mtime.as_nanos()),
                ..Default::default()
            };
            store.update_attributes(&mut txn, oid, Some(&attrs), Some(ctime)).await.unwrap();
            txn.commit().await.unwrap();
            oid
        }

        async fn assert_timestamps(
            store: &Arc<ObjectStore>,
            oid: u64,
            crtime: Timestamp,
            mtime: Timestamp,
            ctime: Timestamp,
        ) {
            let value = store.tree().find_value(&ObjectKey::object(oid)).await.unwrap().unwrap();
            match value {
                ObjectValue::Object { attributes, .. } => {
                    assert_eq!(attributes.creation_time, crtime, "crtime changed for oid {oid}");
                    assert_eq!(attributes.modification_time, mtime, "mtime changed for oid {oid}");
                    assert_eq!(attributes.change_time, ctime, "ctime changed for oid {oid}");
                }
                other => panic!("unexpected object value for {oid}: {other:?}"),
            }
        }

        let env = StatelessTestEnv::new().await;

        let file_a = create_file_with_timestamps(
            &env.store,
            &env.root_dir,
            "ts_a",
            &[0x11; 50],
            crtime,
            mtime,
            ctime,
        )
        .await;
        let file_dirty_unflushed = create_file_with_timestamps(
            &env.store,
            &env.root_dir,
            "ts_dirty_unflushed",
            &[0x22; 50],
            crtime,
            mtime,
            ctime,
        )
        .await;
        let file_clean_grow = create_file_with_timestamps(
            &env.store,
            &env.root_dir,
            "ts_clean_grow",
            &[0x33; 50],
            crtime,
            mtime,
            ctime,
        )
        .await;
        let file_verity = create_file_with_timestamps(
            &env.store,
            &env.root_dir,
            "ts_verity",
            &[0x44; 4096],
            crtime,
            mtime,
            ctime,
        )
        .await;

        // 1. Stream write + Sync must flush data without updating timestamps.
        env.write_file_bytes(file_a, &[0xaa; 50]).await;
        wait_until(|| async { env.remote_vol.node_cache.is_dirty_retained(file_a) }).await;
        env.sync(file_a).await.unwrap();
        assert_timestamps(&env.store, file_a, crtime, mtime, ctime).await;
        {
            let h = ObjectStore::open_object(&env.store, file_a, HandleOptions::default())
                .await
                .unwrap();
            assert_eq!(h.get_size(), 50);
            assert_eq!(&*h.read_bytes(0..50).await.unwrap(), &[0xaa; 50][..]);
        }

        // 2. Growing Truncate within a clean page sets `dirty_size` and persists size on Sync
        //    without touching timestamps.
        env.proxy.truncate(file_a, 100).await.unwrap().unwrap();
        wait_until(|| async { env.remote_vol.node_cache.is_dirty_retained(file_a) }).await;
        env.sync(file_a).await.unwrap();
        assert!(!env.remote_vol.node_cache.contains_key(file_a));
        assert_timestamps(&env.store, file_a, crtime, mtime, ctime).await;
        {
            let h = ObjectStore::open_object(&env.store, file_a, HandleOptions::default())
                .await
                .unwrap();
            assert_eq!(h.get_size(), 100);
            let mut expected = vec![0xaa; 50];
            expected.resize(100, 0);
            assert_eq!(&*h.read_bytes(0..100).await.unwrap(), &expected[..]);
        }

        // 3. Shrinking Truncate + Sync preserves timestamps.
        env.proxy.truncate(file_a, 40).await.unwrap().unwrap();
        env.sync(file_a).await.unwrap();
        assert_timestamps(&env.store, file_a, crtime, mtime, ctime).await;
        {
            let h = ObjectStore::open_object(&env.store, file_a, HandleOptions::default())
                .await
                .unwrap();
            assert_eq!(h.get_size(), 40);
            assert_eq!(&*h.read_bytes(0..40).await.unwrap(), &[0xaa; 40][..]);
        }

        // 4. Shrink-then-grow still below on-disk size (40 -> 10 -> 25) + Sync preserves size & ts.
        env.proxy.truncate(file_a, 10).await.unwrap().unwrap();
        env.proxy.truncate(file_a, 25).await.unwrap().unwrap();
        env.sync(file_a).await.unwrap();
        assert_timestamps(&env.store, file_a, crtime, mtime, ctime).await;
        {
            let h = ObjectStore::open_object(&env.store, file_a, HandleOptions::default())
                .await
                .unwrap();
            assert_eq!(h.get_size(), 25);
            let mut expected = vec![0xaa; 10];
            expected.resize(25, 0);
            assert_eq!(&*h.read_bytes(0..25).await.unwrap(), &expected[..]);
        }

        // 5. Shrink-then-grow above on-disk size (25 -> 10 -> 60) + Sync preserves size & ts.
        env.proxy.truncate(file_a, 10).await.unwrap().unwrap();
        env.proxy.truncate(file_a, 60).await.unwrap().unwrap();
        env.sync(file_a).await.unwrap();
        assert_timestamps(&env.store, file_a, crtime, mtime, ctime).await;
        {
            let h = ObjectStore::open_object(&env.store, file_a, HandleOptions::default())
                .await
                .unwrap();
            assert_eq!(h.get_size(), 60);
            let mut expected = vec![0xaa; 10];
            expected.resize(60, 0);
            assert_eq!(&*h.read_bytes(0..60).await.unwrap(), &expected[..]);
        }

        // 6. Dirty page 0 + clean growing Truncate past page boundary (5000) + Sync flushes both
        //    data and trailing size without updating timestamps.
        env.write_file_bytes(file_a, &[0xcc; 60]).await;
        env.proxy.truncate(file_a, 5000).await.unwrap().unwrap();
        env.sync(file_a).await.unwrap();
        assert!(!env.remote_vol.node_cache.contains_key(file_a));
        assert_timestamps(&env.store, file_a, crtime, mtime, ctime).await;
        {
            let h = ObjectStore::open_object(&env.store, file_a, HandleOptions::default())
                .await
                .unwrap();
            assert_eq!(h.get_size(), 5000);
            let mut expected = vec![0xcc; 60];
            expected.resize(5000, 0);
            assert_eq!(&*h.read_bytes(0..5000).await.unwrap(), &expected[..]);
        }

        // 7. Allocate + Sync preserves timestamps.
        env.proxy.allocate(file_a, 0, 8192, fio::AllocateMode::empty()).await.unwrap().unwrap();
        env.sync(file_a).await.unwrap();
        assert_timestamps(&env.store, file_a, crtime, mtime, ctime).await;
        {
            let h = ObjectStore::open_object(&env.store, file_a, HandleOptions::default())
                .await
                .unwrap();
            assert_eq!(h.get_size(), 8192);
        }

        // 8. EnableVerity + Sync preserves timestamps.
        let verity_opts = fio::VerificationOptions {
            hash_algorithm: Some(fio::HashAlgorithm::Sha256),
            salt: Some(vec![0x11; 8]),
            ..Default::default()
        };
        env.proxy.enable_verity(file_verity, &verity_opts).await.unwrap().unwrap();
        env.sync(file_verity).await.unwrap();
        assert_timestamps(&env.store, file_verity, crtime, mtime, ctime).await;

        // 9. Drop dirty VMO and clean growing Truncate without explicit Sync, then Close() ->
        //    reopen and verify sizes, contents, timestamps, and fsck.
        env.write_file_bytes(file_dirty_unflushed, &[0xdd; 60]).await;
        wait_until(|| async { env.remote_vol.node_cache.is_dirty_retained(file_dirty_unflushed) })
            .await;
        env.proxy.truncate(file_clean_grow, 120).await.unwrap().unwrap();
        wait_until(|| async { env.remote_vol.node_cache.is_dirty_retained(file_clean_grow) }).await;

        let (device, store_id, _) = env.close_and_take_device().await;
        device.reopen(false);
        let fs = new_test_fs_builder().open(device).await.expect("reopen failed");
        let store = {
            let root_vol = root_volume(fs.clone()).await.unwrap();
            root_vol.volume("remote_test_vol", StoreOptions::default()).await.unwrap()
        };
        for oid in [file_a, file_dirty_unflushed, file_clean_grow, file_verity] {
            assert_timestamps(&store, oid, crtime, mtime, ctime).await;
        }
        {
            let h =
                ObjectStore::open_object(&store, file_dirty_unflushed, HandleOptions::default())
                    .await
                    .unwrap();
            assert_eq!(h.get_size(), 60);
            assert_eq!(&*h.read_bytes(0..60).await.unwrap(), &[0xdd; 60][..]);
        }
        {
            let h = ObjectStore::open_object(&store, file_clean_grow, HandleOptions::default())
                .await
                .unwrap();
            assert_eq!(h.get_size(), 120);
            let mut expected = vec![0x33; 50];
            expected.resize(120, 0);
            assert_eq!(&*h.read_bytes(0..120).await.unwrap(), &expected[..]);
        }
        drop(store);
        fsck::fsck(fs.clone()).await.expect("fsck failed");
        fsck::fsck_volume(&fs, store_id, None).await.expect("fsck_volume failed");
        fs.close().await.unwrap();
    }

    #[fuchsia::test(threads = 10)]
    async fn test_remote_volume_page_fault_and_refault_metrics() {
        let page_size_bytes = storage_units::page_size().get();
        let pages_per_chunk = READ_AHEAD_SIZE / page_size_bytes;
        let file_size = READ_AHEAD_SIZE * 2;

        let device = DeviceHolder::new(FakeDevice::new(16384, 512));
        let fs = new_test_fs_builder().format(device).await.unwrap();
        let root_vol = root_volume(fs.clone()).await.unwrap();
        let store =
            root_vol.new_volume("test_remote_refaults_vol", Default::default()).await.unwrap();

        let mut transaction =
            store.new_transaction(LockKeys::default(), Options::default()).await.unwrap();
        let handle =
            ObjectStore::create_object(&store, &mut transaction, HandleOptions::default(), None)
                .await
                .unwrap();
        let object_id = handle.object_id();
        transaction.commit().await.unwrap();

        {
            let mut buffer = handle.allocate_buffer(file_size as usize).await;
            buffer.as_mut_ptr_slice().fill(0x5au8);
            handle.write_or_append(Some(0), buffer.as_ref()).await.unwrap();
        }
        drop(handle);

        let remote_volume = FxRemoteVolume::new(store.clone(), None).unwrap();
        let (proxy, server_end) = create_proxy::<ffxfs::RemoteVolumeMarker>();
        remote_volume.serve(server_end.into_stream());

        let page_fault_counter = remote_volume.page_fault_counter().clone();
        assert_eq!(page_fault_counter.read_faults(Ordering::SeqCst), 0);
        assert_eq!(page_fault_counter.read_refaults(Ordering::SeqCst), 0);

        // Initial page fault on chunk 0 via real kernel VMO read counts faults but 0 refaults.
        let backing_vmo = proxy
            .get_backing_memory(object_id, fio::VmoFlags::READ)
            .await
            .unwrap()
            .map_err(zx::Status::err_from_raw)
            .expect("get_backing_memory failed");
        let backing_vmo_clone = backing_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
        let first_page =
            fasync::unblock(move || backing_vmo_clone.read_to_vec::<u8>(0, page_size_bytes))
                .await
                .expect("read failed");
        assert_eq!(first_page, vec![0x5au8; page_size_bytes as usize]);
        assert_eq!(page_fault_counter.read_faults(Ordering::SeqCst), pages_per_chunk);
        assert_eq!(page_fault_counter.read_refaults(Ordering::SeqCst), 0);

        // Simulate kernel eviction and resupply of chunk 0 via `PagerBacked::page_in`.
        let cached_remote_vmo =
            remote_volume.node_cache.get_if_cached(object_id).expect("expected cached RemoteVmo");
        cached_remote_vmo.0.clone().page_in(PageInRange::new(
            0..page_size_bytes,
            cached_remote_vmo.dup(),
            Epoch::global().guard(),
        ));
        Epoch::global().barrier().await;
        assert_eq!(page_fault_counter.read_faults(Ordering::SeqCst), pages_per_chunk * 2);
        assert_eq!(page_fault_counter.read_refaults(Ordering::SeqCst), pages_per_chunk);

        // Truncating to 0 clears supplied state; regrowing and syncing resets refault tracking
        // for the regrown range.
        proxy
            .truncate(object_id, 0)
            .await
            .unwrap()
            .map_err(zx::Status::err_from_raw)
            .expect("truncate shrink failed");
        proxy
            .truncate(object_id, READ_AHEAD_SIZE)
            .await
            .unwrap()
            .map_err(zx::Status::err_from_raw)
            .expect("truncate grow failed");
        proxy
            .sync(object_id)
            .await
            .unwrap()
            .map_err(zx::Status::err_from_raw)
            .expect("sync failed");

        cached_remote_vmo.0.clone().page_in(PageInRange::new(
            0..page_size_bytes,
            cached_remote_vmo.dup(),
            Epoch::global().guard(),
        ));
        Epoch::global().barrier().await;
        assert_eq!(page_fault_counter.read_faults(Ordering::SeqCst), pages_per_chunk * 3);
        assert_eq!(page_fault_counter.read_refaults(Ordering::SeqCst), pages_per_chunk);

        drop(cached_remote_vmo);
        drop(backing_vmo);
        proxy.close().await.unwrap().unwrap();
        remote_volume.wait().await;
        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_allocate_object_ids_fidl() {
        // 1. Unencrypted store: arg bounds, sequential batching, partial cap, NO_RESOURCES, and
        //    teardown release.
        let env = StatelessTestEnv::new().await;
        assert_eq!(
            env.proxy.allocate_object_ids(0).await.unwrap(),
            Err(zx::Status::INVALID_ARGS.into_raw())
        );
        assert_eq!(
            env.proxy.allocate_object_ids(ffxfs::MAX_ALLOCATE_OBJECT_IDS + 1).await.unwrap(),
            Err(zx::Status::INVALID_ARGS.into_raw())
        );

        let base_id = env.store.last_object_id();
        let first_batch = env.proxy.allocate_object_ids(3).await.unwrap().unwrap();
        assert_eq!(first_batch, vec![base_id + 1, base_id + 2, base_id + 3]);

        let mut total_leased = first_batch.len();
        while total_leased < MAX_OUTSTANDING_LEASED_IDS {
            let batch = env
                .proxy
                .allocate_object_ids(ffxfs::MAX_ALLOCATE_OBJECT_IDS)
                .await
                .unwrap()
                .unwrap();
            let expected_len = (ffxfs::MAX_ALLOCATE_OBJECT_IDS as usize)
                .min(MAX_OUTSTANDING_LEASED_IDS - total_leased);
            assert_eq!(batch.len(), expected_len);
            total_leased += batch.len();
        }
        assert_eq!(total_leased, MAX_OUTSTANDING_LEASED_IDS);
        assert_eq!(
            env.proxy.allocate_object_ids(1).await.unwrap(),
            Err(zx::Status::NO_RESOURCES.into_raw())
        );
        assert_eq!(env.remote_vol.object_id_leases.lock().leased_object_ids.len(), total_leased);

        env.proxy.close().await.unwrap().unwrap();
        env.remote_vol.wait().await;
        assert!(env.remote_vol.object_id_leases.lock().leased_object_ids.is_empty());
        assert_eq!(env.remote_vol.handle_allocate_object_ids(1).await, Err(zx::Status::BAD_STATE));
        let StatelessTestEnv { fs, store, root_dir, remote_vol, proxy, .. } = env;
        drop((proxy, remote_vol, root_dir, store));
        fs.close().await.unwrap();
        let device = fs.take_device().await;

        // 2. Read-only mount rejects AllocateObjectIds with ACCESS_DENIED.
        device.reopen(true);
        let ro_fs = new_test_fs_builder().read_only(true).open(device).await.unwrap();
        let ro_store = {
            let ro_root = root_volume(ro_fs.clone()).await.unwrap();
            ro_root.volume("remote_test_vol", StoreOptions::default()).await.unwrap()
        };
        let ro_env = StatelessTestEnv::from_store(ro_fs, ro_store, None).await;
        assert_eq!(
            ro_env.proxy.allocate_object_ids(1).await.unwrap(),
            Err(zx::Status::ACCESS_DENIED.into_raw())
        );
        ro_env.close().await;

        // 3. Encrypted store allocates distinct valid IDs.
        let enc_env = StatelessTestEnv::new_encrypted().await;
        let enc_ids = enc_env.proxy.allocate_object_ids(4).await.unwrap().unwrap();
        assert_eq!(enc_ids.len(), 4);
        assert!(enc_ids.iter().all(|&oid| oid != INVALID_OBJECT_ID));
        assert_eq!(enc_ids.iter().copied().collect::<FxHashSet<_>>().len(), 4);
        enc_env.close_and_fsck().await;

        // 4. Low32Bit store allocates <= u32::MAX IDs and unreserves on terminate() and Drop.
        let low32_device = DeviceHolder::new(FakeDevice::new(32768, 512));
        let low32_fs = new_test_fs_builder().format(low32_device).await.unwrap();
        let low32_root = root_volume(low32_fs.clone()).await.unwrap();
        let low32_store = low32_root
            .new_volume(
                "low32_remote_vol",
                NewChildStoreOptions { low_32_bit_object_ids: true, ..Default::default() },
            )
            .await
            .unwrap();
        let low32_env = StatelessTestEnv::from_store(low32_fs, low32_store, None).await;
        let low32_ids = low32_env.proxy.allocate_object_ids(4).await.unwrap().unwrap();
        assert_eq!(low32_ids.len(), 4);
        assert!(low32_ids.iter().all(|&oid| oid != INVALID_OBJECT_ID && oid <= u32::MAX as u64));
        assert_eq!(low32_ids.iter().copied().collect::<FxHashSet<_>>().len(), 4);

        low32_env.remote_vol.terminate().await;
        assert!(low32_env.remote_vol.object_id_leases.lock().leased_object_ids.is_empty());
        let extra = low32_env.store.allocate_object_ids(1).await.unwrap();
        assert_eq!(extra.len(), 1);
        drop(extra);

        let drop_vol = FxRemoteVolume::new(low32_env.store.clone(), None).unwrap();
        let drop_ids = drop_vol.handle_allocate_object_ids(4).await.unwrap();
        assert_eq!(drop_ids.len(), 4);
        assert_eq!(drop_vol.object_id_leases.lock().leased_object_ids.len(), 4);
        drop(drop_vol);
        let extra = low32_env.store.allocate_object_ids(1).await.unwrap();
        assert_eq!(extra.len(), 1);
        drop(extra);
        low32_env.close_and_fsck().await;
    }
}
