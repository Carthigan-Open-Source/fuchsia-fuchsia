// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::fuchsia::background::{BackgroundFlushTarget, spawn_volume_background_task};
use crate::fuchsia::component::map_to_raw_status;
use crate::fuchsia::directory::FxDirectory;
use crate::fuchsia::dirent_cache::DirentCache;
use crate::fuchsia::file::{FlushType, FxFile};
use crate::fuchsia::memory_pressure::{MemoryPressureLevel, MemoryPressureMonitor};
use crate::fuchsia::node::{FxNode, GetResult, NodeCache, OpenedNode, TryOpenFileResult};
use crate::fuchsia::paged_object_handle::{FLUSH_BATCH_SIZE, PagerOwner};
use crate::fuchsia::pager::Pager;
use crate::fuchsia::profile::{
    AttributeRecordingHandle, FileRecordingHandle, IO_SIZE, ProfileState, RecordingHandle,
};
use crate::fuchsia::symlink::FxSymlink;
use crate::fuchsia::verity_file::FxFsVerityFile;
use crate::fuchsia::volumes_directory::VolumesDirectory;
use anyhow::{Context as _, Error, bail, ensure};
use async_trait::async_trait;
use event_listener::Event;
use fidl::endpoints::ServerEnd;
use fidl_fuchsia_fxfs::{
    BytesAndNodes, FileBackedVolumeProviderRequest, FileBackedVolumeProviderRequestStream, QuotaId,
    QuotaInfoResponse, QuotaIterToken, QuotaRequest, QuotaRequestStream, QuotaType,
};
use fidl_fuchsia_io as fio;
use fs_inspect::{FsInspectVolume, VolumeData};
use fuchsia_async::epoch::Epoch;
use fuchsia_async::{self as fasync, TimeoutExt as _};
use fuchsia_sync::Mutex;
use futures::TryStreamExt;
use futures::channel::oneshot;
use fxfs::errors::FxfsError;
use fxfs::filesystem::{self, SyncOptions};
use fxfs::future_with_guard::FutureWithGuard;
use fxfs::log::*;
use fxfs::object_handle::{ObjectHandle as _, ReadObjectHandle};
use fxfs::object_store::directory::Directory;
use fxfs::object_store::object_record::ObjectItem;
use fxfs::object_store::project_id::ProjectIdExt;
use fxfs::object_store::transaction::{LockKey, Options, lock_keys};
use fxfs::object_store::{
    AttributeId, AttributeKey, DataObjectHandle, DirType, HandleOptions, HandleOwner,
    ObjectDescriptor, ObjectKey, ObjectKind, ObjectStore, ObjectValue, ProjectId,
};
use fxfs_trace::{TraceFutureExt, trace_future_args};
use mapping::fsverity::MAX_FSVERITY_METADATA_SIZE;
use refaults_vmo::PageFaultCounter;
use rustc_hash::FxHashMap;
use scopeguard::ScopeGuard;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering, fence};
use std::sync::{Arc, Weak};
use std::time::Duration;
use storage_profile::MAX_PROFILE_VMO_SIZE;
use storage_units::BlockSize;
use vfs::directory::entry::DirectoryEntry;
use vfs::directory::simple::Simple;
use vfs::execution_scope::ExecutionScope;

// LINT.IfChange(dirent_cache_limit)
// TODO:(b/299919008) Fix this number to something reasonable, or maybe just for fxblob.
const DIRENT_CACHE_LIMIT: usize = 2000;
// LINT.ThenChange(//src/storage/stressor/src/lib.rs:dirent_cache_limit)

/// The read ahead/around size to target. Increase reads to be this size within the restrictions of
/// the format for the target object.
pub const READ_AHEAD_SIZE: u64 = 128 * 1024;

const PROFILE_DIRECTORY: &str = "profiles";

#[derive(Clone, Copy, Debug)]
pub struct MemoryPressureLevelConfig {
    /// The period to wait between flushes, as well as perform other background maintenance tasks
    /// (e.g. purging caches).
    pub background_task_period: Duration,

    /// The limit of cached nodes.
    pub cache_size_limit: usize,

    /// Global dirty-byte hard ceiling across all volumes; all pager dirty requests wait for
    /// background writeback above this limit. Background writeback and heavy-writer pacing start
    /// at half of this limit (the soft ceiling).
    ///
    /// Note: at `MemoryPressureLevel::Critical`, `VolumesDirectory::max_dirty_bytes_when_critical`
    /// (1% of RAM) triggers synchronous flush-all earlier whenever it is lower than this limit.
    pub dirty_bytes_limit: u64,
}

