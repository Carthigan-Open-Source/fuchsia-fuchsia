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
use crate::fuchsia::volume::{MemoryPressureConfig, READ_AHEAD_SIZE, get_store_volume_data};
use crate::fuchsia::volumes_directory::VolumesDirectory;
use anyhow::Error;
use async_trait::async_trait;
use fidl::endpoints::ServerEnd;
use fidl_fuchsia_fxfs as ffxfs;
use fidl_fuchsia_io as fio;
use fs_inspect::{FsInspectVolume, VolumeData};
use fuchsia_async as fasync;
use fuchsia_async::epoch::Epoch;
use fuchsia_sync::Mutex;
use futures::channel::oneshot;
use futures::future::poll_fn;
use futures::{FutureExt, StreamExt};
use fxfs::filesystem::{MAX_FILE_SIZE, SyncOptions};
use fxfs::future_with_guard::FutureWithGuard;
use fxfs::log::{error, warn};
use fxfs::object_handle::{INVALID_OBJECT_ID, ObjectHandle as _, ReadObjectHandle as _};
use fxfs::object_store::object_record::{EncryptionKey, ObjectKey, ObjectKind, ObjectValue};
use fxfs::object_store::transaction::{LockKey, lock_keys};
use fxfs::object_store::{
    DataObjectHandle, FSCRYPT_KEY_ID, HandleOptions, HandleOwner, KeyManager, ObjectDescriptor,
    ObjectStore,
};
use fxfs_macros::ToWeakNode;
use fxfs_trace::{TraceFutureExt, trace_future_args};
use refaults_vmo::PageFaultCounter;
use rustc_hash::FxHashMap;
use std::collections::hash_map::Entry as HashEntry;
use std::future::Future;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::task::{Poll, Waker};
use storage_device::buffer;
use vfs::directory::entry::{EntryInfo, GetEntryInfo};
use vfs::execution_scope::ExecutionScope;
use vfs::file::{File, FileOptions, GetVmo, StreamIoConnection, SyncMode};
use vfs::{ObjectRequest, attributes};

pub type UnmountFn =
    Box<dyn FnOnce() -> futures::future::BoxFuture<'static, Result<(), Error>> + Send>;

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

    // TODO(https://fxbug.dev/581829884): Remove `fscrypt_policy` once `OpenFile` is removed.
    async fn fscrypt_policy(&self) -> Result<Option<fio::FscryptPolicy>, zx::Status> {
        if self.handle.store().is_encrypted() {
            if let Some(key) = self
                .handle
                .store()
                .get_keys(self.object_id())
                .await
                .map_err(map_to_status)?
                .get(FSCRYPT_KEY_ID)
            {
                match key {
                    EncryptionKey::Fxfs(fxfs_key) => {
                        return Ok(Some(fio::FscryptPolicy {
                            key_identifier: fxfs_key.wrapping_key_id,
                            flags: fio::FscryptPolicyFlags::PAD_16,
                        }));
                    }
                    EncryptionKey::FscryptInoLblk32File { key_identifier } => {
                        return Ok(Some(fio::FscryptPolicy {
                            key_identifier: *key_identifier,
                            flags: fio::FscryptPolicyFlags::PAD_16
                                | fio::FscryptPolicyFlags::IV_INO_LBLK_32,
                        }));
                    }
                    EncryptionKey::FscryptInoLblk64File { key_identifier } => {
                        return Ok(Some(fio::FscryptPolicy {
                            key_identifier: *key_identifier,
                            flags: fio::FscryptPolicyFlags::PAD_16
                                | fio::FscryptPolicyFlags::IV_INO_LBLK_64,
                        }));
                    }
                    EncryptionKey::FscryptInoLblk32Dir { .. }
                    | EncryptionKey::FscryptInoLblk64Dir { .. } => {
                        error!("Unexpected key type for file: {:?}", key);
                        return Ok(None);
                    }
                    EncryptionKey::LegacyFxfs(_) => unreachable!(),
                }
            }
        }
        Ok(None)
    }
}

impl Drop for RemoteVmo {
    fn drop(&mut self) {
        self.handle.owner().vmo_cache.remove(self);
    }
}

// Required by `PagerBacked` (along with `OpenedNode`), independent of `OpenFile`.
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
            owner.vmo_cache.on_open_count_zero(self);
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
}

// TODO(https://fxbug.dev/581829884): Remove the VFS trait impls (`GetEntryInfo`, `Node`, `GetVmo`,
// `File`) on `RemoteVmo` along with `OpenFile` and `handle_open_file` once `remote_volume` migrates
// to the stateless VMO RPCs.
impl GetEntryInfo for RemoteVmo {
    fn entry_info(&self) -> EntryInfo {
        EntryInfo::new(self.object_id(), fio::DirentType::File)
    }
}

