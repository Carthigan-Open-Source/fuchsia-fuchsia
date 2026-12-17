// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use super::FxRemoteVolume;
use crate::fuchsia::directory::FxDirectory;
use crate::fuchsia::file::FlushType;
use crate::fuchsia::node::{FxNode, OpenedNode};
use crate::fuchsia::paged_object_handle::{BACKGROUND_FLUSH_THRESHOLD, PagedObjectHandle};
use crate::fuchsia::pager::{
    MarkDirtyRange, PageInRange, Pager, PagerBacked, PagerPacketReceiverRegistration,
    create_child_vmo, default_page_in,
};
use crate::fuchsia::verity_file::{register_verity_handle, unregister_verity_from_driver_pager};
use crate::fuchsia::volume::READ_AHEAD_SIZE;
use anyhow::Error;
use fidl_fuchsia_io as fio;
use fuchsia_sync::Mutex;
use futures::future::poll_fn;
use fxfs::filesystem::MAX_FILE_SIZE;
use fxfs::log::warn;
use fxfs::object_handle::ReadObjectHandle as _;
use fxfs::object_store::{
    DataObjectHandle, KeyManager, ObjectDescriptor, ObjectStore, StoreObjectHandle,
};
use fxfs_macros::ToWeakNode;
use rustc_hash::FxHashMap;
use std::collections::hash_map::Entry as HashEntry;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::task::{Poll, Waker};
use storage_device::buffer;

// `RemoteVmo` is already heap-allocated inside `Arc`, and the common case is `Paged`; boxing
// `PagedObjectHandle` would add an extra allocation to every regular file.
#[allow(clippy::large_enum_variant)]
enum RemoteVmoBacking {
    Paged(PagedObjectHandle<FxRemoteVolume>),
    Verity { handle: StoreObjectHandle<FxRemoteVolume>, vmo: zx::Vmo, mapper_key: u64, size: u64 },
}

/// A cached pager-backed VMO for a regular file's primary data attribute (`AttributeId::DATA`) on a
/// remote volume.
///
/// Writable unless fs-verity is enabled or the filesystem is read-only. Evicted automatically on
/// `VMO_ZERO_CHILDREN` once clean.
#[derive(ToWeakNode)]
pub(super) struct RemoteVmo {
    backing: RemoteVmoBacking,
    open_count: AtomicU64,
    pager_packet_receiver_registration: PagerPacketReceiverRegistration<Self>,
    background_flush_running: AtomicBool,
}

#[fxfs_trace::trace]
impl RemoteVmo {
    /// Creates a new `RemoteVmo` wrapped in an `OpenedNode` with initial `open_count == 1`.
    pub(super) fn new(handle: DataObjectHandle<FxRemoteVolume>) -> OpenedNode<Self> {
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
                backing: RemoteVmoBacking::Paged(PagedObjectHandle::new(handle, vmo)),
                open_count: AtomicU64::new(1),
                pager_packet_receiver_registration,
                background_flush_running: AtomicBool::new(false),
            }
        }))
    }

    /// Creates a driver-paged `RemoteVmo` for an fsverity-enabled file with initial
    /// `open_count == 1`.
    pub(super) async fn open_verity(
        handle: DataObjectHandle<FxRemoteVolume>,
    ) -> Result<OpenedNode<Self>, Error> {
        let (mapper_key, vmo, size) = register_verity_handle(&handle).await?;
        Ok(OpenedNode(Arc::new_cyclic(|weak| {
            let pager_packet_receiver_registration =
                handle.owner().pager().register_external_vmo(weak.clone());
            Self {
                backing: RemoteVmoBacking::Verity {
                    handle: handle.into_store_object_handle(),
                    vmo,
                    mapper_key,
                    size,
                },
                open_count: AtomicU64::new(1),
                pager_packet_receiver_registration,
                background_flush_running: AtomicBool::new(false),
            }
        })))
    }

    pub(super) fn store_handle(&self) -> &StoreObjectHandle<FxRemoteVolume> {
        match &self.backing {
            RemoteVmoBacking::Paged(handle) => handle.store_handle(),
            RemoteVmoBacking::Verity { handle, .. } => handle,
        }
    }

    fn owner(&self) -> &Arc<FxRemoteVolume> {
        self.store_handle().owner()
    }

    pub(super) fn paged_handle(&self) -> Option<&PagedObjectHandle<FxRemoteVolume>> {
        match &self.backing {
            RemoteVmoBacking::Paged(handle) => Some(handle),
            RemoteVmoBacking::Verity { .. } => None,
        }
    }

    pub(super) fn is_verity(&self) -> bool {
        matches!(self.backing, RemoteVmoBacking::Verity { .. })
    }

    pub(super) fn open_count(&self) -> u64 {
        self.open_count.load(Ordering::Acquire)
    }

    fn is_read_only(&self) -> bool {
        match &self.backing {
            RemoteVmoBacking::Paged(handle) => {
                handle.uncached_handle().is_verified_file()
                    || handle.is_read_only()
                    || handle.store().filesystem().options().read_only
            }
            RemoteVmoBacking::Verity { .. } => true,
        }
    }

    fn needs_flush(&self) -> bool {
        self.paged_handle().is_some_and(|handle| handle.needs_flush())
    }

    pub(super) fn get_child_vmo(&self, flags: fio::VmoFlags) -> Result<zx::Vmo, zx::Status> {
        create_child_vmo(self, flags, self.is_read_only())
    }
}