impl Default for MemoryPressureLevelConfig {
    fn default() -> Self {
        Self {
            background_task_period: Duration::from_secs(20),
            cache_size_limit: DIRENT_CACHE_LIMIT,
            dirty_bytes_limit: default_dirty_bytes_limit(zx::system_get_physmem()),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct MemoryPressureConfig {
    /// The configuration to use at [`MemoryPressureLevel::Normal`].
    pub mem_normal: MemoryPressureLevelConfig,

    /// The configuration to use at [`MemoryPressureLevel::Warning`].
    pub mem_warning: MemoryPressureLevelConfig,

    /// The configuration to use at [`MemoryPressureLevel::Critical`].
    pub mem_critical: MemoryPressureLevelConfig,
}

impl MemoryPressureConfig {
    pub fn for_level(&self, level: &MemoryPressureLevel) -> &MemoryPressureLevelConfig {
        match level {
            MemoryPressureLevel::Normal => &self.mem_normal,
            MemoryPressureLevel::Warning => &self.mem_warning,
            MemoryPressureLevel::Critical => &self.mem_critical,
        }
    }
}

impl Default for MemoryPressureConfig {
    fn default() -> Self {
        let limit = default_dirty_bytes_limit(zx::system_get_physmem());
        // TODO(https://fxbug.dev/42061389): investigate a smarter strategy for determining flush
        // frequency.
        Self {
            mem_normal: MemoryPressureLevelConfig {
                background_task_period: Duration::from_secs(20),
                cache_size_limit: DIRENT_CACHE_LIMIT,
                dirty_bytes_limit: limit,
            },
            mem_warning: MemoryPressureLevelConfig {
                background_task_period: Duration::from_secs(5),
                cache_size_limit: 100,
                dirty_bytes_limit: limit / 2,
            },
            mem_critical: MemoryPressureLevelConfig {
                background_task_period: Duration::from_millis(1500),
                cache_size_limit: 20,
                dirty_bytes_limit: limit / 4,
            },
        }
    }
}

/// FxVolume represents an opened volume. It is also a (weak) cache for all opened Nodes within the
/// volume.
pub struct FxVolume {
    parent: Weak<VolumesDirectory>,
    cache: NodeCache,
    store: Arc<ObjectStore>,
    pager: Pager,
    executor: fasync::EHandle,
    name: String,

    // A tuple of the actual task and a channel to signal to terminate the task.
    background_task: Mutex<Option<(fasync::Task<()>, oneshot::Sender<()>)>>,

    // Unique identifier of the filesystem that owns this volume.
    fs_id: u64,

    // The execution scope for this volume.
    scope: ExecutionScope,

    dirent_cache: DirentCache,

    profile_state: Mutex<Option<Box<dyn ProfileState>>>,

    #[cfg(any(test, feature = "testing"))]
    poisoned: std::sync::atomic::AtomicBool,

    page_fault_counter: Arc<PageFaultCounter>,

    /// The number of dirty bytes in pager backed VMOs that belong to this volume. VolumesDirectory
    /// holds the global count across all volumes.
    pager_dirty_byte_count: AtomicU64,

    /// Active global dirty-byte ceiling, background flush latch, and teardown state.
    dirty_ceiling: DirtyCeiling,

    /// Signaled whenever an in-flight `enable_verity` transition finishes (either committing or
    /// rolling back) so concurrent openers waiting on `VERITY_TRANSITION` can retry lookup.
    verity_transition_event: Event,

    /// Tracks in-flight driver-pager registrations by `object_id` so concurrent cold opens of the
    /// same [`FxFsVerityFile`] coalesce onto a single registration.
    verity_registrations: Mutex<FxHashMap<u64, Arc<Event>>>,
}

/// Upper bound on the default dirty-byte hard ceiling so writeback cache does not balloon on
/// large-RAM devices.
const MAX_DIRTY_BYTES_LIMIT: u64 = 512 * 1024 * 1024;
/// Hysteresis ratio applied to the soft ceiling when computing the background writeback drain
/// target (80% of the soft limit).
const DIRTY_DRAIN_TARGET_NUMERATOR: u64 = 4;
const DIRTY_DRAIN_TARGET_DENOMINATOR: u64 = 5;
/// Safety timeout for a gated dirty-ceiling wait so an unforeseen dependency cannot wedge writers
/// indefinitely.
const CEILING_WAIT_TIMEOUT: Duration = Duration::from_secs(10);

/// Returns the default hard dirty-byte ceiling (20% of physical RAM, capped at 512 MiB).
fn default_dirty_bytes_limit(physmem_bytes: u64) -> u64 {
    (physmem_bytes / 5).min(MAX_DIRTY_BYTES_LIMIT)
}

/// Holds a volume's active dirty-byte ceiling, latched background flush trigger, and termination
/// flag so dirty-ceiling policy stays cohesive and out of `FxVolume`'s top-level fields.
pub(super) struct DirtyCeiling {
    /// Active global dirty-byte hard ceiling; the soft ceiling is `limit / 2`.
    limit: AtomicU64,
    /// Latched flag indicating a background dirty flush has been requested, preventing lost
    /// wake-ups while the background task is busy flushing.
    flush_requested: AtomicBool,
    /// Event paired with `flush_requested` to wake `wait_flush_request()`.
    flush_event: Event,
    /// Whether `FxVolume::terminate()` has begun; unblocks parked waiters so shutdown never stalls.
    terminating: AtomicBool,
    /// Test-only override for `CEILING_WAIT_TIMEOUT` (in milliseconds) to exercise timeout paths
    /// without sleeping 10 s.
    #[cfg(test)]
    wait_timeout_ms: AtomicU64,
}

impl DirtyCeiling {
    pub(super) fn new(limit: u64) -> Self {
        Self {
            limit: AtomicU64::new(limit),
            flush_requested: AtomicBool::new(false),
            flush_event: Event::new(),
            terminating: AtomicBool::new(false),
            #[cfg(test)]
            wait_timeout_ms: AtomicU64::new(CEILING_WAIT_TIMEOUT.as_millis() as u64),
        }
    }

    fn hard_limit(&self) -> u64 {
        self.limit.load(Ordering::Relaxed)
    }

    pub(super) fn soft_limit(&self) -> u64 {
        self.hard_limit() / 2
    }

    pub(super) fn drain_target(&self) -> u64 {
        ((self.soft_limit() as u128 * DIRTY_DRAIN_TARGET_NUMERATOR as u128)
            / DIRTY_DRAIN_TARGET_DENOMINATOR as u128) as u64
    }

    pub(super) fn set_limit(&self, limit: u64) -> u64 {
        self.limit.swap(limit, Ordering::Relaxed)
    }

    fn wait_timeout(&self) -> Duration {
        #[cfg(test)]
        {
            Duration::from_millis(self.wait_timeout_ms.load(Ordering::Relaxed))
        }
        #[cfg(not(test))]
        {
            CEILING_WAIT_TIMEOUT
        }
    }

    /// Requests a global dirty flush if global dirty bytes have reached this volume's soft limit.
    /// The `SeqCst` fence orders prior stores to `pager_dirty_bytes` or `limit` before loading the
    /// counterpart so concurrent mark-dirty and memory-pressure transitions cannot both miss
    /// crossing the soft limit.
    pub(super) fn maybe_request_flush(&self, parent: &Weak<VolumesDirectory>) {
        fence(Ordering::SeqCst);
        if let Some(parent) = parent.upgrade() {
            if parent.pager_dirty_bytes() >= self.soft_limit() {
                parent.request_dirty_flush();
            }
        }
    }

    /// Latches a background flush request and wakes the background task if it was not already
    /// latched.
    pub(super) fn request_flush(&self) {
        if !self.flush_requested.swap(true, Ordering::AcqRel) {
            self.flush_event.notify(1);
        }
    }

    /// Waits until a latched background flush request is pending, consuming the latch.
    pub(super) async fn wait_flush_request(&self) {
        loop {
            if self.flush_requested.swap(false, Ordering::AcqRel) {
                return;
            }
            let listener = self.flush_event.listen();
            if self.flush_requested.swap(false, Ordering::AcqRel) {
                return;
            }
            listener.await;
        }
    }

    /// Marks the volume as terminating so parked ceiling waiters exit immediately.
    fn terminate(&self) {
        self.terminating.store(true, Ordering::Release);
    }

    fn is_terminating(&self) -> bool {
        self.terminating.load(Ordering::Acquire)
    }

    /// Returns whether a dirty request on a file with `file_dirty` dirty bytes should wait for
    /// background writeback given `current_dirty` global dirty bytes.
    ///
    /// Gates on dirty bytes already accounted (not the pending request), so a parked writer
    /// implies `current_dirty >= soft > drain_target` and the background flusher always has work
    /// to do instead of returning immediately and stalling the waiter until `CEILING_WAIT_TIMEOUT`.
    fn is_over_ceiling(&self, current_dirty: u64, file_dirty: u64) -> bool {
        // If nothing is dirty yet, waiting for background writeback cannot free anything.
        if current_dirty == 0 {
            return false;
        }
        let hard = self.hard_limit();
        let soft = hard / 2;
        current_dirty >= hard || (current_dirty >= soft && file_dirty >= FLUSH_BATCH_SIZE)
    }
}

/// Indicates whether an unlinked object must be purged immediately by the caller or has open
/// connections and will be purged when its last connection closes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[must_use]
pub enum PurgeAction {
    /// No open connections exist in the node cache; the caller must purge the object now.
    PurgeNow,
    /// Open connections exist and the node has been marked to be purged when closed.
    Defer,
}

#[fxfs_trace::trace]
impl FxVolume {
    pub fn new(
        parent: Weak<VolumesDirectory>,
        store: Arc<ObjectStore>,
        fs_id: u64,
        name: String,
        page_fault_counter: Arc<PageFaultCounter>,
        memory_pressure_config: MemoryPressureConfig,
    ) -> Result<Self, Error> {
        let scope = ExecutionScope::new();
        Ok(Self {
            parent,
            cache: NodeCache::new(store.is_encrypted().then(|| store.key_manager().clone())),
            store,
            name,
            pager: Pager::new(scope.clone())?,
            executor: fasync::EHandle::local(),
            background_task: Mutex::new(None),
            fs_id,
            scope,
            dirent_cache: DirentCache::new(memory_pressure_config.mem_normal.cache_size_limit),
            profile_state: Mutex::new(None),
            #[cfg(any(test, feature = "testing"))]
            poisoned: std::sync::atomic::AtomicBool::new(false),
            page_fault_counter,
            pager_dirty_byte_count: AtomicU64::new(0),
            dirty_ceiling: DirtyCeiling::new(memory_pressure_config.mem_normal.dirty_bytes_limit),
            verity_transition_event: Event::new(),
            verity_registrations: Mutex::new(FxHashMap::default()),
        })
    }

    pub(crate) fn verity_registrations(&self) -> &Mutex<FxHashMap<u64, Arc<Event>>> {
        &self.verity_registrations
    }

    /// Wakes any concurrent openers waiting for an `enable_verity` transition to finish.
    pub fn notify_verity_transition(&self) {
        self.verity_transition_event.notify(usize::MAX);
    }

    /// Waits until an in-progress `enable_verity` transition on `node` finishes (either by
    /// replacing `node` in `NodeCache` or clearing `VERITY_TRANSITION` on rollback).
    ///
    /// Callers must drop any object or directory locks before calling this method.
    pub async fn wait_for_verity_transition(&self, node: Arc<dyn FxNode>) {
        let listener = self.verity_transition_event.listen();
        let still_transitioning =
            node.is_verity_transition() && self.cache.is_cached(node.as_ref());
        drop(node);
        if still_transitioning {
            listener.await;
        }
    }

    pub fn store(&self) -> &Arc<ObjectStore> {
        &self.store
    }

    pub fn cache(&self) -> &NodeCache {
        &self.cache
    }

    pub fn dirent_cache(&self) -> &DirentCache {
        &self.dirent_cache
    }

    pub fn pager(&self) -> &Pager {
        &self.pager
    }

    pub fn id(&self) -> u64 {
        self.fs_id
    }

    pub fn scope(&self) -> &ExecutionScope {
        &self.scope
    }

    pub fn page_fault_counter(&self) -> &PageFaultCounter {
        &self.page_fault_counter
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// Reports the filesystem info, but if the volume has a space limit applied then the space
    /// available and space used are reported based on the volume instead.
    pub fn filesystem_info_for_volume(&self) -> fio::FilesystemInfo {
        filesystem_info_for_store(&self.store, self.id())
    }

    /// Stop profiling, recover resources from it and finalize recordings.
    pub async fn stop_profile_tasks(&self) {
        let state = self.profile_state.lock().take();
        if let Some(mut state) = state {
            state.wait_for_replay_to_finish().await;
            self.pager.set_recorder(None);
            state.wait_for_recording_to_finish().await;
        }
    }

    /// Reads the named profile from the volume's internal profile directory into a VMO.
    pub async fn get_profile_vmo(self: &Arc<Self>, name: &str) -> Result<zx::Vmo, Error> {
        let handle = self.open_replay_handle(name).await?.ok_or(FxfsError::NotFound)?;
        let raw_size = handle.get_size();
        if raw_size == 0 {
            return Ok(zx::Vmo::create(0)?);
        }
        ensure!(raw_size <= MAX_PROFILE_VMO_SIZE, FxfsError::OutOfRange);
        let file_size = raw_size as usize;
        let block_size = handle.block_size().get() as usize;
        let aligned_size = file_size.next_multiple_of(block_size);
        ensure!(aligned_size <= MAX_PROFILE_VMO_SIZE as usize, FxfsError::OutOfRange);
        let vmo = zx::Vmo::create(aligned_size as u64)?;
        let buf_size = std::cmp::min(aligned_size, IO_SIZE);
        let mut io_buf = handle.allocate_buffer(buf_size).await;
        let mut offset = 0;
        while offset < file_size {
            let actual = handle
                .read_aligned(offset as u64, io_buf.as_mut())
                .await
                .with_context(|| format!("Failed to read profile at offset: {offset}"))?;
            if actual == 0 {
                break;
            }
            io_buf.subslice(0..actual).copy_to_vmo(&vmo, offset as u64)?;
            offset += actual;
        }
        Ok(vmo)
    }

    /// Writes `recorded_vmo` as the named profile in the volume's internal profile directory.
    pub async fn write_profile_vmo(
        self: &Arc<Self>,
        name: &str,
        recorded_vmo: zx::Vmo,
    ) -> Result<(), Error> {
        let vmo_size = recorded_vmo.get_size()? as usize;
        let block_size = self.store().block_size().get() as usize;
        ensure!(vmo_size % block_size == 0, FxfsError::InvalidArgs);
        ensure!(vmo_size <= MAX_PROFILE_VMO_SIZE as usize, FxfsError::OutOfRange);

        let recording_handle = Box::new(FileRecordingHandle::new(name, self.clone()).await?)
            as Box<dyn RecordingHandle>;
        let recording_handle = scopeguard::guard(recording_handle, |recording_handle| {
            recording_handle.abort_cleanup();
        });
        if vmo_size > 0 {
            let buf_size = std::cmp::min(vmo_size, IO_SIZE);
            let mut io_buf = recording_handle.allocate_buffer(buf_size).await;
            let mut offset = 0;
            while offset < vmo_size {
                let chunk_len = std::cmp::min(vmo_size - offset, io_buf.len());
                io_buf.subslice_mut(0..chunk_len).copy_from_vmo(&recorded_vmo, offset as u64)?;
                recording_handle
                    .append(io_buf.subslice(0..chunk_len))
                    .await
                    .context("Failed to write profile block")?;
                offset += chunk_len;
            }
        }
        let recording_handle = ScopeGuard::into_inner(recording_handle);
        recording_handle.commit().await?;
        Ok(())
    }

    /// Opens or creates the profile directory in the volume's internal directory.
    pub async fn get_profile_directory(self: &Arc<Self>) -> Result<Directory<FxVolume>, Error> {
        let internal_dir = self
            .get_or_create_internal_dir()
            .await
            .map_err(|e| e.context("Opening internal directory"))?;
        // Have to do separate calls to create the profile dir if necessary.
        let mut transaction = self
            .store()
            .new_transaction(
                lock_keys![LockKey::object(
                    self.store().store_object_id(),
                    internal_dir.object_id(),
                )],
                Options::default(),
            )
            .await?;
        Ok(match internal_dir.directory().lookup(PROFILE_DIRECTORY).await? {
            Some((object_id, _, _)) => {
                Directory::open_unchecked(self.clone(), object_id, DirType::Normal)
            }
            None => {
                let new_dir = internal_dir
                    .directory()
                    .create_child_dir(&mut transaction, PROFILE_DIRECTORY)
                    .await?;
                transaction.commit().await?;
                new_dir
            }
        })
    }

    async fn open_replay_handle(
        self: &Arc<Self>,
        name: &str,
    ) -> Result<Option<Box<dyn ReadObjectHandle>>, Error> {
        let profile_dir = self.get_profile_directory().await?;
        if let Some((id, descriptor, _)) = profile_dir.lookup(name).await? {
            ensure!(matches!(descriptor, ObjectDescriptor::File), FxfsError::Inconsistent);
            Ok(Some(Box::new(ObjectStore::open_object(self, id, HandleOptions::default()).await?)))
        } else {
            Ok(None)
        }
    }

    /// Starts recording a profile for the volume under the name given, and if a profile exists
    /// under that same name it is replayed and will be replaced after by the new recording if it
    /// is cleanly shutdown and finalized.
    pub async fn record_and_replay_profile(
        self: &Arc<Self>,
        mut state: Box<dyn ProfileState>,
        name: &str,
    ) -> Result<(), Error> {
        // We don't meddle in FxDirectory or FxFile here because we don't want a paged object.
        // Normally we ensure that there's only one copy by using the Node cache on the volume, but
        // that would create FxFile, so in this case we just assume that only one profile operation
        // should be ongoing at a time, as that is ensured in `VolumesDirectory`.

        // If there is a recording already, prepare to replay it.
        let replay_handle = self.open_replay_handle(name).await?;

        info!("Recording new profile '{name}' for volume object {}", self.store.store_object_id());
        // Begin recording first to ensure that we capture any activity from the replay.
        let recording_handle = FileRecordingHandle::new(name, self.clone()).await?;

        let mut profile_state = self.profile_state.lock();
        self.pager.set_recorder(Some(state.record_new(self, Box::new(recording_handle))));
        if let Some(handle) = replay_handle {
            if let Some(guard) = self.scope().try_active_guard() {
                state.replay_profile(handle, self.clone(), guard);
                info!(
                    "Replaying existing profile '{name}' for volume object {}",
                    self.store.store_object_id()
                );
            }
        }
        *profile_state = Some(state);
        Ok(())
    }

    /// Replays a profile if one exists, and only records if one does not exist.
    pub async fn record_xor_replay_profile(
        self: &Arc<Self>,
        mut state: Box<dyn ProfileState>,
        node: OpenedNode<dyn FxNode>,
    ) -> Result<(), Error> {
        let object_id = node.object_id();
        let key = ObjectKey::attribute(
            object_id,
            AttributeId::PROFILE_RECORDING,
            AttributeKey::Attribute,
        );

        let replay_handle =
            if let Some(ObjectItem { value: ObjectValue::Attribute { size, .. }, .. }) =
                self.store().tree().find(&key).await?
            {
                Some(Box::new(DataObjectHandle::new(
                    self.clone(),
                    object_id,
                    AttributeId::PROFILE_RECORDING,
                    size,
                    HandleOptions::default(),
                    false,
                    &[],
                )) as Box<dyn ReadObjectHandle>)
            } else {
                None
            };

        if let Some(handle) = replay_handle {
            let mut profile_state = self.profile_state.lock();
            if let Some(guard) = self.scope().try_active_guard() {
                state.replay_profile(handle, self.clone(), guard);
                info!(
                    "Replaying existing profile for object {object_id} in volume object {}",
                    self.store.store_object_id()
                );
            }
            *profile_state = Some(state);
        } else {
            info!(
                "Recording new profile for object {object_id} in volume object {}",
                self.store.store_object_id()
            );
            let recording_handle = AttributeRecordingHandle::new(node, self.clone()).await?;
            let mut profile_state = self.profile_state.lock();
            self.pager.set_recorder(Some(state.record_new(self, Box::new(recording_handle))));
            *profile_state = Some(state);
        }
        Ok(())
    }

    async fn get_or_create_internal_dir(self: &Arc<Self>) -> Result<Arc<FxDirectory>, Error> {
        let internal_data_id = self.store().get_or_create_internal_directory_id().await?;
        let internal_dir = self
            .get_or_load_node(internal_data_id, ObjectDescriptor::Directory, None)
            .await?
            .into_any()
            .downcast::<FxDirectory>()
            .unwrap();
        Ok(internal_dir)
    }

    pub async fn terminate(&self) {
        let task = std::mem::replace(&mut *self.background_task.lock(), None);
        if let Some((task, terminate)) = task {
            let _ = terminate.send(());
            task.await;
        }

        // `ExecutionScope::shutdown` + `ExecutionScope::wait` closes open FIDL connections and
        // waits for any in-flight tasks (such as `get_backing_memory`) before
        // `NodeCache::terminate` breaks pager registration cycles, preventing concurrent tasks
        // from re-arming `watch_for_zero_children` after cache teardown (`FxFile::terminate` ->
        // `on_zero_children` -> `update_state` is synchronous and does not spawn onto `scope`).
        // Any async tasks required to flush a node should take an active guard on the
        // `ExecutionScope` which will prevent `ExecutionScope::wait` from completing until all
        // nodes are flushed.
        self.dirty_ceiling.terminate();
        self.scope.shutdown();
        if let Some(parent) = self.parent.upgrade() {
            parent.notify_dirty_bytes_cleared();
        }
        self.scope.wait().await;
        self.cache.terminate();

        // Make sure there are no deferred operations still pending for this volume.
        Epoch::global().barrier().await;

        // The dirent_cache must be cleared *after* shutting down the scope because there can be
        // tasks that insert entries into the cache.
        self.dirent_cache.clear();

        if self.store.filesystem().options().read_only {
            // If the filesystem is read only, we don't need to flush/sync anything.
            if self.store.is_unlocked() {
                self.store.lock_read_only();
            }
            return;
        }

        self.flush_all_files(FlushType::LastChance).await;
        self.store.filesystem().ensure_local().graveyard().flush().await;
        if self.store.crypt().is_some() {
            if let Err(e) = self.store.lock().await {
                // The store will be left in a safe state and there won't be data-loss unless
                // there's an issue flushing the journal later.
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

    /// Attempts to get a node from the node cache. If the node wasn't present in the cache, loads
    /// the object from the object store, installing the returned node into the cache and returns
    /// the newly created FxNode backed by the loaded object.  |parent| is only set on the node if
    /// the node was not present in the cache.  Otherwise, it is ignored.
    pub async fn get_or_load_node(
        self: &Arc<Self>,
        object_id: u64,
        object_descriptor: ObjectDescriptor,
        parent: Option<Arc<FxDirectory>>,
    ) -> Result<Arc<dyn FxNode>, Error> {
        match self.cache.get_or_reserve(object_id).await {
            GetResult::Node(node) => Ok(node),
            GetResult::Placeholder(placeholder) => {
                let node = match object_descriptor {
                    ObjectDescriptor::File => {
                        let handle =
                            ObjectStore::open_object(self, object_id, HandleOptions::default())
                                .await?;
                        if handle.is_verified_file()
                            && handle.supports_driver_fsverity(MAX_FSVERITY_METADATA_SIZE).await?
                        {
                            FxFsVerityFile::open(handle) as Arc<dyn FxNode>
                        } else {
                            FxFile::new(handle) as Arc<dyn FxNode>
                        }
                    }
                    ObjectDescriptor::Directory => {
                        // Can't use open_unchecked because we don't know if the dir is
                        // casefolded or encrypted.
                        Arc::new(FxDirectory::new(parent, Directory::open(self, object_id).await?))
                            as Arc<dyn FxNode>
                    }
                    ObjectDescriptor::Symlink => Arc::new(FxSymlink::new(self.clone(), object_id)),
                    _ => bail!(FxfsError::Inconsistent),
                };
                placeholder.commit(&node);
                Ok(node)
            }
        }
    }

    /// Opens a linked regular file by object ID, returning a node with an open count held.
    ///
    /// Opening by ID skips the directory traversal that normally prevents open races, so this
    /// performs the equivalent checks itself while holding a read lock on the object.
    ///
    /// The graveyard is checked before the node is loaded so that we never publish a file node in
    /// the node cache for an object that is about to be destroyed.
    ///
    /// Returns [`FxfsError::NotFound`] if the object does not exist or is awaiting purge, and
    /// [`FxfsError::NotSupported`] if it is not a regular file.
    pub async fn open_file_by_id(
        self: &Arc<Self>,
        object_id: u64,
    ) -> Result<OpenedNode<dyn FxNode>, Error> {
        let store = self.store();
        let fs = store.filesystem();
        loop {
            // A read lock blocks the commit of any transaction that would modify the object,
            // including deletion. So the object cannot be unlinked or purged while the checks below
            // run.
            let _guard = fs
                .lock_manager()
                .read_lock(lock_keys![LockKey::object(store.store_object_id(), object_id)])
                .await;

            match store.tree().find(&ObjectKey::object(object_id)).await? {
                Some(ObjectItem {
                    value: ObjectValue::Object { kind: ObjectKind::File { .. }, .. },
                    ..
                }) => {}
                Some(_) => bail!(FxfsError::NotSupported),
                None => bail!(FxfsError::NotFound),
            }

            // An object with no remaining links is kept alive solely by its graveyard entry, and is
            // either awaiting purge or is an unnamed temporary file. Its object record is
            // indistinguishable from that of a linked file, because `adjust_refs` leaves `refs` at
            // one for objects in the graveyard, so the graveyard entry is the only way to tell them
            // apart.
            // TODO(https://fxbug.dev/570648396): Consider adding a permanent in-memory copy of the
            // graveyard to make this faster.
            if matches!(
                store
                    .tree()
                    .find_value(&ObjectKey::graveyard_entry(
                        store.graveyard_directory_object_id(),
                        object_id,
                    ))
                    .await?,
                Some(ObjectValue::Some)
            ) {
                bail!(FxfsError::NotFound);
            }

            let node = self
                .get_or_load_node(object_id, ObjectDescriptor::File, None)
                .await
                .map_err(|_| FxfsError::NotFound)?;

            // The open count must be taken before `_guard` is released. Once the open count is
            // held, any later unlink defers the tombstone until the returned node is dropped.
            match node.open_as_file() {
                TryOpenFileResult::Opened(opened) => {
                    // Release `_guard` before lazily registering `FxFsVerityFile` so registration
                    // does not hold the object lock across driver-pager IPC.
                    drop(_guard);
                    if let Ok(verity_file) =
                        (*opened).clone().into_any().downcast::<FxFsVerityFile>()
                    {
                        verity_file.ensure_registered().await?;
                    }
                    return Ok(opened);
                }
                TryOpenFileResult::NotOpenable => bail!(FxfsError::NotFound),
                TryOpenFileResult::VerityTransition(node) => {
                    // Release `_guard` before waiting so `enable_verity` can commit its transaction
                    // on `object_id` without deadlocking.
                    drop(_guard);
                    self.wait_for_verity_transition(node).await;
                }
            }
        }
    }

    /// If `object_id` is currently open in the node cache, marks it to be purged when its last open
    /// connection closes (and, for directories, marks it deleted so child lookups and mutations
    /// fail); otherwise returns [`PurgeAction::PurgeNow`] so the caller purges it immediately.
    ///
    /// This must be called inside the commit callback of a transaction that deletes the last
    /// reference to `object_id` (after removing it from any `dirent_cache`), while transaction
    /// locks are still held, so that a concurrent `link_into` on an open handle cannot observe
    /// `to_be_purged() == false` after the last link has been removed.
    #[must_use]
    pub(super) fn mark_to_be_purged_if_open(&self, object_id: u64) -> PurgeAction {
        if let Some(node) = self.cache.get(object_id) {
            node.mark_to_be_purged()
        } else {
            PurgeAction::PurgeNow
        }
    }

    /// Starts the background work task.  This task will periodically:
    ///   - scan all files and flush them to disk, and
    ///   - purge unused cached data.
    /// The task will hold a strong reference to the FxVolume while it is running, so the task must
    /// be closed later with Self::terminate, or the FxVolume will never be dropped.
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

    /// Reports that a certain number of bytes will be dirtied in a pager-backed VMO.
    ///
    /// Note that this function may await flush tasks.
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
            parent.report_pager_dirty(byte_count, &self.scope, &self.executor, callback);
        } else {
            callback();
        }
    }

    #[cfg(test)]
    pub(crate) fn set_dirty_bytes_limit_for_test(&self, limit: u64) {
        self.dirty_ceiling.set_limit(limit);
    }

    #[cfg(test)]
    pub(crate) fn set_ceiling_wait_timeout_for_test(&self, timeout: Duration) {
        self.dirty_ceiling.wait_timeout_ms.store(timeout.as_millis() as u64, Ordering::Relaxed);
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

    /// Reports dirty pager bytes, applying bounded ceiling backpressure when global dirty bytes
    /// exceed the active soft/hard limits. When `bypass_ceiling` is true (during a re-entrant
    /// `vmo.set_stream_size()` while `truncate_guard` is held), the request still wakes background
    /// writeback if over the soft limit but never blocks on the ceiling.
    pub(crate) fn report_pager_dirty_with_backpressure(
        self: Arc<Self>,
        byte_count: u64,
        file_dirty: impl Fn() -> u64 + Send + 'static,
        bypass_ceiling: bool,
        mark_dirty: impl FnOnce() + Send + 'static,
    ) {
        let Some(parent) = self.parent.upgrade() else {
            self.report_pager_dirty(byte_count, mark_dirty);
            return;
        };
        let current_dirty = parent.pager_dirty_bytes();
        if !bypass_ceiling
            && !self.dirty_ceiling.is_terminating()
            && self.dirty_ceiling.is_over_ceiling(current_dirty, file_dirty())
        {
            if let Some(guard) = self.scope.try_active_guard() {
                let this = self.clone();
                self.executor.spawn_detached(FutureWithGuard::new(
                    guard,
                    async move {
                        let deadline = fasync::MonotonicInstant::after(
                            this.dirty_ceiling.wait_timeout().into(),
                        );
                        loop {
                            let listener = parent.listen_dirty_bytes_cleared();
                            let dirty = parent.pager_dirty_bytes();
                            if this.dirty_ceiling.is_terminating()
                                || !this.dirty_ceiling.is_over_ceiling(dirty, file_dirty())
                            {
                                break;
                            }
                            parent.request_dirty_flush();
                            let mut timed_out = false;
                            listener.on_timeout(deadline, || timed_out = true).await;
                            if timed_out {
                                let dirty = parent.pager_dirty_bytes();
                                if this.dirty_ceiling.is_over_ceiling(dirty, file_dirty()) {
                                    warn!(
                                        store_id = this.store.store_object_id(),
                                        dirty_bytes = dirty;
                                        "Dirty-byte ceiling wait timed out; proceeding"
                                    );
                                }
                                break;
                            }
                        }
                        this.report_pager_dirty(byte_count, mark_dirty);
                    }
                    .trace(trace_future_args!("fxfs-dirty-ceiling-wait")),
                ));
                return;
            }
        }
        self.report_pager_dirty(byte_count, mark_dirty);
    }

    /// Reports that a certain number of bytes were cleaned in a pager-backed VMO.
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
        debug_assert!(prev >= byte_count, "Underflowed volume dirty bytes.");
        fxfs_trace::counter!("dirty-bytes", 0, self.name => prev.saturating_sub(byte_count));
    }

    #[trace]
    pub async fn flush_all_files(&self, flush_type: FlushType) {
        let mut flushed = 0;
        for file in self.cache.files() {
            if let Some(node) = file.into_opened_node() {
                if let Err(e) = FxFile::flush(&node, flush_type).await {
                    warn!(
                        store_id = self.store.store_object_id(),
                        oid = node.object_id(),
                        error:? = e;
                        "Failed to flush",
                    )
                }
                if flush_type == FlushType::LastChance {
                    let file = node.clone();
                    std::mem::drop(node);
                    file.force_clean();
                }
            }
            flushed += 1;
        }
        debug!(store_id = self.store.store_object_id(), file_count = flushed; "FxVolume flushed");
    }

    /// Flushes only files with dirty pages.
    ///
    /// `PagedObjectHandle` tracks the number dirty pages locally (except for overwrite files) which
    /// makes determining whether flushing a file will reduce the number of dirty pages efficient.
    /// `flush_all_files` checks if any metadata needs to be flushed which involves a syscall making
    /// it significantly slower when there are lots of open files without dirty pages.
    #[trace]
    pub async fn minimize_memory(&self) {
        for file in self.cache.files() {
            if let Some(node) = file.into_opened_node() {
                // Skip files currently inside `set_stream_size()` (holding `truncate_guard`) so a
                // `truncate()` waiting on a parked `zx::Stream` write cannot stall reclamation for
                // the rest of the volume.
                if node.handle().is_in_stream_size_update() {
                    continue;
                }
                if let Err(e) = node.handle().minimize_memory().await {
                    warn!(
                        store_id = self.store.store_object_id(),
                        oid = node.object_id(),
                        error:? = e;
                        "Failed to flush",
                    )
                }
            }
        }
    }

    /// Flushes files with the most dirty bytes first (to reclaim the most memory per flush) until
    /// global dirty bytes drop to `drain_target` or no dirty files remain on this volume.
    #[trace]
    async fn flush_top_dirty_files(&self, drain_target: u64) {
        let Some(parent) = self.parent.upgrade() else {
            return;
        };
        if parent.pager_dirty_bytes() <= drain_target {
            return;
        }
        let mut files: Vec<_> = self
            .cache
            .files()
            .filter_map(|file| {
                let dirty = file.handle().dirty_bytes();
                (dirty > 0).then_some((dirty, file))
            })
            .collect();
        files.sort_unstable_by_key(|(dirty, _)| std::cmp::Reverse(*dirty));

        for (_, file) in files {
            if parent.pager_dirty_bytes() <= drain_target {
                break;
            }
            if let Some(node) = file.into_opened_node() {
                // Skip files currently inside `set_stream_size()` (holding `truncate_guard`) so a
                // `truncate()` waiting on a parked `zx::Stream` write cannot stall reclamation for
                // the rest of the volume.
                if node.handle().is_in_stream_size_update() {
                    continue;
                }
                if let Err(e) = node.handle().minimize_memory().await {
                    warn!(
                        store_id = self.store.store_object_id(),
                        oid = node.object_id(),
                        error:? = e;
                        "Failed to flush dirty file",
                    );
                }
            }
        }
    }

    /// Spawns a short term task for the volume that includes a guard that will prevent termination.
    pub fn spawn(&self, task: impl Future<Output = ()> + Send + 'static) {
        if let Some(guard) = self.scope.try_active_guard() {
            self.executor.spawn_detached(FutureWithGuard::new(guard, task));
        }
    }

    /// Tries to unwrap this volume.  If it fails, it will poison the volume so that when it is
    /// dropped, you get a backtrace.
    #[cfg(any(test, feature = "testing"))]
    pub fn try_unwrap(self: Arc<Self>) -> Option<FxVolume> {
        self.poisoned.store(true, Ordering::Relaxed);
        match Arc::try_unwrap(self) {
            Ok(volume) => {
                volume.poisoned.store(false, Ordering::Relaxed);
                Some(volume)
            }
            Err(this) => {
                // Log details about all the places where there might be a reference cycle.
                info!(
                    "background_task: {}, profile_state: {}, dirent_cache count: {}, \
                     pager strong file refs={}, no tasks={}",
                    this.background_task.lock().is_some(),
                    this.profile_state.lock().is_some(),
                    this.dirent_cache.len(),
                    crate::pager::STRONG_FILE_REFS.load(Ordering::Relaxed),
                    {
                        let no_tasks = std::pin::pin!(this.scope.wait());
                        no_tasks
                            .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
                            .is_ready()
                    },
                );
                None
            }
        }
    }

    pub async fn handle_file_backed_volume_provider_requests(
        this: Weak<Self>,
        scope: ExecutionScope,
        mut requests: FileBackedVolumeProviderRequestStream,
    ) -> Result<(), Error> {
        while let Some(request) = requests.try_next().await? {
            match request {
                FileBackedVolumeProviderRequest::Open {
                    parent_directory_token,
                    name,
                    server_end,
                    control_handle: _,
                } => {
                    // Try and get an active guard before upgrading.
                    let Some(_guard) = scope.try_active_guard() else {
                        bail!("Volume shutting down")
                    };
                    let Some(this) = this.upgrade() else { bail!("FxVolume dropped") };
                    match this
                        .scope
                        .token_registry()
                        // NB: For now, we only expect these calls in a regular (non-blob) volume.
                        // Hard-code the type for simplicity; attempts to call on a blob volume will
                        // get an error.
                        .get_owner_and_rights(parent_directory_token)
                        .and_then(|dir| {
                            dir.ok_or(zx::Status::BAD_HANDLE).and_then(|(dir, rights)| {
                                if !rights.contains(fio::Rights::MODIFY_DIRECTORY) {
                                    return Err(zx::Status::BAD_HANDLE);
                                }
                                dir.into_any()
                                    .downcast::<FxDirectory>()
                                    .map_err(|_| zx::Status::BAD_HANDLE)
                            })
                        }) {
                        Ok(dir) => {
                            dir.open_block_file(&name, server_end).await;
                        }
                        Err(status) => {
                            let _ = server_end.close_with_epitaph(status).unwrap_or_else(|e| {
                                error!(error:? = e; "open failed to send epitaph");
                            });
                        }
                    }
                }
            }
        }
        Ok(())
    }

    pub async fn handle_quota_requests(
        this: Weak<Self>,
        scope: ExecutionScope,
        mut requests: QuotaRequestStream,
    ) -> Result<(), Error> {
        while let Some(request) = requests.try_next().await? {
            // Try and get an active guard before upgrading.
            let Some(_guard) = scope.try_active_guard() else { bail!("Volume shutting down") };
            let Some(this) = this.upgrade() else { bail!("FxVolume dropped") };
            let store_id = this.store.store_object_id();

            match request {
                QuotaRequest::SetLimit { responder, id, bytes, nodes } => {
                    let result = match id {
                        QuotaId::Project(project_id) => {
                            let Some(project_id) = ProjectId::new(project_id) else {
                                responder.send(Err(zx::Status::OUT_OF_RANGE.into_raw()))?;
                                continue;
                            };
                            this.store().set_project_limit(project_id, bytes, nodes).await.map_err(
                                |error| {
                                    error!(
                                        error:?,
                                        store_id,
                                        project_id;
                                        "Failed to set project limit"
                                    );
                                    map_to_raw_status(error)
                                },
                            )
                        }
                        QuotaId::User(_) | QuotaId::Group(_) | QuotaId::__SourceBreaking { .. } => {
                            Err(zx::Status::NOT_SUPPORTED.into_raw())
                        }
                    };
                    responder.send(result)?
                }
                QuotaRequest::Clear { responder, id } => {
                    let result = match id {
                        QuotaId::Project(project_id) => {
                            let Some(project_id) = ProjectId::new(project_id) else {
                                responder.send(Err(zx::Status::OUT_OF_RANGE.into_raw()))?;
                                continue;
                            };
                            this.store().clear_project_limit(project_id).await.map_err(|error| {
                                error!(
                                    error:?,
                                    store_id,
                                    project_id;
                                    "Failed to clear project limit"
                                );
                                map_to_raw_status(error)
                            })
                        }
                        QuotaId::User(_) | QuotaId::Group(_) | QuotaId::__SourceBreaking { .. } => {
                            Err(zx::Status::NOT_SUPPORTED.into_raw())
                        }
                    };
                    responder.send(result)?
                }
                QuotaRequest::SetProjectForNode { responder, node_id, project_id } => {
                    let result = if let Some(project_id) = ProjectId::new(project_id) {
                        this.store().set_project_for_node(node_id, project_id).await.map_err(
                            |error| {
                                error!(
                                    error:?,
                                    store_id,
                                    node_id,
                                    project_id;
                                    "Failed to apply node."
                                );
                                map_to_raw_status(error)
                            },
                        )
                    } else {
                        Err(zx::Status::OUT_OF_RANGE.into_raw())
                    };
                    responder.send(result)?
                }
                QuotaRequest::GetProjectForNode { responder, node_id } => responder.send(
                    this.store()
                        .get_project_for_node(node_id)
                        .await
                        .map(ProjectIdExt::raw)
                        .map_err(|error| {
                            error!(error:?, store_id, node_id; "Failed to get node.");
                            map_to_raw_status(error)
                        }),
                )?,
                QuotaRequest::ClearProjectForNode { responder, node_id } => responder.send(
                    this.store().clear_project_for_node(node_id).await.map_err(|error| {
                        error!(error:?, store_id, node_id; "Failed to clear for node.");
                        map_to_raw_status(error)
                    }),
                )?,
                QuotaRequest::List { responder, quota_type, token } => match quota_type {
                    QuotaType::Project => {
                        responder.send(match this.list_projects(&token).await {
                            Ok((ref entries, ref next_token)) => Ok((entries, next_token.as_ref())),
                            Err(error) => {
                                error!(error:?, store_id, token:?; "Failed to list projects.");
                                Err(map_to_raw_status(error))
                            }
                        })?
                    }
                    QuotaType::User | QuotaType::Group | QuotaType::__SourceBreaking { .. } => {
                        responder.send(Err(zx::Status::NOT_SUPPORTED.into_raw()))?
                    }
                },
                QuotaRequest::Info { responder, id } => match id {
                    QuotaId::Project(project_id) => {
                        let Some(project_id) = ProjectId::new(project_id) else {
                            responder.send(Err(zx::Status::OUT_OF_RANGE.into_raw()))?;
                            continue;
                        };
                        let result = match this.project_info(project_id).await {
                            Ok(Some(info)) => Ok(info),
                            Ok(None) => Err(zx::Status::NOT_FOUND.into_raw()),
                            Err(error) => {
                                error!(
                                    error:?,
                                    store_id,
                                    project_id;
                                    "Failed to get project info."
                                );
                                Err(map_to_raw_status(error))
                            }
                        };
                        responder.send(result.as_ref().map_err(|e| *e))?
                    }
                    QuotaId::User(_) | QuotaId::Group(_) | QuotaId::__SourceBreaking { .. } => {
                        responder.send(Err(zx::Status::NOT_SUPPORTED.into_raw()))?
                    }
                },
            }
        }
        Ok(())
    }

    /// Clears the directory entry cache and internal object store caches for this volume.
    pub fn clear_caches(&self) {
        self.dirent_cache.clear();
        self.store.clear_caches();
    }

    // Maximum entries to fit based on 64KiB message size minus 16 bytes of header, 16 bytes
    // of vector header, 16 bytes for the optional token header, and 8 bytes of token value.
    // https://fuchsia.dev/fuchsia-src/development/languages/fidl/guides/max-out-pagination
    const MAX_QUOTA_ENTRIES: usize = 8184;

    // Calls out to the inner volume to list available projects, removing and re-adding the fidl
    // wrapper types for the pagination token.
    async fn list_projects(
        &self,
        last_token: &Option<Box<QuotaIterToken>>,
    ) -> Result<(Vec<u64>, Option<QuotaIterToken>), Error> {
        let (entries, token) = self
            .store()
            .list_projects(
                last_token.as_ref().and_then(|v| ProjectId::new(v.value)),
                Self::MAX_QUOTA_ENTRIES,
            )
            .await?;
        Ok((
            entries.into_iter().map(ProjectId::raw).collect(),
            token.map(|value| QuotaIterToken { value: value.raw() }),
        ))
    }

    async fn project_info(
        &self,
        project_id: ProjectId,
    ) -> Result<Option<QuotaInfoResponse>, Error> {
        let (limit, usage) = self.store().project_info(project_id).await?;
        if limit.is_none() && usage.is_none() {
            return Ok(None);
        }
        Ok(Some(QuotaInfoResponse {
            limit: limit.map(|(bytes, nodes)| BytesAndNodes { bytes, nodes }),
            usage: usage.map(|(bytes, nodes)| BytesAndNodes { bytes, nodes }),
            ..Default::default()
        }))
    }
}

#[cfg(any(test, feature = "testing"))]
impl Drop for FxVolume {
    fn drop(&mut self) {
        assert!(!*self.poisoned.get_mut());
    }
}

impl HandleOwner for FxVolume {
    type Store = ObjectStore;

    fn store(&self) -> &ObjectStore {
        &self.store
    }
}

impl PagerOwner for FxVolume {
    fn pager(&self) -> &Pager {
        &self.pager
    }

    fn report_pager_clean(&self, byte_count: u64) {
        FxVolume::report_pager_clean(self, byte_count);
    }

    fn page_fault_counter(&self) -> &PageFaultCounter {
        &self.page_fault_counter
    }
}

impl BackgroundFlushTarget for FxVolume {
    fn store(&self) -> &Arc<ObjectStore> {
        &self.store
    }

    fn set_cache_limit(&self, limit: usize) {
        self.dirent_cache.set_limit(limit);
    }

    async fn flush_periodic(&self) {
        self.flush_all_files(FlushType::Periodic).await;
        self.dirent_cache.recycle_stale_files();
    }

    async fn minimize_memory(&self) {
        self.minimize_memory().await;
    }

    fn set_dirty_bytes_limit(&self, limit: u64) {
        let prev = self.dirty_ceiling.set_limit(limit);
        // Raising the limit can only unblock parked waiters; lowering it can only cross soft.
        if limit > prev {
            if let Some(parent) = self.parent.upgrade() {
                parent.notify_dirty_bytes_cleared();
            }
        } else {
            self.dirty_ceiling.maybe_request_flush(&self.parent);
        }
    }

    async fn wait_dirty_flush_request(&self) {
        self.dirty_ceiling.wait_flush_request().await;
    }

    async fn flush_dirty_if_needed(&self) {
        // Drain to 80% of the soft limit for hysteresis; do not precheck `>= soft_limit` here
        // because a heavy writer crossing the soft limit can park while `current_dirty < soft`.
        self.flush_top_dirty_files(self.dirty_ceiling.drain_target()).await;
    }
}

pub(super) fn get_store_volume_data(
    scope: &ExecutionScope,
    store: &ObjectStore,
) -> Option<VolumeData> {
    // Don't try to return data if the volume is shutting down.
    let _guard = scope.try_active_guard()?;

    let object_count = store.object_count();
    let (used_bytes, bytes_limit) = store
        .filesystem()
        .ensure_local()
        .allocator()
        .owner_allocation_info(store.store_object_id());
    let encrypted = store.crypt().is_some();
    let port_koid = fasync::EHandle::local().port().koid().unwrap().raw_koid();
    Some(VolumeData { bytes_limit, used_bytes, used_nodes: object_count, encrypted, port_koid })
}

#[async_trait]
impl FsInspectVolume for FxVolume {
    async fn get_volume_data(&self) -> Option<VolumeData> {
        get_store_volume_data(&self.scope, &self.store)
    }
}

pub trait RootDir: FxNode + DirectoryEntry {
    fn as_directory_entry(self: Arc<Self>) -> Arc<dyn DirectoryEntry>;

    fn serve(self: Arc<Self>, flags: fio::Flags, server_end: ServerEnd<fio::DirectoryMarker>);

    fn as_node(self: Arc<Self>) -> Arc<dyn FxNode>;

    fn register_additional_volume_services(
        self: Arc<Self>,
        _svc_dir: &Simple,
    ) -> Result<(), Error> {
        Ok(())
    }
}

#[derive(Clone)]
pub struct FxVolumeAndRoot {
    volume: Arc<FxVolume>,
    root: Arc<dyn RootDir>,

    // This is used for service connections and anything that isn't the actual volume.
    admin_scope: ExecutionScope,

    // The outgoing directory that the volume might be served on.
    outgoing_dir: Arc<Simple>,
}

impl FxVolumeAndRoot {
    pub async fn new<T: From<Directory<FxVolume>> + RootDir>(
        parent: Weak<VolumesDirectory>,
        store: Arc<ObjectStore>,
        unique_id: u64,
        volume_name: String,
        page_fault_counter: Arc<PageFaultCounter>,
        memory_pressure_config: MemoryPressureConfig,
    ) -> Result<Self, Error> {
        let volume = Arc::new(FxVolume::new(
            parent,
            store,
            unique_id,
            volume_name,
            page_fault_counter.clone(),
            memory_pressure_config,
        )?);
        let root_object_id = volume.store().root_directory_object_id();
        let root_dir = Directory::open(&volume, root_object_id).await?;
        let root = Arc::<T>::new(root_dir.into()) as Arc<dyn RootDir>;
        volume
            .cache
            .get_or_reserve(root_object_id)
            .await
            .placeholder()
            .unwrap()
            .commit(&root.clone().as_node());
        Ok(Self {
            volume,
            root,
            admin_scope: ExecutionScope::new(),
            outgoing_dir: vfs::directory::immutable::simple(),
        })
    }

    pub fn volume(&self) -> &Arc<FxVolume> {
        &self.volume
    }

    pub fn root(&self) -> &Arc<dyn RootDir> {
        &self.root
    }

    pub fn admin_scope(&self) -> &ExecutionScope {
        &self.admin_scope
    }

    pub fn outgoing_dir(&self) -> &Arc<Simple> {
        &self.outgoing_dir
    }

    // The same as root but downcasted to FxDirectory.
    pub fn root_dir(&self) -> Arc<FxDirectory> {
        self.root().clone().into_any().downcast::<FxDirectory>().expect("Invalid type for root")
    }

    pub fn into_volume(self) -> Arc<FxVolume> {
        self.volume
    }
}

// The correct number here is arguably u64::MAX - 1 (because node 0 is reserved). There's a bug
// where inspect test cases fail if we try and use that, possibly because of a signed/unsigned bug.
// See https://fxbug.dev/42168242.  Until that's fixed, we'll have to use i64::MAX.
const TOTAL_NODES: u64 = i64::MAX as u64;

// An array used to initialize the FilesystemInfo |name| field. This just spells "fxfs" 0-padded to
// 32 bytes.
const FXFS_INFO_NAME_FIDL: [i8; 32] = [
    0x66, 0x78, 0x66, 0x73, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0,
];

/// Reports the filesystem info for `store`, using the volume's space limit if one is applied.
pub(super) fn filesystem_info_for_store(store: &ObjectStore, fs_id: u64) -> fio::FilesystemInfo {
    let allocator = store.filesystem().ensure_local().allocator();
    let info = if let Some(limit) = allocator.get_owner_bytes_limit(store.store_object_id()) {
        filesystem::Info {
            used_bytes: allocator.get_owner_bytes_used(store.store_object_id()),
            total_bytes: limit,
        }
    } else {
        store.filesystem().get_info()
    };

    info_to_filesystem_info(info, store.block_size(), store.object_count(), fs_id)
}

fn info_to_filesystem_info(
    info: filesystem::Info,
    block_size: BlockSize,
    object_count: u64,
    fs_id: u64,
) -> fio::FilesystemInfo {
    fio::FilesystemInfo {
        total_bytes: info.total_bytes,
        used_bytes: info.used_bytes,
        total_nodes: TOTAL_NODES,
        used_nodes: object_count,
        // TODO(https://fxbug.dev/42175592): Support free_shared_pool_bytes.
        free_shared_pool_bytes: 0,
        fs_id,
        block_size: block_size.get() as u32,
        max_filename_size: fio::MAX_NAME_LENGTH as u32,
        fs_type: fidl_fuchsia_fs::VfsType::Fxfs.into_primitive(),
        padding: 0,
        name: FXFS_INFO_NAME_FIDL,
    }
}

#[cfg(test)]
mod tests {
    use super::DIRENT_CACHE_LIMIT;
    use crate::fuchsia::background::BackgroundFlushTarget;
    use crate::fuchsia::file::FxFile;
    use crate::fuchsia::memory_pressure::MemoryPressureLevel;
    use crate::fuchsia::paged_object_handle::{CALLBACK_BEFORE_RANGE_COLLECTION, FLUSH_BATCH_SIZE};
    use crate::fuchsia::pager::PagerBacked;
    use crate::fuchsia::profile::{RECORDED, new_profile_state};
    use crate::fuchsia::testing::{
        TestFixture, TestFixtureOptions, close_dir_checked, close_file_checked, open_dir,
        open_dir_checked, open_file, open_file_checked,
    };
    use crate::fuchsia::volume::{FxVolume, MemoryPressureConfig, MemoryPressureLevelConfig};
    use crate::fuchsia::volumes_directory::VolumesDirectory;
    use fidl_fuchsia_fs_startup::CreateOptions;
    use fidl_fuchsia_fxfs::{BytesAndNodes, QuotaId, QuotaMarker, QuotaType};
    use fidl_fuchsia_io as fio;
    use fs_inspect::FsInspectVolume;
    use fuchsia_async::{self as fasync, TimeoutExt as _, unblock};
    use fuchsia_component_client::connect_to_protocol_at_dir_svc;
    use fuchsia_fs::file;
    use futures::channel::oneshot;
    use futures::future::join_all;
    use fxfs::filesystem::{FxFilesystem, FxFilesystemBuilder};
    use fxfs::fsck::{FsckOptions, fsck, fsck_volume, fsck_volume_with_options, fsck_with_options};
    use fxfs::object_store::directory::replace_child;
    use fxfs::object_store::transaction::{LockKey, Options, lock_keys};
    use fxfs::object_store::volume::root_volume;
    use fxfs::object_store::{HandleOptions, ObjectDescriptor, ObjectStore, StoreOptions};
    use fxfs_crypt_common::CryptBase;
    use fxfs_crypto::{Crypt, WrappingKeyId};
    use fxfs_insecure_crypto::new_insecure_crypt;
    use refaults_vmo::PageFaultCounter;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Weak, mpsc};
    use std::time::Duration;
    use storage_device::DeviceHolder;
    use storage_device::fake_device::FakeDevice;
    use zx::Status;

    const WRAPPING_KEY_ID: WrappingKeyId = u128::to_le_bytes(123);

    #[fuchsia::test(threads = 10)]
    async fn test_rename_different_dirs() {
        use zx::Event;

        let fixture = TestFixture::new().await;
        let root = fixture.root();

        let src = open_dir_checked(
            &root,
            "foo",
            fio::Flags::FLAG_MAYBE_CREATE
                | fio::PERM_READABLE
                | fio::PERM_WRITABLE
                | fio::Flags::PROTOCOL_DIRECTORY,
            Default::default(),
        )
        .await;

        let dst = open_dir_checked(
            &root,
            "bar",
            fio::Flags::FLAG_MAYBE_CREATE
                | fio::PERM_READABLE
                | fio::PERM_WRITABLE
                | fio::Flags::PROTOCOL_DIRECTORY,
            Default::default(),
        )
        .await;

        let f = open_file_checked(
            &root,
            "foo/a",
            fio::Flags::FLAG_MAYBE_CREATE | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;
        close_file_checked(f).await;

        let (status, dst_token) = dst.deprecated_get_token().await.expect("FIDL call failed");
        Status::ok(status).expect("get_token failed");
        src.rename("a", Event::from(dst_token.unwrap()), "b")
            .await
            .expect("FIDL call failed")
            .expect("rename failed");

        assert_eq!(
            open_file(&root, "foo/a", fio::Flags::PROTOCOL_FILE, &Default::default())
                .await
                .expect_err("Open succeeded")
                .root_cause()
                .downcast_ref::<Status>()
                .expect("No status"),
            &Status::NOT_FOUND,
        );
        let f =
            open_file_checked(&root, "bar/b", fio::Flags::PROTOCOL_FILE, &Default::default()).await;
        close_file_checked(f).await;

        close_dir_checked(dst).await;
        close_dir_checked(src).await;
        fixture.close().await;
    }

    #[fuchsia::test(threads = 10)]
    async fn test_rename_same_dir() {
        use zx::Event;
        let fixture = TestFixture::new().await;
        let root = fixture.root();

        let src = open_dir_checked(
            &root,
            "foo",
            fio::Flags::FLAG_MAYBE_CREATE
                | fio::PERM_READABLE
                | fio::PERM_WRITABLE
                | fio::Flags::PROTOCOL_DIRECTORY,
            Default::default(),
        )
        .await;

        let f = open_file_checked(
            &root,
            "foo/a",
            fio::Flags::FLAG_MAYBE_CREATE | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;
        close_file_checked(f).await;

        let (status, src_token) = src.deprecated_get_token().await.expect("FIDL call failed");
        Status::ok(status).expect("get_token failed");
        src.rename("a", Event::from(src_token.unwrap()), "b")
            .await
            .expect("FIDL call failed")
            .expect("rename failed");

        assert_eq!(
            open_file(&root, "foo/a", fio::Flags::PROTOCOL_FILE, &Default::default())
                .await
                .expect_err("Open succeeded")
                .root_cause()
                .downcast_ref::<Status>()
                .expect("No status"),
            &Status::NOT_FOUND,
        );
        let f =
            open_file_checked(&root, "foo/b", fio::Flags::PROTOCOL_FILE, &Default::default()).await;
        close_file_checked(f).await;

        close_dir_checked(src).await;
        fixture.close().await;
    }

    #[fuchsia::test(threads = 10)]
    async fn test_rename_overwrites_file() {
        use zx::Event;
        let fixture = TestFixture::new().await;
        let root = fixture.root();

        let src = open_dir_checked(
            &root,
            "foo",
            fio::Flags::FLAG_MAYBE_CREATE
                | fio::PERM_READABLE
                | fio::PERM_WRITABLE
                | fio::Flags::PROTOCOL_DIRECTORY,
            Default::default(),
        )
        .await;

        let dst = open_dir_checked(
            &root,
            "bar",
            fio::Flags::FLAG_MAYBE_CREATE
                | fio::PERM_READABLE
                | fio::PERM_WRITABLE
                | fio::Flags::PROTOCOL_DIRECTORY,
            Default::default(),
        )
        .await;

        // The src file is non-empty.
        let src_file = open_file_checked(
            &root,
            "foo/a",
            fio::Flags::FLAG_MAYBE_CREATE
                | fio::PERM_READABLE
                | fio::PERM_WRITABLE
                | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;
        let buf = vec![0xaa as u8; 8192];
        file::write(&src_file, buf.as_slice()).await.expect("Failed to write to file");
        close_file_checked(src_file).await;

        // The dst file is empty (so we can distinguish it).
        let f = open_file_checked(
            &root,
            "bar/b",
            fio::Flags::FLAG_MAYBE_CREATE | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;
        close_file_checked(f).await;

        let (status, dst_token) = dst.deprecated_get_token().await.expect("FIDL call failed");
        Status::ok(status).expect("get_token failed");
        src.rename("a", Event::from(dst_token.unwrap()), "b")
            .await
            .expect("FIDL call failed")
            .expect("rename failed");

        assert_eq!(
            open_file(&root, "foo/a", fio::Flags::PROTOCOL_FILE, &Default::default())
                .await
                .expect_err("Open succeeded")
                .root_cause()
                .downcast_ref::<Status>()
                .expect("No status"),
            &Status::NOT_FOUND,
        );
        let file = open_file_checked(
            &root,
            "bar/b",
            fio::PERM_READABLE | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;
        let buf = file::read(&file).await.expect("read file failed");
        assert_eq!(buf, vec![0xaa as u8; 8192]);
        close_file_checked(file).await;

        close_dir_checked(dst).await;
        close_dir_checked(src).await;
        fixture.close().await;
    }

    #[fuchsia::test(threads = 10)]
    async fn test_rename_overwrites_dir() {
        use zx::Event;
        let fixture = TestFixture::new().await;
        let root = fixture.root();

        let src = open_dir_checked(
            &root,
            "foo",
            fio::Flags::FLAG_MAYBE_CREATE
                | fio::PERM_READABLE
                | fio::PERM_WRITABLE
                | fio::Flags::PROTOCOL_DIRECTORY,
            Default::default(),
        )
        .await;

        let dst = open_dir_checked(
            &root,
            "bar",
            fio::Flags::FLAG_MAYBE_CREATE
                | fio::PERM_READABLE
                | fio::PERM_WRITABLE
                | fio::Flags::PROTOCOL_DIRECTORY,
            Default::default(),
        )
        .await;

        // The src dir is non-empty.
        open_dir_checked(
            &root,
            "foo/a",
            fio::Flags::FLAG_MAYBE_CREATE | fio::PERM_WRITABLE | fio::Flags::PROTOCOL_DIRECTORY,
            Default::default(),
        )
        .await;
        open_file_checked(
            &root,
            "foo/a/file",
            fio::Flags::FLAG_MAYBE_CREATE | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;
        open_dir_checked(
            &root,
            "bar/b",
            fio::Flags::FLAG_MAYBE_CREATE | fio::Flags::PROTOCOL_DIRECTORY,
            Default::default(),
        )
        .await;

        let (status, dst_token) = dst.deprecated_get_token().await.expect("FIDL call failed");
        Status::ok(status).expect("get_token failed");
        src.rename("a", Event::from(dst_token.unwrap()), "b")
            .await
            .expect("FIDL call failed")
            .expect("rename failed");

        assert_eq!(
            open_dir(&root, "foo/a", fio::Flags::PROTOCOL_DIRECTORY, &Default::default())
                .await
                .expect_err("Open succeeded")
                .root_cause()
                .downcast_ref::<Status>()
                .expect("No status"),
            &Status::NOT_FOUND,
        );
        let f =
            open_file_checked(&root, "bar/b/file", fio::Flags::PROTOCOL_FILE, &Default::default())
                .await;
        close_file_checked(f).await;

        close_dir_checked(dst).await;
        close_dir_checked(src).await;

        fixture.close().await;
    }

    #[fuchsia::test]
    async fn test_background_flush() {
        let fixture = TestFixture::new().await;
        {
            let file = open_file_checked(
                fixture.root(),
                "file",
                fio::Flags::FLAG_MAYBE_CREATE
                    | fio::PERM_READABLE
                    | fio::PERM_WRITABLE
                    | fio::Flags::PROTOCOL_FILE,
                &Default::default(),
            )
            .await;
            let object_id = file
                .get_attributes(fio::NodeAttributesQuery::ID)
                .await
                .expect("Fidl get attr")
                .expect("get attr")
                .1
                .id
                .unwrap();

            // Write some data to the file, which will only go to the cache for now.
            file.write_at(&[123u8], 0).await.expect("FIDL write_at").expect("write_at");

            // Initialized to the default size.
            assert_eq!(fixture.volume().volume().dirent_cache().limit(), DIRENT_CACHE_LIMIT);
            let volume = fixture.volume().volume().clone();

            let data_has_persisted = || async {
                // We have to reopen the object each time since this is a distinct handle from the
                // one managed by the FxFile.
                let object = ObjectStore::open_object(&volume, object_id, HandleOptions::default())
                    .await
                    .expect("open_object failed");
                let data = object.contents(8192).await.expect("read failed");
                data.len() == 1 && data[..] == [123u8]
            };
            assert!(!data_has_persisted().await);

            fixture.volume().volume().start_background_task(
                MemoryPressureConfig {
                    mem_normal: MemoryPressureLevelConfig {
                        background_task_period: Duration::from_millis(100),
                        ..Default::default()
                    },
                    mem_warning: Default::default(),
                    mem_critical: Default::default(),
                },
                None,
            );

            const MAX_WAIT: Duration = Duration::from_secs(20);
            let wait_increments = Duration::from_millis(400);
            let mut total_waited = Duration::ZERO;

            while total_waited < MAX_WAIT {
                fasync::Timer::new(wait_increments).await;
                total_waited += wait_increments;

                if data_has_persisted().await {
                    break;
                }
            }

            assert!(data_has_persisted().await);
        }

        fixture.close().await;
    }

    #[fuchsia::test(threads = 2)]
    async fn test_background_flush_with_warning_memory_pressure() {
        let fixture = TestFixture::new().await;
        {
            let file = open_file_checked(
                fixture.root(),
                "file",
                fio::Flags::FLAG_MAYBE_CREATE
                    | fio::PERM_READABLE
                    | fio::PERM_WRITABLE
                    | fio::Flags::PROTOCOL_FILE,
                &Default::default(),
            )
            .await;
            let object_id = file
                .get_attributes(fio::NodeAttributesQuery::ID)
                .await
                .expect("Fidl get attr")
                .expect("get attr")
                .1
                .id
                .unwrap();

            // Write some data to the file, which will only go to the cache for now.
            file.write_at(&[123u8], 0).await.expect("FIDL write_at").expect("write_at");

            // Initialized to the default size.
            assert_eq!(fixture.volume().volume().dirent_cache().limit(), DIRENT_CACHE_LIMIT);
            let volume = fixture.volume().volume().clone();

            let data_has_persisted = || async {
                // We have to reopen the object each time since this is a distinct handle from the
                // one managed by the FxFile.
                let object = ObjectStore::open_object(&volume, object_id, HandleOptions::default())
                    .await
                    .expect("open_object failed");
                let data = object.contents(8192).await.expect("read failed");
                data.len() == 1 && data[..] == [123u8]
            };
            assert!(!data_has_persisted().await);

            // Configure the flush task to only flush quickly on warning.
            let flush_config = MemoryPressureConfig {
                mem_normal: MemoryPressureLevelConfig {
                    background_task_period: Duration::from_secs(20),
                    cache_size_limit: DIRENT_CACHE_LIMIT,
                    ..Default::default()
                },
                mem_warning: MemoryPressureLevelConfig {
                    background_task_period: Duration::from_millis(100),
                    cache_size_limit: 100,
                    ..Default::default()
                },
                mem_critical: MemoryPressureLevelConfig {
                    background_task_period: Duration::from_secs(20),
                    cache_size_limit: 50,
                    ..Default::default()
                },
            };
            fixture.volume().volume().start_background_task(
                flush_config,
                fixture.volumes_directory().memory_pressure_monitor(),
            );

            // Send the memory pressure update.
            fixture
                .memory_pressure_proxy()
                .on_level_changed(MemoryPressureLevel::Warning)
                .await
                .expect("Failed to send memory pressure level change");

            // Wait a bit of time for the flush to occur (but less than the normal and critical
            // periods).
            const MAX_WAIT: Duration = Duration::from_secs(3);
            let wait_increments = Duration::from_millis(400);
            let mut total_waited = Duration::ZERO;

            while total_waited < MAX_WAIT {
                fasync::Timer::new(wait_increments).await;
                total_waited += wait_increments;

                if data_has_persisted().await {
                    break;
                }
            }

            assert!(data_has_persisted().await);
            assert_eq!(fixture.volume().volume().dirent_cache().limit(), 100);
        }

        fixture.close().await;
    }

    #[fuchsia::test(threads = 2)]
    async fn test_background_flush_with_critical_memory_pressure() {
        let fixture = TestFixture::new().await;
        {
            let file = open_file_checked(
                fixture.root(),
                "file",
                fio::Flags::FLAG_MAYBE_CREATE
                    | fio::PERM_READABLE
                    | fio::PERM_WRITABLE
                    | fio::Flags::PROTOCOL_FILE,
                &Default::default(),
            )
            .await;
            let object_id = file
                .get_attributes(fio::NodeAttributesQuery::ID)
                .await
                .expect("Fidl get attr")
                .expect("get attr")
                .1
                .id
                .unwrap();

            // Write some data to the file, which will only go to the cache for now.
            file.write_at(&[123u8], 0).await.expect("FIDL write_at").expect("write_at");

            // Initialized to the default size.
            assert_eq!(fixture.volume().volume().dirent_cache().limit(), DIRENT_CACHE_LIMIT);
            let volume = fixture.volume().volume().clone();

            let data_has_persisted = || async {
                // We have to reopen the object each time since this is a distinct handle from the
                // one managed by the FxFile.
                let object = ObjectStore::open_object(&volume, object_id, HandleOptions::default())
                    .await
                    .expect("open_object failed");
                let data = object.contents(8192).await.expect("read failed");
                data.len() == 1 && data[..] == [123u8]
            };
            assert!(!data_has_persisted().await);

            let flush_config = MemoryPressureConfig {
                mem_normal: MemoryPressureLevelConfig {
                    cache_size_limit: DIRENT_CACHE_LIMIT,
                    ..Default::default()
                },
                mem_warning: MemoryPressureLevelConfig {
                    cache_size_limit: 100,
                    ..Default::default()
                },
                mem_critical: MemoryPressureLevelConfig {
                    cache_size_limit: 50,
                    ..Default::default()
                },
            };
            fixture.volume().volume().start_background_task(
                flush_config,
                fixture.volumes_directory().memory_pressure_monitor(),
            );

            // Send the memory pressure update.
            fixture
                .memory_pressure_proxy()
                .on_level_changed(MemoryPressureLevel::Critical)
                .await
                .expect("Failed to send memory pressure level change");

            // Critical memory should trigger a flush immediately so expect a flush very quickly.
            const MAX_WAIT: Duration = Duration::from_secs(2);
            let wait_increments = Duration::from_millis(400);
            let mut total_waited = Duration::ZERO;

            while total_waited < MAX_WAIT {
                fasync::Timer::new(wait_increments).await;
                total_waited += wait_increments;

                if data_has_persisted().await {
                    break;
                }
            }

            assert!(data_has_persisted().await);
            assert_eq!(fixture.volume().volume().dirent_cache().limit(), 50);
        }

        fixture.close().await;
    }

    // This test verifies that it is safe to query a volume after it is unmounted in case of a race
    // during unmount/shutdown.
    #[fuchsia::test(threads = 2)]
    async fn test_query_info_unmounted_volume() {
        const TEST_VOLUME: &str = "test_1234";
        let crypt = Arc::new(new_insecure_crypt()) as Arc<dyn Crypt>;

        let fixture = TestFixture::new().await;
        {
            let volumes_directory = fixture.volumes_directory();
            let volume = volumes_directory
                .create_and_mount_volume(
                    TEST_VOLUME,
                    Some(crypt.clone()),
                    false,
                    CreateOptions::default(),
                )
                .await
                .unwrap();

            assert!(volume.volume().get_volume_data().await.is_some());

            // Unmount it but keep a reference.
            volumes_directory
                .lock()
                .await
                .unmount(volume.volume().store().store_object_id())
                .await
                .expect("unmount failed");

            // This returns None, but doesn't crash.
            assert!(volume.volume().get_volume_data().await.is_none());
        }
        fixture.close().await;
    }

    #[fuchsia::test]
    async fn test_project_limit_persistence() {
        const BYTES_LIMIT_1: u64 = 123456;
        const NODES_LIMIT_1: u64 = 4321;
        const BYTES_LIMIT_2: u64 = 456789;
        const NODES_LIMIT_2: u64 = 9876;
        const VOLUME_NAME: &str = "A";
        const FILE_NAME: &str = "B";
        const PROJECT_ID: u64 = 42;
        const PROJECT_ID2: u64 = 343;
        let volume_store_id;
        let node_id;
        let mut device = DeviceHolder::new(FakeDevice::new(8192, 512));
        let filesystem = FxFilesystem::new_empty(device).await.unwrap();
        {
            let page_fault_counter =
                Arc::new(PageFaultCounter::new().expect("Failed to create PageFaultCounter"));
            let volumes_directory = VolumesDirectory::new(
                root_volume(filesystem.clone()).await.unwrap(),
                Weak::new(),
                None,
                page_fault_counter,
                MemoryPressureConfig::default(),
            )
            .await
            .unwrap();

            let volume_and_root = volumes_directory
                .create_and_mount_volume(VOLUME_NAME, None, false, CreateOptions::default())
                .await
                .expect("create unencrypted volume failed");
            volume_store_id = volume_and_root.volume().store().store_object_id();

            let (volume_dir_proxy, dir_server_end) =
                fidl::endpoints::create_proxy::<fio::DirectoryMarker>();
            volumes_directory
                .serve_volume(&volume_and_root, dir_server_end, false)
                .expect("serve_volume failed");

            let quota_proxy = connect_to_protocol_at_dir_svc::<QuotaMarker>(&volume_dir_proxy)
                .expect("Unable to connect to quota service");

            quota_proxy
                .set_limit(&QuotaId::Project(0), BYTES_LIMIT_1, NODES_LIMIT_1)
                .await
                .unwrap()
                .expect_err("Should not set limits for project id 0");

            assert_eq!(
                quota_proxy
                    .clear(&QuotaId::Project(0))
                    .await
                    .unwrap()
                    .expect_err("Should not clear project id 0"),
                Status::OUT_OF_RANGE.into_raw()
            );

            assert_eq!(
                quota_proxy
                    .info(&QuotaId::Project(0))
                    .await
                    .unwrap()
                    .expect_err("Should not get info for project id 0"),
                Status::OUT_OF_RANGE.into_raw()
            );

            quota_proxy
                .set_limit(&QuotaId::Project(PROJECT_ID), BYTES_LIMIT_1, NODES_LIMIT_1)
                .await
                .unwrap()
                .expect("To set limits");
            {
                let info = quota_proxy
                    .info(&QuotaId::Project(PROJECT_ID))
                    .await
                    .unwrap()
                    .expect("Fetching project info");
                assert_eq!(
                    info.limit,
                    Some(BytesAndNodes { bytes: BYTES_LIMIT_1, nodes: NODES_LIMIT_1 })
                );
                assert_eq!(info.usage, None);
            }

            let file_proxy = {
                let (root_proxy, root_server_end) =
                    fidl::endpoints::create_proxy::<fio::DirectoryMarker>();
                volume_dir_proxy
                    .open(
                        "root",
                        fio::PERM_READABLE | fio::PERM_WRITABLE | fio::Flags::PROTOCOL_DIRECTORY,
                        &Default::default(),
                        root_server_end.into_channel(),
                    )
                    .expect("Failed to open volume root");

                open_file_checked(
                    &root_proxy,
                    FILE_NAME,
                    fio::Flags::FLAG_MAYBE_CREATE
                        | fio::PERM_READABLE
                        | fio::PERM_WRITABLE
                        | fio::Flags::PROTOCOL_FILE,
                    &Default::default(),
                )
                .await
            };

            let (_, immutable_attributes) =
                file_proxy.get_attributes(fio::NodeAttributesQuery::ID).await.unwrap().unwrap();
            node_id = immutable_attributes.id.unwrap();

            quota_proxy
                .set_project_for_node(node_id, 0)
                .await
                .unwrap()
                .expect_err("Should not set 0 project id");

            quota_proxy
                .set_project_for_node(node_id, PROJECT_ID)
                .await
                .unwrap()
                .expect("Setting project on node");

            quota_proxy
                .set_limit(&QuotaId::Project(PROJECT_ID), BYTES_LIMIT_2, NODES_LIMIT_2)
                .await
                .unwrap()
                .expect("To set limits");
            {
                let BytesAndNodes { bytes, nodes } = quota_proxy
                    .info(&QuotaId::Project(PROJECT_ID))
                    .await
                    .unwrap()
                    .expect("Fetching project info")
                    .limit
                    .expect("Expected project limit");
                assert_eq!(bytes, BYTES_LIMIT_2);
                assert_eq!(nodes, NODES_LIMIT_2);
            }

            assert_eq!(
                quota_proxy.get_project_for_node(node_id).await.unwrap().expect("Checking project"),
                PROJECT_ID
            );

            volumes_directory.terminate().await;
            filesystem.close().await.expect("close filesystem failed");
        }
        device = filesystem.take_device().await;
        device.ensure_unique();
        device.reopen(false);
        let filesystem = FxFilesystem::open(device as DeviceHolder).await.unwrap();
        {
            fsck(filesystem.clone()).await.expect("Fsck");
            fsck_volume(filesystem.as_ref(), volume_store_id, None).await.expect("Fsck volume");
            let page_fault_counter =
                Arc::new(PageFaultCounter::new().expect("Failed to create PageFaultCounter"));
            let volumes_directory = VolumesDirectory::new(
                root_volume(filesystem.clone()).await.unwrap(),
                Weak::new(),
                None,
                page_fault_counter,
                MemoryPressureConfig::default(),
            )
            .await
            .unwrap();
            let volume_and_root = volumes_directory
                .mount_volume(VOLUME_NAME, None, false)
                .await
                .expect("mount unencrypted volume failed");

            let (volume_proxy, _scope) = crate::volumes_directory::serve_startup_volume_proxy(
                &volumes_directory,
                VOLUME_NAME,
            );

            let quota_proxy = {
                let (volume_dir_proxy, dir_server_end) =
                    fidl::endpoints::create_proxy::<fio::DirectoryMarker>();
                volumes_directory
                    .serve_volume(&volume_and_root, dir_server_end, false)
                    .expect("serve_volume failed");

                connect_to_protocol_at_dir_svc::<QuotaMarker>(&volume_dir_proxy)
                    .expect("Unable to connect to quota service")
            };

            let usage_bytes_and_nodes = {
                let info = quota_proxy
                    .info(&QuotaId::Project(PROJECT_ID))
                    .await
                    .unwrap()
                    .expect("Fetching project info");
                assert_eq!(
                    info.limit,
                    Some(BytesAndNodes { bytes: BYTES_LIMIT_2, nodes: NODES_LIMIT_2 })
                );
                info.usage.expect("Expected project usage")
            };

            // Clear the project limit even while still in use; usage remains visible.
            quota_proxy
                .clear(&QuotaId::Project(PROJECT_ID))
                .await
                .unwrap()
                .expect("To clear limits");
            let info_after_clear = quota_proxy
                .info(&QuotaId::Project(PROJECT_ID))
                .await
                .unwrap()
                .expect("Fetching project info after clearing limit");
            assert_eq!(info_after_clear.limit, None);
            assert_eq!(info_after_clear.usage, Some(usage_bytes_and_nodes));

            assert_eq!(
                quota_proxy.get_project_for_node(node_id).await.unwrap().expect("Checking project"),
                PROJECT_ID
            );
            quota_proxy
                .set_project_for_node(node_id, PROJECT_ID2)
                .await
                .unwrap()
                .expect("Changing project");
            assert_eq!(
                quota_proxy.get_project_for_node(node_id).await.unwrap().expect("Checking project"),
                PROJECT_ID2
            );

            assert_eq!(
                quota_proxy
                    .info(&QuotaId::Project(PROJECT_ID))
                    .await
                    .unwrap()
                    .expect_err("Expect missing limits"),
                Status::NOT_FOUND.into_raw()
            );
            let info2 = quota_proxy
                .info(&QuotaId::Project(PROJECT_ID2))
                .await
                .unwrap()
                .expect("Fetching project info");
            assert_eq!(info2.limit, None);
            assert_eq!(info2.usage, Some(usage_bytes_and_nodes));

            std::mem::drop(volume_proxy);
            volumes_directory.terminate().await;
            std::mem::drop(volumes_directory);
            filesystem.close().await.expect("close filesystem failed");
        }
        device = filesystem.take_device().await;
        device.ensure_unique();
        device.reopen(false);
        let filesystem = FxFilesystem::open(device as DeviceHolder).await.unwrap();
        fsck(filesystem.clone()).await.expect("Fsck");
        fsck_volume(filesystem.as_ref(), volume_store_id, None).await.expect("Fsck volume");
        let page_fault_counter =
            Arc::new(PageFaultCounter::new().expect("Failed to create PageFaultCounter"));
        let volumes_directory = VolumesDirectory::new(
            root_volume(filesystem.clone()).await.unwrap(),
            Weak::new(),
            None,
            page_fault_counter,
            MemoryPressureConfig::default(),
        )
        .await
        .unwrap();
        let volume_and_root = volumes_directory
            .mount_volume(VOLUME_NAME, None, false)
            .await
            .expect("mount unencrypted volume failed");
        let (volume_dir_proxy, dir_server_end) =
            fidl::endpoints::create_proxy::<fio::DirectoryMarker>();
        volumes_directory
            .serve_volume(&volume_and_root, dir_server_end, false)
            .expect("serve_volume failed");
        let quota_proxy = connect_to_protocol_at_dir_svc::<QuotaMarker>(&volume_dir_proxy)
            .expect("Unable to connect to quota service");
        assert_eq!(
            quota_proxy
                .info(&QuotaId::Project(PROJECT_ID))
                .await
                .unwrap()
                .expect_err("Expect missing limits"),
            Status::NOT_FOUND.into_raw()
        );
        volumes_directory.terminate().await;
        std::mem::drop(volumes_directory);
        filesystem.close().await.expect("close filesystem failed");
    }

    #[fuchsia::test]
    async fn test_project_limit_accounting() {
        const BYTES_LIMIT: u64 = 123456;
        const NODES_LIMIT: u64 = 4321;
        const VOLUME_NAME: &str = "A";
        const FILE_NAME: &str = "B";
        const PROJECT_ID: u64 = 42;
        let volume_store_id;
        let mut device = DeviceHolder::new(FakeDevice::new(8192, 512));
        let first_object_id;
        let mut bytes_usage;
        let filesystem = FxFilesystem::new_empty(device).await.unwrap();
        {
            let page_fault_counter =
                Arc::new(PageFaultCounter::new().expect("Failed to create PageFaultCounter"));
            let volumes_directory = VolumesDirectory::new(
                root_volume(filesystem.clone()).await.unwrap(),
                Weak::new(),
                None,
                page_fault_counter,
                MemoryPressureConfig::default(),
            )
            .await
            .unwrap();

            let volume_and_root = volumes_directory
                .create_and_mount_volume(
                    VOLUME_NAME,
                    Some(Arc::new(new_insecure_crypt())),
                    false,
                    CreateOptions::default(),
                )
                .await
                .expect("create unencrypted volume failed");
            volume_store_id = volume_and_root.volume().store().store_object_id();

            let (volume_dir_proxy, dir_server_end) =
                fidl::endpoints::create_proxy::<fio::DirectoryMarker>();
            volumes_directory
                .serve_volume(&volume_and_root, dir_server_end, false)
                .expect("serve_volume failed");

            let quota_proxy = connect_to_protocol_at_dir_svc::<QuotaMarker>(&volume_dir_proxy)
                .expect("Unable to connect to quota service");

            quota_proxy
                .set_limit(&QuotaId::Project(PROJECT_ID), BYTES_LIMIT, NODES_LIMIT)
                .await
                .unwrap()
                .expect("To set limits");
            {
                let BytesAndNodes { bytes, nodes } = quota_proxy
                    .info(&QuotaId::Project(PROJECT_ID))
                    .await
                    .unwrap()
                    .expect("Fetching project info")
                    .limit
                    .expect("Expected project limit");
                assert_eq!(bytes, BYTES_LIMIT);
                assert_eq!(nodes, NODES_LIMIT);
            }

            let file_proxy = {
                let (root_proxy, root_server_end) =
                    fidl::endpoints::create_proxy::<fio::DirectoryMarker>();
                volume_dir_proxy
                    .open(
                        "root",
                        fio::PERM_READABLE | fio::PERM_WRITABLE,
                        &Default::default(),
                        root_server_end.into_channel(),
                    )
                    .expect("Failed to open volume root");

                open_file_checked(
                    &root_proxy,
                    FILE_NAME,
                    fio::Flags::FLAG_MAYBE_CREATE | fio::PERM_READABLE | fio::PERM_WRITABLE,
                    &Default::default(),
                )
                .await
            };

            assert_eq!(
                8192,
                file_proxy
                    .write(&vec![0xff as u8; 8192])
                    .await
                    .expect("FIDL call failed")
                    .map_err(Status::err_from_raw)
                    .expect("File write was successful")
            );
            file_proxy.sync().await.expect("FIDL call failed").expect("Sync failed.");

            {
                let info = quota_proxy
                    .info(&QuotaId::Project(PROJECT_ID))
                    .await
                    .unwrap()
                    .expect("Fetching project info");
                assert_eq!(info.usage, None);
            }

            let (_, immutable_attributes) =
                file_proxy.get_attributes(fio::NodeAttributesQuery::ID).await.unwrap().unwrap();
            let node_id = immutable_attributes.id.unwrap();

            first_object_id = node_id;
            quota_proxy
                .set_project_for_node(node_id, PROJECT_ID)
                .await
                .unwrap()
                .expect("Setting project on node");

            bytes_usage = {
                let BytesAndNodes { bytes, nodes } = quota_proxy
                    .info(&QuotaId::Project(PROJECT_ID))
                    .await
                    .unwrap()
                    .expect("Fetching project info")
                    .usage
                    .expect("Expected project usage");
                assert!(bytes > 0);
                assert_eq!(nodes, 1);
                bytes
            };

            // Grow the file by a block.
            assert_eq!(
                8192,
                file_proxy
                    .write(&vec![0xff as u8; 8192])
                    .await
                    .expect("FIDL call failed")
                    .map_err(Status::err_from_raw)
                    .expect("File write was successful")
            );
            file_proxy.sync().await.expect("FIDL call failed").expect("Sync failed.");
            bytes_usage = {
                let BytesAndNodes { bytes, nodes } = quota_proxy
                    .info(&QuotaId::Project(PROJECT_ID))
                    .await
                    .unwrap()
                    .expect("Fetching project info")
                    .usage
                    .expect("Expected project usage");
                assert!(bytes > bytes_usage);
                assert_eq!(nodes, 1);
                bytes
            };

            volumes_directory.terminate().await;
            filesystem.close().await.expect("close filesystem failed");
        }
        device = filesystem.take_device().await;
        device.ensure_unique();
        device.reopen(false);
        let filesystem = FxFilesystem::open(device as DeviceHolder).await.unwrap();
        {
            fsck(filesystem.clone()).await.expect("Fsck");
            fsck_volume(filesystem.as_ref(), volume_store_id, Some(Arc::new(new_insecure_crypt())))
                .await
                .expect("Fsck volume");
            let page_fault_counter =
                Arc::new(PageFaultCounter::new().expect("Failed to create PageFaultCounter"));
            let volumes_directory = VolumesDirectory::new(
                root_volume(filesystem.clone()).await.unwrap(),
                Weak::new(),
                None,
                page_fault_counter,
                MemoryPressureConfig::default(),
            )
            .await
            .unwrap();
            let volume_and_root = volumes_directory
                .mount_volume(VOLUME_NAME, Some(Arc::new(new_insecure_crypt())), false)
                .await
                .expect("mount unencrypted volume failed");

            let (root_proxy, quota_proxy) = {
                let (volume_dir_proxy, dir_server_end) =
                    fidl::endpoints::create_proxy::<fio::DirectoryMarker>();
                volumes_directory
                    .serve_volume(&volume_and_root, dir_server_end, false)
                    .expect("serve_volume failed");

                let (root_proxy, root_server_end) =
                    fidl::endpoints::create_proxy::<fio::DirectoryMarker>();
                volume_dir_proxy
                    .open(
                        "root",
                        fio::PERM_READABLE | fio::PERM_WRITABLE,
                        &Default::default(),
                        root_server_end.into_channel(),
                    )
                    .expect("Failed to open volume root");
                let quota_proxy = {
                    connect_to_protocol_at_dir_svc::<QuotaMarker>(&volume_dir_proxy)
                        .expect("Unable to connect to quota service")
                };
                (root_proxy, quota_proxy)
            };

            {
                let BytesAndNodes { bytes, nodes } = quota_proxy
                    .info(&QuotaId::Project(PROJECT_ID))
                    .await
                    .unwrap()
                    .expect("Fetching project info")
                    .usage
                    .expect("Expected project usage");
                assert_eq!(bytes, bytes_usage);
                assert_eq!(nodes, 1);
            }

            assert_eq!(
                quota_proxy
                    .get_project_for_node(first_object_id)
                    .await
                    .unwrap()
                    .expect("Checking project"),
                PROJECT_ID
            );
            root_proxy
                .unlink(FILE_NAME, &fio::UnlinkOptions::default())
                .await
                .expect("FIDL call failed")
                .expect("unlink failed");
            filesystem.graveyard().flush().await;

            {
                let info = quota_proxy
                    .info(&QuotaId::Project(PROJECT_ID))
                    .await
                    .unwrap()
                    .expect("Fetching project info");
                assert_eq!(info.usage, None);
            }

            let file_proxy = open_file_checked(
                &root_proxy,
                FILE_NAME,
                fio::Flags::FLAG_MAYBE_CREATE | fio::PERM_READABLE | fio::PERM_WRITABLE,
                &Default::default(),
            )
            .await;

            let (_, immutable_attributes) =
                file_proxy.get_attributes(fio::NodeAttributesQuery::ID).await.unwrap().unwrap();
            let node_id = immutable_attributes.id.unwrap();

            quota_proxy
                .set_project_for_node(node_id, PROJECT_ID)
                .await
                .unwrap()
                .expect("Applying project");

            bytes_usage = {
                let BytesAndNodes { bytes, nodes } = quota_proxy
                    .info(&QuotaId::Project(PROJECT_ID))
                    .await
                    .unwrap()
                    .expect("Fetching project info")
                    .usage
                    .expect("Expected project usage");
                // Empty file should have less space than the non-empty file from above.
                assert!(bytes < bytes_usage);
                assert_eq!(nodes, 1);
                bytes
            };

            assert_eq!(
                8192,
                file_proxy
                    .write(&vec![0xff as u8; 8192])
                    .await
                    .expect("FIDL call failed")
                    .map_err(Status::err_from_raw)
                    .expect("File write was successful")
            );
            file_proxy.sync().await.expect("FIDL call failed").expect("Sync failed.");
            bytes_usage = {
                let BytesAndNodes { bytes, nodes } = quota_proxy
                    .info(&QuotaId::Project(PROJECT_ID))
                    .await
                    .unwrap()
                    .expect("Fetching project info")
                    .usage
                    .expect("Expected project usage");
                assert!(bytes > bytes_usage);
                assert_eq!(nodes, 1);
                bytes
            };

            // Trim to zero. Bytes should decrease.
            file_proxy.resize(0).await.expect("FIDL call failed").expect("Resize file");
            file_proxy.sync().await.expect("FIDL call failed").expect("Sync failed.");
            {
                let BytesAndNodes { bytes, nodes } = quota_proxy
                    .info(&QuotaId::Project(PROJECT_ID))
                    .await
                    .unwrap()
                    .expect("Fetching project info")
                    .usage
                    .expect("Expected project usage");
                assert!(bytes < bytes_usage);
                assert_eq!(nodes, 1);
            };

            // Dropping node from project. Usage should go to zero.
            quota_proxy
                .clear_project_for_node(node_id)
                .await
                .expect("FIDL call failed")
                .expect("Clear failed.");
            {
                let info = quota_proxy
                    .info(&QuotaId::Project(PROJECT_ID))
                    .await
                    .unwrap()
                    .expect("Fetching project info");
                assert_eq!(info.usage, None);
            };

            volumes_directory.terminate().await;
            filesystem.close().await.expect("close filesystem failed");
        }
        device = filesystem.take_device().await;
        device.ensure_unique();
        device.reopen(false);
        let filesystem = FxFilesystem::open(device as DeviceHolder).await.unwrap();
        fsck(filesystem.clone()).await.expect("Fsck");
        fsck_volume(filesystem.as_ref(), volume_store_id, Some(Arc::new(new_insecure_crypt())))
            .await
            .expect("Fsck volume");
        filesystem.close().await.expect("close filesystem failed");
    }

    #[fuchsia::test]
    async fn test_project_node_inheritance() {
        const BYTES_LIMIT: u64 = 123456;
        const NODES_LIMIT: u64 = 4321;
        const VOLUME_NAME: &str = "A";
        const DIR_NAME: &str = "B";
        const SUBDIR_NAME: &str = "C";
        const FILE_NAME: &str = "D";
        const PROJECT_ID: u64 = 42;
        let volume_store_id;
        let mut device = DeviceHolder::new(FakeDevice::new(8192, 512));
        let filesystem = FxFilesystem::new_empty(device).await.unwrap();
        {
            let page_fault_counter =
                Arc::new(PageFaultCounter::new().expect("Failed to create PageFaultCounter"));
            let volumes_directory = VolumesDirectory::new(
                root_volume(filesystem.clone()).await.unwrap(),
                Weak::new(),
                None,
                page_fault_counter,
                MemoryPressureConfig::default(),
            )
            .await
            .unwrap();

            let volume_and_root = volumes_directory
                .create_and_mount_volume(
                    VOLUME_NAME,
                    Some(Arc::new(new_insecure_crypt())),
                    false,
                    CreateOptions::default(),
                )
                .await
                .expect("create unencrypted volume failed");
            volume_store_id = volume_and_root.volume().store().store_object_id();

            let (volume_dir_proxy, dir_server_end) =
                fidl::endpoints::create_proxy::<fio::DirectoryMarker>();
            volumes_directory
                .serve_volume(&volume_and_root, dir_server_end, false)
                .expect("serve_volume failed");

            let quota_proxy = connect_to_protocol_at_dir_svc::<QuotaMarker>(&volume_dir_proxy)
                .expect("Unable to connect to quota service");

            quota_proxy
                .set_limit(&QuotaId::Project(PROJECT_ID), BYTES_LIMIT, NODES_LIMIT)
                .await
                .unwrap()
                .expect("To set limits");

            let dir_proxy = {
                let (root_proxy, root_server_end) =
                    fidl::endpoints::create_proxy::<fio::DirectoryMarker>();
                volume_dir_proxy
                    .open(
                        "root",
                        fio::PERM_READABLE | fio::PERM_WRITABLE,
                        &Default::default(),
                        root_server_end.into_channel(),
                    )
                    .expect("Failed to open volume root");

                open_dir_checked(
                    &root_proxy,
                    DIR_NAME,
                    fio::Flags::FLAG_MAYBE_CREATE
                        | fio::PERM_READABLE
                        | fio::PERM_WRITABLE
                        | fio::Flags::PROTOCOL_DIRECTORY,
                    Default::default(),
                )
                .await
            };
            {
                let (_, immutable_attributes) =
                    dir_proxy.get_attributes(fio::NodeAttributesQuery::ID).await.unwrap().unwrap();
                let node_id = immutable_attributes.id.unwrap();

                quota_proxy
                    .set_project_for_node(node_id, PROJECT_ID)
                    .await
                    .unwrap()
                    .expect("Setting project on node");
            }

            let subdir_proxy = open_dir_checked(
                &dir_proxy,
                SUBDIR_NAME,
                fio::Flags::FLAG_MAYBE_CREATE
                    | fio::PERM_READABLE
                    | fio::PERM_WRITABLE
                    | fio::Flags::PROTOCOL_DIRECTORY,
                Default::default(),
            )
            .await;
            {
                let (_, immutable_attributes) = subdir_proxy
                    .get_attributes(fio::NodeAttributesQuery::ID)
                    .await
                    .unwrap()
                    .unwrap();
                let node_id = immutable_attributes.id.unwrap();

                assert_eq!(
                    quota_proxy
                        .get_project_for_node(node_id)
                        .await
                        .unwrap()
                        .expect("Setting project on node"),
                    PROJECT_ID
                );
            }

            let file_proxy = open_file_checked(
                &subdir_proxy,
                FILE_NAME,
                fio::Flags::FLAG_MAYBE_CREATE | fio::PERM_READABLE | fio::PERM_WRITABLE,
                &Default::default(),
            )
            .await;
            {
                let (_, immutable_attributes) =
                    file_proxy.get_attributes(fio::NodeAttributesQuery::ID).await.unwrap().unwrap();
                let node_id = immutable_attributes.id.unwrap();

                assert_eq!(
                    quota_proxy
                        .get_project_for_node(node_id)
                        .await
                        .unwrap()
                        .expect("Setting project on node"),
                    PROJECT_ID
                );
            }

            // An unnamed temporary file is created slightly differently to a regular file object.
            // Just in case, check that it inherits project ID as well.
            let tmpfile_proxy = open_file_checked(
                &subdir_proxy,
                ".",
                fio::Flags::PROTOCOL_FILE
                    | fio::Flags::FLAG_CREATE_AS_UNNAMED_TEMPORARY
                    | fio::PERM_READABLE,
                &fio::Options::default(),
            )
            .await;
            {
                let (_, immutable_attributes) = tmpfile_proxy
                    .get_attributes(fio::NodeAttributesQuery::ID)
                    .await
                    .unwrap()
                    .unwrap();
                let node_id: u64 = immutable_attributes.id.unwrap();
                assert_eq!(
                    quota_proxy
                        .get_project_for_node(node_id)
                        .await
                        .unwrap()
                        .expect("Setting project on node"),
                    PROJECT_ID
                );
            }

            let BytesAndNodes { nodes, .. } = quota_proxy
                .info(&QuotaId::Project(PROJECT_ID))
                .await
                .unwrap()
                .expect("Fetching project info")
                .usage
                .expect("Expected project usage");
            assert_eq!(nodes, 4);

            // Closing the unnamed temporary file queues it to be reaped in the graveyard; flush
            // the graveyard before unmounting so we verify project usage and fsck after reaping.
            file::close(tmpfile_proxy).await.expect("close tmpfile failed");
            filesystem.graveyard().flush().await;
            let BytesAndNodes { nodes, .. } = quota_proxy
                .info(&QuotaId::Project(PROJECT_ID))
                .await
                .unwrap()
                .expect("Fetching project info")
                .usage
                .expect("Expected project usage");
            assert_eq!(nodes, 3);

            volumes_directory.terminate().await;
            filesystem.close().await.expect("close filesystem failed");
        }
        device = filesystem.take_device().await;
        device.ensure_unique();
        device.reopen(false);
        let filesystem = FxFilesystem::open(device as DeviceHolder).await.unwrap();
        let options = FsckOptions { fail_on_warning: true, ..Default::default() };
        fsck_with_options(filesystem.clone(), &options).await.expect("Fsck");
        fsck_volume_with_options(
            filesystem.as_ref(),
            &options,
            volume_store_id,
            Some(Arc::new(new_insecure_crypt())),
        )
        .await
        .expect("Fsck volume");
        filesystem.close().await.expect("close filesystem failed");
    }

    #[fuchsia::test]
    async fn test_project_listing() {
        const VOLUME_NAME: &str = "A";
        const FILE_NAME: &str = "B";
        const NON_ZERO_PROJECT_ID: u64 = 3;
        let mut device = DeviceHolder::new(FakeDevice::new(8192, 512));
        let volume_store_id;
        let filesystem = FxFilesystem::new_empty(device).await.unwrap();
        {
            let page_fault_counter =
                Arc::new(PageFaultCounter::new().expect("Failed to create PageFaultCounter"));
            let volumes_directory = VolumesDirectory::new(
                root_volume(filesystem.clone()).await.unwrap(),
                Weak::new(),
                None,
                page_fault_counter,
                MemoryPressureConfig::default(),
            )
            .await
            .unwrap();
            let volume_and_root = volumes_directory
                .create_and_mount_volume(VOLUME_NAME, None, false, CreateOptions::default())
                .await
                .expect("create unencrypted volume failed");
            volume_store_id = volume_and_root.volume().store().store_object_id();

            let (volume_dir_proxy, dir_server_end) =
                fidl::endpoints::create_proxy::<fio::DirectoryMarker>();
            volumes_directory
                .serve_volume(&volume_and_root, dir_server_end, false)
                .expect("serve_volume failed");
            let quota_proxy = connect_to_protocol_at_dir_svc::<QuotaMarker>(&volume_dir_proxy)
                .expect("Unable to connect to quota service");
            // This is just to ensure that the small numbers below can be used for this test.
            assert!(FxVolume::MAX_QUOTA_ENTRIES >= 4);
            // Create a bunch of entries. 3 more than the limit to ensure pagination.
            let num_entries = u64::try_from(FxVolume::MAX_QUOTA_ENTRIES + 3).unwrap();
            for project_id in 1..=num_entries {
                quota_proxy
                    .set_limit(&QuotaId::Project(project_id), 1, 1)
                    .await
                    .unwrap()
                    .expect("To set limits");
            }

            // Add one usage entry to be interspersed with the limit entries. Verifies that the
            // iterator will progress past it with no effect.
            let file_proxy = {
                let (root_proxy, root_server_end) =
                    fidl::endpoints::create_proxy::<fio::DirectoryMarker>();
                volume_dir_proxy
                    .open(
                        "root",
                        fio::PERM_READABLE | fio::PERM_WRITABLE,
                        &Default::default(),
                        root_server_end.into_channel(),
                    )
                    .expect("Failed to open volume root");

                open_file_checked(
                    &root_proxy,
                    FILE_NAME,
                    fio::Flags::FLAG_MAYBE_CREATE | fio::PERM_READABLE | fio::PERM_WRITABLE,
                    &Default::default(),
                )
                .await
            };
            let (_, immutable_attributes) =
                file_proxy.get_attributes(fio::NodeAttributesQuery::ID).await.unwrap().unwrap();
            let node_id = immutable_attributes.id.unwrap();
            quota_proxy
                .set_project_for_node(node_id, NON_ZERO_PROJECT_ID)
                .await
                .unwrap()
                .expect("Setting project on node");
            {
                let BytesAndNodes { nodes, .. } = quota_proxy
                    .info(&QuotaId::Project(NON_ZERO_PROJECT_ID))
                    .await
                    .unwrap()
                    .expect("Fetching project info")
                    .usage
                    .expect("Expected project usage");
                assert_eq!(nodes, 1);
            }

            // If this `unwrap()` fails, it is likely the MAX_QUOTA_ENTRIES is too large for fidl.
            let (mut entries, mut next_token) = quota_proxy
                .list(QuotaType::Project, None)
                .await
                .unwrap()
                .expect("To get project listing");
            assert_eq!(entries.len(), FxVolume::MAX_QUOTA_ENTRIES);
            assert!(next_token.is_some());
            assert!(entries.contains(&1));
            assert!(entries.contains(&3));
            assert!(!entries.contains(&num_entries));
            // Page two should have a small set at the end.
            (entries, next_token) = quota_proxy
                .list(QuotaType::Project, next_token.as_deref())
                .await
                .unwrap()
                .expect("To get project listing");
            assert_eq!(entries.len(), 3);
            assert!(next_token.is_none());
            assert!(entries.contains(&num_entries));
            assert!(!entries.contains(&1));
            assert!(!entries.contains(&3));
            // Delete a couple and list all again, but one has usage still.
            quota_proxy.clear(&QuotaId::Project(1)).await.unwrap().expect("Clear project");
            quota_proxy.clear(&QuotaId::Project(3)).await.unwrap().expect("Clear project");
            (entries, next_token) = quota_proxy
                .list(QuotaType::Project, None)
                .await
                .unwrap()
                .expect("To get project listing");
            assert_eq!(entries.len(), FxVolume::MAX_QUOTA_ENTRIES);
            assert!(next_token.is_some());
            assert!(!entries.contains(&num_entries));
            assert!(!entries.contains(&1));
            assert!(entries.contains(&3));
            (entries, next_token) = quota_proxy
                .list(QuotaType::Project, next_token.as_deref())
                .await
                .unwrap()
                .expect("To get project listing");
            assert_eq!(entries.len(), 2);
            assert!(next_token.is_none());
            assert!(entries.contains(&num_entries));
            // Delete two more to hit the edge case.
            quota_proxy.clear(&QuotaId::Project(2)).await.unwrap().expect("Clear project");
            quota_proxy.clear(&QuotaId::Project(4)).await.unwrap().expect("Clear project");
            (entries, next_token) = quota_proxy
                .list(QuotaType::Project, None)
                .await
                .unwrap()
                .expect("To get project listing");
            assert_eq!(entries.len(), FxVolume::MAX_QUOTA_ENTRIES);
            assert!(next_token.is_none());
            assert!(entries.contains(&num_entries));
            volumes_directory.terminate().await;
            filesystem.close().await.expect("close filesystem failed");
        }
        device = filesystem.take_device().await;
        device.ensure_unique();
        device.reopen(false);
        let filesystem = FxFilesystem::open(device as DeviceHolder).await.unwrap();
        fsck(filesystem.clone()).await.expect("Fsck");
        fsck_volume(filesystem.as_ref(), volume_store_id, None).await.expect("Fsck volume");
        filesystem.close().await.expect("close filesystem failed");
    }

    #[fuchsia::test]
    async fn test_quota_unsupported_skeletons() {
        let device = DeviceHolder::new(FakeDevice::new(8192, 512));
        let filesystem = FxFilesystem::new_empty(device).await.unwrap();
        let page_fault_counter =
            Arc::new(PageFaultCounter::new().expect("Failed to create PageFaultCounter"));
        let volumes_directory = VolumesDirectory::new(
            root_volume(filesystem.clone()).await.unwrap(),
            Weak::new(),
            None,
            page_fault_counter,
            MemoryPressureConfig::default(),
        )
        .await
        .unwrap();
        let volume_and_root = volumes_directory
            .create_and_mount_volume("A", None, false, CreateOptions::default())
            .await
            .expect("create volume failed");

        let (volume_dir_proxy, dir_server_end) =
            fidl::endpoints::create_proxy::<fio::DirectoryMarker>();
        volumes_directory
            .serve_volume(&volume_and_root, dir_server_end, false)
            .expect("serve_volume failed");
        let quota_proxy = connect_to_protocol_at_dir_svc::<QuotaMarker>(&volume_dir_proxy)
            .expect("Unable to connect to quota service");

        for id in [QuotaId::User(1000), QuotaId::Group(1000)] {
            assert_eq!(
                quota_proxy.set_limit(&id, 1024, 10).await.unwrap().unwrap_err(),
                Status::NOT_SUPPORTED.into_raw()
            );
            assert_eq!(
                quota_proxy.clear(&id).await.unwrap().unwrap_err(),
                Status::NOT_SUPPORTED.into_raw()
            );
            assert_eq!(
                quota_proxy.info(&id).await.unwrap().unwrap_err(),
                Status::NOT_SUPPORTED.into_raw()
            );
        }

        for quota_type in [QuotaType::User, QuotaType::Group] {
            assert_eq!(
                quota_proxy.list(quota_type, None).await.unwrap().unwrap_err(),
                Status::NOT_SUPPORTED.into_raw()
            );
        }

        volumes_directory.terminate().await;
        filesystem.close().await.expect("close filesystem failed");
    }

    #[fuchsia::test(threads = 10)]
    async fn test_profile_file() {
        let mut hashes = Vec::new();
        let crypt_file_id;
        let device = {
            let fixture = TestFixture::new().await;
            // Include a crypt file to access during the recording. It should not be added.
            {
                let crypt_dir = open_dir_checked(
                    fixture.root(),
                    "crypt_dir",
                    fio::Flags::FLAG_MUST_CREATE
                        | fio::PERM_WRITABLE
                        | fio::Flags::PERM_GET_ATTRIBUTES,
                    Default::default(),
                )
                .await;
                let crypt: Arc<CryptBase> = fixture.crypt().unwrap();
                crypt
                    .add_wrapping_key(WRAPPING_KEY_ID, [1; 32].into())
                    .expect("add_wrapping_key failed");
                crypt_dir
                    .update_attributes(&fio::MutableNodeAttributes {
                        encryption_policy: Some(fio::FscryptPolicy {
                            key_identifier: Some(WRAPPING_KEY_ID),
                            flags: Some(fxfs::object_store::LEGACY_FSCRYPT_FLAGS),
                            ..Default::default()
                        }),
                        ..Default::default()
                    })
                    .await
                    .expect("update_attributes wire call failed")
                    .expect("update_attributes failed");
                let crypt_file = open_file_checked(
                    &crypt_dir,
                    "crypt_file",
                    fio::Flags::FLAG_MUST_CREATE
                        | fio::PERM_WRITABLE
                        | fio::Flags::PERM_GET_ATTRIBUTES,
                    &Default::default(),
                )
                .await;
                crypt_file.write("asdf".as_bytes()).await.unwrap().expect("Writing crypt file");
                crypt_file_id = crypt_file
                    .get_attributes(fio::NodeAttributesQuery::ID)
                    .await
                    .unwrap()
                    .expect("Get id")
                    .1
                    .id
                    .expect("Reading id in response");
            }

            for i in 0..3u64 {
                let file_proxy = open_file_checked(
                    fixture.root(),
                    &i.to_string(),
                    fio::Flags::FLAG_MUST_CREATE
                        | fio::PERM_WRITABLE
                        | fio::Flags::PERM_GET_ATTRIBUTES,
                    &Default::default(),
                )
                .await;
                file_proxy.write(i.to_string().as_bytes()).await.unwrap().expect("Writing file");
                let id = file_proxy
                    .get_attributes(fio::NodeAttributesQuery::ID)
                    .await
                    .unwrap()
                    .expect("Get id")
                    .1
                    .id
                    .expect("Reading id in response");
                hashes.push((i, id));
            }
            fixture.close().await
        };
        device.ensure_unique();

        device.reopen(false);
        let mut device = {
            let fixture = TestFixture::open(
                device,
                TestFixtureOptions { format: false, ..Default::default() },
            )
            .await;
            fixture
                .volume()
                .volume()
                .record_and_replay_profile(new_profile_state(), "foo")
                .await
                .expect("Recording");

            {
                let crypt: Arc<CryptBase> = fixture.crypt().unwrap();
                crypt
                    .add_wrapping_key(WRAPPING_KEY_ID, [1; 32].into())
                    .expect("add wrapping key failed");
                let crypt_file = open_file_checked(
                    fixture.root(),
                    "crypt_dir/crypt_file",
                    fio::PERM_READABLE,
                    &Default::default(),
                )
                .await;
                crypt_file.read(1).await.unwrap().expect("Reading crypt file");
            }
            // Page in the zero offsets only to avoid readahead strangeness.
            for (i, _) in &hashes {
                let file_proxy = open_file_checked(
                    fixture.root(),
                    &i.to_string(),
                    fio::PERM_READABLE,
                    &Default::default(),
                )
                .await;
                file_proxy.read(1).await.unwrap().expect("Reading file");
            }
            fixture.volume().volume().stop_profile_tasks().await;
            fixture.close().await
        };

        // Do this multiple times to ensure that the re-recording doesn't drop anything.
        for i in 0..3 {
            device.ensure_unique();
            device.reopen(false);
            let fixture = TestFixture::open(
                device,
                TestFixtureOptions { format: false, ..Default::default() },
            )
            .await;
            {
                // Need to get the root vmo to check committed bytes.
                let volume = fixture.volume().volume().clone();
                // Ensure that nothing is paged in right now.
                {
                    let crypt_file = volume
                        .get_or_load_node(crypt_file_id, ObjectDescriptor::File, None)
                        .await
                        .expect("Opening file internally")
                        .into_any()
                        .downcast::<FxFile>()
                        .expect("Should be file");
                    assert_eq!(crypt_file.vmo().info().unwrap().populated_bytes, 0);
                }
                for (_, id) in &hashes {
                    let file = volume
                        .get_or_load_node(*id, ObjectDescriptor::File, None)
                        .await
                        .expect("Opening file internally")
                        .into_any()
                        .downcast::<FxFile>()
                        .expect("Should be file");
                    assert_eq!(file.vmo().info().unwrap().populated_bytes, 0);
                }

                fixture
                    .volume()
                    .volume()
                    .record_and_replay_profile(new_profile_state(), "foo")
                    .await
                    .expect("Replaying");

                // Move the file in flight to ensure a new version lands to be used next time.
                {
                    let store = fixture.volume().volume().store();
                    let store_id = store.store_object_id();
                    let dir = fixture.volume().volume().get_profile_directory().await.unwrap();
                    let old_file = dir.lookup("foo").await.unwrap().unwrap().0;
                    let mut transaction = store
                        .new_transaction(
                            lock_keys!(
                                LockKey::object(store_id, dir.object_id()),
                                LockKey::object(store_id, old_file),
                            ),
                            Options::default(),
                        )
                        .await
                        .unwrap();
                    replace_child(&mut transaction, Some((&dir, b"foo")), (&dir, &i.to_string()))
                        .await
                        .expect("Replace old profile.");
                    transaction.commit().await.unwrap();
                    assert!(
                        dir.lookup("foo").await.unwrap().is_none(),
                        "Old profile should be moved"
                    );
                }

                // Await all data being played back by checking that things have paged in.
                async {
                    for (_, id) in &hashes {
                        let file = volume
                            .get_or_load_node(*id, ObjectDescriptor::File, None)
                            .await
                            .expect("Opening file internally")
                            .into_any()
                            .downcast::<FxFile>()
                            .expect("Should be file");
                        while file.vmo().info().unwrap().populated_bytes == 0 {
                            fasync::Timer::new(Duration::from_millis(25)).await;
                        }
                    }
                }
                .on_timeout(std::time::Duration::from_secs(120), || {
                    panic!("Replay did not page in for all VMOs")
                })
                .await;
                // The crypt file access should not have been recorded or replayed.
                {
                    let crypt_file = volume
                        .get_or_load_node(crypt_file_id, ObjectDescriptor::File, None)
                        .await
                        .expect("Opening file internally")
                        .into_any()
                        .downcast::<FxFile>()
                        .expect("Should be file");
                    assert_eq!(crypt_file.vmo().info().unwrap().populated_bytes, 0);
                }

                // Open all the files to show that they have been used.
                for (i, _) in &hashes {
                    let _file_proxy = open_file_checked(
                        fixture.root(),
                        &i.to_string(),
                        fio::PERM_READABLE,
                        &Default::default(),
                    )
                    .await;
                }

                // Complete the recording.
                fixture.volume().volume().stop_profile_tasks().await;
            }
            device = fixture.close().await;
        }
    }

    #[fuchsia::test(threads = 10)]
    async fn test_profile_update() {
        async fn get_file(volume: &Arc<FxVolume>, id: u64) -> Arc<FxFile> {
            volume
                .get_or_load_node(id, ObjectDescriptor::File, None)
                .await
                .expect("Opening file internally")
                .into_any()
                .downcast::<FxFile>()
                .expect("Should be file")
        }

        let mut ids = Vec::new();
        let device = {
            let fixture = TestFixture::new().await;
            for i in 0..2u64 {
                let file_proxy = open_file_checked(
                    fixture.root(),
                    &i.to_string(),
                    fio::Flags::FLAG_MUST_CREATE
                        | fio::PERM_WRITABLE
                        | fio::Flags::PERM_GET_ATTRIBUTES,
                    &Default::default(),
                )
                .await;
                file_proxy.write(i.to_string().as_bytes()).await.unwrap().expect("Writing file");
                let id = file_proxy
                    .get_attributes(fio::NodeAttributesQuery::ID)
                    .await
                    .unwrap()
                    .expect("Get id")
                    .1
                    .id
                    .expect("Reading id in response");
                ids.push((i, id));
            }
            fixture.close().await
        };
        device.ensure_unique();

        device.reopen(false);
        let device = {
            let fixture = TestFixture::open(
                device,
                TestFixtureOptions { format: false, ..Default::default() },
            )
            .await;

            {
                let volume = fixture.volume().volume();
                volume
                    .record_and_replay_profile(new_profile_state(), "foo")
                    .await
                    .expect("Recording");

                let original_recorded = RECORDED.load(Ordering::Relaxed);

                // Page in the zero offsets only to avoid readahead strangeness.
                {
                    let (i, _) = &ids[0];
                    let file_proxy = open_file_checked(
                        fixture.root(),
                        &i.to_string(),
                        fio::PERM_READABLE,
                        &Default::default(),
                    )
                    .await;
                    file_proxy.read(1).await.unwrap().expect("Reading file");
                }

                // The recording happens asynchronously, so we must wait.  This is crude, but it's
                // only for testing and it's simple.
                while RECORDED.load(Ordering::Relaxed) == original_recorded {
                    fasync::Timer::new(std::time::Duration::from_millis(10)).await;
                }

                volume.stop_profile_tasks().await;
            }
            fixture.close().await
        };

        device.ensure_unique();
        device.reopen(false);
        let fixture =
            TestFixture::open(device, TestFixtureOptions { format: false, ..Default::default() })
                .await;
        {
            // Need to get the root vmo to check committed bytes.
            // Ensure that nothing is paged in right now.
            let volume = fixture.volume().volume().clone();
            for (_, id) in &ids {
                assert_eq!(get_file(&volume, *id).await.vmo().info().unwrap().populated_bytes, 0);
            }

            volume.record_and_replay_profile(new_profile_state(), "foo").await.expect("Replaying");

            // Await all data being played back by checking that things have paged in.
            async {
                let (_, id) = &ids[0];
                let file = get_file(&volume, *id).await;
                while file.vmo().info().unwrap().populated_bytes == 0 {
                    fasync::Timer::new(Duration::from_millis(25)).await;
                }
            }
            .on_timeout(std::time::Duration::from_secs(120), || {
                panic!("Replay did not page in for all VMOs")
            })
            .await;

            let original_recorded = RECORDED.load(Ordering::Relaxed);

            // Record the new profile that will overwrite it.
            {
                let (i, _) = &ids[1];
                let file_proxy = open_file_checked(
                    fixture.root(),
                    &i.to_string(),
                    fio::PERM_READABLE,
                    &Default::default(),
                )
                .await;
                file_proxy.read(1).await.unwrap().expect("Reading file");
            }

            // The recording happens asynchronously, so we must wait.  This is crude, but it's only
            // for testing and it's simple.
            while RECORDED.load(Ordering::Relaxed) == original_recorded {
                fasync::Timer::new(std::time::Duration::from_millis(10)).await;
            }

            // Complete the recording.
            volume.stop_profile_tasks().await;
        }
        let device = fixture.close().await;

        device.ensure_unique();
        device.reopen(false);
        let fixture =
            TestFixture::open(device, TestFixtureOptions { format: false, ..Default::default() })
                .await;
        {
            // Need to get the root vmo to check committed bytes.
            // Ensure that nothing is paged in right now.
            let volume = fixture.volume().volume().clone();
            for (_, id) in &ids {
                assert_eq!(get_file(&volume, *id).await.vmo().info().unwrap().populated_bytes, 0);
            }

            volume.record_and_replay_profile(new_profile_state(), "foo").await.expect("Replaying");

            // Await all data being played back by checking that things have paged in.
            async {
                let (_, id) = &ids[1];
                let file = get_file(&volume, *id).await;
                while file.vmo().info().unwrap().populated_bytes == 0 {
                    fasync::Timer::new(Duration::from_millis(25)).await;
                }
            }
            .on_timeout(std::time::Duration::from_secs(30), || {
                panic!("Replay did not page in for all VMOs")
            })
            .await;

            // Complete the recording.
            volume.stop_profile_tasks().await;

            // Verify that first file was not paged in as it should be dropped from the profile.
            {
                let (_, id) = &ids[0];
                assert_eq!(get_file(&volume, *id).await.vmo().info().unwrap().populated_bytes, 0);
            }
        }
        fixture.close().await;
    }

    #[fuchsia::test(threads = 10)]
    async fn test_unencrypted_volume() {
        let fixture = TestFixture::new_unencrypted().await;
        let root = fixture.root();

        let f = open_file_checked(
            &root,
            "foo",
            fio::Flags::FLAG_MAYBE_CREATE | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;
        close_file_checked(f).await;

        fixture.close().await;
    }

    #[fuchsia::test]
    async fn test_read_only_unencrypted_volume() {
        // Make a new Fxfs filesystem with an unencrypted volume named "vol".
        let fs = {
            let device = fxfs::filesystem::mkfs_with_volume(
                DeviceHolder::new(FakeDevice::new(8192, 512)),
                "vol",
                None,
            )
            .await
            .unwrap();
            // Re-open the device as read-only and mount the filesystem as read-only.
            device.reopen(true);
            FxFilesystemBuilder::new().read_only(true).open(device).await.unwrap()
        };
        // Ensure we can access the volume and gracefully terminate any tasks.
        {
            let root_volume = root_volume(fs.clone()).await.unwrap();
            let store = root_volume.volume("vol", StoreOptions::default()).await.unwrap();
            let unique_id = store.store_object_id();
            let page_fault_counter =
                Arc::new(PageFaultCounter::new().expect("Failed to create PageFaultCounter"));
            let volume = FxVolume::new(
                Weak::new(),
                store,
                unique_id,
                "vol".to_owned(),
                page_fault_counter,
                MemoryPressureConfig::default(),
            )
            .unwrap();
            volume.terminate().await;
        }
        // Close the filesystem, and make sure we don't have any dangling references.
        fs.close().await.unwrap();
        let device = fs.take_device().await;
        device.ensure_unique();
    }

    #[fuchsia::test]
    async fn test_read_only_encrypted_volume() {
        let crypt: Arc<CryptBase> = Arc::new(new_insecure_crypt());
        // Make a new Fxfs filesystem with an encrypted volume named "vol".
        let fs = {
            let device = fxfs::filesystem::mkfs_with_volume(
                DeviceHolder::new(FakeDevice::new(8192, 512)),
                "vol",
                Some(crypt.clone()),
            )
            .await
            .unwrap();
            // Re-open the device as read-only and mount the filesystem as read-only.
            device.reopen(true);
            FxFilesystemBuilder::new().read_only(true).open(device).await.unwrap()
        };
        // Ensure we can access the volume and gracefully terminate any tasks.
        {
            let root_volume = root_volume(fs.clone()).await.unwrap();
            let store = root_volume
                .volume("vol", StoreOptions { crypt: Some(crypt), ..StoreOptions::default() })
                .await
                .unwrap();
            let unique_id = store.store_object_id();
            let page_fault_counter =
                Arc::new(PageFaultCounter::new().expect("Failed to create PageFaultCounter"));
            let volume = FxVolume::new(
                Weak::new(),
                store,
                unique_id,
                "vol".to_owned(),
                page_fault_counter,
                MemoryPressureConfig::default(),
            )
            .unwrap();
            volume.terminate().await;
        }
        // Close the filesystem, and make sure we don't have any dangling references.
        fs.close().await.unwrap();
        let device = fs.take_device().await;
        device.ensure_unique();
    }

    #[fuchsia::test(threads = 10)]
    async fn test_shutdown_with_concurrent_get_backing_memory() {
        const NUM_FILES: usize = 8;
        const ITERATIONS: usize = 20;

        for iter in 0..ITERATIONS {
            let fixture = TestFixture::new_unencrypted().await;
            let (ready_tx, ready_rx) = async_channel::bounded(NUM_FILES);
            let mut tasks = Vec::with_capacity(NUM_FILES);
            for i in 0..NUM_FILES {
                let file = open_file_checked(
                    fixture.root(),
                    &format!("file_{i}"),
                    fio::Flags::FLAG_MAYBE_CREATE | fio::PERM_READABLE | fio::PERM_WRITABLE,
                    &Default::default(),
                )
                .await;
                let ready_tx = ready_tx.clone();
                let flags = fio::VmoFlags::READ
                    | if i % 2 == 0 {
                        fio::VmoFlags::empty()
                    } else {
                        fio::VmoFlags::PRIVATE_CLONE
                    };
                tasks.push(fasync::Task::spawn(async move {
                    let mut signaled = false;
                    loop {
                        match file.get_backing_memory(flags).await {
                            Ok(res) => drop(res.expect("get_backing_memory failed")),
                            Err(err) if err.is_closed() => break,
                            Err(err) => panic!("unexpected FIDL error: {err:?}"),
                        }
                        if !signaled {
                            signaled = true;
                            let _ = ready_tx.send(()).await;
                        }
                    }
                }));
            }
            drop(ready_tx);
            for _ in 0..NUM_FILES {
                ready_rx.recv().await.unwrap();
            }
            fixture
                .close()
                .on_timeout(Duration::from_secs(30), || {
                    panic!("TestFixture::close timed out on iter {iter} (leaked FxVolume ref)")
                })
                .await;
            join_all(tasks).await;
        }
    }

    #[fuchsia::test(threads = 4)]
    async fn test_dirty_ceiling_backpressure_blocks_until_flush_completes() {
        let fixture = TestFixture::new().await;
        let page_size = zx::system_get_page_size() as u64;
        {
            let volume = fixture.volume().volume().clone();
            // Inject an 8-page hard limit (4-page soft limit) so writes cross the soft limit,
            // wake the background flusher, and then block at the hard limit while the flush is
            // paused.
            volume.set_dirty_bytes_limit_for_test(page_size * 8);
            volume.start_background_task(MemoryPressureConfig::default(), None);
        }

        let root = fixture.root();
        let file = open_file_checked(
            root,
            "stream",
            fio::PERM_READABLE | fio::PERM_WRITABLE | fio::Flags::FLAG_MAYBE_CREATE,
            &Default::default(),
        )
        .await;
        let vmo = file
            .get_backing_memory(
                fio::VmoFlags::READ | fio::VmoFlags::WRITE | fio::VmoFlags::SHARED_BUFFER,
            )
            .await
            .expect("FIDL call failed")
            .map_err(zx::Status::err_from_raw)
            .expect("get_backing_memory failed");

        file.resize(page_size * 16)
            .await
            .expect("FIDL call failed")
            .map_err(zx::Status::err_from_raw)
            .expect("resize failed");

        // Pause the first background flush inside `CALLBACK_BEFORE_RANGE_COLLECTION` so we can
        // deterministically assert that a write past the hard ceiling blocks until the flush is
        // released.
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let release_rx = std::sync::Mutex::new(release_rx);
        let paused_once = AtomicBool::new(false);
        let _cb_guard = CALLBACK_BEFORE_RANGE_COLLECTION.set(move || {
            if !paused_once.swap(true, Ordering::AcqRel) {
                let _ = entered_tx.send(());
                let _ = release_rx.lock().unwrap().recv();
            }
        });

        // Write 4 pages to cross the soft limit and trigger the background flush.
        let vmo_for_first = vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
        let first_buf = vec![0xab; (page_size * 4) as usize];
        unblock(move || vmo_for_first.write(&first_buf, 0).expect("initial vmo write failed"))
            .await;

        // Wait until the background flusher has entered `flush_locked` and paused.
        unblock(move || entered_rx.recv_timeout(Duration::from_secs(5)))
            .await
            .expect("background flusher did not wake at soft limit");

        // Write 4 more pages to reach the 8-page hard ceiling while the flush is paused (passes
        // because current dirty is 4 pages < hard and the file is below FLUSH_BATCH_SIZE).
        let vmo_for_fill = vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
        let fill_buf = vec![0xbc; (page_size * 4) as usize];
        unblock(move || {
            vmo_for_fill.write(&fill_buf, page_size * 4).expect("hard-ceiling fill write failed")
        })
        .await;

        // Now write 4 more pages while current dirty is at the 8-page hard limit and confirm the
        // writer stays blocked while the flush is paused.
        let write_done = Arc::new(AtomicBool::new(false));
        let write_done_clone = write_done.clone();
        let vmo_for_gated = vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
        let gated_buf = vec![0xcd; (page_size * 4) as usize];
        let gated_task = fasync::Task::spawn(async move {
            unblock(move || {
                vmo_for_gated.write(&gated_buf, page_size * 8).expect("gated vmo write failed")
            })
            .await;
            write_done_clone.store(true, Ordering::Release);
        });

        fasync::Timer::new(Duration::from_millis(100)).await;
        assert!(
            !write_done.load(Ordering::Acquire),
            "write past hard ceiling must block while background flush is paused"
        );

        // Release the paused background flush; the gated write must now complete promptly.
        release_tx.send(()).expect("failed to release paused flush");
        gated_task
            .on_timeout(Duration::from_secs(5), || {
                panic!("gated write did not unblock after background flush completed")
            })
            .await;
        assert!(write_done.load(Ordering::Acquire));

        drop(_cb_guard);
        file.sync()
            .await
            .expect("FIDL call failed")
            .map_err(zx::Status::err_from_raw)
            .expect("sync failed");
        drop(vmo);
        close_file_checked(file).await;
        fixture.close().await;
    }

    #[fuchsia::test]
    async fn test_dirty_ceiling_soft_limit_heavy_writer() {
        let fixture = TestFixture::new().await;
        let page_size = zx::system_get_page_size() as u64;
        let (heavy_tx, mut heavy_rx) = oneshot::channel();
        let (light_tx, mut light_rx) = oneshot::channel();
        {
            let volume = fixture.volume().volume().clone();
            // Hard = 16 pages, soft = 8 pages, no background task.
            volume.set_dirty_bytes_limit_for_test(page_size * 16);

            // Seed 8 dirty pages (at soft = 8 pages, below hard = 16 pages).
            volume.clone().report_pager_dirty(page_size * 8, || {});

            // A light writer (file_dirty < FLUSH_BATCH_SIZE) must pass immediately.
            volume.clone().report_pager_dirty_with_backpressure(
                page_size,
                move || page_size,
                false,
                move || {
                    let _ = light_tx.send(());
                },
            );
            assert!(
                light_rx.try_recv().expect("light_tx dropped").is_some(),
                "light writer below heavy threshold should not be gated between soft and hard"
            );

            // A heavy writer (file_dirty >= FLUSH_BATCH_SIZE) must park at soft (current = 9).
            volume.clone().report_pager_dirty_with_backpressure(
                page_size,
                move || FLUSH_BATCH_SIZE,
                false,
                move || {
                    let _ = heavy_tx.send(());
                },
            );
            // Yield so the spawned waiter polls, registers its listener, and stays parked.
            fasync::Timer::new(Duration::from_millis(50)).await;
            assert!(
                heavy_rx.try_recv().expect("heavy_tx dropped").is_none(),
                "heavy writer should be gated at the soft ceiling"
            );

            // Cleaning 2 pages drops current_dirty from 9 to 7 (non-zero, below soft = 8),
            // exercising the actual `< soft` transition rather than the `current_dirty == 0` path.
            volume.report_pager_clean(page_size * 2);
            heavy_rx
                .on_timeout(Duration::from_secs(2), || {
                    panic!("heavy writer did not unblock after dirty bytes dropped below soft")
                })
                .await
                .expect("heavy writer callback dropped");

            // Clean remaining dirty bytes (7 + 1 from heavy writer) so fixture teardown starts
            // clean.
            volume.report_pager_clean(page_size * 8);
        }
        fixture.close().await;
    }

    #[fuchsia::test]
    async fn test_dirty_ceiling_raising_limit_wakes_waiter() {
        let fixture = TestFixture::new().await;
        let page_size = zx::system_get_page_size() as u64;
        let (done_tx, mut done_rx) = oneshot::channel();
        {
            let volume = fixture.volume().volume().clone();
            // Seed 4 dirty pages at the 4-page hard limit with no background task running.
            volume.set_dirty_bytes_limit_for_test(page_size * 4);
            volume.clone().report_pager_dirty(page_size * 4, || {});

            volume.clone().report_pager_dirty_with_backpressure(
                page_size,
                || 0,
                false,
                move || {
                    let _ = done_tx.send(());
                },
            );
            // Yield so the spawned waiter polls, registers its listener, and stays parked before
            // the limit is raised.
            fasync::Timer::new(Duration::from_millis(50)).await;
            assert!(
                done_rx.try_recv().expect("done_tx dropped").is_none(),
                "writer should park at the hard ceiling"
            );

            // Raising the limit (e.g. memory pressure dropping from Warning to Normal) must wake
            // the parked writer immediately.
            BackgroundFlushTarget::set_dirty_bytes_limit(&*volume, page_size * 16);
            done_rx
                .on_timeout(Duration::from_secs(2), || {
                    panic!("parked writer did not unblock when dirty_bytes_limit was raised")
                })
                .await
                .expect("writer callback dropped");

            volume.report_pager_clean(page_size * 5);
        }
        fixture.close().await;
    }

    #[fuchsia::test]
    async fn test_dirty_ceiling_timeout_proceeds() {
        let fixture = TestFixture::new().await;
        let page_size = zx::system_get_page_size() as u64;
        let (done_tx, mut done_rx) = oneshot::channel();
        {
            let volume = fixture.volume().volume().clone();
            volume.set_dirty_bytes_limit_for_test(page_size);
            volume.set_ceiling_wait_timeout_for_test(Duration::from_millis(50));
            // Seed 1 dirty page so the ceiling is active with no background task running.
            volume.clone().report_pager_dirty(page_size, || {});
            let volume_for_callback = volume.clone();
            volume.clone().report_pager_dirty_with_backpressure(
                page_size,
                || 0,
                false,
                move || {
                    volume_for_callback.report_pager_clean(page_size);
                    let _ = done_tx.send(());
                },
            );
            // Immediately after submission, the callback must be parked (not fired synchronously).
            assert!(
                done_rx.try_recv().expect("done_tx dropped").is_none(),
                "callback should park before timeout elapses"
            );
            // After the 50 ms timeout, the safety bound must let it proceed.
            done_rx
                .on_timeout(Duration::from_secs(2), || {
                    panic!("parked dirty callback did not proceed after ceiling timeout")
                })
                .await
                .expect("done_tx dropped");
            volume.report_pager_clean(page_size);
        }
        fixture.close().await;
    }

    #[fuchsia::test]
    async fn test_dirty_ceiling_unblocks_on_terminate() {
        let fixture = TestFixture::new().await;
        let page_size = zx::system_get_page_size() as u64;
        let (done_tx, mut done_rx) = oneshot::channel();
        {
            let volume = fixture.volume().volume().clone();
            // Seed 1 dirty page at the hard limit with no background task so a parked dirty
            // callback relies on volume shutdown to exit the wait loop promptly (well below the
            // 10 s timeout).
            volume.set_dirty_bytes_limit_for_test(page_size);
            volume.clone().report_pager_dirty(page_size, || {});
            let volume_for_callback = volume.clone();
            volume.report_pager_dirty_with_backpressure(
                page_size,
                || 0,
                false,
                move || {
                    volume_for_callback.report_pager_clean(page_size * 2);
                    let _ = done_tx.send(());
                },
            );
            assert!(
                done_rx.try_recv().expect("done_tx dropped").is_none(),
                "dirty callback must be parked before volume terminate"
            );
        }
        fixture
            .close()
            .on_timeout(Duration::from_secs(2), || {
                panic!("volume terminate stalled waiting on parked dirty callback")
            })
            .await;
        done_rx.await.expect("parked dirty callback must still fire on terminate");
    }

    #[fuchsia::test(threads = 4)]
    async fn test_truncate_under_hard_dirty_ceiling_does_not_deadlock() {
        let fixture = TestFixture::new().await;
        let page_size = zx::system_get_page_size() as u64;
        let root = fixture.root();
        let file = open_file_checked(
            root,
            "trunc_file",
            fio::PERM_READABLE | fio::PERM_WRITABLE | fio::Flags::FLAG_MAYBE_CREATE,
            &Default::default(),
        )
        .await;
        let vmo = file
            .get_backing_memory(
                fio::VmoFlags::READ | fio::VmoFlags::WRITE | fio::VmoFlags::SHARED_BUFFER,
            )
            .await
            .expect("FIDL call failed")
            .map_err(zx::Status::err_from_raw)
            .expect("get_backing_memory failed");

        file.resize(page_size * 8)
            .await
            .expect("FIDL call failed")
            .map_err(zx::Status::err_from_raw)
            .expect("initial resize failed");

        // Write and sync so page 3 is clean on disk; truncating mid-page will then force the
        // kernel to send a re-entrant DIRTY request while `truncate_guard` is held.
        let vmo_write = vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
        let buf = vec![0x5a; (page_size * 6) as usize];
        unblock(move || vmo_write.write(&buf, 0).expect("vmo write failed")).await;
        file.sync()
            .await
            .expect("FIDL call failed")
            .map_err(zx::Status::err_from_raw)
            .expect("sync failed");

        // Saturate the hard ceiling with no background task running so any non-bypassed dirty
        // request would park for the full 10 s safety timeout.
        let volume = fixture.volume().volume().clone();
        volume.set_dirty_bytes_limit_for_test(page_size * 4);
        volume.clone().report_pager_dirty(page_size * 4, || {});

        file.resize(page_size * 3 + 123)
            .on_timeout(Duration::from_secs(3), || {
                panic!("truncate stalled on dirty-byte ceiling instead of bypassing")
            })
            .await
            .expect("FIDL call failed")
            .map_err(zx::Status::err_from_raw)
            .expect("truncate failed");

        volume.report_pager_clean(page_size * 4);
        drop(volume);
        drop(vmo);
        close_file_checked(file).await;
        fixture.close().await;
    }

    #[fuchsia::test(threads = 4)]
    async fn test_memory_pressure_transition_triggers_dirty_writeback() {
        let fixture = TestFixture::new().await;
        let page_size = zx::system_get_page_size() as u64;
        {
            let volume = fixture.volume().volume().clone();
            // Normal soft limit = 8 pages, Warning soft limit = 4 pages. Long periodic periods
            // ensure only the dirty-ceiling transition can trigger writeback.
            let config = MemoryPressureConfig {
                mem_normal: MemoryPressureLevelConfig {
                    background_task_period: Duration::from_secs(60),
                    dirty_bytes_limit: page_size * 16,
                    ..Default::default()
                },
                mem_warning: MemoryPressureLevelConfig {
                    background_task_period: Duration::from_secs(60),
                    dirty_bytes_limit: page_size * 8,
                    ..Default::default()
                },
                mem_critical: MemoryPressureLevelConfig {
                    background_task_period: Duration::from_secs(60),
                    dirty_bytes_limit: page_size * 4,
                    ..Default::default()
                },
            };
            volume.set_dirty_bytes_limit_for_test(config.mem_normal.dirty_bytes_limit);
            volume.start_background_task(
                config,
                fixture.volumes_directory().memory_pressure_monitor(),
            );
        }

        let root = fixture.root();
        let file = open_file_checked(
            root,
            "pressure_stream",
            fio::PERM_READABLE | fio::PERM_WRITABLE | fio::Flags::FLAG_MAYBE_CREATE,
            &Default::default(),
        )
        .await;
        let vmo = file
            .get_backing_memory(
                fio::VmoFlags::READ | fio::VmoFlags::WRITE | fio::VmoFlags::SHARED_BUFFER,
            )
            .await
            .expect("FIDL call failed")
            .map_err(zx::Status::err_from_raw)
            .expect("get_backing_memory failed");

        file.resize(page_size * 8)
            .await
            .expect("FIDL call failed")
            .map_err(zx::Status::err_from_raw)
            .expect("resize failed");

        let (flushed_tx, flushed_rx) = mpsc::channel();
        let notified_once = AtomicBool::new(false);
        let _cb_guard = CALLBACK_BEFORE_RANGE_COLLECTION.set(move || {
            if !notified_once.swap(true, Ordering::AcqRel) {
                let _ = flushed_tx.send(());
            }
        });

        // Dirty 4 pages: below Normal soft limit (8 pages), at Warning soft limit (4 pages).
        let vmo_write = vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
        let buf = vec![0xcd; (page_size * 4) as usize];
        unblock(move || vmo_write.write(&buf, 0).expect("vmo write failed")).await;

        fixture
            .memory_pressure_proxy()
            .on_level_changed(MemoryPressureLevel::Warning)
            .await
            .expect("Failed to send memory pressure level change");

        unblock(move || flushed_rx.recv_timeout(Duration::from_secs(5)))
            .await
            .expect("Warning transition did not lower dirty limit and wake background flusher");

        drop(_cb_guard);
        drop(vmo);
        close_file_checked(file).await;
        fixture.close().await;
    }
}