impl vfs::node::Node for RemoteVmo {
    async fn get_attributes(
        &self,
        requested_attributes: fio::NodeAttributesQuery,
    ) -> Result<fio::NodeAttributes2, zx::Status> {
        let needs_props = requested_attributes.intersects(
            !(fio::NodeAttributesQuery::PROTOCOLS
                | fio::NodeAttributesQuery::ABILITIES
                | fio::NodeAttributesQuery::ID),
        );
        let mut props = if needs_props {
            Some(self.handle.get_properties().await.map_err(map_to_status)?)
        } else {
            None
        };
        let link_count = props.as_ref().map(|p| p.refs);

        if requested_attributes.contains(fio::NodeAttributesQuery::PENDING_ACCESS_TIME_UPDATE)
            && !self.handle.store().filesystem().options().read_only
        {
            self.handle
                .store()
                .update_access_time(self.handle.object_id(), props.as_mut().unwrap(), || true)
                .await
                .map_err(map_to_status)?;
        }

        let (verification_options, root_hash) = if requested_attributes.intersects(
            fio::NodeAttributesQuery::OPTIONS.union(fio::NodeAttributesQuery::ROOT_HASH),
        ) {
            self.handle.uncached_handle().get_descriptor().unzip()
        } else {
            (None, None)
        };

        let is_verified = self.handle.uncached_handle().is_verified_file();
        let mut abilities = fio::Operations::GET_ATTRIBUTES | fio::Operations::READ_BYTES;
        if !self.is_read_only() {
            abilities |= fio::Operations::UPDATE_ATTRIBUTES | fio::Operations::WRITE_BYTES;
        }

        Ok(attributes!(
            requested_attributes,
            Mutable {
                creation_time: props.as_ref().map(|p| p.creation_time.as_nanos()),
                modification_time: props.as_ref().map(|p| p.modification_time.as_nanos()),
                access_time: props.as_ref().map(|p| p.access_time.as_nanos()),
                mode: props.as_ref().and_then(|p| p.posix_attributes.map(|a| a.mode)),
                uid: props.as_ref().and_then(|p| p.posix_attributes.map(|a| a.uid)),
                gid: props.as_ref().and_then(|p| p.posix_attributes.map(|a| a.gid)),
                rdev: props.as_ref().and_then(|p| p.posix_attributes.map(|a| a.rdev)),
                selinux_context: self
                    .handle
                    .uncached_handle()
                    .get_inline_selinux_context()
                    .await
                    .map_err(map_to_status)?,
                encryption_policy: self.fscrypt_policy().await?,
            },
            Immutable {
                protocols: fio::NodeProtocolKinds::FILE,
                abilities: abilities,
                content_size: self.handle.get_size(),
                storage_size: props.as_ref().map(|p| p.allocated_size),
                link_count: link_count,
                id: self.handle.object_id(),
                change_time: props.as_ref().map(|p| p.change_time.as_nanos()),
                options: verification_options,
                root_hash: root_hash,
                verity_enabled: is_verified,
            }
        ))
    }

    fn will_clone(&self) {
        self.open_count_add_one();
    }

    fn close(self: Arc<Self>) {
        self.open_count_sub_one();
    }
}

impl GetVmo for RemoteVmo {
    const PAGER_ON_FIDL_EXECUTOR: bool = true;

    fn get_vmo(&self) -> &zx::Vmo {
        self.vmo()
    }
}

impl File for RemoteVmo {
    fn writable(&self) -> bool {
        !self.is_read_only()
    }

    async fn open_file(&self, _options: &FileOptions) -> Result<(), zx::Status> {
        Ok(())
    }

    async fn truncate(&self, length: u64) -> Result<(), zx::Status> {
        if self.is_read_only() {
            return Err(zx::Status::ACCESS_DENIED);
        }
        if length > MAX_FILE_SIZE {
            return Err(zx::Status::INVALID_ARGS);
        }
        self.handle.truncate(length).await.map_err(map_to_status)?;
        Ok(())
    }

    async fn enable_verity(&self, options: fio::VerificationOptions) -> Result<(), zx::Status> {
        if self.handle.store().filesystem().options().read_only {
            return Err(zx::Status::ACCESS_DENIED);
        }
        self.handle.enable_verity(options).await.map_err(map_to_status)
    }

    async fn get_backing_memory(&self, flags: fio::VmoFlags) -> Result<zx::Vmo, zx::Status> {
        self.get_child_vmo(flags)
    }

    async fn get_size(&self) -> Result<u64, zx::Status> {
        Ok(self.handle.get_size())
    }

    async fn update_attributes(
        &self,
        attributes: fio::MutableNodeAttributes,
    ) -> Result<(), zx::Status> {
        if self.is_read_only() {
            return Err(zx::Status::ACCESS_DENIED);
        }
        if attributes == fio::MutableNodeAttributes::default() {
            return Ok(());
        }
        self.handle.update_attributes(&attributes).await.map_err(map_to_status)?;
        Ok(())
    }