impl Drop for RemoteVmo {
    fn drop(&mut self) {
        self.owner().node_cache.remove(self);
        if let RemoteVmoBacking::Verity { handle, mapper_key, .. } = &self.backing {
            unregister_verity_from_driver_pager(handle.store().filesystem().as_ref(), *mapper_key);
        }
    }
}

// Required by `PagerBacked` (along with `OpenedNode`).
impl FxNode for RemoteVmo {
    fn object_id(&self) -> u64 {
        self.store_handle().object_id()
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
            let owner = self.owner().clone();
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
        self.owner().pager()
    }

    fn pager_packet_receiver_registration(&self) -> &PagerPacketReceiverRegistration<Self> {
        &self.pager_packet_receiver_registration
    }

    fn vmo(&self) -> &zx::Vmo {
        match &self.backing {
            RemoteVmoBacking::Paged(handle) => handle.vmo(),
            RemoteVmoBacking::Verity { vmo, .. } => vmo,
        }
    }

    fn page_in(self: Arc<Self>, range: PageInRange<Self>) {
        if self.is_verity() {
            unreachable!("driver-paged verity VMO does not receive Fxfs pager read packets");
        }
        default_page_in(self, range, READ_AHEAD_SIZE);
    }

    #[trace]
    fn mark_dirty(self: Arc<Self>, range: MarkDirtyRange<Self>) {
        let Some(_) = self.paged_handle() else {
            unreachable!("driver-paged verity VMO is read-only");
        };
        let (valid_pages, invalid_pages) = range.split(MAX_FILE_SIZE);
        if let Some(invalid_pages) = invalid_pages {
            invalid_pages.report_failure(zx::Status::FILE_BIG);
        }
        let Some(range) = valid_pages else {
            return;
        };

        let byte_count = range.len();
        self.owner().clone().report_pager_dirty(byte_count, move || {
            let handle = self.paged_handle().unwrap();
            match handle.mark_dirty(range) {
                Ok(dirty_bytes) => {
                    if dirty_bytes > BACKGROUND_FLUSH_THRESHOLD
                        && !self.background_flush_running.swap(true, Ordering::AcqRel)
                    {
                        let opened = scopeguard::guard(OpenedNode::new(self.clone()), |opened| {
                            opened.background_flush_running.store(false, Ordering::Release);
                        });
                        let owner = self.owner().clone();
                        owner.spawn(async move {
                            let _ =
                                opened.paged_handle().unwrap().flush(FlushType::Background).await;
                        });
                    }
                }
                Err(_) => {
                    self.owner().report_pager_clean(byte_count);
                }
            }
        });
    }

    fn on_zero_children(self: Arc<Self>) {
        self.open_count_sub_one();
    }

    fn byte_size(&self) -> u64 {
        match &self.backing {
            RemoteVmoBacking::Paged(handle) => handle.uncached_size(),
            RemoteVmoBacking::Verity { size, .. } => *size,
        }
    }

