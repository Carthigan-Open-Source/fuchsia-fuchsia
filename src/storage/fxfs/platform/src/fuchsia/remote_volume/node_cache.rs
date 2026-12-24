// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use super::FxRemoteVolume;
use crate::fuchsia::directory::FxDirectory;
use crate::fuchsia::errors::map_to_status;
use crate::fuchsia::file::FlushType;
use crate::fuchsia::node::{FxNode, OpenedNode, TryOpenResult};
use crate::fuchsia::paged_object_handle::{BACKGROUND_FLUSH_THRESHOLD, PagedObjectHandle};
use crate::fuchsia::pager::{
    MarkDirtyRange, PageInRange, Pager, PagerBacked, PagerPacketReceiverRegistration,
    create_child_vmo, default_page_in,
};
use crate::fuchsia::verity_file::{
    get_or_load_verity_descriptor, try_register_verity_handle,
    try_register_verity_with_driver_pager, unregister_verity_from_driver_pager,
};
use crate::fuchsia::volume::READ_AHEAD_SIZE;
use anyhow::Error;
use fidl_fuchsia_io as fio;
use fuchsia_sync::Mutex;
use futures::future::poll_fn;
use fxfs::filesystem::MAX_FILE_SIZE;
use fxfs::log::warn;
use fxfs::object_handle::ReadObjectHandle as _;
use fxfs::object_store::data_object_handle::FsverityDriverInfo;
use fxfs::object_store::object_record::AttributeId;
use fxfs::object_store::{
    DataObjectHandle, HandleOptions, KeyManager, ObjectDescriptor, ObjectStore, StoreObjectHandle,
};
use fxfs_macros::ToWeakNode;
use rustc_hash::{FxHashMap, FxHashSet};
use std::collections::hash_map::Entry as HashEntry;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::task::{Poll, Waker};
use storage_device::buffer;

enum VerityTransitionState {
    None,
    Transitioning,
    Replaced(Option<OpenedNode<RemoteVmo>>),
}

// `RemoteVmo` is already heap-allocated inside `Arc`, and the common case is `Paged`; boxing
// `PagedObjectHandle` would add an extra allocation to every regular file.
#[allow(clippy::large_enum_variant)]
enum RemoteVmoBacking {
    Paged(PagedObjectHandle<FxRemoteVolume>),
    Verity {
        handle: StoreObjectHandle<FxRemoteVolume>,
        vmo: zx::Vmo,
        mapper_key: u64,
        size: u64,
        descriptor: OnceLock<(fio::VerificationOptions, Box<[u8]>)>,
    },
}

struct RemoteVmoState {
    open_count: u64,
    to_be_purged: bool,
    verity_transition: VerityTransitionState,
}

impl RemoteVmoState {
    fn will_be_tombstoned(&self) -> bool {
        self.to_be_purged && self.open_count == 0
    }
}