    async fn allocate(
        &self,
        offset: u64,
        length: u64,
        _mode: fio::AllocateMode,
    ) -> Result<(), zx::Status> {
        if self.is_read_only() {
            return Err(zx::Status::ACCESS_DENIED);
        }
        let range = offset..offset.checked_add(length).ok_or(zx::Status::FILE_BIG)?;
        self.handle.allocate(range).await.map_err(map_to_status)
    }

    async fn sync(&self, mode: SyncMode) -> Result<(), zx::Status> {
        if self.handle.store().filesystem().options().read_only {
            return Ok(());
        }
        self.handle.flush(FlushType::Sync).await.map_err(map_to_status)?;
        if mode == SyncMode::Normal {
            self.handle
                .store()
                .filesystem()
                .sync(SyncOptions::default())
                .await
                .map_err(map_to_status)?;
        }
        Ok(())
    }
}

enum CacheSlot {
    Placeholder(Vec<Waker>),
    Entry { weak: Weak<RemoteVmo>, dirty: Option<Arc<RemoteVmo>> },
}

struct RemoteVmoCacheInner {
    map: FxHashMap<u64, CacheSlot>,
}

struct RemoteVmoPlaceholder<'a> {
    object_id: u64,
    committed: bool,
    cache: &'a RemoteVmoCache,
}

impl RemoteVmoPlaceholder<'_> {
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

impl Drop for RemoteVmoPlaceholder<'_> {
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

enum VmoGetResult<'a> {
    Vmo(OpenedNode<RemoteVmo>),
    Placeholder(RemoteVmoPlaceholder<'a>),
}

/// Stateless `object_id -> VMO` cache for a remote volume's `AttributeId::DATA` VMOs.
///
/// Lock ordering:
/// - Never drop an `Arc<RemoteVmo>` while holding `self.inner` (its `Drop` acquires `self.inner`).
/// - Never acquire `PagerPacketReceiver::file` while holding `self.inner` (`on_zero_children`
///   acquires `self.inner` while `PagerPacketReceiver::file` is held).
struct RemoteVmoCache {
    store: Arc<ObjectStore>,
    key_manager: Option<KeyManager>,
    inner: Mutex<RemoteVmoCacheInner>,
}

#[fxfs_trace::trace]
impl RemoteVmoCache {
    fn new(store: Arc<ObjectStore>) -> Self {
        let key_manager = store.is_encrypted().then(|| store.key_manager().clone());
        Self {
            store,
            key_manager,
            inner: Mutex::new(RemoteVmoCacheInner { map: FxHashMap::default() }),
        }
    }

    async fn get_or_reserve(&self, object_id: u64) -> Result<VmoGetResult<'_>, zx::Status> {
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
                            return Poll::Ready(Ok(VmoGetResult::Vmo(OpenedNode::new(vmo))));
                        }
                    }
                }
            }
            inner.map.insert(object_id, CacheSlot::Placeholder(Vec::new()));
            Poll::Ready(Ok(VmoGetResult::Placeholder(RemoteVmoPlaceholder {
                object_id,
                committed: false,
                cache: self,
            })))
        })
        .await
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
            match inner.map.get_mut(&vmo.object_id()) {
                Some(CacheSlot::Entry { weak, dirty }) if weak.as_ptr() == Arc::as_ptr(vmo) => {
                    dirty.take()
                }
                _ => None,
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
/// Starnix). It handles the `fuchsia.fxfs.RemoteVolume` FIDL interface.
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
    terminate_storage_task: Mutex<Option<futures::future::Shared<fasync::Task<()>>>>,
    unmount_fn: Mutex<Option<UnmountFn>>,
    scope: fasync::Scope,
    vmo_cache: RemoteVmoCache,
}

#[fxfs_trace::trace]
impl FxRemoteVolume {
    pub(super) fn new_for_mount(
        parent: Weak<VolumesDirectory>,
        store: Arc<ObjectStore>,
        fs_id: u64,
        name: String,
        page_fault_counter: Arc<PageFaultCounter>,
        unmount_fn: Option<UnmountFn>,
    ) -> Result<Arc<Self>, Error> {
        let pager_scope = ExecutionScope::new();
        Ok(Arc::new(Self {
            parent,
            vmo_cache: RemoteVmoCache::new(store.clone()),
            store,
            pager: Pager::new(pager_scope.clone())?,
            pager_scope,
            executor: fasync::EHandle::local(),
            fs_id,
            name,
            background_task: Mutex::new(None),
            page_fault_counter,
            pager_dirty_byte_count: AtomicU64::new(0),
            terminate_storage_task: Mutex::new(None),
            unmount_fn: Mutex::new(unmount_fn),
            scope: fasync::Scope::new_with_name("fxfs-remote-vol"),
        }))
    }

