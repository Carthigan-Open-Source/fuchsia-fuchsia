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
    try_register_verity_handle, try_register_verity_with_driver_pager,
    unregister_verity_from_driver_pager,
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
use fxfs::object_store::{
    DataObjectHandle, HandleOptions, KeyManager, ObjectDescriptor, ObjectStore, StoreObjectHandle,
};
use fxfs_macros::ToWeakNode;
use rustc_hash::FxHashMap;
use std::collections::hash_map::Entry as HashEntry;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::task::{Poll, Waker};
use storage_device::buffer;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VerityTransitionState {
    None,
    Transitioning,
    Replaced,
}

#[derive(Clone, Copy)]
struct RemoteVmoState {
    open_count: u64,
    verity_transition: VerityTransitionState,
}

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
                },
                state: Mutex::new(RemoteVmoState {
                    open_count: 1,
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
                backing: RemoteVmoBacking::Verity { handle: store_handle, vmo, mapper_key, size },
                state: Mutex::new(RemoteVmoState {
                    open_count: 1,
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
        self.state.lock().verity_transition != VerityTransitionState::None
    }

    fn claim_verity_transition(&self) -> Result<(), zx::Status> {
        let mut state = self.state.lock();
        match state.verity_transition {
            VerityTransitionState::None => {
                state.verity_transition = VerityTransitionState::Transitioning;
                Ok(())
            }
            VerityTransitionState::Transitioning => Err(zx::Status::UNAVAILABLE),
            VerityTransitionState::Replaced => Err(zx::Status::ALREADY_EXISTS),
        }
    }

    fn commit_verity_transition(&self) {
        let mut state = self.state.lock();
        assert_eq!(state.verity_transition, VerityTransitionState::Transitioning);
        state.verity_transition = VerityTransitionState::Replaced;
    }

    fn abort_verity_transition(&self) {
        let mut state = self.state.lock();
        assert_eq!(state.verity_transition, VerityTransitionState::Transitioning);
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
                // `VerityTransitionState::Replaced` already blocks new pager faults in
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
                        self.commit_verity_transition();
                        owner.node_cache.replace(self, &**opened_verity);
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
        state.open_count = state.open_count.checked_add(1).expect("RemoteVmo open count overflow");
    }

    fn open_count_sub_one(self: Arc<Self>) {
        let hit_zero = {
            let mut state = self.state.lock();
            debug_assert!(state.open_count > 0);
            state.open_count -= 1;
            state.open_count == 0
        };
        if hit_zero {
            let owner = self.owner().clone();
            owner.node_cache.on_open_count_zero(self);
        }
    }

    fn try_open_count_add_one(&self) -> bool {
        let mut state = self.state.lock();
        if state.verity_transition != VerityTransitionState::None {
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
            if state.open_count == 0 || state.verity_transition == VerityTransitionState::Replaced {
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
    VerityTransition(Arc<RemoteVmo>),
}

/// Coordinates node lifecycle, cached `AttributeId::DATA` VMOs, and in-flight reservations per
/// `object_id` for a remote volume.
///
/// Lock ordering:
/// - `PagerPacketReceiver::state` -> `RemoteNodeCache::inner` -> `RemoteVmo::state`.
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
                            return Poll::Ready(Ok(match OpenedNode::try_new(vmo) {
                                TryOpenResult::Opened(opened) => NodeGetResult::Vmo(opened),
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

    pub(super) fn get_if_cached(&self, object_id: u64) -> Option<TryOpenResult<RemoteVmo>> {
        let vmo = {
            let inner = self.inner.lock();
            match inner.map.get(&object_id) {
                Some(CacheSlot::Entry { weak, .. }) => weak.upgrade(),
                _ => None,
            }
        }?;
        Some(OpenedNode::try_new(vmo))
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

    pub(super) fn replace(&self, old: &RemoteVmo, replacement: &Arc<RemoteVmo>) {
        let object_id = old.object_id();
        let drop_dirty = {
            let mut inner = self.inner.lock();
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
            if let Some(key_manager) = &self.key_manager {
                key_manager.evict(object_id);
            }
            drop_dirty
        };
        drop(drop_dirty);
    }

    fn on_open_count_zero(&self, vmo: Arc<RemoteVmo>) {
        let mut drop_dirty: Option<Arc<RemoteVmo>> = None;
        let mut abandon_dirty = false;
        {
            let mut inner = self.inner.lock();
            // Load `open_count` and `verity_transition` together under `inner.lock()` ->
            // `vmo.state.lock()` so a concurrent `enable_verity` that reopened `vmo`
            // (`open_count >= 1`) cannot have its dirty pages discarded.
            let state = *vmo.state.lock();
            if state.open_count == 0 {
                if state.verity_transition == VerityTransitionState::Replaced {
                    if let Some(CacheSlot::Entry { weak, dirty }) =
                        inner.map.get_mut(&vmo.object_id())
                        && weak.as_ptr() == Arc::as_ptr(&vmo)
                    {
                        drop_dirty = dirty.take();
                    }
                    abandon_dirty = true;
                } else if let Some(CacheSlot::Entry { weak, dirty }) =
                    inner.map.get_mut(&vmo.object_id())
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
        if abandon_dirty
            && let Some(handle) = vmo.paged_handle()
            && handle.needs_flush()
        {
            handle.forget_dirty_pages();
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
        // Collect live VMOs under `self.inner` and release the lock before filtering or attempting
        // to open them, since dropping an `Arc<RemoteVmo>` invokes `RemoteNodeCache::remove` which
        // acquires `self.inner`.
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
        vmos.into_iter()
            .filter(|vmo| !vmo.is_verity())
            .filter_map(|vmo| match OpenedNode::try_new(vmo) {
                TryOpenResult::Opened(opened) => Some(opened),
                TryOpenResult::VerityTransition(_) => None,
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