/// A cached pager-backed VMO for a regular file's primary data attribute (`AttributeId::DATA`) on a
/// remote volume.
///
/// Writable unless fs-verity is enabled or the filesystem is read-only. Evicted once `open_count`
/// reaches zero and no dirty pages remain; if `to_be_purged` is set, tombstoning is deferred while
/// `open_count > 0` and dirty pages are discarded when the last open count drops.
#[derive(ToWeakNode)]
pub(super) struct RemoteVmo {
    backing: RemoteVmoBacking,
    state: Mutex<RemoteVmoState>,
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
                state: Mutex::new(RemoteVmoState {
                    open_count: 1,
                    to_be_purged: false,
                    verity_transition: VerityTransitionState::None,
                }),
                pager_packet_receiver_registration,
                background_flush_running: AtomicBool::new(false),
            }
        }))
    }

    /// Creates a driver-paged `RemoteVmo` for an fsverity-enabled file with initial
    /// `open_count == 1`, falling back to a paged `RemoteVmo` if a driver pager is present but
    /// this file's format or extent count exceeds driver-pager support.
    pub(super) async fn open_verity(
        handle: DataObjectHandle<FxRemoteVolume>,
    ) -> Result<OpenedNode<Self>, Error> {
        let Some((mapper_key, vmo, size)) = try_register_verity_handle(&handle).await? else {
            return Ok(Self::new(handle));
        };
        Ok(OpenedNode(Arc::new_cyclic(|weak| {
            let pager_packet_receiver_registration =
                handle.owner().pager().register_external_vmo(weak.clone());
            Self {
                backing: RemoteVmoBacking::Verity {
                    handle: handle.into_store_object_handle(),
                    vmo,
                    mapper_key,
                    size,
                    descriptor: OnceLock::new(),
                },
                state: Mutex::new(RemoteVmoState {
                    open_count: 1,
                    to_be_purged: false,
                    verity_transition: VerityTransitionState::None,
                }),
                pager_packet_receiver_registration,
                background_flush_running: AtomicBool::new(false),
            }
        })))
    }

    /// Creates a driver-paged `RemoteVmo` from precomputed [`FsverityDriverInfo`] before
    /// committing `enable_verity` on an open paged `RemoteVmo`, with initial `open_count == 1`, or
    /// returns `Ok(None)` if a driver pager is present but this file exceeds driver-pager support.
    async fn open_verity_with_driver_info(
        owner: Arc<FxRemoteVolume>,
        object_id: u64,
        size: u64,
        driver_info: Option<FsverityDriverInfo>,
    ) -> Result<Option<OpenedNode<Self>>, Error> {
        let Some((mapper_key, vmo)) = try_register_verity_with_driver_pager(
            owner.store().filesystem().as_ref(),
            size,
            driver_info.as_ref(),
        )
        .await?
        else {
            return Ok(None);
        };
        let store_handle =
            StoreObjectHandle::new(owner, object_id, HandleOptions::default(), false);
        Ok(Some(OpenedNode(Arc::new_cyclic(|weak| {
            let pager_packet_receiver_registration =
                store_handle.owner().pager().register_external_vmo(weak.clone());
            Self {
                backing: RemoteVmoBacking::Verity {
                    handle: store_handle,
                    vmo,
                    mapper_key,
                    size,
                    descriptor: OnceLock::new(),
                },
                state: Mutex::new(RemoteVmoState {
                    open_count: 1,
                    to_be_purged: false,
                    verity_transition: VerityTransitionState::None,
                }),
                pager_packet_receiver_registration,
                background_flush_running: AtomicBool::new(false),
            }
        }))))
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

    pub(super) async fn get_verity_descriptor(
        &self,
    ) -> Result<Option<(fio::VerificationOptions, Vec<u8>)>, Error> {
        match &self.backing {
            RemoteVmoBacking::Paged(handle) => handle.uncached_handle().get_descriptor().await,
            RemoteVmoBacking::Verity { handle, descriptor, .. } => {
                get_or_load_verity_descriptor(handle, descriptor).await
            }
        }
    }

    pub(super) fn is_verity(&self) -> bool {
        match &self.backing {
            RemoteVmoBacking::Verity { .. } => true,
            RemoteVmoBacking::Paged(handle) => handle.uncached_handle().is_verified_file(),
        }
    }

    #[cfg(test)]
    pub(super) fn open_count(&self) -> u64 {
        self.state.lock().open_count
    }

    pub(super) fn is_verity_transition(&self) -> bool {
        !matches!(self.state.lock().verity_transition, VerityTransitionState::None)
    }

    fn claim_verity_transition(&self) -> Result<(), zx::Status> {
        let mut state = self.state.lock();
        if state.to_be_purged {
            return Err(zx::Status::NOT_FOUND);
        }
        match state.verity_transition {
            VerityTransitionState::None => {
                state.verity_transition = VerityTransitionState::Transitioning;
                Ok(())
            }
            VerityTransitionState::Transitioning => Err(zx::Status::UNAVAILABLE),
            VerityTransitionState::Replaced(_) => Err(zx::Status::ALREADY_EXISTS),
        }
    }

    fn abort_verity_transition(&self) {
        let mut state = self.state.lock();
        assert!(matches!(state.verity_transition, VerityTransitionState::Transitioning));
        state.verity_transition = VerityTransitionState::None;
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

    pub(super) async fn enable_verity_inner(
        &self,
        options: fio::VerificationOptions,
    ) -> Result<Option<OpenedNode<Self>>, zx::Status> {
        let Some(handle) = self.paged_handle() else {
            return Err(zx::Status::ALREADY_EXISTS);
        };
        if handle.uncached_handle().is_verified_file() {
            return Err(zx::Status::ALREADY_EXISTS);
        }
        if self.store_handle().store().filesystem().options().read_only {
            return Err(zx::Status::ACCESS_DENIED);
        }
        // Fail fast before `claim_verity_transition()` so calling `enable_verity` on an
        // already-mapped file does not momentarily block concurrent opens.
        if handle.vmo().info()?.num_children > 0 {
            return Err(zx::Status::UNAVAILABLE);
        }

        let owner = self.owner();
        let object_id = self.object_id();

        // Atomically transition to `Transitioning` so concurrent opens wait for the transition.
        self.claim_verity_transition()?;
        let committed_replacement = AtomicBool::new(false);
        let transition = scopeguard::guard((), |()| {
            if committed_replacement.load(Ordering::Relaxed) {
                // Detach outside `on_commit` (off `commit_mutex` and `LockKey::object`) so
                // `O(resident_pages)` kernel teardown does not stall concurrent transactions.
                // `VerityTransitionState::Replaced(_)` already blocks new pager faults in
                // `try_keep_open`, `is_verity_transition()` blocks concurrent `get_backing_memory`,
                // and the caller's `OpenedNode` keeps `open_count >= 1` until this guard finishes.
                self.pager().detach_vmo(self);
            } else {
                self.abort_verity_transition();
            }
            owner.notify_verity_transition();
        });

        let opened_verity = handle
            .enable_verity(
                options,
                |driver_info| async move {
                    let size = handle.uncached_size();
                    RemoteVmo::open_verity_with_driver_info(
                        owner.clone(),
                        object_id,
                        size,
                        driver_info,
                    )
                    .await
                },
                |opened_verity| {
                    if let Some(opened_verity) = opened_verity {
                        owner.node_cache.replace_for_verity(self, opened_verity);
                        committed_replacement.store(true, Ordering::Relaxed);
                    }
                },
            )
            .await
            .map_err(map_to_status)?;

        drop(transition);
        Ok(opened_verity)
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
        let mut state = self.state.lock();
        assert!(!state.will_be_tombstoned(), "open_count_add_one called on tombstoning RemoteVmo");
        state.open_count = state.open_count.checked_add(1).expect("RemoteVmo open count overflow");
    }

    fn open_count_sub_one(self: Arc<Self>) {
        let reached_zero = {
            let mut state = self.state.lock();
            debug_assert!(state.open_count > 0);
            state.open_count -= 1;
            state.open_count == 0
        };
        if reached_zero {
            let owner = self.owner().clone();
            owner.node_cache.on_open_count_zero(self);
        }
    }

    fn try_open_count_add_one(&self) -> bool {
        let mut state = self.state.lock();
        if state.to_be_purged || !matches!(state.verity_transition, VerityTransitionState::None) {
            return false;
        }
        state.open_count = state.open_count.checked_add(1).expect("RemoteVmo open count overflow");
        true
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
        {
            let mut state = self.state.lock();
            if state.open_count == 0
                || matches!(state.verity_transition, VerityTransitionState::Replaced(_))
            {
                drop(state);
                return Err(self);
            }
            state.open_count =
                state.open_count.checked_add(1).expect("RemoteVmo open count overflow");
        }
        Ok(OpenedNode(self))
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
        if self.paged_handle().is_none() {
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
                        && !self.background_flush_running.load(Ordering::Relaxed)
                        && let TryOpenResult::Opened(opened) = OpenedNode::try_new(self.clone())
                        && !self.background_flush_running.swap(true, Ordering::AcqRel)
                    {
                        let opened = scopeguard::guard(opened, |opened| {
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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PurgeState {
    /// Cached `AttributeId::DATA` VMO or `Placeholder` is still open; `purge_async` is deferred
    /// until it drops.
    Deferred,
    /// `store.purge_async` has been queued; awaiting `did_tombstone_object`.
    Queued,
}

pub(super) enum CacheSlot {
    Placeholder(Vec<Waker>),
    Entry { weak: Weak<RemoteVmo>, dirty: Option<Arc<RemoteVmo>> },
}

pub(super) enum PurgingTarget {
    Object(u64),
    Attribute(u64, AttributeId),
}

pub(super) struct RemoteNodeCacheInner {
    pub(super) map: FxHashMap<u64, CacheSlot>,
    purging: FxHashMap<u64, PurgeState>,
    purging_attributes: FxHashSet<(u64, AttributeId)>,
}

pub(super) struct RemoteNodePlaceholder<'a> {
    object_id: u64,
    committed: bool,
    cache: &'a RemoteNodeCache,
}

impl RemoteNodePlaceholder<'_> {
    pub(super) fn commit(
        mut self,
        vmo: OpenedNode<RemoteVmo>,
    ) -> Result<OpenedNode<RemoteVmo>, zx::Status> {
        let prev = {
            let mut inner = self.cache.inner.lock();
            if inner.purging.contains_key(&self.object_id) {
                drop(inner);
                drop(vmo);
                // Leaving `self.committed == false` lets `RemoteNodePlaceholder::drop` remove the
                // placeholder, wake waiters, evict keys, and queue `store.purge_async`.
                return Err(zx::Status::NOT_FOUND);
            }
            self.committed = true;
            inner.map.insert(
                self.object_id,
                CacheSlot::Entry { weak: Arc::downgrade(&vmo), dirty: None },
            )
        };
        let Some(CacheSlot::Placeholder(wakers)) = prev else {
            unreachable!("placeholder slot unexpectedly replaced or missing");
        };
        for waker in wakers {
            waker.wake();
        }
        Ok(vmo)
    }
}

impl Drop for RemoteNodePlaceholder<'_> {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        let (prev, should_purge) = {
            let mut inner = self.cache.inner.lock();
            let prev = inner.map.remove(&self.object_id);
            let should_purge =
                if matches!(inner.purging.get(&self.object_id), Some(PurgeState::Deferred)) {
                    inner.purging.insert(self.object_id, PurgeState::Queued);
                    self.cache.evict_key(self.object_id);
                    true
                } else {
                    false
                };
            (prev, should_purge)
        };
        let Some(CacheSlot::Placeholder(wakers)) = prev else {
            unreachable!("placeholder slot unexpectedly missing");
        };
        for waker in wakers {
            waker.wake();
        }
        if should_purge {
            self.cache.store.purge_async(self.object_id);
        }
    }
}

pub(super) enum NodeGetResult<'a> {
    Vmo(OpenedNode<RemoteVmo>),
    Placeholder(RemoteNodePlaceholder<'a>),
    VerityTransition(Arc<RemoteVmo>),
}

/// Coordinates node lifecycle, cached `AttributeId::DATA` VMOs, in-flight reservations, and purge
/// state per `object_id` for a remote volume.
///
/// Lock ordering:
/// - `PagerPacketReceiver::state` -> `RemoteNodeCache::inner` -> `RemoteVmo::state` (leaf).
/// - Never drop an `Arc<RemoteVmo>` while holding `self.inner` (its `Drop` acquires `self.inner`).
/// - Never acquire `PagerPacketReceiver::state` while holding `self.inner` (`on_zero_children`
///   acquires `self.inner` while `PagerPacketReceiver::state` is held).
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
            inner: Mutex::new(RemoteNodeCacheInner {
                map: FxHashMap::default(),
                purging: FxHashMap::default(),
                purging_attributes: FxHashSet::default(),
            }),
        }
    }

    pub(super) async fn get_or_reserve(
        &self,
        object_id: u64,
    ) -> Result<NodeGetResult<'_>, zx::Status> {
        poll_fn(|cx| {
            let mut inner = self.inner.lock();
            if inner.purging.contains_key(&object_id) {
                return Poll::Ready(Err(zx::Status::NOT_FOUND));
            }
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
                            return Poll::Ready(Ok(match OpenedNode::try_new(vmo) {
                                TryOpenResult::Opened(vmo) => NodeGetResult::Vmo(vmo),
                                TryOpenResult::VerityTransition(vmo) => {
                                    NodeGetResult::VerityTransition(vmo)
                                }
                            }));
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

    pub(super) fn get_if_cached(
        &self,
        object_id: u64,
    ) -> Result<Option<TryOpenResult<RemoteVmo>>, zx::Status> {
        let inner = self.inner.lock();
        if inner.purging.contains_key(&object_id) {
            return Err(zx::Status::NOT_FOUND);
        }
        Ok(match inner.map.get(&object_id) {
            Some(CacheSlot::Entry { weak, .. }) => weak.upgrade().map(OpenedNode::try_new),
            _ => None,
        })
    }

    pub(super) fn is_purging(&self, object_id: u64) -> bool {
        self.inner.lock().purging.contains_key(&object_id)
    }

    pub(super) fn is_attribute_purging(&self, object_id: u64, attribute_id: AttributeId) -> bool {
        let inner = self.inner.lock();
        !inner.purging_attributes.is_empty()
            && inner.purging_attributes.contains(&(object_id, attribute_id))
    }

    /// Returns the first object ID or `(object_id, attribute_id)` pair that is currently purging,
    /// acquiring `self.inner` at most once (with an empty-set fast path).
    pub(super) fn first_purging_mutation(
        &self,
        object_ids: impl IntoIterator<Item = u64>,
        attributes: impl IntoIterator<Item = (u64, AttributeId)>,
    ) -> Option<PurgingTarget> {
        let inner = self.inner.lock();
        if inner.purging.is_empty() && inner.purging_attributes.is_empty() {
            return None;
        }
        if !inner.purging.is_empty()
            && let Some(oid) = object_ids.into_iter().find(|oid| inner.purging.contains_key(oid))
        {
            return Some(PurgingTarget::Object(oid));
        }
        if !inner.purging_attributes.is_empty()
            && let Some((oid, attr_id)) =
                attributes.into_iter().find(|pair| inner.purging_attributes.contains(pair))
        {
            return Some(PurgingTarget::Attribute(oid, attr_id));
        }
        None
    }

    #[cfg(test)]
    pub(super) fn get_cached_vmo_arc_for_test(&self, object_id: u64) -> Option<Arc<RemoteVmo>> {
        match self.inner.lock().map.get(&object_id) {
            Some(CacheSlot::Entry { weak, .. }) => weak.upgrade(),
            _ => None,
        }
    }

    #[cfg(test)]
    pub(super) fn on_open_count_zero_for_test(&self, vmo: Arc<RemoteVmo>) {
        self.on_open_count_zero(vmo);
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

    pub(super) fn is_cached(&self, vmo: &RemoteVmo) -> bool {
        let inner = self.inner.lock();
        matches!(
            inner.map.get(&vmo.object_id()),
            Some(CacheSlot::Entry { weak, .. }) if std::ptr::eq(weak.as_ptr(), vmo)
        )
    }

    /// Replaces `old` with `replacement` upon committing `enable_verity`.
    ///
    /// Keeps `replacement` open via a keepalive stored on `old` and propagates any pending
    /// `to_be_purged` state so a concurrent `Purge` waits for both VMOs before tombstoning.
    pub(super) fn replace_for_verity(&self, old: &RemoteVmo, replacement: &OpenedNode<RemoteVmo>) {
        let object_id = old.object_id();
        let keepalive = replacement.dup();
        let drop_dirty = {
            let mut inner = self.inner.lock();
            let to_be_purged = {
                let mut old_state = old.state.lock();
                assert!(matches!(
                    old_state.verity_transition,
                    VerityTransitionState::Transitioning
                ));
                old_state.verity_transition = VerityTransitionState::Replaced(Some(keepalive));
                old_state.to_be_purged
            };
            if to_be_purged {
                replacement.state.lock().to_be_purged = true;
            }
            let drop_dirty = match inner.map.get_mut(&object_id) {
                Some(CacheSlot::Entry { weak, dirty }) => {
                    *weak = Arc::downgrade(replacement);
                    dirty.take()
                }
                None => {
                    inner.map.insert(
                        object_id,
                        CacheSlot::Entry { weak: Arc::downgrade(replacement), dirty: None },
                    );
                    None
                }
                Some(CacheSlot::Placeholder(_)) => {
                    unreachable!("cannot replace a placeholder slot for object {object_id}");
                }
            };
            self.evict_key(object_id);
            drop_dirty
        };
        drop(drop_dirty);
    }

    /// Marks `object_id` as purging, queueing `store.purge_async` immediately if no cached VMO or
    /// in-flight reservation is open, or deferring it until the open reference drops.
    pub(super) fn mark_purging(&self, object_id: u64) {
        let mut drop_dirty = None;
        let mut drop_vmo = None;
        let mut forget_dirty = false;

        let should_purge_now = {
            let mut inner = self.inner.lock();
            if inner.purging.contains_key(&object_id) {
                return;
            }
            let has_open = match inner.map.entry(object_id) {
                HashEntry::Vacant(_) => false,
                HashEntry::Occupied(mut occupied) => {
                    let keep_entry = match occupied.get_mut() {
                        CacheSlot::Placeholder(_) => true,
                        CacheSlot::Entry { weak, dirty } => {
                            drop_dirty = dirty.take();
                            if let Some(vmo) = weak.upgrade() {
                                let is_open = {
                                    let mut state = vmo.state.lock();
                                    state.to_be_purged = true;
                                    state.open_count > 0
                                };
                                forget_dirty = !is_open;
                                drop_vmo = Some(vmo);
                                is_open
                            } else {
                                false
                            }
                        }
                    };
                    if !keep_entry {
                        occupied.remove();
                        self.evict_key(object_id);
                    }
                    keep_entry
                }
            };
            let state = if has_open { PurgeState::Deferred } else { PurgeState::Queued };
            inner.purging.insert(object_id, state);
            !has_open
        };

        // Discard dirty pages outside `self.inner` before dropping strong VMO references.
        if forget_dirty
            && let Some(vmo) = &drop_vmo
            && let Some(handle) = vmo.paged_handle()
        {
            handle.forget_dirty_pages();
        }
        drop(drop_vmo);
        drop(drop_dirty);
        if should_purge_now {
            self.store.purge_async(object_id);
        }
    }

    /// Marks `(object_id, attribute_id)` as purging and queues asynchronous tombstoning in the
    /// graveyard. Returns `false` if the object or attribute is already purging.
    pub(super) fn mark_attribute_purging(&self, object_id: u64, attribute_id: AttributeId) -> bool {
        {
            let mut inner = self.inner.lock();
            if inner.purging.contains_key(&object_id)
                || !inner.purging_attributes.insert((object_id, attribute_id))
            {
                return false;
            }
        }
        self.store.purge_attribute_async(object_id, attribute_id);
        true
    }

    fn evict_key(&self, object_id: u64) {
        if let Some(key_manager) = &self.key_manager {
            key_manager.evict(object_id);
        }
    }

    pub(super) fn on_tombstone_complete(&self, object_id: u64) {
        let mut inner = self.inner.lock();
        inner.purging.remove(&object_id);
        if !inner.purging_attributes.is_empty() {
            inner.purging_attributes.retain(|(oid, _)| *oid != object_id);
        }
    }

    pub(super) fn on_attribute_tombstone_complete(
        &self,
        object_id: u64,
        attribute_id: AttributeId,
    ) {
        self.inner.lock().purging_attributes.remove(&(object_id, attribute_id));
    }

    fn on_open_count_zero(&self, vmo: Arc<RemoteVmo>) {
        let mut drop_dirty = None;
        let mut forget_dirty = false;
        let replaced_keepalive;
        let mut should_purge_oid = None;
        {
            let mut inner = self.inner.lock();
            let oid = vmo.object_id();
            // Load `open_count`, `to_be_purged`, and `verity_transition` together under
            // `inner.lock()` -> `vmo.state.lock()` so a concurrent `enable_verity` or
            // `mark_purging` cannot observe a stale transition state or discard reopened dirty
            // pages.
            let (to_be_purged, is_replaced, keepalive) = {
                let mut state = vmo.state.lock();
                if state.open_count != 0 {
                    return;
                }
                let (is_replaced, keepalive) = match &mut state.verity_transition {
                    VerityTransitionState::Replaced(slot) => (true, slot.take()),
                    _ => (false, None),
                };
                (state.to_be_purged, is_replaced, keepalive)
            };
            replaced_keepalive = keepalive;
            if is_replaced {
                // `replace_for_verity` already swapped the map entry, cleared `dirty`, and
                // propagated `to_be_purged` to the replacement VMO while storing `keepalive`. A
                // replaced VMO must never queue `purge_async` itself; dropping `replaced_keepalive`
                // below will trigger the replacement's drop path.
                forget_dirty = true;
            } else if to_be_purged {
                if let HashEntry::Occupied(occupied) = inner.map.entry(oid)
                    && matches!(
                        occupied.get(),
                        CacheSlot::Entry { weak, .. } if weak.as_ptr() == Arc::as_ptr(&vmo)
                    )
                {
                    let CacheSlot::Entry { dirty, .. } = occupied.remove() else {
                        unreachable!();
                    };
                    drop_dirty = dirty;
                }
                self.evict_key(oid);
                if matches!(inner.purging.get(&oid), Some(PurgeState::Deferred)) {
                    inner.purging.insert(oid, PurgeState::Queued);
                    should_purge_oid = Some(oid);
                }
                forget_dirty = true;
            } else if let Some(CacheSlot::Entry { weak, dirty }) = inner.map.get_mut(&oid)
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
        if forget_dirty && let Some(handle) = vmo.paged_handle() {
            handle.forget_dirty_pages();
        }
        drop(vmo);
        drop(drop_dirty);
        drop(replaced_keepalive);
        if let Some(oid) = should_purge_oid {
            self.store.purge_async(oid);
        }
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
                self.evict_key(object_id);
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
            self.evict_key(object_id);
        }
    }

    /// Snapshots cached non-purging, non-verity VMOs, partitioning them into immediately opened
    /// nodes and VMOs currently undergoing a verity transition.
    pub(super) fn snapshot_cached_vmos(&self) -> (Vec<OpenedNode<RemoteVmo>>, Vec<Arc<RemoteVmo>>) {
        // Collect live VMOs under `self.inner` and release the lock before filtering or attempting
        // to open them, since dropping an `Arc<RemoteVmo>` invokes `RemoteNodeCache::remove` which
        // acquires `self.inner`.
        let vmos: Vec<Arc<RemoteVmo>> = {
            let inner = self.inner.lock();
            inner
                .map
                .iter()
                .filter(|(oid, _)| !inner.purging.contains_key(oid))
                .filter_map(|(_, slot)| match slot {
                    CacheSlot::Entry { weak, .. } => weak.upgrade(),
                    CacheSlot::Placeholder(_) => None,
                })
                .collect()
        };
        let mut opened = Vec::with_capacity(vmos.len());
        let mut transitioning = Vec::new();
        for vmo in vmos {
            if vmo.is_verity() {
                continue;
            }
            match OpenedNode::try_new(vmo) {
                TryOpenResult::Opened(node) => opened.push(node),
                TryOpenResult::VerityTransition(vmo) => transitioning.push(vmo),
            }
        }
        (opened, transitioning)
    }

    pub(super) fn open_cached_vmos(&self) -> Vec<OpenedNode<RemoteVmo>> {
        self.snapshot_cached_vmos().0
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
        // which acquires `PagerPacketReceiver::state` and calls `on_zero_children` -> `self.inner`.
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