    pub fn new(store: Arc<ObjectStore>, unmount_fn: Option<UnmountFn>) -> Result<Arc<Self>, Error> {
        Self::new_for_mount(
            Weak::new(),
            store,
            zx::Event::create().koid()?.raw_koid(),
            "remote".to_string(),
            Arc::new(PageFaultCounter::new()?),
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
        };
        if let Some(parent) = self.parent.upgrade() {
            parent.report_pager_dirty(byte_count, &self.pager_scope, &self.executor, callback);
        } else {
            callback();
        }
    }

    /// Reports that `byte_count` bytes have been cleaned in a pager-backed VMO.
    pub fn report_pager_clean(&self, byte_count: u64) {
        if let Some(parent) = self.parent.upgrade() {
            parent.report_pager_clean(byte_count);
        }
        let prev = self.pager_dirty_byte_count.fetch_sub(byte_count, Ordering::Relaxed);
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
        self.vmo_cache.flush_all(flush_type).await;
    }

    #[trace]
    pub async fn minimize_memory(&self) {
        self.vmo_cache.minimize_memory().await;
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
        self.vmo_cache.terminate();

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
        let this = self.clone();
        self.scope.spawn(async move {
            this.handle_requests(stream).await;
        });
    }

    pub fn shutdown(&self) {
        let _ = self.scope.to_handle().cancel();
    }

    pub async fn wait(&self) {
        self.scope.on_no_tasks().await;
        let terminate_storage_task = self.terminate_storage_task.lock().clone();
        if let Some(task) = terminate_storage_task {
            task.await;
        }
    }

    pub async fn terminate(self: &Arc<Self>) {
        self.shutdown();
        self.scope.on_no_tasks().await;
        self.terminate_storage().await;
    }

    /// Returns the persistent layers from the ObjectStore's LSM tree as read-only VMOs.
    pub async fn get_layer_set(&self) -> Result<ffxfs::LayerSet, Error> {
        let layer_set = self.store.tree().immutable_layer_set();
        let mut layer_files = Vec::new();
        let rights =
            zx::Rights::BASIC | zx::Rights::READ | zx::Rights::MAP | zx::Rights::GET_PROPERTY;
        for layer in layer_set.layers.iter() {
            if let Some(handle) = layer.handle() {
                let object_id = handle.object_id();
                let vmo = if let Some(vmo) = handle.get_vmo() {
                    vmo.duplicate_handle(rights)?
                } else {
                    let size = handle.get_size();
                    let vmo = zx::Vmo::create(size)?;
                    vmo.set_content_size(&size)?;
                    if size > 0 {
                        let aligned_size = handle.block_size().align_up(size).unwrap() as usize;
                        let mut buf = handle.allocate_buffer(aligned_size).await;
                        let read_len = handle.read_aligned(0, buf.as_mut()).await?;
                        vmo.write(&buf.subslice(..read_len).to_vec(), 0)?;
                    }
                    vmo.replace_handle(rights)?
                };
                layer_files.push(ffxfs::LayerFile { object_id, vmo });
            }
        }
        Ok(ffxfs::LayerSet { layers: layer_files })
    }

    /// Looks up or loads `object_id`'s `AttributeId::DATA` VMO into `self.vmo_cache`, returning an
    /// `OpenedNode<RemoteVmo>` (with `open_count >= 1`).
    ///
    /// Caller MUST hold `read_lock` on `(store_id, object_id)`.
    async fn get_or_load_vmo_locked(
        self: &Arc<Self>,
        object_id: u64,
    ) -> Result<OpenedNode<RemoteVmo>, zx::Status> {
        match self.vmo_cache.get_or_reserve(object_id).await? {
            VmoGetResult::Vmo(opened) => Ok(opened),
            VmoGetResult::Placeholder(placeholder) => {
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
                let handle =
                    ObjectStore::open_object(self, object_id, HandleOptions::default(), None)
                        .await
                        .map_err(map_to_status)?;
                let vmo = RemoteVmo::new(handle);
                placeholder.commit(&vmo);
                Ok(vmo)
            }
        }
    }