    #[trace("len" => (range.end - range.start))]
    async fn aligned_read(&self, range: Range<u64>) -> Result<buffer::Buffer<'_>, Error> {
        match &self.backing {
            RemoteVmoBacking::Paged(handle) => handle.read_uncached(range).await,
            RemoteVmoBacking::Verity { .. } => {
                unreachable!("driver-paged verity VMO does not use Fxfs pager reads")
            }
        }
    }

    fn on_page_in(&self, read_range: Range<u64>, fault_range: Range<u64>) {
        if let RemoteVmoBacking::Paged(handle) = &self.backing {
            handle.record_page_fault_metric(&read_range, &fault_range);
        }
    }
}

pub(super) enum CacheSlot {
    Placeholder(Vec<Waker>),
    Entry { weak: Weak<RemoteVmo>, dirty: Option<Arc<RemoteVmo>> },
}

pub(super) struct RemoteNodeCacheInner {
    pub(super) map: FxHashMap<u64, CacheSlot>,
}

pub(super) struct RemoteNodePlaceholder<'a> {
    object_id: u64,
    committed: bool,
    cache: &'a RemoteNodeCache,
}

impl RemoteNodePlaceholder<'_> {
    pub(super) fn commit(mut self, vmo: &Arc<RemoteVmo>) {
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

pub(super) enum NodeGetResult<'a> {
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
pub(super) struct RemoteNodeCache {
    store: Arc<ObjectStore>,
    key_manager: Option<KeyManager>,
    pub(super) inner: Mutex<RemoteNodeCacheInner>,
}

#[fxfs_trace::trace]
impl RemoteNodeCache {
    pub(super) fn new(store: Arc<ObjectStore>) -> Self {
        let key_manager = store.is_encrypted().then(|| store.key_manager().clone());
        Self {
            store,
            key_manager,
            inner: Mutex::new(RemoteNodeCacheInner { map: FxHashMap::default() }),
        }
    }

    pub(super) async fn get_or_reserve(
        &self,
        object_id: u64,
    ) -> Result<NodeGetResult<'_>, zx::Status> {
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

    pub(super) fn get_if_cached(&self, object_id: u64) -> Option<OpenedNode<RemoteVmo>> {
        match self.inner.lock().map.get(&object_id) {
            Some(CacheSlot::Entry { weak, .. }) => weak.upgrade().map(OpenedNode::new),
            _ => None,
        }
    }

    #[cfg(test)]
    pub(super) fn contains_key(&self, object_id: u64) -> bool {
        match self.inner.lock().map.get(&object_id) {
            Some(CacheSlot::Placeholder(_)) => true,
            Some(CacheSlot::Entry { weak, dirty, .. }) => {
                dirty.is_some() || weak.strong_count() > 0
            }
            None => false,
        }
    }

    #[cfg(test)]
    pub(super) fn is_dirty_retained(&self, object_id: u64) -> bool {
        matches!(
            self.inner.lock().map.get(&object_id),
            Some(CacheSlot::Entry { dirty: Some(vmo), .. }) if vmo.open_count() == 0
        )
    }

    #[cfg(test)]
    pub(super) fn has_placeholder_waiter(&self, object_id: u64) -> bool {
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
                    if vmo.needs_flush() {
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
        if let Some(handle) = vmo.paged_handle()
            && handle.needs_flush()
        {
            warn!(
                oid = vmo.object_id();
                "Remote VMO was forcibly marked clean; data may be lost",
            );
            handle.forget_dirty_pages();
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

    pub(super) fn open_cached_vmos(&self) -> Vec<OpenedNode<RemoteVmo>> {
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
    pub(super) async fn flush_all(&self, flush_type: FlushType) {
        let nodes = self.open_cached_vmos();
        for node in nodes {
            if let Some(handle) = node.paged_handle()
                && let Err(e) = handle.flush(flush_type).await
            {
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
    pub(super) async fn minimize_memory(&self) {
        for node in self.open_cached_vmos() {
            if let Some(handle) = node.paged_handle()
                && let Err(e) = handle.minimize_memory().await
            {
                warn!(
                    store_id = self.store.store_object_id(),
                    oid = node.object_id(),
                    error:? = e;
                    "Failed to minimize memory for remote VMO",
                );
            }
        }
    }

    pub(super) fn terminate(&self) {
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