    // TODO(https://fxbug.dev/581829884): Remove `OpenFile` and `handle_open_file` once
    // `remote_volume` migrates to the stateless VMO RPCs.
    async fn handle_open_file(
        self: &Arc<Self>,
        object_id: u64,
        file: ServerEnd<fio::FileMarker>,
    ) -> Result<fio::FileInfo, zx::Status> {
        if object_id == INVALID_OBJECT_ID || object_id == self.store.graveyard_directory_object_id()
        {
            return Err(zx::Status::INVALID_ARGS);
        }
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
        if matches!(
            self.store
                .tree()
                .find_value(&ObjectKey::graveyard_entry(
                    self.store.graveyard_directory_object_id(),
                    object_id,
                ))
                .await
                .map_err(map_to_status)?,
            Some(ObjectValue::Some)
        ) {
            return Err(zx::Status::NOT_FOUND);
        }
        let vmo = self.get_or_load_vmo_locked(object_id).await?;
        let read_only = vmo.is_read_only();
        let stream_options = if read_only {
            zx::StreamOptions::MODE_READ
        } else {
            zx::StreamOptions::MODE_READ | zx::StreamOptions::MODE_WRITE
        };
        let stream = zx::Stream::create(stream_options, vmo.handle.vmo(), 0)?;
        let client_stream = stream.duplicate_handle(zx::Rights::SAME_RIGHTS)?;
        if let Some(fut) = vmo.handle.pre_fetch_keys() {
            self.pager_scope.spawn(
                FutureWithGuard::new(read_lock, fut)
                    .trace(trace_future_args!("RemoteVmo::pre_fetch_keys")),
            );
        } else {
            drop(read_lock);
        }
        let mut flags = fio::Flags::PROTOCOL_FILE | fio::PERM_READABLE;
        if !read_only {
            flags |= fio::PERM_WRITABLE;
        }
        let mut request = ObjectRequest::new(flags, &fio::Options::default(), file.into_channel());
        StreamIoConnection::create_with_stream(
            self.pager_scope.clone(),
            vmo.take(),
            stream,
            flags,
            (&mut request).into(),
        )
        .await?;
        Ok(fio::FileInfo { stream: Some(client_stream), ..Default::default() })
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

    /// Dispatches FIDL requests for `fuchsia.fxfs.RemoteVolume`.
    pub async fn handle_requests(self: Arc<Self>, mut stream: ffxfs::RemoteVolumeRequestStream) {
        let mut unmounted = false;
        while let Some(request) = stream.next().await {
            match request {
                Ok(ffxfs::RemoteVolumeRequest::OpenFile { object_id, file, responder }) => {
                    let res = self.handle_open_file(object_id, file).await;
                    let _ = responder.send(res.map_err(zx::Status::into_raw));
                }

                Ok(ffxfs::RemoteVolumeRequest::Close { responder }) => {
                    let res = self.unmount().await;
                    let _ = responder.send(res.map_err(|e| map_to_status(e).into_raw()));
                    // NOTE: After calling this, this task might be dropped at the next await
                    // point.
                    self.shutdown();
                    unmounted = true;
                    break;
                }

                Err(e) => {
                    error!(e:?; "RemoteVolume request stream error");
                    break;
                }
            }
        }
        if !unmounted {
            let _ = self.unmount().await;
            self.shutdown();
        }
    }
}

impl HandleOwner for FxRemoteVolume {
    type Store = ObjectStore;

    fn store(&self) -> &ObjectStore {
        &self.store
    }
}

impl PagerOwner for FxRemoteVolume {
    fn pager(&self) -> &Pager {
        &self.pager
    }

    fn report_pager_clean(&self, byte_count: u64) {
        FxRemoteVolume::report_pager_clean(self, byte_count);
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
    use fidl::endpoints::create_proxy;
    use fxfs::filesystem::FxFilesystemBuilder;
    use fxfs::object_handle::WriteObjectHandle;
    use fxfs::object_store::transaction::Options;
    use fxfs::object_store::volume::root_volume;
    use fxfs_insecure_crypto::new_insecure_crypt;
    use storage_device::DeviceHolder;
    use storage_device::fake_device::FakeDevice;

    fn new_test_fs_builder() -> FxFilesystemBuilder {
        FxFilesystemBuilder::new()
    }

    #[fuchsia::test]
    async fn test_remote_volume_layer_set() {
        let device = DeviceHolder::new(FakeDevice::new(16384, 512));
        let fs = new_test_fs_builder().format(device).await.unwrap();
        let root_vol = root_volume(fs.clone()).await.unwrap();
        let store = root_vol.new_volume("test_remote_vol", Default::default()).await.unwrap();

        let mut transaction = store
            .new_transaction(
                fxfs::object_store::transaction::LockKeys::default(),
                Options::default(),
            )
            .await
            .unwrap();
        let _file = ObjectStore::create_object(
            &store,
            &mut transaction,
            fxfs::object_store::HandleOptions::default(),
            None,
        )
        .await
        .unwrap();
        transaction.commit().await.unwrap();
        store.flush().await.expect("flush failed");

        let remote_vol = FxRemoteVolume::new(store.clone(), None).unwrap();
        let layer_set = remote_vol.get_layer_set().await.expect("get_layer_set failed");
        assert!(!layer_set.layers.is_empty());

        remote_vol.terminate().await;
        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_remote_volume_close_fidl() {
        use std::sync::atomic::{AtomicBool, Ordering};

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

    #[fuchsia::test(threads = 4)]
    async fn test_remote_volume_open_file() {
        const WRAPPING_KEY_ID: [u8; 16] = [1; 16];

        let device = DeviceHolder::new(FakeDevice::new(16384, 512));
        let fs = new_test_fs_builder().format(device).await.unwrap();
        let crypt = Arc::new(new_insecure_crypt());
        crypt.add_wrapping_key(WRAPPING_KEY_ID, [1; 32].into()).unwrap();

        let root_vol = root_volume(fs.clone()).await.unwrap();
        let store = root_vol
            .new_volume(
                "test_remote_vol",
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
        let fscrypt_file = ObjectStore::create_object(
            &store,
            &mut transaction,
            fxfs::object_store::HandleOptions::default(),
            Some(WRAPPING_KEY_ID.into()),
        )
        .await
        .unwrap();
        let fscrypt_file_id = fscrypt_file.object_id();
        transaction.commit().await.unwrap();

        let payload = b"encrypted file read test";
        {
            let mut buf = fscrypt_file.allocate_buffer(payload.len()).await;
            buf.as_mut_ptr_slice().copy_from_slice(payload);
            fscrypt_file.write_or_append(Some(0), buf.as_ref()).await.unwrap();
        }
        // Drop the creation handle before `open_file` opens the cached `RemoteVmo`.
        drop(fscrypt_file);

        let remote_vol = FxRemoteVolume::new(store.clone(), None).unwrap();
        let (proxy, server_end) = create_proxy::<ffxfs::RemoteVolumeMarker>();
        remote_vol.serve(server_end.into_stream());

        let (file_proxy_1, file_server_1) = create_proxy::<fio::FileMarker>();
        let info_1 = proxy
            .open_file(fscrypt_file_id, file_server_1)
            .await
            .unwrap()
            .map_err(zx::Status::err_from_raw)
            .expect("open_file #1 failed");
        let stream_1 = info_1.stream.expect("Stream expected in FileInfo");

        let (file_proxy_2, file_server_2) = create_proxy::<fio::FileMarker>();
        let info_2 = proxy
            .open_file(fscrypt_file_id, file_server_2)
            .await
            .unwrap()
            .map_err(zx::Status::err_from_raw)
            .expect("open_file #2 failed");
        let stream_2 = info_2.stream.expect("Stream expected in FileInfo");

        assert_eq!(stream_1.seek(std::io::SeekFrom::End(0)), Ok(payload.len() as u64));
        let read_1 = fasync::unblock({
            let s = stream_1.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
            move || s.read_at_to_vec(zx::StreamReadOptions::empty(), 0, payload.len()).unwrap()
        })
        .await;
        assert_eq!(&read_1, payload);

        // Closing the first connection preserves the shared `RemoteVmo` and key for the second.
        drop(stream_1);
        drop(file_proxy_1);

        let read_2 = fasync::unblock({
            let s = stream_2.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
            move || s.read_at_to_vec(zx::StreamReadOptions::empty(), 0, payload.len()).unwrap()
        })
        .await;
        assert_eq!(&read_2, payload);

        let child_vmo = file_proxy_2
            .get_backing_memory(fio::VmoFlags::READ)
            .await
            .unwrap()
            .map_err(zx::Status::err_from_raw)
            .expect("get_backing_memory failed");
        let mut vmo_bytes = vec![0u8; payload.len()];
        child_vmo.read(&mut vmo_bytes, 0).unwrap();
        assert_eq!(&vmo_bytes, payload);
        assert_eq!(child_vmo.write(&[0], 0), Err(zx::Status::ACCESS_DENIED));
        assert_eq!(
            file_proxy_2.get_backing_memory(fio::VmoFlags::EXECUTE).await.unwrap(),
            Err(zx::Status::ACCESS_DENIED.into_raw())
        );

        let (_, dir_server) = create_proxy::<fio::FileMarker>();
        assert_eq!(
            proxy
                .open_file(store.root_directory_object_id(), dir_server)
                .await
                .unwrap()
                .map_err(zx::Status::err_from_raw),
            Err(zx::Status::NOT_SUPPORTED)
        );
        let (_, missing_server) = create_proxy::<fio::FileMarker>();
        assert_eq!(
            proxy
                .open_file(999_999, missing_server)
                .await
                .unwrap()
                .map_err(zx::Status::err_from_raw),
            Err(zx::Status::NOT_FOUND)
        );

        let verity_options = fio::VerificationOptions {
            hash_algorithm: Some(fio::HashAlgorithm::Sha256),
            salt: Some(vec![0x42; 8]),
            ..Default::default()
        };
        file_proxy_2.enable_verity(&verity_options).await.unwrap().expect("enable_verity failed");
        assert_eq!(
            file_proxy_2.enable_verity(&verity_options).await.unwrap(),
            Err(zx::Status::ALREADY_EXISTS.into_raw())
        );
        assert_eq!(
            file_proxy_2
                .update_attributes(&fio::MutableNodeAttributes {
                    mode: Some(0o600),
                    ..Default::default()
                })
                .await
                .unwrap(),
            Err(zx::Status::ACCESS_DENIED.into_raw())
        );
        assert_eq!(
            file_proxy_2
                .get_backing_memory(fio::VmoFlags::READ | fio::VmoFlags::WRITE)
                .await
                .unwrap(),
            Err(zx::Status::ACCESS_DENIED.into_raw())
        );

        let (verity_proxy, verity_server) = create_proxy::<fio::FileMarker>();
        let verity_info = proxy
            .open_file(fscrypt_file_id, verity_server)
            .await
            .unwrap()
            .map_err(zx::Status::err_from_raw)
            .expect("open_file on verified file failed");
        let verity_stream = verity_info.stream.expect("Stream expected in FileInfo");
        let verity_read = fasync::unblock({
            let s = verity_stream.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
            move || s.read_at_to_vec(zx::StreamReadOptions::empty(), 0, payload.len()).unwrap()
        })
        .await;
        assert_eq!(&verity_read, payload);
        assert_eq!(
            verity_stream.write_at(zx::StreamWriteOptions::empty(), 0, b"nope"),
            Err(zx::Status::ACCESS_DENIED)
        );
        assert_eq!(
            verity_proxy
                .update_attributes(&fio::MutableNodeAttributes {
                    mode: Some(0o600),
                    ..Default::default()
                })
                .await
                .unwrap(),
            Err(zx::Status::BAD_HANDLE.into_raw())
        );
        assert_eq!(verity_proxy.write(b"x").await.unwrap(), Err(zx::Status::BAD_HANDLE.into_raw()));
        assert_eq!(verity_proxy.resize(0).await.unwrap(), Err(zx::Status::BAD_HANDLE.into_raw()));
        let (_, verity_immutable) = verity_proxy
            .get_attributes(
                fio::NodeAttributesQuery::ABILITIES | fio::NodeAttributesQuery::VERITY_ENABLED,
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(verity_immutable.verity_enabled, Some(true));
        let abilities = verity_immutable.abilities.unwrap();
        assert!(!abilities.contains(fio::Operations::WRITE_BYTES));
        assert!(!abilities.contains(fio::Operations::UPDATE_ATTRIBUTES));

        drop((child_vmo, stream_2, file_proxy_2, verity_stream, verity_proxy));
        proxy.close().await.unwrap().unwrap();
        remote_vol.wait().await;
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
            // pinned in `vmo_cache` until `terminate_storage` flushes them.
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

            // Calling `terminate()` cancels `self.scope` while `handle_requests` is suspended inside
            // `terminate_storage()`. Both `terminate()` and a concurrent `terminate_storage()`
            // call must stay pending until teardown completes rather than returning early.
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
        let handle = ObjectStore::open_object(&store, file_id, HandleOptions::default(), None)
            .await
            .unwrap();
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
        assert!(remote_vol.vmo_cache.inner.lock().map.contains_key(&file_id));

        // Dropping the last child triggers `VMO_ZERO_CHILDREN` and evicts the clean entry.
        drop(child_ref);
        while remote_vol.vmo_cache.inner.lock().map.contains_key(&file_id) {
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
        assert!(remote_vol.vmo_cache.inner.lock().map.is_empty());
        drop(leaked_ref);
        assert_eq!(Arc::strong_count(&remote_vol), 1);

        let check_handle =
            ObjectStore::open_object(&store, file_id, HandleOptions::default(), None)
                .await
                .unwrap();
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

            // Wait for `VMO_ZERO_CHILDREN` to run; `open_count` drops to 0 while `dirty` stays Some.
            loop {
                let pinned = {
                    let inner = remote_vol.vmo_cache.inner.lock();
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
            assert!(!remote_vol.vmo_cache.inner.lock().map.contains_key(&file_id));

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
        let handle = ObjectStore::open_object(&store, file_id, HandleOptions::default(), None)
            .await
            .unwrap();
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
                let inner = remote_vol.vmo_cache.inner.lock();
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
        assert!(!remote_vol.vmo_cache.inner.lock().map.contains_key(&file_id));

        remote_vol.terminate().await;
        let _ = fs.close().await;
    }

    #[fuchsia::test]
    async fn test_vmo_cache_placeholder_contention() {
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

        let p1 = match remote_vol.vmo_cache.get_or_reserve(file_id).await.unwrap() {
            VmoGetResult::Placeholder(p) => p,
            VmoGetResult::Vmo(_) => panic!("expected placeholder"),
        };

        let mut waiter_a = std::pin::pin!(remote_vol.vmo_cache.get_or_reserve(file_id));
        let mut waiter_b = std::pin::pin!(remote_vol.vmo_cache.get_or_reserve(file_id));
        assert!(futures::poll!(waiter_a.as_mut()).is_pending());
        assert!(futures::poll!(waiter_b.as_mut()).is_pending());

        // Dropping `p1` without committing wakes waiters so one acquires the replacement placeholder.
        drop(p1);
        let p2 = match waiter_a.await.unwrap() {
            VmoGetResult::Placeholder(p) => p,
            VmoGetResult::Vmo(_) => panic!("expected replacement placeholder after drop"),
        };
        assert!(futures::poll!(waiter_b.as_mut()).is_pending());

        let handle = ObjectStore::open_object(&remote_vol, file_id, HandleOptions::default(), None)
            .await
            .unwrap();
        let vmo = RemoteVmo::new(handle);
        p2.commit(&vmo);

        // Committing `p2` wakes `waiter_b` with a handle to the committed `RemoteVmo`.
        let vmo_b = match waiter_b.await.unwrap() {
            VmoGetResult::Vmo(opened) => opened,
            VmoGetResult::Placeholder(_) => panic!("expected committed VMO"),
        };
        assert!(Arc::ptr_eq(&*vmo, &*vmo_b));

        drop((vmo, vmo_b));
        remote_vol.terminate().await;
        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_vmo_cache_evicts_key_unless_superseded() {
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
        let p0 = match remote_vol.vmo_cache.get_or_reserve(file_id).await.unwrap() {
            VmoGetResult::Placeholder(p) => p,
            VmoGetResult::Vmo(_) => panic!("expected placeholder"),
        };
        let handle0 =
            ObjectStore::open_object(&remote_vol, file_id, HandleOptions::default(), None)
                .await
                .unwrap();
        let vmo0 = RemoteVmo::new(handle0);
        p0.commit(&vmo0);
        let _ = vmo0.handle.uncached_handle().get_key(None).await.unwrap();
        assert!(store.key_manager().get(file_id).await.unwrap().is_some());
        drop(vmo0);
        assert!(!remote_vol.vmo_cache.inner.lock().map.contains_key(&file_id));
        assert!(store.key_manager().get(file_id).await.unwrap().is_none());

        // A dead weak entry in `vmo_cache` does not block `get_or_reserve`, and dropping an
        // uncached/superseded `RemoteVmo` does not evict a live replacement's entry or key.
        let dead_handle =
            ObjectStore::open_object(&remote_vol, file_id, HandleOptions::default(), None)
                .await
                .unwrap();
        let dead_vmo = RemoteVmo::new(dead_handle);
        let dead_weak = Arc::downgrade(&*dead_vmo);
        drop(dead_vmo);
        assert_eq!(dead_weak.strong_count(), 0);
        remote_vol
            .vmo_cache
            .inner
            .lock()
            .map
            .insert(file_id, CacheSlot::Entry { weak: dead_weak, dirty: None });

        let p1 = match remote_vol.vmo_cache.get_or_reserve(file_id).await.unwrap() {
            VmoGetResult::Placeholder(p) => p,
            VmoGetResult::Vmo(_) => panic!("expected placeholder over dead weak entry"),
        };
        let stale_handle =
            ObjectStore::open_object(&remote_vol, file_id, HandleOptions::default(), None)
                .await
                .unwrap();
        let stale_vmo = RemoteVmo::new(stale_handle);
        let live_handle =
            ObjectStore::open_object(&remote_vol, file_id, HandleOptions::default(), None)
                .await
                .unwrap();
        let live_vmo = RemoteVmo::new(live_handle);
        p1.commit(&live_vmo);
        let _ = live_vmo.handle.uncached_handle().get_key(None).await.unwrap();
        assert!(store.key_manager().get(file_id).await.unwrap().is_some());

        drop(stale_vmo);
        assert!(matches!(
            remote_vol.vmo_cache.inner.lock().map.get(&file_id),
            Some(CacheSlot::Entry { weak, .. })
                if std::ptr::eq(weak.as_ptr(), Arc::as_ptr(&*live_vmo))
        ));
        assert!(store.key_manager().get(file_id).await.unwrap().is_some());

        drop(live_vmo);
        assert!(!remote_vol.vmo_cache.inner.lock().map.contains_key(&file_id));
        assert!(store.key_manager().get(file_id).await.unwrap().is_none());

        // Dropping a `RemoteVmo` after `terminate()` locks the encrypted store (clearing
        // `store_info`) must not panic in `RemoteVmoCache::remove`.
        let p2 = match remote_vol.vmo_cache.get_or_reserve(file_id).await.unwrap() {
            VmoGetResult::Placeholder(p) => p,
            VmoGetResult::Vmo(_) => panic!("expected placeholder"),
        };
        let after_lock_handle =
            ObjectStore::open_object(&remote_vol, file_id, HandleOptions::default(), None)
                .await
                .unwrap();
        let after_lock_vmo = RemoteVmo::new(after_lock_handle);
        p2.commit(&after_lock_vmo);
        let _ = after_lock_vmo.handle.uncached_handle().get_key(None).await.unwrap();
        let after_lock_arc = (*after_lock_vmo).clone();
        drop(after_lock_vmo);

        remote_vol.terminate().await;
        assert!(!store.is_unlocked());
        drop(after_lock_arc);
        assert!(!remote_vol.vmo_cache.inner.lock().map.contains_key(&file_id));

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
}
