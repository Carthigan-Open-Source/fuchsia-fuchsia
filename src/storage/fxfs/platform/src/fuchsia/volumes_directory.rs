// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::fuchsia::component::{FsckInspect, map_to_raw_status};
use crate::fuchsia::crash_report::{FsckCrashReporter, FsckIssueCollector, FsckScope};
use crate::fuchsia::directory::FxDirectory;
use crate::fuchsia::errors::map_to_status;
use crate::fuchsia::fxblob::BlobDirectory;
use crate::fuchsia::memory_pressure::{MemoryPressureLevel, MemoryPressureMonitor};
use crate::fuchsia::profile::new_profile_state;
use crate::fuchsia::remote_volume::{REMOTE_VOLUME_SUPPORT_MINIMUM_VERSION, UnmountFn};
use crate::fuchsia::volume::{FxVolume, FxVolumeAndRoot, MemoryPressureConfig, RootDir};
use crate::fuchsia::{FxRemoteVolume, RemoteCrypt};
use anyhow::{Context, Error, anyhow, ensure};
use event_listener::{Event, EventListener};
use fidl::endpoints::{DiscoverableProtocolMarker, ServerEnd};
use fidl_fuchsia_fs::{AdminMarker, AdminRequest, AdminRequestStream};
use fidl_fuchsia_fs_startup::{
    CheckOptions, CreateOptions, MountOptions, VolumeRequest, VolumeRequestStream,
};
use fidl_fuchsia_fxfs::{
    self as ffxfs, DebugMarker, DebugRequest, DebugRequestStream, FileBackedVolumeProviderMarker,
    ProfileManagerRequest, QuotaMarker,
};
use fidl_fuchsia_io as fio;
use fs_inspect::{FsInspectTree, FsInspectVolume};
use fuchsia_async as fasync;
use fuchsia_sync::Mutex;
use futures::stream::FuturesUnordered;
use futures::{StreamExt, TryStreamExt};
use fxfs::errors::FxfsError;
use fxfs::filesystem::{FlushReason, ForceMajor, FxFilesystem};
use fxfs::fsck;
use fxfs::future_with_guard::FutureWithGuard;
use fxfs::log::*;
use fxfs::object_store::transaction::{LockKey, Options, ReservationOptions, lock_keys};
use fxfs::object_store::volume::RootVolume;
use fxfs::object_store::{
    Directory, NewChildStoreOptions, ObjectDescriptor, ObjectStore, StoreOptions,
};
use fxfs_crypto::Crypt;
use fxfs_trace::{TraceFutureExt, trace_future_args};
use refaults_vmo::PageFaultCounter;
use rustc_hash::FxHashMap as HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use vfs::directory::entry_container::MutableDirectory;
use vfs::directory::helper::DirectlyMutable;
use vfs::execution_scope::ExecutionScope;
const MEBIBYTE: u64 = 1024 * 1024;

struct ProfileState {
    task: fasync::Task<()>,
    profile_name: String,
    all_volumes: bool,
}

/// VolumesDirectory is a special pseudo-directory used to enumerate and operate on volumes.
/// Volume creation happens via fuchsia.fs.startup.Volumes.Create, rather than open.
///
/// Note that VolumesDirectory assumes exclusive access to |root_volume| and if volumes are
/// manipulated from elsewhere, strange things will happen.
pub struct VolumesDirectory {
    root_volume: RootVolume,
    directory_node: Arc<vfs::directory::immutable::Simple>,
    // Serializes volume lifecycle operations (mount, unmount, remove, check, install, terminate,
    // and profile setup/teardown). Never acquired from `report_pager_dirty` so awaiting
    // `scope.wait()` / `pager_scope.wait()` during unmount cannot deadlock with
    // `flush-before-mark-dirty` tasks holding an active scope guard.
    mount_lock: futures::lock::Mutex<()>,
    // Leaf synchronous lock protecting the mounted-volume map; never held across `.await` or
    // external callbacks.
    mounted_volumes: Mutex<HashMap<u64, MountedVolume>>,
    // Coalesces concurrent `flush-before-mark-dirty` flushes under critical memory pressure.
    critical_flush_lock: futures::lock::Mutex<()>,
    inspect_tree: Weak<FsInspectTree>,
    mem_monitor: Option<MemoryPressureMonitor>,
    page_fault_counter: Arc<PageFaultCounter>,
    // The state of profile recordings. Should be locked *after* mount_lock.
    profiling_state: futures::lock::Mutex<Option<ProfileState>>,

    /// A running estimate of the number of dirty bytes outstanding in all pager-backed VMOs across
    /// all volumes.
    pager_dirty_bytes_count: PagerDirtyByteCount,

    /// Event notified when dirty pager bytes are cleaned on any volume, waking writers parked on
    /// the global dirty-byte ceiling.
    dirty_bytes_cleared_event: Event,

    /// Max outstanding dirty bytes under critical memory pressure. This could be hardcoded, but is
    /// broken out for testing.
    max_dirty_bytes_when_critical: AtomicU64,

    // A callback to invoke when a volume is added.  When the volume is removed, this is called
    // again with `None` as the second parameter.
    on_volume_added:
        OnceLock<Box<dyn Fn(&str, Option<(MountedVolumeRef, Arc<ObjectStore>)>) + Send + Sync>>,

    /// The cache configuration to use under different memory pressure levels.
    memory_pressure_config: MemoryPressureConfig,

    /// Background reporter used to file non-fatal crash reports on volume fsck issues.
    fsck_crash_reporter: OnceLock<FsckCrashReporter>,

    /// Handle for recording per-volume fsck results into Fxfs Inspect.
    fsck_inspect: OnceLock<FsckInspect>,
}

/// Operations on VolumesDirectory that cannot be performed concurrently (i.e. most
/// volume creation/removal ops) should exist on this guard instead of VolumesDirectory.
pub struct MountedVolumesGuard<'a> {
    volumes_directory: Arc<VolumesDirectory>,
    _guard: futures::lock::MutexGuard<'a, ()>,
}

#[derive(Clone)]
pub enum MountedVolumeRef {
    Local(Arc<FxVolume>),
    Remote(Arc<FxRemoteVolume>),
}

#[derive(Clone)]
enum MountedVolumeKind {
    Local(FxVolumeAndRoot),
    Remote(Arc<FxRemoteVolume>),
}

impl MountedVolumeKind {
    fn name(&self) -> &str {
        match self {
            Self::Local(volume) => volume.volume().name(),
            Self::Remote(remote) => remote.name(),
        }
    }

    fn try_active_guard(&self) -> Option<vfs::execution_scope::ActiveGuard> {
        match self {
            Self::Local(volume) => volume.volume().scope().try_active_guard(),
            Self::Remote(remote) => remote.pager_scope().try_active_guard(),
        }
    }

    fn clear_caches(&self) {
        match self {
            Self::Local(volume) => volume.volume().clear_caches(),
            Self::Remote(remote) => remote.clear_caches(),
        }
    }

    async fn minimize_memory(&self) {
        match self {
            Self::Local(volume) => volume.volume().minimize_memory().await,
            Self::Remote(remote) => remote.minimize_memory().await,
        }
    }
}

struct MountedVolume {
    sequence: u64,
    kind: MountedVolumeKind,

    // True if the volume was forcibly locked.
    locked: bool,
}

fn next_mount_sequence() -> u64 {
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    SEQUENCE.fetch_add(1, Ordering::Relaxed)
}

pub(crate) enum Mode {
    Mount,
    Create { guid: Option<[u8; 16]>, low_32_bit_object_ids: bool },
}

impl MountedVolumesGuard<'_> {
    fn has_mount(&self, store_id: u64) -> bool {
        self.volumes_directory.mounted_volumes.lock().contains_key(&store_id)
    }

    fn has_mount_with_sequence(&self, store_id: u64, sequence: u64) -> bool {
        matches!(
            self.volumes_directory.mounted_volumes.lock().get(&store_id),
            Some(m) if m.sequence == sequence
        )
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.volumes_directory.mounted_volumes.lock().is_empty()
    }

    async fn open_or_create_store(
        &self,
        name: &str,
        crypt: Option<Arc<dyn Crypt>>,
        mode: &Mode,
    ) -> Result<Arc<ObjectStore>, Error> {
        match *mode {
            Mode::Create { guid, low_32_bit_object_ids } => {
                vfs::name::validate_name(name).map_err(|_| FxfsError::InvalidArgs)?;
                self.volumes_directory
                    .root_volume
                    .new_volume(
                        name,
                        NewChildStoreOptions {
                            options: StoreOptions { crypt },
                            guid,
                            low_32_bit_object_ids,
                            ..Default::default()
                        },
                    )
                    .await
                    .context("failed to create new volume")
            }
            Mode::Mount => {
                self.volumes_directory.root_volume.volume(name, StoreOptions { crypt }).await
            }
        }
    }

    /// Creates or mounts a volume. If |crypt| is set, the volume will be created or mounted as
    /// encrypted. The volume is mounted according to |as_blob|.
    async fn create_or_mount_volume(
        &mut self,
        name: &str,
        crypt: Option<Arc<dyn Crypt>>,
        mode: Mode,
        as_blob: bool,
    ) -> Result<FxVolumeAndRoot, Error> {
        let store = self.open_or_create_store(name, crypt, &mode).await?;
        ensure!(!self.has_mount(store.store_object_id()), FxfsError::AlreadyBound);

        let volume = if as_blob {
            self.mount_store::<BlobDirectory>(
                name,
                store,
                self.volumes_directory.memory_pressure_config,
            )
            .await?
        } else {
            self.mount_store::<FxDirectory>(
                name,
                store,
                self.volumes_directory.memory_pressure_config,
            )
            .await?
        };
        // If there is an ongoing startup profile activity across all volumes, apply it to the
        // mounted volume unless this is a blob volume (where pkg-cache drives blob profiling).
        if !as_blob {
            if let Some(ProfileState { profile_name, all_volumes: true, .. }) =
                &(*self.volumes_directory.profiling_state.lock().await)
            {
                if let Err(e) = volume
                    .volume()
                    .record_and_replay_profile(new_profile_state(), profile_name)
                    .await
                {
                    error!(
                        "Failed to record or replay profile '{}' for volume {}: {:?}",
                        profile_name, name, e
                    );
                }
            }
        }

        if let Mode::Create { .. } = mode {
            let store_object_id = volume.volume().store().store_object_id();
            self.volumes_directory.add_directory_entry(name, store_object_id);
        }
        Ok(volume)
    }

    pub(crate) async fn create_or_mount_remote_volume(
        &mut self,
        name: &str,
        crypt: Option<Arc<dyn Crypt>>,
        mode: Mode,
        server_end: ServerEnd<ffxfs::RemoteVolumeMarker>,
    ) -> Result<(ffxfs::VolumeInfo, ffxfs::LayerSet, [u8; 16]), Error> {
        let store = self.open_or_create_store(name, crypt, &mode).await?;
        let store_object_id = store.store_object_id();
        if let Mode::Create { .. } = mode {
            // Register the `volumes/<name>` entry as soon as the volume exists in `root_volume` so
            // directory state stays consistent with on-disk state (including for later
            // `remove_volume`) even if a subsequent mount step fails.
            self.volumes_directory.add_directory_entry(name, store_object_id);
        }
        ensure!(!self.has_mount(store_object_id), FxfsError::AlreadyBound);

        let result = self.finish_remote_mount(name, &store, server_end).await;
        if result.is_err() && store.is_unlocked() {
            if store.filesystem().options().read_only {
                store.lock_read_only();
            } else {
                let _ = store.lock().await;
            }
        }
        result
    }

    async fn finish_remote_mount(
        &mut self,
        name: &str,
        store: &Arc<ObjectStore>,
        server_end: ServerEnd<ffxfs::RemoteVolumeMarker>,
    ) -> Result<(ffxfs::VolumeInfo, ffxfs::LayerSet, [u8; 16]), Error> {
        let store_object_id = store.store_object_id();

        // Wait for any initial graveyard reaping queued on volume unlock or filesystem open to
        // finish before flushing the store, so the background reaper task cannot mutate the
        // mutable layer concurrently with or after the flush.
        self.volumes_directory.root_volume.filesystem().graveyard().flush().await;

        // If the volume still contains records older than `REMOTE_VOLUME_SUPPORT_MINIMUM_VERSION`,
        // upgrade it with a major compaction so any `legacy_allocated_size` fields are split out into
        // `ObjectKey::allocated_size` before mounting as a remote volume.
        if !store.filesystem().options().read_only
            && store.tree().get_earliest_version() < REMOTE_VOLUME_SUPPORT_MINIMUM_VERSION
        {
            store
                .flush_with_reason(FlushReason::UpgradeVersion)
                .await
                .context("failed to upgrade volume before remote mount")?;
        }
        // Always flush the in-memory mutable layer (since the client only receives persistent layer
        // files). A concurrent background `UpgradeVersion` flush spawned by `RootVolume::volume()`
        // can finish before the check above while graveyard reaping wrote into the new mutable
        // layer, so this cannot be an `else`.
        store
            .flush_with_reason(FlushReason::Journal(ForceMajor::False))
            .await
            .context("failed to flush volume")?;
        assert_eq!(store.tree().mutable_layer().len(), 0, "Mutable layer should be empty");

        let guid = store.guid();
        let sequence = next_mount_sequence();
        let fs_id = zx::Event::create().koid()?.raw_koid();

        let volumes_dir_weak = Arc::downgrade(&self.volumes_directory);
        let unmount_fn: UnmountFn = Box::new(move || {
            Box::pin(async move {
                if let Some(volumes_dir) = volumes_dir_weak.upgrade() {
                    let mut mounted_volumes = volumes_dir.lock().await;
                    if !mounted_volumes.has_mount_with_sequence(store_object_id, sequence) {
                        return Ok(());
                    }
                    let root_store = volumes_dir.root_volume.volume_directory().store();
                    let fs = root_store.filesystem();
                    let _guard = fs
                        .lock_manager()
                        .txn_lock(lock_keys![LockKey::object(
                            root_store.store_object_id(),
                            volumes_dir.root_volume.volume_directory().object_id(),
                        )])
                        .await;
                    mounted_volumes.unmount_remote_for_close(store_object_id, sequence).await;
                }
                Ok(())
            })
        });

        let remote_vol = FxRemoteVolume::new_for_mount(
            Arc::downgrade(&self.volumes_directory),
            store.clone(),
            fs_id,
            name.to_owned(),
            self.volumes_directory.page_fault_counter.clone(),
            self.volumes_directory.memory_pressure_config,
            Some(unmount_fn),
        )?;
        let (info, initial_layers) = match async {
            let info = remote_vol.volume_info()?;
            let initial_layers = remote_vol.get_layer_set().await?;
            Ok::<_, Error>((info, initial_layers))
        }
        .await
        {
            Ok(res) => res,
            Err(e) => {
                remote_vol.terminate().await;
                return Err(e);
            }
        };
        remote_vol.start_background_task(
            self.volumes_directory.memory_pressure_config,
            self.volumes_directory.mem_monitor.as_ref(),
        );
        self.register_mount(
            sequence,
            store_object_id,
            name,
            MountedVolumeKind::Remote(remote_vol.clone()),
        );
        remote_vol.serve(server_end.into_stream());

        Ok((info, initial_layers, guid))
    }

    /// Returns the volume if it is found and unlocked, along with a bool to indicate that it is or
    /// isn't a blob volume.
    async fn get_unlocked_volume_by_name(
        &self,
        volume_name: &str,
    ) -> Result<(FxVolumeAndRoot, bool), zx::Status> {
        let (store_object_id, _, _) = self
            .volumes_directory
            .root_volume
            .volume_directory()
            .lookup(volume_name)
            .await
            .map_err(map_to_status)?
            .ok_or(zx::Status::NOT_FOUND)?;
        let kind = self
            .volumes_directory
            .mounted_volumes
            .lock()
            .get(&store_object_id)
            .map(|m| m.kind.clone());
        match kind {
            Some(MountedVolumeKind::Local(volume)) => {
                let is_blob = volume.root().clone().into_any().downcast::<BlobDirectory>().is_ok();
                Ok((volume, is_blob))
            }
            Some(MountedVolumeKind::Remote(_)) => Err(zx::Status::NOT_SUPPORTED),
            None => Err(zx::Status::UNAVAILABLE),
        }
    }

    // Mounts the given store.  A lock *must* be held on the volume directory.
    async fn mount_store<T: From<Directory<FxVolume>> + RootDir>(
        &mut self,
        name: &str,
        store: Arc<ObjectStore>,
        flush_task_config: MemoryPressureConfig,
    ) -> Result<FxVolumeAndRoot, Error> {
        let unique_id = zx::Event::create();
        let volume = FxVolumeAndRoot::new::<T>(
            Arc::downgrade(&self.volumes_directory),
            store,
            unique_id.koid().unwrap().raw_koid(),
            name.to_owned(),
            self.volumes_directory.page_fault_counter.clone(),
            self.volumes_directory.memory_pressure_config,
        )
        .await?;
        volume
            .volume()
            .start_background_task(flush_task_config, self.volumes_directory.mem_monitor.as_ref());
        self.add_mount(name, &volume);
        Ok(volume)
    }

    /// Adds a volume (`FxVolumeAndRoot`) into the mount list.
    pub fn add_mount(&mut self, name: &str, volume: &FxVolumeAndRoot) {
        self.register_mount(
            next_mount_sequence(),
            volume.volume().store().store_object_id(),
            name,
            MountedVolumeKind::Local(volume.clone()),
        );
    }

    fn register_mount(
        &mut self,
        sequence: u64,
        store_id: u64,
        name: &str,
        kind: MountedVolumeKind,
    ) {
        self.volumes_directory
            .mounted_volumes
            .lock()
            .insert(store_id, MountedVolume { sequence, kind: kind.clone(), locked: false });
        if let Some(inspect) = self.volumes_directory.inspect_tree.upgrade() {
            let weak: Weak<dyn FsInspectVolume + Send + Sync> = match &kind {
                MountedVolumeKind::Local(volume) => {
                    Arc::downgrade(volume.volume()) as Weak<dyn FsInspectVolume + Send + Sync>
                }
                MountedVolumeKind::Remote(remote) => {
                    Arc::downgrade(remote) as Weak<dyn FsInspectVolume + Send + Sync>
                }
            };
            inspect.register_volume(name.to_string(), weak);
        }
        if let Some(callback) = self.volumes_directory.on_volume_added.get() {
            let vol_ref = match &kind {
                MountedVolumeKind::Local(volume) => {
                    MountedVolumeRef::Local(volume.volume().clone())
                }
                MountedVolumeKind::Remote(remote) => MountedVolumeRef::Remote(remote.clone()),
            };
            callback(
                name,
                Some((vol_ref, self.volumes_directory.root_volume.filesystem().root_store())),
            );
        }
    }

    fn unregister_mount(&self, name: &str, locked: bool) {
        if let Some(callback) = self.volumes_directory.on_volume_added.get() {
            callback(name, None);
        }
        if !locked && let Some(inspect) = self.volumes_directory.inspect_tree.upgrade() {
            inspect.unregister_volume(name);
        }
    }

    async fn unmount_remote_for_close(&mut self, store_id: u64, sequence: u64) {
        let mut mounted_volume = {
            let mut mounted = self.volumes_directory.mounted_volumes.lock();
            let Some(m) = mounted.get(&store_id) else {
                return;
            };
            if m.sequence != sequence {
                return;
            }
            mounted.remove(&store_id).unwrap()
        };
        if let MountedVolumeKind::Remote(remote_volume) = &mounted_volume.kind {
            self.unregister_mount(mounted_volume.kind.name(), mounted_volume.locked);
            if !mounted_volume.locked {
                remote_volume.terminate_storage().await;
                mounted_volume.locked = true;
            }
        }
    }

    async fn lock_mount(&self, mounted_volume: &mut MountedVolume) {
        let MountedVolume { kind, locked, .. } = mounted_volume;

        self.unregister_mount(kind.name(), *locked);
        if !*locked {
            match kind {
                MountedVolumeKind::Local(volume) => {
                    // We must make sure to remove the root entry which holds strong references to
                    // the volume since otherwise `Volume::try_unwrap` might fail.
                    let _ = volume.outgoing_dir().remove_entry("root", true);
                    volume.volume().terminate().await;
                }
                MountedVolumeKind::Remote(remote_volume) => {
                    remote_volume.terminate().await;
                }
            }
            *locked = true;
        }
    }

    async fn remove_volume(&mut self, name: &str) -> Result<(), Error> {
        let (object_id, transaction) = self
            .volumes_directory
            .root_volume
            .acquire_transaction_for_remove_volume(
                name,
                [],
                false,
                Options { reservation: ReservationOptions::Borrowed, ..Default::default() },
            )
            .await?;

        // Cowardly refuse to delete a mounted volume.
        ensure!(!self.has_mount(object_id), FxfsError::AlreadyBound);
        let directory_node = self.volumes_directory.directory_node.clone();
        let fsck_inspect = self.volumes_directory.fsck_inspect.get();
        self.volumes_directory
            .root_volume
            .delete_volume(name, transaction, || {
                // This shouldn't fail because the entry should exist.
                directory_node.remove_entry(name, /* must_be_directory: */ false).unwrap();
                if let Some(fsck_inspect) = fsck_inspect {
                    fsck_inspect.remove_volume(name);
                }
            })
            .await?;
        Ok(())
    }

    async fn terminate(&mut self) {
        let mut volumes = std::mem::take(&mut *self.volumes_directory.mounted_volumes.lock());
        for mounted_volume in volumes.values_mut() {
            if let MountedVolumeKind::Local(volume) = &mounted_volume.kind {
                let admin_scope = volume.admin_scope();
                admin_scope.shutdown();
                admin_scope.wait().await;
            }

            self.lock_mount(mounted_volume).await;
        }
    }

    // Unmounts the volume identified by `store_id`.  The caller should take locks to avoid races if
    // necessary.
    //
    // NOTE: This will not terminate any connections on the admin scope.
    pub async fn unmount(&mut self, store_id: u64) -> Result<Option<FxVolumeAndRoot>, Error> {
        let mut mounted_volume = self
            .volumes_directory
            .mounted_volumes
            .lock()
            .remove(&store_id)
            .ok_or(FxfsError::NotFound)?;
        self.lock_mount(&mut mounted_volume).await;
        Ok(match mounted_volume.kind {
            MountedVolumeKind::Local(volume) => Some(volume),
            MountedVolumeKind::Remote(_) => None,
        })
    }

    // Auto-unmount the volume when the last connection to the volume is closed.
    fn auto_unmount(&self, store_id: u64) {
        let volumes_directory = self.volumes_directory.clone();
        let (sequence, admin_scope, scope) = {
            let mounted = self.volumes_directory.mounted_volumes.lock();
            let mounted_volume = mounted.get(&store_id).unwrap();
            let MountedVolumeKind::Local(volume) = &mounted_volume.kind else {
                return;
            };
            (mounted_volume.sequence, volume.admin_scope().clone(), volume.volume().scope().clone())
        };
        fasync::Task::spawn(
            async move {
                // Check the admin_scope first because once that has finished, there can never be
                // any more connections to it.
                admin_scope.wait().await;
                scope.wait().await;

                // Check that the same volume is still mounted i.e. there wasn't an explicit
                // unmount.
                let mut mounted_volumes = volumes_directory.lock().await;
                if !mounted_volumes.has_mount_with_sequence(store_id, sequence) {
                    return;
                }

                warn!(store_id; "Last connection to volume closed without unmount, shutting down");
                let root_store = volumes_directory.root_volume.volume_directory().store();
                let fs = root_store.filesystem();
                let _guard = fs
                    .lock_manager()
                    .txn_lock(lock_keys![LockKey::object(
                        root_store.store_object_id(),
                        volumes_directory.root_volume.volume_directory().object_id(),
                    )])
                    .await;

                if let Err(e) = mounted_volumes.unmount(store_id).await {
                    warn!(e:?, store_id; "Failed to unmount volume");
                }
            }
            .trace(trace_future_args!("Volume::auto_unmount")),
        )
        .detach();
    }
}

impl VolumesDirectory {
    /// Fills the VolumesDirectory with all volumes in |root_volume|.  No volume is opened during
    /// this.
    pub async fn new(
        root_volume: RootVolume,
        inspect_tree: Weak<FsInspectTree>,
        mem_monitor: Option<MemoryPressureMonitor>,
        page_fault_counter: Arc<PageFaultCounter>,
        memory_pressure_config: MemoryPressureConfig,
    ) -> Result<Arc<Self>, Error> {
        let layer_set = root_volume.volume_directory().store().tree().layer_set();
        let mut merger = layer_set.merger();
        let me = Arc::new(Self {
            root_volume,
            directory_node: vfs::directory::immutable::simple(),
            mount_lock: futures::lock::Mutex::new(()),
            mounted_volumes: Mutex::new(HashMap::default()),
            critical_flush_lock: futures::lock::Mutex::new(()),
            inspect_tree,
            mem_monitor,
            page_fault_counter,
            profiling_state: futures::lock::Mutex::new(None),
            pager_dirty_bytes_count: PagerDirtyByteCount::new(),
            dirty_bytes_cleared_event: Event::new(),
            max_dirty_bytes_when_critical: AtomicU64::new(zx::system_get_physmem() / 100),
            on_volume_added: OnceLock::new(),
            memory_pressure_config,
            fsck_crash_reporter: OnceLock::new(),
            fsck_inspect: OnceLock::new(),
        });
        let mut iter = me.root_volume.volume_directory().iter(&mut merger).await?;
        while let Some((name, store_id, object_descriptor)) = iter.get() {
            ensure!(*object_descriptor == ObjectDescriptor::Volume, FxfsError::Inconsistent);
            let name = std::str::from_utf8(name).map_err(|_| FxfsError::Inconsistent)?;

            me.add_directory_entry(name, store_id);

            iter.advance().await?;
        }
        Ok(me)
    }

    pub(crate) fn set_fsck_crash_reporter(&self, reporter: FsckCrashReporter) {
        let _ = self.fsck_crash_reporter.set(reporter);
    }

    pub(crate) fn set_fsck_inspect(&self, inspect: FsckInspect) {
        let _ = self.fsck_inspect.set(inspect);
    }

    async fn run_volume_fsck(
        &self,
        filesystem: &FxFilesystem,
        name: &str,
        store_id: u64,
        crypt: Option<Arc<dyn Crypt>>,
    ) -> Result<fsck::FsckResult, Error> {
        let res = if let Some(reporter) = self.fsck_crash_reporter.get() {
            let collector = FsckIssueCollector::default();
            let options =
                fsck::FsckOptions { on_error: collector.on_error(), ..Default::default() };
            let res = fsck::fsck_volume_with_options(filesystem, &options, store_id, crypt).await;
            reporter.report_result(FsckScope::Volume { store_id, name }, &collector, &res);
            res
        } else {
            fsck::fsck_volume(filesystem, store_id, crypt).await
        };
        if let Ok(result) = &res
            && let Some(fsck_inspect) = self.fsck_inspect.get()
        {
            fsck_inspect.record_volume(name, result);
        }
        res
    }

    /// Clears the directory entry cache (dirent cache) and internal object store caches for all
    /// mounted volumes and filesystem metadata stores.
    pub async fn clear_caches(&self) {
        let volumes: Vec<_> =
            self.mounted_volumes.lock().values().map(|v| v.kind.clone()).collect();
        for kind in volumes {
            kind.clear_caches();
        }
        let fs = self.root_volume.filesystem();
        fs.root_store().clear_caches();
        fs.root_parent_store().clear_caches();
        fs.allocator().tree().clear_cache();
    }

    /// Delete a profile for a given volume. Fails if that volume isn't mounted or if there is
    /// active profile recording or replay.
    pub async fn delete_profile(
        self: &Arc<Self>,
        volume_name: &str,
        profile_name: &str,
    ) -> Result<(), zx::Status> {
        // Mount lock is taken first to provide consistent lock ordering with mounting a volume.
        let _volumes = self.lock().await;
        let state = self.profiling_state.lock().await;

        // Only allow deletion when no operations are in flight. This removes confusion around
        // deleting a profile while one is recording with the same name, as the profile will not be
        // available for deletion until the recording completes. This would also mean that deleting
        // during a recording may succeed for deleting an older version but will be confusingly
        // replaced moments later.
        if state.is_some() {
            warn!("Failing profile deletion while profile operations are in flight.");
            return Err(zx::Status::SHOULD_WAIT);
        }
        let target_kind = self
            .mounted_volumes
            .lock()
            .values()
            .find(|MountedVolume { kind, .. }| kind.name() == volume_name)
            .map(|MountedVolume { kind, .. }| kind.clone());
        match target_kind {
            Some(MountedVolumeKind::Local(volume)) => {
                let dir = Arc::new(FxDirectory::new(
                    None,
                    volume.volume().get_profile_directory().await.map_err(map_to_status)?,
                ));
                dir.unlink(profile_name, false).await
            }
            Some(MountedVolumeKind::Remote(_)) => Err(zx::Status::NOT_SUPPORTED),
            None => {
                warn!(volume_name, profile_name; "Volume not found while deleting profile");
                Err(zx::Status::NOT_FOUND)
            }
        }
    }

    pub fn memory_pressure_monitor(&self) -> Option<&MemoryPressureMonitor> {
        self.mem_monitor.as_ref()
    }

    /// Stop all ongoing replays, and complete and persist ongoing recordings.
    pub async fn stop_profile_tasks(self: &Arc<Self>) {
        let mut state;
        let volumes;
        // Take `mount_lock` first to keep consistent lock ordering with other operations, but
        // don't need to hold it for the entire operation. We need to take `profiling_state` before
        // `mount_lock` is dropped to ensure that another thread doesn't mount a volume and start a
        // profile task on it in between.
        {
            let _guard = self.lock().await;
            volumes = self
                .mounted_volumes
                .lock()
                .values()
                .filter_map(|v| match &v.kind {
                    MountedVolumeKind::Local(volume) => Some(volume.volume().clone()),
                    MountedVolumeKind::Remote(_) => None,
                })
                .collect::<Vec<Arc<FxVolume>>>();
            state = self.profiling_state.lock().await;
        }
        for volume in volumes {
            volume.stop_profile_tasks().await;
        }
        *state = None;
    }

    /// Record a named profile for a number of seconds, fails if there is an in flight recording or
    /// replay. The given volume must be unlocked, if no volume is given then all volumes will be
    /// affected and all volumes mounted during the process will also be affected.
    pub async fn record_and_replay_profile(
        self: &Arc<Self>,
        volume_name: Option<String>,
        profile_name: String,
        duration_secs: u32,
    ) -> Result<(), zx::Status> {
        // Volumes lock is taken first to provide consistent lock ordering with mounting a volume.
        let volumes = self.lock().await;
        let mut state = self.profiling_state.lock().await;
        if state.is_some() {
            // Consistency in the recording and replaying cannot be ensured at the volume level
            // if more than one operation can be in flight at a time.
            return Err(zx::Status::SHOULD_WAIT);
        }
        match volume_name.as_ref() {
            Some(volume_name) => {
                let (volume, is_blob) = volumes.get_unlocked_volume_by_name(&volume_name).await?;
                if is_blob {
                    return Err(zx::Status::NOT_SUPPORTED);
                }
                if let Err(error) = volume
                    .volume()
                    .record_and_replay_profile(new_profile_state(), &profile_name)
                    .await
                {
                    error!(
                        error:?,
                        profile_name = profile_name.as_str(),
                        volume_name = volume_name.as_str();
                        "Failed to record or replay profile",
                    );
                    return Err(map_to_status(error));
                }
            }
            None => {
                let local_volumes: Vec<FxVolumeAndRoot> = self
                    .mounted_volumes
                    .lock()
                    .values()
                    .filter_map(|MountedVolume { kind, .. }| match kind {
                        MountedVolumeKind::Local(volume) => Some(volume.clone()),
                        MountedVolumeKind::Remote(_) => None,
                    })
                    .collect();
                for volume in local_volumes {
                    let is_blob =
                        volume.root().clone().into_any().downcast::<BlobDirectory>().is_ok();
                    if is_blob {
                        continue;
                    }
                    // Just log the errors, don't stop half-way.
                    if let Err(error) = volume
                        .volume()
                        .record_and_replay_profile(new_profile_state(), &profile_name)
                        .await
                    {
                        error!(
                            error:?,
                            profile_name = profile_name.as_str(),
                            volume_name = volume.volume().name();
                            "Failed to record or replay profile",
                        );
                    }
                }
            }
        }

        let this = self.clone();
        let task = fasync::Task::spawn(async move {
            fasync::Timer::new(fasync::MonotonicDuration::from_seconds(duration_secs.into())).await;
            this.stop_profile_tasks().await;
        });
        *state = Some(ProfileState { task, profile_name, all_volumes: volume_name.is_none() });
        Ok(())
    }

    /// Replays a profile if one exists, and only records if one does not exist.
    /// The given volume must be unlocked.
    pub async fn record_xor_replay_profile(
        self: &Arc<Self>,
        volume_name: String,
        identifier: fidl_fuchsia_fxfs::ProfileIdentifier,
        duration_secs: u32,
    ) -> Result<(), zx::Status> {
        let volumes = self.lock().await;
        let mut state = self.profiling_state.lock().await;
        if state.is_some() {
            return Err(zx::Status::SHOULD_WAIT);
        }
        let (volume, is_blob) = volumes.get_unlocked_volume_by_name(&volume_name).await?;
        if is_blob {
            return Err(zx::Status::NOT_SUPPORTED);
        }

        let (opened_node, profile_name) = match identifier {
            fidl_fuchsia_fxfs::ProfileIdentifier::BlobHash(_) => {
                warn!("Attempted to use a blob hash identifier on a non-blob volume");
                return Err(zx::Status::INVALID_ARGS);
            }
            fidl_fuchsia_fxfs::ProfileIdentifier::ObjectId(oid) => {
                let opened_node =
                    volume.volume().open_file_by_id(oid).await.map_err(map_to_status)?;

                (opened_node, oid.to_string())
            }
            _ => return Err(zx::Status::INVALID_ARGS),
        };

        if let Err(error) =
            volume.volume().record_xor_replay_profile(new_profile_state(), opened_node).await
        {
            error!(
                error:?,
                profile_name = profile_name.as_str(),
                volume_name = volume_name.as_str();
                "Failed to replay or record profile",
            );
            return Err(map_to_status(error));
        }

        let this = self.clone();
        let task = fasync::Task::spawn(async move {
            fasync::Timer::new(fasync::MonotonicDuration::from_seconds(duration_secs.into())).await;
            this.stop_profile_tasks().await;
        });
        *state = Some(ProfileState { task, profile_name, all_volumes: false });
        Ok(())
    }

    pub async fn handle_profile_request(
        self: &Arc<Self>,
        request: ProfileManagerRequest,
    ) -> Result<(), fidl::Error> {
        match request {
            ProfileManagerRequest::Delete { responder, volume, profile } => responder
                .send(self.delete_profile(&volume, &profile).await.map_err(zx::Status::into_raw)),
            ProfileManagerRequest::RecordAndReplay {
                responder,
                volume,
                profile,
                duration_secs,
            } => responder.send(
                self.record_and_replay_profile(volume, profile, duration_secs)
                    .await
                    .map_err(zx::Status::into_raw),
            ),
            ProfileManagerRequest::RecordXorReplay {
                responder,
                volume,
                identifier,
                duration_secs,
            } => responder.send(
                self.record_xor_replay_profile(volume, identifier, duration_secs)
                    .await
                    .map_err(zx::Status::into_raw),
            ),
            ProfileManagerRequest::StopTasks { responder } => {
                self.stop_profile_tasks().await;
                responder.send(Ok(()))
            }
        }
    }

    /// Handles a single `fuchsia.fxfs.Debug` request. Debug operations are filesystem-wide: they
    /// apply to every mounted volume and the root/metadata stores regardless of which outgoing
    /// directory (the component's or a volume's) the request arrived on.
    ///
    /// Returns an error only if the response could not be sent.
    pub async fn handle_debug_request(&self, request: DebugRequest) -> Result<(), fidl::Error> {
        match request {
            DebugRequest::Compact { responder } => responder.send(
                self.root_volume
                    .filesystem()
                    .journal()
                    .force_compact()
                    .await
                    .map_err(map_to_raw_status),
            ),
            DebugRequest::ClearCaches { responder } => {
                self.clear_caches().await;
                responder.send(Ok(()))
            }
        }
    }

    /// Returns the directory node which can be used to provide connections for e.g. enumerating
    /// entries in the VolumesDirectory.
    /// Directly manipulating the entries in this node will result in strange behaviour.
    pub fn directory_node(&self) -> &Arc<vfs::directory::immutable::Simple> {
        &self.directory_node
    }

    // This serves as an exclusive lock for operations that manipulate the set of mounted volumes.
    pub async fn lock<'a>(self: &'a Arc<Self>) -> MountedVolumesGuard<'a> {
        MountedVolumesGuard {
            volumes_directory: self.clone(),
            _guard: self.mount_lock.lock().await,
        }
    }

    fn add_directory_entry(self: &Arc<Self>, name: &str, store_id: u64) {
        let weak = Arc::downgrade(self);
        let name_owned = Arc::new(name.to_string());
        self.directory_node
            .add_entry(
                name,
                vfs::service::host(move |requests| {
                    let weak = weak.clone();
                    let name = name_owned.clone();
                    async move {
                        if let Some(me) = weak.upgrade() {
                            let _ =
                                me.handle_volume_requests(name.as_ref(), requests, store_id).await;
                        }
                    }
                }),
            )
            .unwrap();
    }

    /// Creates and mounts a new volume. If |crypt| is set, the volume will be encrypted. The
    /// volume is mounted according to |as_blob|.
    pub async fn create_and_mount_volume(
        self: &Arc<Self>,
        name: &str,
        crypt: Option<Arc<dyn Crypt>>,
        as_blob: bool,
        options: CreateOptions,
    ) -> Result<FxVolumeAndRoot, Error> {
        self.lock()
            .await
            .create_or_mount_volume(
                name,
                crypt,
                Mode::Create {
                    guid: options.guid,
                    low_32_bit_object_ids: options.restrict_inode_ids_to_32_bit.unwrap_or(false),
                },
                as_blob,
            )
            .await
    }

    /// Mounts an existing volume. `crypt` will be used to unlock the volume if provided.
    /// If `as_blob` is `true`, the volume will be mounted as a blob filesystem, otherwise
    /// it will be treated as a regular fxfs volume.
    pub async fn mount_volume(
        self: &Arc<Self>,
        name: &str,
        crypt: Option<Arc<dyn Crypt>>,
        as_blob: bool,
    ) -> Result<FxVolumeAndRoot, Error> {
        self.lock().await.create_or_mount_volume(name, crypt, Mode::Mount, as_blob).await
    }

    /// Checks the integrity of volume `name`, or succeeds silently if the volume doesn't exist.
    pub async fn check_volume(
        self: &Arc<Self>,
        name: &str,
        crypt: Option<Arc<dyn Crypt>>,
    ) -> Result<(), Error> {
        let _guard = self.lock().await;
        let fs = self.root_volume.filesystem();
        if let Some((store_id, descriptor, _)) =
            self.root_volume.volume_directory().lookup(name).await?
        {
            ensure!(descriptor == ObjectDescriptor::Volume, FxfsError::Inconsistent);
            self.run_volume_fsck(fs.as_ref(), name, store_id, crypt).await?;
        }
        Ok(())
    }

    /// Removes a volume. The volume must exist but encrypted volume keys are not required.
    pub async fn remove_volume(self: &Arc<Self>, name: &str) -> Result<(), Error> {
        self.lock().await.remove_volume(name).await
    }

    /// Terminates all opened volumes.  This will not cancel any profiling that might be taking
    /// place.
    pub async fn terminate(self: &Arc<Self>) {
        // Abort the profiling timer task.
        let profiling_state = self.profiling_state.lock().await.take();
        if let Some(state) = profiling_state {
            state.task.abort().await;
        }
        self.lock().await.terminate().await;
        // TODO(https://fxbug.dev/452935329): Turn this into a real assert.
        debug_assert!(
            self.pager_dirty_bytes_count.load() == 0,
            "Leaked {} dirty bytes.",
            self.pager_dirty_bytes_count.load()
        );
    }

    /// Serves the given volume on `outgoing_dir_server_end`.
    pub fn serve_volume(
        self: &Arc<Self>,
        volume: &FxVolumeAndRoot,
        outgoing_dir_server_end: ServerEnd<fio::DirectoryMarker>,
        as_blob: bool,
    ) -> Result<(), Error> {
        // A note regarding strong references to `FxVolume`: connections to services here are all on
        // the admin scope.  When we force lock a volume, we want to keep the admin scope running
        // but terminate the volume.  When a volume is terminated in this way, we want to ensure
        // that there are no outstanding strong references to the volume.  With that in mind, the
        // services here should not hold strong references.  They can hold a strong reference to
        // VolumesDirectory and find the volume via the mount list, or they can hold a weak
        // reference to the FxVolume.  Before upgrading the weak reference, an active guard must be
        // acquired on the volume's scope first.  This ensures that no new strong references are
        // taken once the volume has commenced termination.  The "root" entry just below is an
        // exception that does hold a strong reference.  We handle that by making sure we remove
        // that entry before we call `FxVolume::terminate`.

        let outgoing_dir = volume.outgoing_dir();
        outgoing_dir.add_entry("root", volume.root().clone().as_directory_entry())?;
        let svc_dir = vfs::directory::immutable::simple();
        outgoing_dir.add_entry("svc", svc_dir.clone())?;

        let store_id = volume.volume().store().store_object_id();
        let me = self.clone();
        svc_dir.add_entry(
            AdminMarker::PROTOCOL_NAME,
            vfs::service::host(move |requests| {
                let me = me.clone();
                async move {
                    let _ = me.handle_admin_requests(requests, store_id).await;
                }
            }),
        )?;
        let vol_scope = volume.volume().scope().clone();
        let weak_vol = Arc::downgrade(volume.volume());
        {
            let vol_scope = vol_scope.clone();
            let weak_vol = weak_vol.clone();
            svc_dir.add_entry(
                QuotaMarker::PROTOCOL_NAME,
                vfs::service::host(move |requests| {
                    let weak_vol = weak_vol.clone();
                    let scope = vol_scope.clone();
                    async move {
                        let _ = FxVolume::handle_quota_requests(weak_vol, scope, requests).await;
                    }
                }),
            )?;
        }
        svc_dir.add_entry(
            FileBackedVolumeProviderMarker::PROTOCOL_NAME,
            vfs::service::host(move |requests| {
                let weak_vol = weak_vol.clone();
                let scope = vol_scope.clone();
                async move {
                    let _ = FxVolume::handle_file_backed_volume_provider_requests(
                        weak_vol, scope, requests,
                    )
                    .await;
                }
            }),
        )?;
        // The Debug protocol is filesystem-wide, so it is served by VolumesDirectory rather than
        // the volume. Like the Admin entry above, this holds a strong reference to
        // VolumesDirectory, which is permitted (see the note at the top of this function).
        let me = self.clone();
        svc_dir.add_entry(
            DebugMarker::PROTOCOL_NAME,
            vfs::service::host(move |requests| {
                let me = me.clone();
                async move {
                    let _ = me.handle_debug_requests(requests).await;
                }
            }),
        )?;
        volume.root().clone().register_additional_volume_services(&svc_dir)?;

        let scope = volume.admin_scope().clone();
        let mut flags = fio::PERM_READABLE | fio::PERM_WRITABLE;
        if as_blob {
            flags |= fio::PERM_EXECUTABLE;
        }
        vfs::directory::serve_on(Arc::clone(outgoing_dir), flags, scope, outgoing_dir_server_end);

        info!(
            store_id;
            "Serving volume, pager port koid={}",
            fasync::EHandle::local().port().koid().unwrap().raw_koid()
        );
        Ok(())
    }

    /// Creates and serves the volume with the given name.
    pub async fn create_and_serve_volume(
        self: &Arc<Self>,
        name: &str,
        outgoing_directory_server_end: ServerEnd<fio::DirectoryMarker>,
        mount_options: MountOptions,
        create_options: CreateOptions,
    ) -> Result<(), Error> {
        let mut guard = self.lock().await;
        let device = self.root_volume.filesystem().device();
        let crypt = mount_options
            .crypt
            .map(|crypt| Arc::new(RemoteCrypt::new_with_device(crypt, device)) as Arc<dyn Crypt>);
        let as_blob = mount_options.as_blob.unwrap_or(false);
        let guid = create_options.guid;
        let low_32_bit_object_ids = create_options.restrict_inode_ids_to_32_bit.unwrap_or(false);
        let volume = guard
            .create_or_mount_volume(
                name,
                crypt,
                Mode::Create { guid, low_32_bit_object_ids },
                as_blob,
            )
            .await?;
        self.serve_volume(&volume, outgoing_directory_server_end, as_blob)
            .context("failed to serve volume")?;
        guard.auto_unmount(volume.volume().store().store_object_id());
        Ok(())
    }

    /// Creates and mounts a new volume for remote in-process serving. If `crypt` is set, the
    /// volume will be encrypted.
    pub async fn create_and_mount_remote_volume(
        self: &Arc<Self>,
        name: &str,
        crypt: Option<Arc<dyn Crypt>>,
        options: CreateOptions,
        server_end: ServerEnd<ffxfs::RemoteVolumeMarker>,
    ) -> Result<(ffxfs::VolumeInfo, ffxfs::LayerSet, [u8; 16]), Error> {
        self.lock()
            .await
            .create_or_mount_remote_volume(
                name,
                crypt,
                Mode::Create {
                    guid: options.guid,
                    low_32_bit_object_ids: options.restrict_inode_ids_to_32_bit.unwrap_or(false),
                },
                server_end,
            )
            .await
    }

    /// Creates and mounts the volume with the given name for remote in-process serving.
    pub async fn create_and_serve_remote_volume(
        self: &Arc<Self>,
        name: &str,
        mount_options: MountOptions,
        create_options: CreateOptions,
        volume: ServerEnd<ffxfs::RemoteVolumeMarker>,
    ) -> Result<(ffxfs::VolumeInfo, ffxfs::LayerSet, [u8; 16]), Error> {
        ensure!(!mount_options.as_blob.unwrap_or(false), FxfsError::NotSupported);
        let device = self.root_volume.filesystem().device();
        let crypt = mount_options
            .crypt
            .map(|crypt| Arc::new(RemoteCrypt::new_with_device(crypt, device)) as Arc<dyn Crypt>);
        self.create_and_mount_remote_volume(name, crypt, create_options, volume).await
    }

    pub async fn mount_remote_volume(
        self: &Arc<Self>,
        name: &str,
        crypt: Option<Arc<dyn Crypt>>,
        server_end: ServerEnd<ffxfs::RemoteVolumeMarker>,
    ) -> Result<(ffxfs::VolumeInfo, ffxfs::LayerSet, [u8; 16]), Error> {
        self.lock().await.create_or_mount_remote_volume(name, crypt, Mode::Mount, server_end).await
    }

    #[cfg(any(test, feature = "testing"))]
    pub fn mounted_remote_volume(&self, store_id: u64) -> Option<Arc<FxRemoteVolume>> {
        match self.mounted_volumes.lock().get(&store_id).map(|m| &m.kind) {
            Some(MountedVolumeKind::Remote(remote)) => Some(remote.clone()),
            _ => None,
        }
    }

    async fn handle_volume_requests(
        self: &Arc<Self>,
        name: &str,
        mut requests: VolumeRequestStream,
        store_id: u64,
    ) -> Result<(), Error> {
        while let Some(request) = requests.try_next().await? {
            match request {
                VolumeRequest::Check { responder, options } => {
                    async move {
                        responder.send(self.handle_check(name, store_id, options).await.map_err(
                            |error| {
                                error!(error:?, store_id; "Failed to check volume");
                                map_to_raw_status(error)
                            },
                        ))
                    }
                    .trace(trace_future_args!("Volume::Check"))
                    .await?;
                }
                VolumeRequest::Mount { responder, outgoing_directory, options } => {
                    async move {
                        responder.send(
                            self.handle_mount(name, store_id, outgoing_directory, options)
                                .await
                                .map_err(|error| {
                                    error!(error:?, name, store_id; "Failed to mount volume");
                                    map_to_raw_status(error)
                                }),
                        )
                    }
                    .trace(trace_future_args!("Volume::Mount"))
                    .await?;
                }
                VolumeRequest::SetLimit { responder, bytes } => {
                    async move {
                        responder.send(self.handle_set_limit(store_id, bytes).await.map_err(
                            |error| {
                                error!(error:?, store_id; "Failed to set volume limit");
                                map_to_raw_status(error)
                            },
                        ))
                    }
                    .trace(trace_future_args!("Volume::SetLimit"))
                    .await?;
                }
                VolumeRequest::GetLimit { responder } => {
                    fxfs_trace::duration!("Volume::GetLimit");
                    responder.send(Ok(self.handle_get_limit(store_id)))?
                }
                VolumeRequest::GetInfo { responder } => {
                    async move {
                        let result = self.handle_get_info(store_id).await.map(|guid| {
                            fidl_fuchsia_fs_startup::VolumeInfo {
                                guid: Some(guid),
                                ..Default::default()
                            }
                        });
                        match result {
                            Ok(response) => responder.send(Ok(&response)),
                            Err(error) => {
                                error!(error:?, store_id; "Failed to get volume info");
                                responder.send(Err(map_to_raw_status(error)))
                            }
                        }
                    }
                    .trace(trace_future_args!("Volume::GetInfo"))
                    .await?;
                }
                VolumeRequest::MountRemote { responder, options, volume } => {
                    async move {
                        let result =
                            self.handle_mount_remote(name, store_id, options, volume).await;
                        match result {
                            Ok((info, initial_layers, guid)) => {
                                responder.send(Ok((info, initial_layers, &guid)))
                            }
                            Err(error) => {
                                error!(error:?, name, store_id; "Failed to mount remote volume");
                                responder.send(Err(map_to_raw_status(error)))
                            }
                        }
                    }
                    .trace(trace_future_args!("Volume::MountRemote"))
                    .await?;
                }
            }
        }
        Ok(())
    }

    pub fn memory_pressure_config(&self) -> &MemoryPressureConfig {
        &self.memory_pressure_config
    }

    /// Returns the global estimate of dirty pager bytes across all mounted volumes.
    pub(crate) fn pager_dirty_bytes(&self) -> u64 {
        self.pager_dirty_bytes_count.load()
    }

    /// Returns a listener for the next dirty-bytes-cleared notification on any volume.
    pub(crate) fn listen_dirty_bytes_cleared(&self) -> EventListener {
        self.dirty_bytes_cleared_event.listen()
    }

    /// Wakes all writers parked on the global dirty-byte ceiling (used on volume teardown and
    /// ceiling limit increases).
    pub(crate) fn notify_dirty_bytes_cleared(&self) {
        self.dirty_bytes_cleared_event.notify(usize::MAX);
    }

    /// Latches a background dirty-flush request on every mounted volume that currently has dirty
    /// pager bytes, so global writeback drains whichever volumes hold dirty pages without churning
    /// idle volumes.
    pub(crate) fn request_dirty_flush(&self) {
        for volume in self.mounted_volumes.lock().values() {
            match &volume.kind {
                MountedVolumeKind::Local(local) => {
                    if local.volume().pager_dirty_bytes() > 0 {
                        local.volume().request_dirty_flush();
                    }
                }
                MountedVolumeKind::Remote(remote) => {
                    if remote.pager_dirty_bytes() > 0 {
                        remote.request_dirty_flush();
                    }
                }
            }
        }
    }

    fn is_flush_required_to_dirty(&self, byte_count: u64) -> bool {
        let mem_pressure = self
            .mem_monitor
            .as_ref()
            .map(|mem_monitor| mem_monitor.level())
            .unwrap_or(MemoryPressureLevel::Normal);
        if !matches!(mem_pressure, MemoryPressureLevel::Critical) {
            return false;
        }

        let total_dirty = self.pager_dirty_bytes_count.load();
        total_dirty + byte_count >= self.max_dirty_bytes_when_critical.load(Ordering::Relaxed)
    }

    /// Reports that a certain number of bytes will be dirtied in a pager-backed VMO. If the memory
    /// pressure level is critical and fxfs has lots of dirty pages then a new task will be spawned
    /// onto `executor` guarded by `scope` to flush the dirty pages before `mark_dirty` is called.
    /// If the memory pressure level is not critical then `mark_dirty` will be synchronously called.
    pub fn report_pager_dirty(
        self: Arc<Self>,
        byte_count: u64,
        scope: &ExecutionScope,
        executor: &fasync::EHandle,
        mark_dirty: impl FnOnce() + Send + 'static,
    ) {
        if !self.is_flush_required_to_dirty(byte_count) {
            self.pager_dirty_bytes_count.fetch_add(byte_count);
            mark_dirty();
        } else if let Some(guard) = scope.try_active_guard() {
            executor.spawn_detached(FutureWithGuard::new(
                guard,
                async move {
                    let _flush_guard = self.critical_flush_lock.lock().await;

                    // Re-check the number of outstanding pager dirty bytes because another thread
                    // could have raced and flushed the volumes first.
                    if self.is_flush_required_to_dirty(byte_count) {
                        debug!(
                            "Flushing all volumes. Memory pressure is critical & dirty pager bytes \
                            ({} MiB) >= limit ({} MiB)",
                            self.pager_dirty_bytes_count.load() / MEBIBYTE,
                            self.max_dirty_bytes_when_critical.load(Ordering::Relaxed) / MEBIBYTE
                        );

                        let kinds: Vec<_> = self
                            .mounted_volumes
                            .lock()
                            .values()
                            .filter_map(|v| {
                                let guard = v.kind.try_active_guard()?;
                                Some((v.kind.clone(), guard))
                            })
                            .collect();
                        let flushes = FuturesUnordered::new();
                        for (kind, guard) in kinds {
                            flushes.push(async move {
                                kind.minimize_memory().await;
                                drop(kind);
                                drop(guard);
                            });
                        }

                        flushes.collect::<()>().await;
                    }
                    self.pager_dirty_bytes_count.fetch_add(byte_count);
                    mark_dirty();
                }
                .trace(trace_future_args!("flush-before-mark-dirty")),
            ))
        } else {
            // The scope is already shutting down; run `mark_dirty` synchronously so the pager
            // request is never dropped and global dirty accounting stays balanced.
            self.pager_dirty_bytes_count.fetch_add(byte_count);
            mark_dirty();
        }
    }

    /// Reports that a certain number of bytes were cleaned in a pager-backed VMO.
    pub fn report_pager_clean(&self, byte_count: u64) {
        let prev_dirty = self.pager_dirty_bytes_count.fetch_sub(byte_count);
        // TODO(https://fxbug.dev/452935329): Turn this into a real assert.
        debug_assert!(prev_dirty >= byte_count, "Underflowed dirty bytes.");

        if prev_dirty < byte_count {
            // An unlikely scenario, but if there was an underflow, reset the pager dirty bytes to
            // zero.
            self.pager_dirty_bytes_count.store(0);
        }
        self.dirty_bytes_cleared_event.notify(usize::MAX);
    }

    async fn handle_check(
        self: &Arc<Self>,
        name: &str,
        store_id: u64,
        options: CheckOptions,
    ) -> Result<(), Error> {
        // Hold the volumes lock across fsck and repair to prevent concurrent Mount/Check races
        // (fsck already takes commit locks).
        let guard = self.lock().await;
        let fs = self.root_volume.filesystem();
        let crypt = if let Some(crypt) = options.crypt {
            Some(Arc::new(RemoteCrypt::new_with_device(crypt, fs.device())) as Arc<dyn Crypt>)
        } else {
            None
        };
        let result = self.run_volume_fsck(fs.as_ref(), name, store_id, crypt.clone()).await?;
        info!(
            store_id:%,
            fragmentation:? = result.fragmentation,
            warnings = result.warnings.len();
            "Volume check complete"
        );
        if options.repair_warnings.unwrap_or(false) && !result.warnings.is_empty() {
            if fs.options().read_only {
                warn!(store_id; "Skipping warning repair on read-only filesystem");
            } else if guard.has_mount(store_id) {
                warn!(store_id; "Skipping warning repair on mounted volume");
            } else if let Some(store) = fs.object_manager().store(store_id) {
                fsck::repair_warnings(&store, crypt, &result.warnings).await;
            } else {
                warn!(store_id; "Store missing during warning repair");
            }
        }
        Ok(())
    }

    async fn handle_set_limit(self: &Arc<Self>, store_id: u64, bytes: u64) -> Result<(), Error> {
        let fs = self.root_volume.filesystem();
        if fs.allocator().get_owner_bytes_limit(store_id) == Some(bytes) {
            return Ok(());
        }
        let mut transaction = self
            .root_volume
            .volume_directory()
            .store()
            .new_transaction(lock_keys![], Options::default())
            .await?;
        fs.allocator().set_bytes_limit(&mut transaction, store_id, bytes)?;
        transaction.commit().await?;
        Ok(())
    }

    fn handle_get_limit(self: &Arc<Self>, store_id: u64) -> u64 {
        let fs = self.root_volume.filesystem();
        fs.allocator().get_owner_bytes_limit(store_id).unwrap_or_default()
    }

    async fn handle_get_info(self: &Arc<Self>, store_id: u64) -> Result<[u8; 16], Error> {
        let fs = self.root_volume.filesystem();
        let store =
            fs.object_manager().store(store_id).ok_or_else(|| anyhow!("Store not found"))?;
        Ok(store.guid())
    }

    async fn handle_mount(
        self: &Arc<Self>,
        name: &str,
        store_id: u64,
        outgoing_directory_server_end: ServerEnd<fio::DirectoryMarker>,
        options: MountOptions,
    ) -> Result<(), Error> {
        info!(name:%, store_id:%, options:?; "Received mount request");
        let device = self.root_volume.filesystem().device();
        let crypt = options
            .crypt
            .map(|crypt| Arc::new(RemoteCrypt::new_with_device(crypt, device)) as Arc<dyn Crypt>);
        let as_blob = options.as_blob.unwrap_or(false);
        let mut guard = self.lock().await;
        let volume = guard
            .create_or_mount_volume(name, crypt, Mode::Mount, as_blob)
            .await
            .context("failed to mount volume")?;
        self.serve_volume(&volume, outgoing_directory_server_end, as_blob)
            .context("failed to serve volume")?;
        guard.auto_unmount(volume.volume().store().store_object_id());
        Ok(())
    }

    async fn handle_mount_remote(
        self: &Arc<Self>,
        name: &str,
        store_id: u64,
        options: MountOptions,
        volume: ServerEnd<ffxfs::RemoteVolumeMarker>,
    ) -> Result<(ffxfs::VolumeInfo, ffxfs::LayerSet, [u8; 16]), Error> {
        info!(name:%, store_id:%, options:?; "Received mount remote request");
        ensure!(!options.as_blob.unwrap_or(false), FxfsError::NotSupported);
        let device = self.root_volume.filesystem().device();
        let crypt = options
            .crypt
            .map(|crypt| Arc::new(RemoteCrypt::new_with_device(crypt, device)) as Arc<dyn Crypt>);
        self.mount_remote_volume(name, crypt, volume).await
    }

    async fn handle_admin_requests(
        self: &Arc<Self>,
        mut stream: AdminRequestStream,
        store_id: u64,
    ) -> Result<(), Error> {
        // If the Admin protocol ever supports more methods, this should change to a while.
        if let Some(request) = stream.try_next().await.context("Reading request")? {
            match request {
                AdminRequest::Shutdown { responder } => {
                    info!(store_id; "Received shutdown request for volume");

                    let root_store = self.root_volume.volume_directory().store();
                    let fs = root_store.filesystem();
                    // Acquire `VolumesDirectory`'s lock before `txn_lock` to match `auto_unmount`,
                    // `create_or_mount_volume`, and `remove_volume`.
                    let mut guard = self.lock().await;
                    let _txn_guard = fs
                        .lock_manager()
                        .txn_lock(lock_keys![LockKey::object(
                            root_store.store_object_id(),
                            self.root_volume.volume_directory().object_id(),
                        )])
                        .await;

                    let maybe_volume = guard.unmount(store_id).await;
                    drop(guard);
                    responder
                        .send()
                        .unwrap_or_else(|e| warn!("Failed to send shutdown response: {}", e));

                    if let Ok(Some(volume)) = maybe_volume {
                        // NOTE: After calling this, this task might be dropped at the next await
                        // point.
                        volume.admin_scope().shutdown();
                    }

                    return Ok(());
                }
            }
        }
        Ok(())
    }

    /// Serves `fuchsia.fxfs.Debug` requests on `stream` until the client closes the connection or
    /// an error occurs.
    async fn handle_debug_requests(&self, mut stream: DebugRequestStream) -> Result<(), Error> {
        while let Some(request) = stream.try_next().await.context("Reading request")? {
            self.handle_debug_request(request).await.context("Sending response")?;
        }
        Ok(())
    }

    /// Sets a callback which is invoked when a volume is added.  When the volume is removed, this
    /// is called again with `None` as the second parameter. The root store is included along with
    /// volume so the volume's layers can be accessed. Note that this can only be set once per
    /// VolumesDirectory; repeated calls will panic.
    pub fn set_on_mount_callback<
        F: Fn(&str, Option<(MountedVolumeRef, Arc<ObjectStore>)>) + Send + Sync + 'static,
    >(
        &self,
        callback: F,
    ) {
        self.on_volume_added.set(Box::new(callback)).ok().unwrap();
    }

    pub async fn install_volume(
        self: &Arc<Self>,
        src: &str,
        image_file: &str,
        dst: &str,
    ) -> Result<(), Error> {
        let guard = self.lock().await;
        info!("installing {src}/{image_file} -> {dst}");
        {
            let mounted_volumes = self.mounted_volumes.lock();
            for MountedVolume { kind, .. } in mounted_volumes.values() {
                if kind.name() == src {
                    return Err(zx::Status::ALREADY_BOUND)
                        .with_context(|| format!("volume {src} is already mounted"));
                }
                if kind.name() == dst {
                    return Err(zx::Status::ALREADY_BOUND)
                        .with_context(|| format!("volume {dst} is already mounted"));
                }
            }
        }
        guard.volumes_directory.root_volume.install_volume(&src, &image_file, &dst).await?;

        // The above function ensures that we've deleted `src` and `dst` now exists. Before we
        // release `guard`, we need to update the entries in the volumes directory accordingly.
        guard
            .volumes_directory
            .directory_node()
            .remove_entry(src, /* must_be_directory: */ false)
            .unwrap();
        guard
            .volumes_directory
            .directory_node()
            .remove_entry(dst, /* must_be_directory: */ false)
            .unwrap();
        if let Some(fsck_inspect) = self.fsck_inspect.get() {
            fsck_inspect.remove_volume(src);
            fsck_inspect.remove_volume(dst);
        }
        let new_dst_object_id =
            match guard.volumes_directory.root_volume.volume_directory().lookup(dst).await? {
                Some((object_id, ObjectDescriptor::Volume, _)) => Ok(object_id),
                Some(_) => Err(FxfsError::Inconsistent),
                None => Err(FxfsError::NotFound),
            }?;
        self.add_directory_entry(dst, new_dst_object_id);

        info!("install complete");
        Ok(())
    }
}

#[cfg(test)]
pub(crate) fn serve_startup_volume_proxy(
    volumes_directory: &Arc<VolumesDirectory>,
    volume_name: &str,
) -> (fidl_fuchsia_fs_startup::VolumeProxy, vfs::ExecutionScope) {
    use vfs::ToObjectRequest;
    use vfs::service::ServiceLike;
    let scope = vfs::ExecutionScope::new();
    let entry = volumes_directory.directory_node().get_entry(volume_name).unwrap();
    let service = entry.into_any().downcast::<vfs::service::Service>().unwrap();
    let (proxy, server) = fidl::endpoints::create_proxy::<fidl_fuchsia_fs_startup::VolumeMarker>();
    service
        .connect(
            scope.clone(),
            Default::default(),
            &mut fio::Flags::PROTOCOL_SERVICE.to_object_request(server),
        )
        .unwrap();
    (proxy, scope)
}

struct PagerDirtyByteCount(AtomicU64);

impl PagerDirtyByteCount {
    pub fn new() -> Self {
        Self(AtomicU64::new(0))
    }

    pub fn fetch_add(&self, value: u64) -> u64 {
        let prev = self.0.fetch_add(value, Ordering::Relaxed);
        fxfs_trace::counter!("dirty-bytes", 0, "total" => prev.saturating_add(value));
        prev
    }

    pub fn fetch_sub(&self, value: u64) -> u64 {
        let prev = self.0.fetch_sub(value, Ordering::Relaxed);
        fxfs_trace::counter!("dirty-bytes", 0, "total" => prev.saturating_sub(value));
        prev
    }

    pub fn load(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }

    pub fn store(&self, value: u64) {
        self.0.store(value, Ordering::Relaxed);
        fxfs_trace::counter!("dirty-bytes", 0, "total" => value);
    }
}

#[cfg(test)]
mod tests {
    use super::{Mode, serve_startup_volume_proxy};
    use crate::fuchsia::RemoteCrypt;
    use crate::fuchsia::component::FsckInspect;
    use crate::fuchsia::driver_pager::TestVmoDriverPager;
    use crate::fuchsia::fxblob::testing::new_blob_fixture;
    use crate::fuchsia::memory_pressure::MemoryPressureLevel;
    use crate::fuchsia::remote_volume::DEFAULT_FIFO_CAPACITY_SLOTS;
    use crate::fuchsia::remote_volume::tests::RemoteVolumeClient;
    use crate::fuchsia::testing::{
        self, TestFixture, close_file_checked, open_dir_checked, open_file_checked,
    };
    use crate::fuchsia::volume::MemoryPressureConfig;
    use crate::fuchsia::volumes_directory::VolumesDirectory;
    use crate::testing::TestFixtureOptions;
    use diagnostics_assertions::{AnyProperty, assert_data_tree};
    use fidl::endpoints::{DiscoverableProtocolMarker, create_proxy, create_request_stream};
    use fidl_fuchsia_fs::AdminMarker;
    use fidl_fuchsia_fs_startup::{CheckOptions, CreateOptions, MountOptions, VolumeProxy};
    use fidl_fuchsia_fxfs as ffxfs;
    use fidl_fuchsia_fxfs::{
        CryptMarker, CryptRequest, DebugMarker, FxfsKey, KeyPurpose, ProfileIdentifier,
        ProfileManagerMarker, WrappedKey,
    };
    use fidl_fuchsia_io as fio;
    use fuchsia_async as fasync;
    use fuchsia_async::{TimeoutExt, unblock};
    use fuchsia_component_client::connect_to_protocol_at_dir_svc;
    use fuchsia_fs::file;
    use futures::future::{FusedFuture, join_all};
    use futures::{FutureExt, TryStreamExt, join};
    use fxfs::errors::FxfsError;
    use fxfs::filesystem::{
        FlushReason, ForceMajor, FxFilesystem, FxFilesystemBuilder, OpenFxFilesystem,
    };
    use fxfs::fsck::{FsckOptions, fsck, fsck_volume, fsck_volume_with_options, fsck_with_options};
    use fxfs::lock_keys;
    use fxfs::object_handle::{INVALID_OBJECT_ID, ObjectHandle};
    use fxfs::object_store::allocator::Allocator;
    use fxfs::object_store::project_id::ProjectId;
    use fxfs::object_store::transaction::{LockKey, Options};
    use fxfs::object_store::volume::root_volume;
    use fxfs::object_store::{
        AttributeId, AttributeKey, BytesAndNodes, NewChildStoreOptions, ObjectDescriptor,
        ObjectKey, ObjectStore, ObjectValue, StoreOptions,
    };
    use fxfs_crypto::Crypt;
    use fxfs_insecure_crypto::new_insecure_crypt;
    use refaults_vmo::PageFaultCounter;
    use std::sync::atomic::Ordering;
    use std::sync::{Arc, Weak};
    use std::task::Poll;
    use std::time::Duration;
    use storage_device::DeviceHolder;
    use storage_device::fake_device::FakeDevice;
    use storage_units::{BlockSize, page_size};
    use transaction_fifo::{FIFO_CLOSED_SIGNAL, FifoError};
    use vfs::execution_scope::ExecutionScope;
    use vfs::temp_clone::TempClonable;
    use zx::Status;
    async fn write_image_to_file(image: DeviceHolder, file: fio::FileProxy) {
        file.resize(image.size()).await.unwrap().expect("resize failed");
        let vmo = TempClonable::new(
            file.get_backing_memory(fio::VmoFlags::SHARED_BUFFER | fio::VmoFlags::WRITE)
                .await
                .unwrap()
                .expect("get backing memory failed"),
        );

        const CHUNK_READ_SIZE: usize = 131_072; /* 128 KiB */
        let mut buff = image.allocate_buffer(CHUNK_READ_SIZE).await;
        let total = image.size();
        let mut offset = 0;
        while offset < total {
            let amount = std::cmp::min(total - offset, CHUNK_READ_SIZE as u64);
            image.read(offset, buff.as_mut()).await.expect("image read failed");
            {
                // *NOTE*: We have to unblock our write to the VMO since it's pager backed and could
                // be running on the same thread as the filesystem is.
                let vmo = vmo.temp_clone();
                let data = buff.subslice(0..amount as usize).to_vec();
                let offset = offset;
                unblock(move || vmo.write(&data, offset)).await.expect("vmo write failed");
            }
            offset += amount;
        }
        assert_eq!(offset, total);
        file.sync().await.unwrap().expect("sync failed");
        file.close().await.unwrap().expect("close failed");
    }

    #[fuchsia::test]
    async fn test_volume_creation() {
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

        let crypt = Arc::new(new_insecure_crypt()) as Arc<dyn Crypt>;
        {
            let vol = volumes_directory
                .create_and_mount_volume(
                    "encrypted",
                    Some(crypt.clone()),
                    false,
                    CreateOptions::default(),
                )
                .await
                .expect("create encrypted volume failed");
            vol.volume().store().store_object_id()
        };

        volumes_directory.terminate().await;
        std::mem::drop(volumes_directory);
        filesystem.close().await.expect("close filesystem failed");
        let device = filesystem.take_device().await;
        device.reopen(false);
        let filesystem = FxFilesystem::open(device).await.unwrap();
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

        let error = volumes_directory
            .create_and_mount_volume(
                "encrypted",
                Some(crypt.clone()),
                false,
                CreateOptions::default(),
            )
            .await
            .err()
            .expect("Creating existing encrypted volume should fail");
        assert!(FxfsError::AlreadyExists.matches(&error));
    }

    #[fuchsia::test]
    async fn test_dirty_pages_accumulate_in_parent() {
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

        let crypt = Arc::new(new_insecure_crypt()) as Arc<dyn Crypt>;
        let vol = volumes_directory
            .create_and_mount_volume(
                "encrypted",
                Some(crypt.clone()),
                false,
                CreateOptions::default(),
            )
            .await
            .expect("create encrypted volume failed");
        let old_dirty = volumes_directory.pager_dirty_bytes_count.load();

        let new_dirty = {
            let (root, server_end) = create_proxy::<fio::DirectoryMarker>();
            vol.root().clone().serve(fio::PERM_READABLE | fio::PERM_WRITABLE, server_end);
            let f = open_file_checked(
                &root,
                "foo",
                fio::Flags::FLAG_MAYBE_CREATE
                    | fio::PERM_READABLE
                    | fio::PERM_WRITABLE
                    | fio::Flags::PROTOCOL_FILE,
                &Default::default(),
            )
            .await;
            let buf = vec![0xaa as u8; 8192];
            file::write(&f, buf.as_slice()).await.expect("Write");
            // It's important to check the dirty bytes before closing the file, as closing can
            // trigger a flush.
            volumes_directory.pager_dirty_bytes_count.load()
        };
        assert_ne!(old_dirty, new_dirty);

        volumes_directory.terminate().await;
        std::mem::drop(volumes_directory);
        filesystem.close().await.expect("close filesystem failed");
    }

    #[fuchsia::test]
    async fn test_volume_reopen() {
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

        let crypt = Arc::new(new_insecure_crypt()) as Arc<dyn Crypt>;
        let volume_id = {
            let vol = volumes_directory
                .create_and_mount_volume(
                    "encrypted",
                    Some(crypt.clone()),
                    false,
                    CreateOptions::default(),
                )
                .await
                .expect("create encrypted volume failed");
            vol.volume().store().store_object_id()
        };

        volumes_directory.terminate().await;
        std::mem::drop(volumes_directory);
        filesystem.close().await.expect("close filesystem failed");
        let device = filesystem.take_device().await;
        device.reopen(false);
        let filesystem = FxFilesystem::open(device).await.unwrap();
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

        {
            let vol = volumes_directory
                .mount_volume("encrypted", Some(crypt.clone()), false)
                .await
                .expect("open existing encrypted volume failed");
            assert_eq!(vol.volume().store().store_object_id(), volume_id);
        }

        volumes_directory.terminate().await;
        std::mem::drop(volumes_directory);
        filesystem.close().await.expect("close filesystem failed");
    }

    #[fuchsia::test]
    async fn test_volume_creation_unencrypted() {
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

        {
            let vol = volumes_directory
                .create_and_mount_volume("unencrypted", None, false, CreateOptions::default())
                .await
                .expect("create unencrypted volume failed");
            vol.volume().store().store_object_id()
        };

        volumes_directory.terminate().await;
        std::mem::drop(volumes_directory);
        filesystem.close().await.expect("close filesystem failed");
        let device = filesystem.take_device().await;
        device.reopen(false);
        let filesystem = FxFilesystem::open(device).await.unwrap();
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

        let error = volumes_directory
            .create_and_mount_volume("unencrypted", None, false, CreateOptions::default())
            .await
            .err()
            .expect("Creating existing unencrypted volume should fail");
        assert!(FxfsError::AlreadyExists.matches(&error));

        volumes_directory.terminate().await;
        std::mem::drop(volumes_directory);
        filesystem.close().await.expect("close filesystem failed");
    }

    #[fuchsia::test]
    async fn test_volume_reopen_unencrypted() {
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

        let volume_id = {
            let vol = volumes_directory
                .create_and_mount_volume("unencrypted", None, false, CreateOptions::default())
                .await
                .expect("create unencrypted volume failed");
            vol.volume().store().store_object_id()
        };

        volumes_directory.terminate().await;
        std::mem::drop(volumes_directory);
        filesystem.close().await.expect("close filesystem failed");
        let device = filesystem.take_device().await;
        device.reopen(false);
        let filesystem = FxFilesystem::open(device).await.unwrap();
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

        {
            let vol = volumes_directory
                .mount_volume("unencrypted", None, false)
                .await
                .expect("open existing unencrypted volume failed");
            assert_eq!(vol.volume().store().store_object_id(), volume_id);
        }

        volumes_directory.terminate().await;
        std::mem::drop(volumes_directory);
        filesystem.close().await.expect("close filesystem failed");
    }

    #[fuchsia::test]
    async fn test_volume_enumeration() {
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

        // Add an encrypted volume...
        let crypt = Arc::new(new_insecure_crypt()) as Arc<dyn Crypt>;
        {
            volumes_directory
                .create_and_mount_volume(
                    "encrypted",
                    Some(crypt.clone()),
                    false,
                    CreateOptions::default(),
                )
                .await
                .expect("create encrypted volume failed");
        };
        // And an unencrypted volume.
        {
            volumes_directory
                .create_and_mount_volume("unencrypted", None, false, CreateOptions::default())
                .await
                .expect("create unencrypted volume failed");
        };

        // Restart, so that we can test enumeration of unopened volumes.
        volumes_directory.terminate().await;
        std::mem::drop(volumes_directory);
        filesystem.close().await.expect("close filesystem failed");
        let device = filesystem.take_device().await;
        device.reopen(false);
        let filesystem = FxFilesystem::open(device).await.unwrap();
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

        let readdir = |dir: Arc<fio::DirectoryProxy>| async move {
            let status = dir.rewind().await.expect("FIDL call failed");
            Status::ok(status).expect("rewind failed");
            let (status, buf) = dir.read_dirents(fio::MAX_BUF).await.expect("FIDL call failed");
            Status::ok(status).expect("read_dirents failed");
            let mut entries = vec![];
            for res in fuchsia_fs::directory::parse_dir_entries(&buf) {
                entries.push(res.expect("Failed to parse entry").name);
            }
            entries
        };

        let dir_proxy = Arc::new(vfs::directory::serve_read_only(
            volumes_directory.directory_node().clone(),
            ExecutionScope::new(),
        ));
        let entries = readdir(dir_proxy.clone()).await;
        assert_eq!(entries, [".", "encrypted", "unencrypted"]);

        let _vol = volumes_directory
            .mount_volume("encrypted", Some(crypt.clone()), false)
            .await
            .expect("Open encrypted volume failed");

        // Ensure that the behaviour is the same after we've opened a volume.
        let entries = readdir(dir_proxy).await;
        assert_eq!(entries, [".", "encrypted", "unencrypted"]);

        volumes_directory.terminate().await;
        std::mem::drop(volumes_directory);
        filesystem.close().await.expect("close filesystem failed");
    }

    #[fuchsia::test]
    async fn test_get_info() {
        let device = DeviceHolder::new(FakeDevice::new(8192, 512));
        let filesystem = FxFilesystem::new_empty(device).await.unwrap();
        let root_volume = root_volume(filesystem.clone()).await.unwrap();
        let page_fault_counter =
            Arc::new(PageFaultCounter::new().expect("Failed to create PageFaultCounter"));
        let volumes_directory = VolumesDirectory::new(
            root_volume,
            Weak::new(),
            None,
            page_fault_counter,
            MemoryPressureConfig::default(),
        )
        .await
        .unwrap();

        let vol = volumes_directory
            .create_and_mount_volume("vol", None, false, CreateOptions::default())
            .await
            .expect("create_and_mount_volume failed");
        let guid = vol.volume().store().guid();

        let (volume_proxy, _scope) = serve_startup_volume_proxy(&volumes_directory, "vol");

        let info: fidl_fuchsia_fs_startup::VolumeInfo = volume_proxy
            .get_info()
            .await
            .expect("get_info failed")
            .expect("get_info returned error");
        assert_eq!(info.guid, Some(guid));

        volumes_directory.terminate().await;
    }

    #[fuchsia::test]
    async fn test_deleted_encrypted_volume_while_mounted() {
        const VOLUME_NAME: &str = "encrypted";

        let device = DeviceHolder::new(FakeDevice::new(8192, 512));
        let filesystem = FxFilesystem::new_empty(device).await.unwrap();
        let crypt = Arc::new(new_insecure_crypt()) as Arc<dyn Crypt>;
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
        volumes_directory
            .create_and_mount_volume(
                VOLUME_NAME,
                Some(crypt.clone()),
                false,
                CreateOptions::default(),
            )
            .await
            .expect("create encrypted volume failed");
        // We have the volume mounted so delete attempts should fail.
        assert!(
            FxfsError::AlreadyBound.matches(
                &volumes_directory
                    .remove_volume(VOLUME_NAME)
                    .await
                    .err()
                    .expect("Deleting volume should fail")
            )
        );
        volumes_directory.terminate().await;
        std::mem::drop(volumes_directory);
        filesystem.close().await.expect("close filesystem failed");
    }

    #[fuchsia::test]
    async fn test_mount_volume_using_volume_protocol() {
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

        let crypt = Arc::new(new_insecure_crypt()) as Arc<dyn Crypt>;
        let store_id = {
            let vol = volumes_directory
                .create_and_mount_volume(
                    "encrypted",
                    Some(crypt.clone()),
                    false,
                    CreateOptions::default(),
                )
                .await
                .expect("create encrypted volume failed");
            vol.volume().store().store_object_id()
        };
        volumes_directory.lock().await.unmount(store_id).await.expect("unmount failed");

        let (volume_proxy, _scope) = serve_startup_volume_proxy(&volumes_directory, "encrypted");

        let (dir_proxy, dir_server_end) = fidl::endpoints::create_proxy::<fio::DirectoryMarker>();

        let crypt_service = fxfs_crypt::CryptService::new();
        crypt_service
            .add_wrapping_key(0, fxfs_insecure_crypto::DATA_KEY.to_vec())
            .expect("add_wrapping_key failed");
        crypt_service
            .add_wrapping_key(1, fxfs_insecure_crypto::METADATA_KEY.to_vec())
            .expect("add_wrapping_key failed");
        crypt_service.set_active_key(KeyPurpose::Data, 0).expect("set_active_key failed");
        crypt_service.set_active_key(KeyPurpose::Metadata, 1).expect("set_active_key failed");
        let (client1, stream1) = create_request_stream();
        let (client2, stream2) = create_request_stream();

        join!(
            async {
                volume_proxy
                    .mount(
                        dir_server_end,
                        MountOptions { crypt: Some(client1), ..MountOptions::default() },
                    )
                    .await
                    .expect("mount (fidl) failed")
                    .expect("mount failed");

                open_file_checked(
                    &dir_proxy,
                    "root/test",
                    fio::PERM_READABLE | fio::PERM_WRITABLE | fio::Flags::FLAG_MAYBE_CREATE,
                    &Default::default(),
                )
                .await;

                // Attempting to mount again should fail with ALREADY_BOUND.
                let (_dir_proxy, dir_server_end) =
                    fidl::endpoints::create_proxy::<fio::DirectoryMarker>();

                assert_eq!(
                    Status::ok(
                        volume_proxy
                            .mount(
                                dir_server_end,
                                MountOptions { crypt: Some(client2), ..MountOptions::default() },
                            )
                            .await
                            .expect("mount (fidl) failed")
                            .expect_err("mount succeeded")
                    ),
                    Err(Status::ALREADY_BOUND)
                );

                std::mem::drop(dir_proxy);

                // The volume should get unmounted a short time later.
                let mut count = 0;
                loop {
                    if volumes_directory.lock().await.is_empty() {
                        break;
                    }
                    count += 1;
                    assert!(count <= 100);
                    fasync::Timer::new(Duration::from_millis(100)).await;
                }
            },
            async {
                crypt_service
                    .handle_request(fxfs_crypt::Services::Crypt(stream1))
                    .await
                    .expect("handle_request failed");
                crypt_service
                    .handle_request(fxfs_crypt::Services::Crypt(stream2))
                    .await
                    .expect("handle_request failed");
            }
        );
        // Make sure the background thread that actually calls terminate() on the volume finishes
        // before exiting the test. terminate() should be a no-op since we already verified
        // mounted_directories is empty, but the volume's terminate() future in the background task
        // may still be outstanding. As both the background task and VolumesDirectory::terminate()
        // hold the write lock, we use that to block until the background task has completed.
        volumes_directory.terminate().await;
    }

    #[fuchsia::test]
    #[ignore] // TODO(b/293917849) re-enable this test when de-flaked

    async fn test_volume_dir_races() {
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

        let crypt = Arc::new(new_insecure_crypt()) as Arc<dyn Crypt>;
        let store_id = {
            let vol = volumes_directory
                .create_and_mount_volume(
                    "encrypted",
                    Some(crypt.clone()),
                    false,
                    CreateOptions::default(),
                )
                .await
                .expect("create encrypted volume failed");
            vol.volume().store().store_object_id()
        };
        volumes_directory.lock().await.unmount(store_id).await.expect("unmount failed");

        let (volume_proxy, _scope) = serve_startup_volume_proxy(&volumes_directory, "encrypted");

        let crypt_service = Arc::new(fxfs_crypt::CryptService::new());
        crypt_service
            .add_wrapping_key(0, fxfs_insecure_crypto::DATA_KEY.to_vec())
            .expect("add_wrapping_key failed");
        crypt_service
            .add_wrapping_key(1, fxfs_insecure_crypto::METADATA_KEY.to_vec())
            .expect("add_wrapping_key failed");
        crypt_service.set_active_key(KeyPurpose::Data, 0).expect("set_active_key failed");
        crypt_service.set_active_key(KeyPurpose::Metadata, 1).expect("set_active_key failed");
        let (client1, stream1) = create_request_stream();
        let (client2, stream2) = create_request_stream();
        let crypt_service_clone = crypt_service.clone();
        let crypt_task1 = fasync::Task::spawn(async move {
            crypt_service_clone
                .handle_request(fxfs_crypt::Services::Crypt(stream1))
                .await
                .expect("handle_request failed");
        });
        let crypt_task2 = fasync::Task::spawn(async move {
            crypt_service
                .handle_request(fxfs_crypt::Services::Crypt(stream2))
                .await
                .expect("handle_request failed");
        });

        // Create two tasks each of mount and remove, and one to recreate the volume, so that we get
        // to exercise a wide variety of concurrent actions.
        // Delay remove and create a bit, since mount is slower due to FIDL.
        join!(
            async {
                let (_dir_proxy, dir_server_end) =
                    fidl::endpoints::create_proxy::<fio::DirectoryMarker>();
                if let Err(status) = volume_proxy
                    .mount(
                        dir_server_end,
                        MountOptions { crypt: Some(client1), ..MountOptions::default() },
                    )
                    .await
                    .expect("mount (fidl) failed")
                {
                    let status = Status::err_from_raw(status);
                    if status != Status::NOT_FOUND && status != Status::ALREADY_BOUND {
                        assert!(false, "Unexpected status {:}", status);
                    }
                }
            },
            async {
                let (_dir_proxy, dir_server_end) =
                    fidl::endpoints::create_proxy::<fio::DirectoryMarker>();
                if let Err(status) = volume_proxy
                    .mount(
                        dir_server_end,
                        MountOptions { crypt: Some(client2), ..MountOptions::default() },
                    )
                    .await
                    .expect("mount (fidl) failed")
                {
                    let status = Status::err_from_raw(status);
                    if status != Status::NOT_FOUND && status != Status::ALREADY_BOUND {
                        assert!(false, "Unexpected status {:}", status);
                    }
                }
            },
            async {
                let volumes_directory = volumes_directory.clone();
                let wait_time = rand::random_range(0..5);
                fasync::Timer::new(Duration::from_millis(wait_time)).await;
                if let Err(err) = volumes_directory.remove_volume("encrypted").await {
                    assert!(
                        FxfsError::NotFound.matches(&err) || FxfsError::AlreadyBound.matches(&err),
                        "Unexpected error {:?}",
                        err
                    );
                }
            },
            async {
                let volumes_directory = volumes_directory.clone();
                let wait_time = rand::random_range(0..5);
                fasync::Timer::new(Duration::from_millis(wait_time)).await;
                if let Err(err) = volumes_directory.remove_volume("encrypted").await {
                    assert!(
                        FxfsError::NotFound.matches(&err) || FxfsError::AlreadyBound.matches(&err),
                        "Unexpected error {:?}",
                        err
                    );
                }
            },
            async {
                let volumes_directory = volumes_directory.clone();
                let wait_time = rand::random_range(0..5);
                fasync::Timer::new(Duration::from_millis(wait_time)).await;
                let mut guard = volumes_directory.lock().await;
                match guard
                    .create_or_mount_volume(
                        "encrypted",
                        Some(crypt.clone()),
                        Mode::Create { guid: None, low_32_bit_object_ids: false },
                        false,
                    )
                    .await
                {
                    Ok(vol) => {
                        let store_id = vol.volume().store().store_object_id();
                        std::mem::drop(vol);
                        guard.unmount(store_id).await.expect("unmount failed");
                    }
                    Err(err) => {
                        assert!(
                            FxfsError::AlreadyExists.matches(&err)
                                || FxfsError::AlreadyBound.matches(&err),
                            "Unexpected error {:?}",
                            err
                        );
                    }
                }
            }
        );
        std::mem::drop(crypt_task1);
        std::mem::drop(crypt_task2);
        // Make sure the background thread that actually calls terminate() on the volume finishes
        // before exiting the test. terminate() should be a no-op since we already verified
        // mounted_directories is empty, but the volume's terminate() future in the background task
        // may still be outstanding. As both the background task and VolumesDirectory::terminate()
        // hold the write lock, we use that to block until the background task has completed.
        volumes_directory.terminate().await;
        filesystem.close().await.expect("close filesystem failed");
    }

    #[fuchsia::test]
    async fn test_shutdown_volume() {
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

        let crypt = Arc::new(new_insecure_crypt()) as Arc<dyn Crypt>;
        let vol = volumes_directory
            .create_and_mount_volume(
                "encrypted",
                Some(crypt.clone()),
                false,
                CreateOptions::default(),
            )
            .await
            .expect("create encrypted volume failed");

        let (dir_proxy, dir_server_end) = fidl::endpoints::create_proxy::<fio::DirectoryMarker>();

        volumes_directory.serve_volume(&vol, dir_server_end, false).expect("serve_volume failed");

        let admin_proxy = connect_to_protocol_at_dir_svc::<AdminMarker>(&dir_proxy)
            .expect("Unable to connect to admin service");

        admin_proxy.shutdown().await.expect("shutdown failed");

        assert!(volumes_directory.lock().await.is_empty());
    }

    #[fuchsia::test]
    async fn test_volume_debug_clear_caches() {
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

        let crypt = Arc::new(new_insecure_crypt()) as Arc<dyn Crypt>;
        let vol = volumes_directory
            .create_and_mount_volume("test_vol", Some(crypt), false, CreateOptions::default())
            .await
            .expect("create encrypted volume failed");

        let other_vol = volumes_directory
            .create_and_mount_volume("other_vol", None, false, CreateOptions::default())
            .await
            .expect("create second volume failed");

        let (dir_proxy, dir_server_end) = fidl::endpoints::create_proxy::<fio::DirectoryMarker>();
        volumes_directory.serve_volume(&vol, dir_server_end, false).expect("serve_volume failed");

        let (root, root_server_end) = create_proxy::<fio::DirectoryMarker>();
        vol.root().clone().serve(fio::PERM_READABLE | fio::PERM_WRITABLE, root_server_end);
        let file = open_file_checked(
            &root,
            "foo",
            fio::Flags::FLAG_MAYBE_CREATE
                | fio::PERM_READABLE
                | fio::PERM_WRITABLE
                | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;

        file.write(b"Hello, world!").await.expect("write fidl failed").expect("write failed");
        file.sync()
            .await
            .expect("sync fidl failed")
            .map_err(Status::err_from_raw)
            .expect("sync failed");

        let (other_root, other_root_server_end) = create_proxy::<fio::DirectoryMarker>();
        other_vol
            .root()
            .clone()
            .serve(fio::PERM_READABLE | fio::PERM_WRITABLE, other_root_server_end);
        let other_file = open_file_checked(
            &other_root,
            "bar",
            fio::Flags::FLAG_MAYBE_CREATE
                | fio::PERM_READABLE
                | fio::PERM_WRITABLE
                | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;
        other_file.write(b"Other volume").await.expect("write fidl failed").expect("write failed");
        other_file
            .sync()
            .await
            .expect("sync fidl failed")
            .map_err(Status::err_from_raw)
            .expect("sync failed");

        let (_, attrs) = file
            .get_attributes(fio::NodeAttributesQuery::ID)
            .await
            .expect("get_attributes fidl failed")
            .expect("get_attributes failed");
        let file_id = attrs.id.expect("missing file id");

        let (_, other_attrs) = other_file
            .get_attributes(fio::NodeAttributesQuery::ID)
            .await
            .expect("get_attributes fidl failed")
            .expect("get_attributes failed");
        let other_file_id = other_attrs.id.expect("missing other file id");

        let store = vol.volume().store();
        // Flush the store so that records are compacted into a PersistentLayer.
        store.flush().await.expect("flush failed");

        // Clear the tree cache so the lookup below misses TreeCache and reads from the
        // PersistentLayer on disk, populating both the layer chunk cache and TreeCache.
        store.tree().clear_cache();
        let _ = store
            .tree()
            .find(&fxfs::object_store::ObjectKey::object(file_id))
            .await
            .expect("tree find failed");

        let other_store = other_vol.volume().store();
        other_store.flush().await.expect("flush other store failed");
        other_store.tree().clear_cache();
        let _ = other_store
            .tree()
            .find(&fxfs::object_store::ObjectKey::object(other_file_id))
            .await
            .expect("other tree find failed");

        let layer_object_id =
            store.tree().immutable_layer_set().layers[0].handle().unwrap().object_id();

        // Verify all caches are populated prior to ClearCaches.
        assert!(vol.volume().dirent_cache().len() > 0);
        assert!(store.tree().cache_len() > 0);
        assert!(other_vol.volume().dirent_cache().len() > 0);
        assert!(other_store.tree().cache_len() > 0);
        assert!(store.key_manager().get(file_id).await.unwrap().is_some());
        assert!(
            filesystem.root_store().key_manager().get(layer_object_id).await.unwrap().is_none()
        );

        let debug_proxy = connect_to_protocol_at_dir_svc::<DebugMarker>(&dir_proxy)
            .expect("Unable to connect to debug service");

        debug_proxy.compact().await.expect("compact fidl failed").expect("compact failed");

        debug_proxy
            .clear_caches()
            .await
            .expect("clear_caches fidl failed")
            .expect("clear_caches failed");

        // Verify dirent cache and TreeCache are cleared across all mounted volumes.
        assert_eq!(vol.volume().dirent_cache().len(), 0);
        assert_eq!(store.tree().cache_len(), 0);
        assert_eq!(other_vol.volume().dirent_cache().len(), 0);
        assert_eq!(other_store.tree().cache_len(), 0);

        // Verify the file key is evicted from the volume store.
        assert!(store.key_manager().get(file_id).await.unwrap().is_none());

        // Verify reading from the encrypted volume continues to work after clearing caches.
        assert!(
            filesystem.root_store().key_manager().get(layer_object_id).await.unwrap().is_none()
        );
        let _ = store
            .tree()
            .find(&fxfs::object_store::ObjectKey::object(file_id))
            .await
            .expect("tree find after clear_caches failed");

        close_file_checked(file).await;
        close_file_checked(other_file).await;
        std::mem::drop(root);
        std::mem::drop(other_root);
        std::mem::drop(dir_proxy);
        std::mem::drop(vol);
        std::mem::drop(other_vol);
        volumes_directory.terminate().await;
        std::mem::drop(volumes_directory);
        filesystem.close().await.expect("close filesystem failed");
    }

    #[fuchsia::test]
    async fn test_byte_limit_persistence() {
        const BYTES_LIMIT_1: u64 = 123456;
        const BYTES_LIMIT_2: u64 = 456789;
        const VOLUME_NAME: &str = "A";
        let mut device = DeviceHolder::new(FakeDevice::new(8192, 512));
        {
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

            volumes_directory
                .create_and_mount_volume(VOLUME_NAME, None, false, CreateOptions::default())
                .await
                .expect("create unencrypted volume failed");

            let (volume_proxy, _scope) =
                serve_startup_volume_proxy(&volumes_directory, VOLUME_NAME);

            volume_proxy.set_limit(BYTES_LIMIT_1).await.unwrap().expect("To set limits");
            {
                let limits = (filesystem.allocator() as Arc<Allocator>).owner_byte_limits();
                assert_eq!(limits.len(), 1);
                assert_eq!(limits[0].1, BYTES_LIMIT_1);
            }

            volume_proxy.set_limit(BYTES_LIMIT_2).await.unwrap().expect("To set limits");
            {
                let limits = (filesystem.allocator() as Arc<Allocator>).owner_byte_limits();
                assert_eq!(limits.len(), 1);
                assert_eq!(limits[0].1, BYTES_LIMIT_2);
            }
            std::mem::drop(volume_proxy);
            volumes_directory.terminate().await;
            std::mem::drop(volumes_directory);
            filesystem.close().await.expect("close filesystem failed");
            device = filesystem.take_device().await;
        }
        device.ensure_unique();
        device.reopen(false);
        {
            let filesystem = FxFilesystem::open(device as DeviceHolder).await.unwrap();
            fsck(filesystem.clone()).await.expect("Fsck");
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
            {
                let limits = (filesystem.allocator() as Arc<Allocator>).owner_byte_limits();
                assert_eq!(limits.len(), 1);
                assert_eq!(limits[0].1, BYTES_LIMIT_2);
            }
            volumes_directory.remove_volume(VOLUME_NAME).await.expect("Volume deletion failed");
            {
                let limits = (filesystem.allocator() as Arc<Allocator>).owner_byte_limits();
                assert_eq!(limits.len(), 0);
            }
            volumes_directory.terminate().await;
            std::mem::drop(volumes_directory);
            filesystem.close().await.expect("close filesystem failed");
            device = filesystem.take_device().await;
        }
        device.ensure_unique();
        device.reopen(false);
        let filesystem = FxFilesystem::open(device as DeviceHolder).await.unwrap();
        fsck(filesystem.clone()).await.expect("Fsck");
        let limits = (filesystem.allocator() as Arc<Allocator>).owner_byte_limits();
        assert_eq!(limits.len(), 0);
    }

    struct VolumeInfo {
        _scope: vfs::ExecutionScope,
        volume_proxy: VolumeProxy,
        file_proxy: fio::FileProxy,
    }

    impl VolumeInfo {
        async fn new(volumes_directory: &Arc<VolumesDirectory>, name: &'static str) -> Self {
            let volume = volumes_directory
                .create_and_mount_volume(name, None, false, CreateOptions::default())
                .await
                .expect("create unencrypted volume failed");

            let (volume_dir_proxy, dir_server_end) =
                fidl::endpoints::create_proxy::<fio::DirectoryMarker>();
            volumes_directory
                .serve_volume(&volume, dir_server_end, false)
                .expect("serve_volume failed");

            let (volume_proxy, _scope) = serve_startup_volume_proxy(&volumes_directory, name);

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

            let file_proxy = open_file_checked(
                &root_proxy,
                "foo",
                fio::Flags::FLAG_MAYBE_CREATE
                    | fio::PERM_READABLE
                    | fio::PERM_WRITABLE
                    | fio::Flags::PROTOCOL_FILE,
                &Default::default(),
            )
            .await;
            VolumeInfo { _scope, volume_proxy, file_proxy }
        }
    }

    #[fuchsia::test]
    async fn test_limit_bytes() {
        const BYTES_LIMIT: u64 = 262_144; // 256KiB
        const BLOCK_SIZE: BlockSize = BlockSize::SIZE_512B;
        let device = DeviceHolder::new(FakeDevice::new(8192, BLOCK_SIZE.get() as u32));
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

        let vol = VolumeInfo::new(&volumes_directory, "foo").await;
        let old_info = {
            let (status, info) = vol.file_proxy.query_filesystem().await.expect("Getting fs info");
            assert_eq!(status, zx::sys::ZX_OK);
            let info = info.unwrap();
            // With no limit set, the total filesystem size should be returned.
            assert!(info.total_bytes > BYTES_LIMIT);
            info
        };

        vol.volume_proxy.set_limit(BYTES_LIMIT).await.unwrap().expect("To set limits");
        {
            let (status, info) = vol.file_proxy.query_filesystem().await.expect("Getting fs info");
            assert_eq!(status, zx::sys::ZX_OK);
            let new_info = info.unwrap();
            assert_eq!(new_info.total_bytes, BYTES_LIMIT);
            // Now since the limit is the volume limit, the space used should be the volume usage,
            // which should be strictly less than the filesystem.
            assert!(new_info.used_bytes < old_info.used_bytes);
        }

        let zeros = vec![0u8; BLOCK_SIZE.get() as usize];
        // First write should succeed.
        assert_eq!(
            vol.file_proxy
                .write(&zeros)
                .await
                .expect("Failed Write message")
                .expect("Failed write"),
            BLOCK_SIZE
        );
        // Likely to run out of space before writing the full limit due to overheads.
        for _ in (BLOCK_SIZE.get()..BYTES_LIMIT).step_by(BLOCK_SIZE.get() as usize) {
            match vol.file_proxy.write(&zeros).await.expect("Failed Write message") {
                Err(_) => break,
                Ok(b) if b < BLOCK_SIZE => break,
                _ => (),
            };
        }

        // Any further writes should fail with out of space.
        assert_eq!(
            vol.file_proxy
                .write(&zeros)
                .await
                .expect("Failed write message")
                .expect_err("Write should have been limited"),
            Status::NO_SPACE.into_raw()
        );

        // Double the limit and try again. We should have write space again.
        vol.volume_proxy.set_limit(BYTES_LIMIT * 2).await.unwrap().expect("To set limits");
        assert_eq!(
            vol.file_proxy
                .write(&zeros)
                .await
                .expect("Failed Write message")
                .expect("Failed write"),
            BLOCK_SIZE
        );

        vol.file_proxy.close().await.unwrap().expect("Failed to close file");
        volumes_directory.terminate().await;
        std::mem::drop(volumes_directory);
        filesystem.close().await.expect("close filesystem failed");
    }

    #[fuchsia::test]
    async fn test_limit_bytes_two_hit_device_limit() {
        const BYTES_LIMIT: u64 = 3_145_728; // 3MiB
        const BLOCK_SIZE: BlockSize = BlockSize::SIZE_512B;
        const BLOCK_COUNT: u64 = 8192;
        let device = DeviceHolder::new(FakeDevice::new(BLOCK_COUNT, BLOCK_SIZE.get() as u32));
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

        let a = VolumeInfo::new(&volumes_directory, "foo").await;
        let b = VolumeInfo::new(&volumes_directory, "bar").await;
        a.volume_proxy.set_limit(BYTES_LIMIT).await.unwrap().expect("To set limits");
        b.volume_proxy.set_limit(BYTES_LIMIT).await.unwrap().expect("To set limits");
        let mut a_written: u64 = 0;
        let mut b_written: u64 = 0;

        // Write chunks of BLOCK_SIZE.
        let zeros = vec![0u8; BLOCK_SIZE.get() as usize];

        // First write should succeed for both.
        assert_eq!(
            a.file_proxy.write(&zeros).await.expect("Failed Write message").expect("Failed write"),
            BLOCK_SIZE
        );
        a_written += BLOCK_SIZE;
        assert_eq!(
            b.file_proxy.write(&zeros).await.expect("Failed Write message").expect("Failed write"),
            BLOCK_SIZE
        );
        b_written += BLOCK_SIZE;

        // Likely to run out of space before writing the full limit due to overheads.
        for _ in (BLOCK_SIZE.get()..BYTES_LIMIT).step_by(BLOCK_SIZE.get() as usize) {
            match a.file_proxy.write(&zeros).await.expect("Failed Write message") {
                Err(_) => break,
                Ok(bytes) => {
                    a_written += bytes;
                    if bytes < BLOCK_SIZE {
                        break;
                    }
                }
            };
        }
        // Any further writes should fail with out of space.
        assert_eq!(
            a.file_proxy
                .write(&zeros)
                .await
                .expect("Failed write message")
                .expect_err("Write should have been limited"),
            Status::NO_SPACE.into_raw()
        );

        // Now write to the second volume. Likely to run out of space before writing the full limit
        // due to overheads.
        for _ in (BLOCK_SIZE.get()..BYTES_LIMIT).step_by(BLOCK_SIZE.get() as usize) {
            match b.file_proxy.write(&zeros).await.expect("Failed Write message") {
                Err(_) => break,
                Ok(bytes) => {
                    b_written += bytes;
                    if bytes < BLOCK_SIZE {
                        break;
                    }
                }
            };
        }
        // Any further writes should fail with out of space.
        assert_eq!(
            b.file_proxy
                .write(&zeros)
                .await
                .expect("Failed write message")
                .expect_err("Write should have been limited"),
            Status::NO_SPACE.into_raw()
        );

        // Second volume should have failed very early.
        assert!(BLOCK_SIZE * BLOCK_COUNT - BYTES_LIMIT >= b_written);
        // First volume should have gotten further.
        assert!(BLOCK_SIZE * BLOCK_COUNT - BYTES_LIMIT <= a_written);

        a.file_proxy.close().await.unwrap().expect("Failed to close file");
        b.file_proxy.close().await.unwrap().expect("Failed to close file");
        volumes_directory.terminate().await;
        std::mem::drop(volumes_directory);
        filesystem.close().await.expect("close filesystem failed");
    }

    #[fuchsia::test(threads = 10)]
    async fn test_profile_start() {
        const PREMOUNT_BLOB: &str = "premount_blob";
        const PREMOUNT_NOBLOB: &str = "premount_noblob";
        const LIVE_BLOB: &str = "live_blob";
        const LIVE_NOBLOB: &str = "live_noblob";

        const RECORDING_NAME: &str = "foo";

        let device = {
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
            volumes_directory
                .create_and_mount_volume(PREMOUNT_BLOB, None, true, CreateOptions::default())
                .await
                .unwrap();
            volumes_directory
                .create_and_mount_volume(PREMOUNT_NOBLOB, None, false, CreateOptions::default())
                .await
                .unwrap();
            volumes_directory
                .create_and_mount_volume(LIVE_BLOB, None, true, CreateOptions::default())
                .await
                .unwrap();
            volumes_directory
                .create_and_mount_volume(LIVE_NOBLOB, None, false, CreateOptions::default())
                .await
                .unwrap();

            volumes_directory.terminate().await;
            std::mem::drop(volumes_directory);
            filesystem.close().await.expect("Filesystem close");
            filesystem.take_device().await
        };

        device.ensure_unique();
        device.reopen(false);
        let device = {
            let filesystem = FxFilesystem::open(device as DeviceHolder).await.unwrap();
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

            // Premount volumes.
            let _premount_blob = volumes_directory
                .mount_volume(PREMOUNT_BLOB, None, true)
                .await
                .expect("Reopen volume");
            let _premount_noblob = volumes_directory
                .mount_volume(PREMOUNT_NOBLOB, None, false)
                .await
                .expect("Reopen volume");

            // Start the recording, let it run a really long time, it doesn't need to end for this
            // test. If it does wait this long then it should trigger test timeouts.
            volumes_directory
                .clone()
                .record_and_replay_profile(None, RECORDING_NAME.to_owned(), 600)
                .await
                .expect("Recording");

            // Live mount volumes.
            let _live_blob =
                volumes_directory.mount_volume(LIVE_BLOB, None, true).await.expect("Reopen volume");
            let _live_noblob = volumes_directory
                .mount_volume(LIVE_NOBLOB, None, false)
                .await
                .expect("Reopen volume");

            // Wait for the recordings to finish.
            volumes_directory.stop_profile_tasks().await;

            volumes_directory.terminate().await;
            std::mem::drop(volumes_directory);
            filesystem.close().await.expect("Filesystem close");
            filesystem.take_device().await
        };

        device.ensure_unique();
        device.reopen(false);
        let filesystem = FxFilesystem::open(device as DeviceHolder).await.unwrap();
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

            let _premount_blob = volumes_directory
                .mount_volume(PREMOUNT_BLOB, None, true)
                .await
                .expect("Reopen volume");
            let _premount_noblob = volumes_directory
                .mount_volume(PREMOUNT_NOBLOB, None, false)
                .await
                .expect("Reopen volume");
            let _live_blob =
                volumes_directory.mount_volume(LIVE_BLOB, None, true).await.expect("Reopen volume");
            let _live_noblob = volumes_directory
                .mount_volume(LIVE_NOBLOB, None, false)
                .await
                .expect("Reopen volume");

            // Verify which recordings ran based on the saved recordings.
            assert_eq!(
                volumes_directory
                    .delete_profile(PREMOUNT_BLOB, RECORDING_NAME)
                    .await
                    .expect_err("Blob volume should not have recorded a profile in Fxfs"),
                zx::Status::NOT_FOUND
            );
            volumes_directory
                .delete_profile(PREMOUNT_NOBLOB, RECORDING_NAME)
                .await
                .expect("Finding profile to delete.");
            assert_eq!(
                volumes_directory
                    .delete_profile(LIVE_BLOB, RECORDING_NAME)
                    .await
                    .expect_err("Blob volume should not have recorded a profile in Fxfs"),
                zx::Status::NOT_FOUND
            );
            volumes_directory
                .delete_profile(LIVE_NOBLOB, RECORDING_NAME)
                .await
                .expect("Finding profile to delete.");

            volumes_directory.terminate().await;
        }

        filesystem.close().await.expect("Filesystem close");
    }

    #[fuchsia::test(threads = 10)]
    async fn test_profile_stop() {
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
        let volume = volumes_directory
            .create_and_mount_volume("foo", None, false, CreateOptions::default())
            .await
            .unwrap();

        // Run the recording with no time at all and ensure that it still shuts down properly.
        volumes_directory
            .clone()
            .record_and_replay_profile(None, "foo".to_owned(), 0)
            .await
            .expect("Recording");

        // Delete will succeed once the profile is completed.
        while volumes_directory.delete_profile("foo", "foo").await.is_err() {
            fasync::Timer::new(Duration::from_millis(10)).await;
        }

        std::mem::drop(volume);
        volumes_directory.terminate().await;
        std::mem::drop(volumes_directory);
        filesystem.close().await.expect("Filesystem close");
    }

    #[fuchsia::test(threads = 10)]
    async fn test_delete_profile() {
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
        let volume = volumes_directory
            .create_and_mount_volume("foo", None, false, CreateOptions::default())
            .await
            .unwrap();

        volumes_directory
            .clone()
            .record_and_replay_profile(None, "foo".to_owned(), 600)
            .await
            .expect("Recording");

        // Deletion fails during in-flight recording.
        assert_eq!(
            volumes_directory.delete_profile("foo", "foo").await.expect_err("File shouldn't exist"),
            Status::SHOULD_WAIT
        );

        volumes_directory.stop_profile_tasks().await;

        // Missing volume name.
        assert_eq!(
            volumes_directory.delete_profile("bar", "foo").await.expect_err("File shouldn't exist"),
            Status::NOT_FOUND
        );

        // Missing Profile name.
        assert_eq!(
            volumes_directory.delete_profile("foo", "bar").await.expect_err("File shouldn't exist"),
            Status::NOT_FOUND
        );

        // Deletion should now succeed as the profile will be placed as part of `finish_profiling()`
        volumes_directory.delete_profile("foo", "foo").await.expect("Deleting");

        // Deletion fails as the file shouldn't exist anymore.
        assert_eq!(
            volumes_directory.delete_profile("foo", "foo").await.expect_err("File shouldn't exist"),
            Status::NOT_FOUND
        );

        std::mem::drop(volume);
        volumes_directory.terminate().await;
        std::mem::drop(volumes_directory);
        filesystem.close().await.expect("Filesystem close");
    }

    #[fuchsia::test(threads = 10)]
    async fn test_profile_start_single_volume() {
        const TEST_VOLUME: &str = "test_1234";
        const TEST_RECORDING: &str = "test_5678";
        let crypt = Arc::new(new_insecure_crypt()) as Arc<dyn Crypt>;

        let fixture = TestFixture::new().await;
        {
            let volumes_directory = fixture.volumes_directory();
            // Start recording for volume that doesn't exist.
            assert_eq!(
                volumes_directory
                    .record_and_replay_profile(
                        Some(TEST_VOLUME.to_owned()),
                        TEST_RECORDING.to_owned(),
                        1
                    )
                    .await
                    .expect_err("Volumes doesn't exist yet"),
                Status::NOT_FOUND
            );

            // Create the volume unmounted.
            {
                let volume = volumes_directory
                    .create_and_mount_volume(
                        TEST_VOLUME,
                        Some(crypt.clone()),
                        false,
                        CreateOptions::default(),
                    )
                    .await
                    .unwrap();
                volumes_directory
                    .lock()
                    .await
                    .unmount(volume.volume().store().store_object_id())
                    .await
                    .expect("unmount failed");
            }

            // Start recording for volume that is not mounted.
            assert_eq!(
                volumes_directory
                    .record_and_replay_profile(
                        Some(TEST_VOLUME.to_owned()),
                        TEST_RECORDING.to_owned(),
                        1
                    )
                    .await
                    .expect_err("Volumes doesn't exist yet"),
                Status::UNAVAILABLE
            );

            // Remount the volume and try again.
            let volume = volumes_directory
                .mount_volume(TEST_VOLUME, Some(crypt.clone()), false)
                .await
                .expect("Remount volume");
            volumes_directory
                .record_and_replay_profile(
                    Some(TEST_VOLUME.to_owned()),
                    TEST_RECORDING.to_owned(),
                    1,
                )
                .await
                .expect("Starting recording");

            // Stop the recording and check that it was created on the new volume.
            volumes_directory.stop_profile_tasks().await;
            {
                let profile_dir = volume.volume().get_profile_directory().await.unwrap();
                assert!(profile_dir.lookup(TEST_RECORDING).await.unwrap().is_some());
            }

            // Should be no recording for the other volume.
            {
                let profile_dir = fixture.volume().volume().get_profile_directory().await.unwrap();
                assert!(profile_dir.lookup(TEST_RECORDING).await.unwrap().is_none());
            }
        }
        fixture.close().await;
    }

    #[fuchsia::test(threads = 10)]
    async fn test_record_xor_replay_profile_blob() {
        let fixture = new_blob_fixture().await;
        {
            let volumes_directory = fixture.volumes_directory().clone();
            let identifier = ProfileIdentifier::BlobHash([0u8; 32]);

            let err = volumes_directory
                .record_xor_replay_profile("blob".to_owned(), identifier, 600)
                .await
                .expect_err("record_xor_replay_profile should not be supported on blob volumes");
            assert_eq!(err, zx::Status::NOT_SUPPORTED);
        }
        fixture.close().await;
    }

    #[fuchsia::test(threads = 10)]
    async fn test_record_xor_replay_profile_file() {
        use crate::fuchsia::file::FxFile;
        use crate::fuchsia::pager::PagerBacked;

        let fixture = TestFixture::new_unencrypted().await;
        let object_id = {
            // 1. Create a file.
            let file_proxy = open_file_checked(
                fixture.root(),
                "foo",
                fio::Flags::FLAG_MAYBE_CREATE
                    | fio::PERM_READABLE
                    | fio::PERM_WRITABLE
                    | fio::Flags::PROTOCOL_FILE,
                &Default::default(),
            )
            .await;

            let data = vec![88u8; 1024];
            file::write(&file_proxy, &data).await.expect("Write failed");
            file_proxy
                .get_attributes(fio::NodeAttributesQuery::ID)
                .await
                .unwrap()
                .expect("get_id")
                .1
                .id
                .expect("Missing id")
        };

        let device = fixture.close().await;
        device.ensure_unique();

        device.reopen(false);
        let fixture = TestFixture::open(
            device,
            TestFixtureOptions { encrypted: false, format: false, ..Default::default() },
        )
        .await;
        {
            let volumes_directory = fixture.volumes_directory().clone();
            let identifier = ProfileIdentifier::ObjectId(object_id);

            // New profile, should record.
            volumes_directory
                .clone()
                .record_xor_replay_profile("vol".to_owned(), identifier, 600)
                .await
                .expect("Starting record_xor_replay_profile recording");

            // Trigger page faults by reading the VMO.
            let file_proxy = open_file_checked(
                fixture.root(),
                "foo",
                fio::PERM_READABLE | fio::Flags::PROTOCOL_FILE,
                &Default::default(),
            )
            .await;
            let vmo = file_proxy
                .get_backing_memory(fio::VmoFlags::READ)
                .await
                .unwrap()
                .expect("Getting vmo");
            let mut buf = vec![0u8; 1024];
            vmo.read(&mut buf, 0).unwrap();

            volumes_directory.stop_profile_tasks().await;
        }

        let device = fixture.close().await;
        device.ensure_unique();

        device.reopen(false);
        let fixture = TestFixture::open(
            device,
            TestFixtureOptions { encrypted: false, format: false, ..Default::default() },
        )
        .await;
        {
            let volumes_directory = fixture.volumes_directory().clone();
            let identifier = ProfileIdentifier::ObjectId(object_id);

            // Verify initially nothing is paged in.
            let file_node = fixture
                .volume()
                .volume()
                .get_or_load_node(
                    object_id,
                    ObjectDescriptor::File,
                    Some(fixture.volume().root_dir()),
                )
                .await
                .expect("get_or_load_node failed")
                .into_any()
                .downcast::<FxFile>()
                .expect("Expected FxFile");
            assert_eq!(file_node.vmo().info().unwrap().populated_bytes, 0);

            volumes_directory
                .clone()
                .record_xor_replay_profile("vol".to_owned(), identifier, 600)
                .await
                .expect("Starting record_xor_replay_profile replay");

            // Await all data being played back.
            async {
                while file_node.vmo().info().unwrap().populated_bytes == 0 {
                    fasync::Timer::new(Duration::from_millis(25)).await;
                }
            }
            .on_timeout(Duration::from_secs(60), || panic!("Replay did not page in for all VMOs"))
            .await;

            volumes_directory.stop_profile_tasks().await;
        }
        fixture.close().await;
    }

    #[fuchsia::test(threads = 10)]
    async fn test_record_xor_replay_profile_unsupported_for_directory() {
        use crate::fuchsia::node::FxNode;

        let fixture = TestFixture::new_unencrypted().await;
        {
            let dir_object_id = fixture.volume().root_dir().object_id();
            let volumes_directory = fixture.volumes_directory().clone();
            let identifier = ProfileIdentifier::ObjectId(dir_object_id);

            let err = volumes_directory
                .clone()
                .record_xor_replay_profile("vol".to_owned(), identifier, 600)
                .await
                .expect_err("Expected NOT_SUPPORTED for directory");
            assert_eq!(err, zx::Status::NOT_SUPPORTED);
        }

        fixture.close().await;
    }

    #[fuchsia::test(threads = 10)]
    async fn test_record_xor_replay_profile_fails_if_unlinked() {
        let fixture = TestFixture::new_unencrypted().await;
        let (file_proxy, object_id) = {
            let file_proxy = open_file_checked(
                fixture.root(),
                "foo",
                fio::Flags::FLAG_MAYBE_CREATE
                    | fio::PERM_READABLE
                    | fio::PERM_WRITABLE
                    | fio::Flags::PROTOCOL_FILE,
                &Default::default(),
            )
            .await;
            let object_id = file_proxy
                .get_attributes(fio::NodeAttributesQuery::ID)
                .await
                .unwrap()
                .expect("get_id")
                .1
                .id
                .expect("Missing id");
            (file_proxy, object_id)
        };

        // Unlink and close the file so it is purged.
        fixture
            .root()
            .unlink("foo", &fio::UnlinkOptions::default())
            .await
            .unwrap()
            .expect("unlink failed");
        file_proxy.close().await.expect("FIDL call failed").expect("close failed");

        {
            let volumes_directory = fixture.volumes_directory().clone();
            let identifier = ProfileIdentifier::ObjectId(object_id);

            let err = volumes_directory
                .clone()
                .record_xor_replay_profile("vol".to_owned(), identifier, 600)
                .await
                .expect_err("Expected NOT_FOUND for unlinked file");
            assert_eq!(err, zx::Status::NOT_FOUND);
        }

        fixture.close().await;
    }

    #[fuchsia::test(threads = 10)]
    async fn test_record_xor_replay_profile_fails_if_unlinked_while_open() {
        let fixture = TestFixture::new_unencrypted().await;
        let (file_proxy, object_id) = {
            let file_proxy = open_file_checked(
                fixture.root(),
                "foo",
                fio::Flags::FLAG_MAYBE_CREATE
                    | fio::PERM_READABLE
                    | fio::PERM_WRITABLE
                    | fio::Flags::PROTOCOL_FILE,
                &Default::default(),
            )
            .await;
            let object_id = file_proxy
                .get_attributes(fio::NodeAttributesQuery::ID)
                .await
                .unwrap()
                .expect("get_id")
                .1
                .id
                .expect("Missing id");
            (file_proxy, object_id)
        };

        // Unlink the file while it is still open by file_proxy.
        fixture
            .root()
            .unlink("foo", &fio::UnlinkOptions::default())
            .await
            .unwrap()
            .expect("unlink failed");

        {
            let volumes_directory = fixture.volumes_directory().clone();
            let identifier = ProfileIdentifier::ObjectId(object_id);

            // The file is still open, but it is in the graveyard, so any profile we recorded would
            // be purged along with the file once the last handle closes. Reject it.
            let err = volumes_directory
                .clone()
                .record_xor_replay_profile("vol".to_owned(), identifier, 600)
                .await
                .expect_err("Expected NOT_FOUND for unlinked file that is still open");
            assert_eq!(err, zx::Status::NOT_FOUND);
        }

        drop(file_proxy);
        fixture.close().await;
    }

    // A file that has been truncated may have a `Trim` graveyard entry while remaining perfectly
    // live. That must not be confused with the `Some` entry that marks an object for purging.
    #[fuchsia::test(threads = 10)]
    async fn test_record_xor_replay_profile_succeeds_after_truncate() {
        let fixture = TestFixture::new_unencrypted().await;
        let file_proxy = open_file_checked(
            fixture.root(),
            "foo",
            fio::Flags::FLAG_MAYBE_CREATE
                | fio::PERM_READABLE
                | fio::PERM_WRITABLE
                | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;
        let object_id = file_proxy
            .get_attributes(fio::NodeAttributesQuery::ID)
            .await
            .unwrap()
            .expect("get_id")
            .1
            .id
            .expect("Missing id");

        // Grow the file and then truncate it back down, which may leave a `Trim` graveyard entry.
        file_proxy.resize(1_048_576).await.expect("FIDL call failed").expect("resize failed");
        file_proxy.resize(0).await.expect("FIDL call failed").expect("resize failed");

        {
            let volumes_directory = fixture.volumes_directory().clone();
            let identifier = ProfileIdentifier::ObjectId(object_id);

            volumes_directory
                .clone()
                .record_xor_replay_profile("vol".to_owned(), identifier, 600)
                .await
                .expect("Profiling a live, recently truncated file should succeed");

            volumes_directory.stop_profile_tasks().await;
        }

        file_proxy.close().await.expect("FIDL call failed").expect("close failed");
        fixture.close().await;
    }

    // Unlinking while a recording is in progress must not purge the file, because the recording
    // handle holds an open count. The purge should happen once the recording finishes.
    #[fuchsia::test(threads = 10)]
    async fn test_record_xor_replay_profile_unlink_during_recording() {
        let fixture = TestFixture::new_unencrypted().await;
        let file_proxy = open_file_checked(
            fixture.root(),
            "foo",
            fio::Flags::FLAG_MAYBE_CREATE
                | fio::PERM_READABLE
                | fio::PERM_WRITABLE
                | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;
        let object_id = file_proxy
            .get_attributes(fio::NodeAttributesQuery::ID)
            .await
            .unwrap()
            .expect("get_id")
            .1
            .id
            .expect("Missing id");

        // Borrow rather than clone: an extra `Arc<ObjectStore>` alive at `fixture.close()` would
        // trip the fixture's check for dangling device references.
        let store = fixture.volume().volume().store();
        let graveyard_id = store.graveyard_directory_object_id();

        {
            let volumes_directory = fixture.volumes_directory().clone();
            let identifier = ProfileIdentifier::ObjectId(object_id);

            volumes_directory
                .clone()
                .record_xor_replay_profile("vol".to_owned(), identifier, 600)
                .await
                .expect("Starting record_xor_replay_profile recording");

            // Unlink and close while the recording is active. The recording handle holds an open
            // count, so the tombstone must be deferred rather than run now.
            fixture
                .root()
                .unlink("foo", &fio::UnlinkOptions::default())
                .await
                .unwrap()
                .expect("unlink failed");
            file_proxy.close().await.expect("FIDL call failed").expect("close failed");

            // Drain the graveyard queue. Anything that was going to purge the object has now had
            // its chance, so the assertions below distinguish "deferred" from "merely slow".
            fixture.fs().graveyard().flush().await;

            assert!(
                store.tree().find(&ObjectKey::object(object_id)).await.unwrap().is_some(),
                "Object must not be purged while a recording holds it open",
            );
            assert!(
                matches!(
                    store
                        .tree()
                        .find_value(&ObjectKey::graveyard_entry(graveyard_id, object_id))
                        .await
                        .unwrap(),
                    Some(ObjectValue::Some)
                ),
                "Object should be in the graveyard awaiting purge",
            );

            // Completes the recording and drops the handle, releasing the open count.
            volumes_directory.stop_profile_tasks().await;
        }

        // The deferred purge must now actually run, rather than leaking the object.
        fixture.fs().graveyard().flush().await;

        assert!(
            store.tree().find(&ObjectKey::object(object_id)).await.unwrap().is_none(),
            "Object should be purged once the recording handle is dropped",
        );
        assert!(
            store
                .tree()
                .find_value(&ObjectKey::graveyard_entry(graveyard_id, object_id))
                .await
                .unwrap()
                .is_none(),
            "Graveyard entry should be removed once the object is purged",
        );
        assert!(
            store
                .tree()
                .find(&ObjectKey::attribute(
                    object_id,
                    AttributeId::PROFILE_RECORDING,
                    AttributeKey::Attribute,
                ))
                .await
                .unwrap()
                .is_none(),
            "Profile recording attribute should not outlive the object",
        );

        fixture.close().await;
    }

    #[fuchsia::test]
    async fn test_handle_profile_request() {
        let fixture = TestFixture::new().await;
        {
            let (proxy, mut stream) =
                fidl::endpoints::create_proxy_and_stream::<ProfileManagerMarker>();
            let volumes = fixture.volumes_directory().clone();
            let scope = fasync::Scope::new();
            scope.spawn(async move {
                while let Some(req) = stream.try_next().await.unwrap() {
                    volumes.handle_profile_request(req).await.unwrap();
                }
            });

            proxy.stop_tasks().await.unwrap().unwrap();
            assert!(proxy.delete("nonexistent_vol", "prof").await.unwrap().is_err());

            drop(proxy);
            scope.join().await;
        }
        fixture.close().await;
    }

    #[fuchsia::test(threads = 10)]
    async fn test_delete_volume_while_flushing() {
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
        let name = "vol";
        let volume = volumes_directory
            .create_and_mount_volume(name, None, false, CreateOptions::default())
            .await
            .unwrap();
        let mut transaction = filesystem
            .root_store()
            .new_transaction(
                lock_keys![LockKey::object(
                    volume.volume().store().store_object_id(),
                    volume.root_dir().directory().object_id()
                )],
                Options::default(),
            )
            .await
            .unwrap();
        volume
            .root_dir()
            .directory()
            .create_child_file(&mut transaction, "foo")
            .await
            .expect("create_child_file failed");
        transaction.commit().await.expect("commit failed");
        volumes_directory
            .lock()
            .await
            .unmount(volume.volume().store().store_object_id())
            .await
            .expect("unmount failed");

        let filesystem_clone = filesystem.clone();
        let filesystem_clone2 = filesystem.clone();
        let volumes_directory_clone1 = volumes_directory.clone();
        let volumes_directory_clone2 = volumes_directory.clone();
        let root_store_object_id = filesystem.root_store().store_object_id();
        let store_info_object_id = volume.volume().store().store_info_handle_object_id().unwrap();
        join!(
            async move {
                // Take a lock that the EndFlush transaction requires, so we interleave removing
                // the volume between StartFlush and EndFlush.  Release it on a timer since once the
                // volume is deleted, `remove_volume` needs to take this lock as well to tombstone
                // the store info.
                let _guard = filesystem_clone2
                    .lock_manager()
                    .read_lock(lock_keys![LockKey::object(
                        root_store_object_id,
                        store_info_object_id,
                    )])
                    .await;
                fasync::Timer::new(Duration::from_millis(200)).await;
            },
            async move {
                filesystem_clone.journal().force_compact().await.expect("Compact failed");
            },
            async move {
                if let Err(e) = volumes_directory_clone1.remove_volume(name).await {
                    if !FxfsError::NotFound.matches(&e) {
                        panic!("remove_volume failed: {e:?}");
                    }
                }
            },
            async move {
                if let Err(e) = volumes_directory_clone2.remove_volume(name).await {
                    if !FxfsError::NotFound.matches(&e) {
                        panic!("remove_volume failed: {e:?}");
                    }
                }
            },
        );
        volumes_directory.terminate().await;
        std::mem::drop(volumes_directory);
        filesystem.close().await.expect("Filesystem close");
    }

    // This mostly just ensures that we exercise the code path. It was added because the path at
    // one point contained a deadlock.
    #[fuchsia::test(threads = 10)]
    async fn test_flush_before_mark_dirty_under_critical_memory_pressure() {
        let fixture = TestFixture::new().await;
        // Memory is critical, and it's always our fault.
        let _ = fixture
            .memory_pressure_proxy()
            .on_level_changed(MemoryPressureLevel::Critical)
            .await
            .expect("memory pressure FIDL");
        fixture.volumes_directory().max_dirty_bytes_when_critical.store(1, Ordering::Relaxed);

        let root = fixture.root();
        let file = open_file_checked(
            &root,
            "foo",
            fio::Flags::FLAG_MAYBE_CREATE
                | fio::PERM_READABLE
                | fio::PERM_WRITABLE
                | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;

        file.resize((page_size() * 2).into()).await.expect("resize (FIDL)").expect("resize failed");
        // The above resize creates zero pages which aren't dirty pages and don't contribute to the
        // dirty bytes count but still need to be flushed. The first write below will cross the
        // `max_dirty_bytes_when_critical` threshold but `minimize_memory` won't flush the file
        // because the zero pages aren't dirty pages. The second write below will also cross the
        // `max_dirty_bytes_when_critical` threshold and since the first write dirtied a page, a
        // flush will occur. The flush cleans the 2nd page which is a zero page and the kernel is
        // actively trying to dirty. The kernel doesn't end up dirtying the 2nd page because it's
        // concerned that the clean and dirty raced so it issues another dirty request for the same
        // page. The duplicate dirty request again crosses the `max_dirty_bytes_when_critical`
        // threshold. The file thinks that it has a dirty page so `minimize_memory` flushes the
        // file. `zx_pager_query_dirty_ranges` doesn't return any pages because the kernel didn't
        // actually dirty the page that fxfs thought it did. This causes only the file metadata to
        // be flushed and the dirty page count to not be reduced. The 2nd page finally gets dirtied
        // and now fxfs thinks it has 2 dirty pages instead of 1. `PagedObjectHandle` knows that
        // this can happen and will fix up the counts on the next flush. This test doesn't want to
        // deal with all of that so it syncs here to clean the zero pages that would cause that
        // mess.
        file.sync().await.expect("Failed to make sync call").expect("sync failed");

        let vmo = file
            .get_backing_memory(fio::VmoFlags::READ | fio::VmoFlags::WRITE)
            .await
            .expect("get_backing_memory (FIDL)")
            .expect("get_backing_memory");

        let buf = [0xAAu8];
        // One call to get dirty bytes over 0, the second to force a flush during mark_dirty.
        vmo.write(&buf, 0).expect("Writing to create dirty bytes");
        let before = fixture.volumes_directory().pager_dirty_bytes_count.load();
        vmo.write(&buf, page_size().get()).expect("Writing to force a flush during mark_dirty");
        // This is still the page size because we forced a flush of the first write during the
        // second write.
        assert_eq!(fixture.volumes_directory().pager_dirty_bytes_count.load(), before,);

        fixture.close().await;
    }

    #[fuchsia::test(threads = 10)]
    async fn test_allocate_does_not_deadlock_under_critical_memory_pressure() {
        let fixture = TestFixture::new_unencrypted().await;
        let page_bytes = page_size().get();
        let flags = fio::Flags::FLAG_MAYBE_CREATE
            | fio::PERM_READABLE
            | fio::PERM_WRITABLE
            | fio::Flags::PROTOCOL_FILE;

        // Create a target file with an unaligned CoW tail page and flush it so `allocate()` must
        // dirty page 0 during `vmo.set_stream_size()`.
        let target = open_file_checked(fixture.root(), "target", flags, &Default::default()).await;
        file::write(&target, &vec![0xaa; 100]).await.unwrap();
        target.sync().await.unwrap().map_err(Status::err_from_raw).unwrap();

        // Keep a separate file dirty so `minimize_memory()` needs a transaction to flush it.
        let dirty_file =
            open_file_checked(fixture.root(), "dirty", flags, &Default::default()).await;
        file::write(&dirty_file, &vec![0xbb; 100]).await.unwrap();

        let _ = fixture
            .memory_pressure_proxy()
            .on_level_changed(MemoryPressureLevel::Critical)
            .await
            .expect("memory pressure FIDL");
        fixture.volumes_directory().max_dirty_bytes_when_critical.store(1, Ordering::Relaxed);

        // Guards `prepare_allocate()` against holding a transaction across
        // `vmo.set_stream_size()`: hold 3 of the 4 in-flight transaction slots so
        // `minimize_memory` would block waiting for a slot to flush `dirty`, deadlocking the
        // pager dirty request.
        let mut held_txns = Vec::new();
        for _ in 0..3 {
            held_txns.push(
                fixture
                    .fs()
                    .root_store()
                    .new_transaction(lock_keys![], Options::default())
                    .await
                    .unwrap(),
            );
        }

        target
            .allocate(page_bytes, page_bytes, fio::AllocateMode::empty())
            .await
            .unwrap()
            .map_err(Status::err_from_raw)
            .expect("allocate failed");
        drop(held_txns);
        close_file_checked(dirty_file).await;
        close_file_checked(target).await;
        fixture.close().await;
    }

    #[fuchsia::test(threads = 10)]
    async fn test_delete_crypt_for_volume() {
        let device = DeviceHolder::new(FakeDevice::new(8192, 512));
        let filesystem = FxFilesystem::new_empty(device).await.unwrap();
        let store_id;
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
            let name = "vol";
            let crypt = Arc::new(new_insecure_crypt());
            let volume = volumes_directory
                .create_and_mount_volume(name, Some(crypt.clone()), false, CreateOptions::default())
                .await
                .unwrap();
            store_id = volume.volume().store().store_object_id();
            // Make sure the volume has some journaled mutations.
            let mut transaction = filesystem
                .root_store()
                .new_transaction(
                    lock_keys![LockKey::object(
                        volume.volume().store().store_object_id(),
                        volume.root_dir().directory().object_id()
                    )],
                    Options::default(),
                )
                .await
                .unwrap();
            volume
                .root_dir()
                .directory()
                .create_child_file(&mut transaction, "foo")
                .await
                .expect("create_child_file failed");
            transaction.commit().await.expect("commit failed");

            let (volume_dir_proxy, dir_server_end) =
                fidl::endpoints::create_proxy::<fio::DirectoryMarker>();
            volumes_directory
                .serve_volume(&volume, dir_server_end, false)
                .expect("serve_volume failed");
            let (root_dir, root_server_end) =
                fidl::endpoints::create_proxy::<fio::DirectoryMarker>();
            volume_dir_proxy
                .open(
                    "root",
                    fio::PERM_READABLE | fio::PERM_WRITABLE | fio::Flags::PROTOCOL_DIRECTORY,
                    &Default::default(),
                    root_server_end.into_channel(),
                )
                .expect("Failed to open volume root");

            let filesystem_clone = filesystem.clone();
            join!(
                async move {
                    filesystem_clone.journal().force_compact().await.expect("Compact failed");
                },
                async move {
                    let mut i = 0;
                    while let Ok(_) = fuchsia_fs::directory::open_file(
                        &root_dir,
                        &format!("foo{i}"),
                        fio::Flags::FLAG_MAYBE_CREATE | fio::PERM_READABLE,
                    )
                    .await
                    {
                        i += 1;
                    }
                },
                async move {
                    crypt.shutdown();
                },
            );

            // Make sure we can still ask the volume to shutdown.
            let (admin_proxy, server_end) =
                fidl::endpoints::create_proxy::<fidl_fuchsia_fs::AdminMarker>();
            volume_dir_proxy
                .open(
                    &format!("svc/{}", fidl_fuchsia_fs::AdminMarker::PROTOCOL_NAME),
                    fio::Flags::PROTOCOL_SERVICE,
                    &Default::default(),
                    server_end.into(),
                )
                .expect("Failed to open Admin connection");
            admin_proxy.shutdown().await.expect("shutdown failed");

            volumes_directory.terminate().await;
        }
        filesystem.close().await.expect("Filesystem close");
        let device = filesystem.take_device().await;
        device.reopen(false);
        let filesystem = FxFilesystem::open(device).await.expect("open failed");
        let options = FsckOptions { fail_on_warning: true, ..Default::default() };
        fsck_with_options(filesystem.clone(), &options).await.expect("fsck failed");
        fsck_volume_with_options(
            filesystem.as_ref(),
            &options,
            store_id,
            Some(Arc::new(new_insecure_crypt())),
        )
        .await
        .expect("fsck_volume failed");
        filesystem.close().await.expect("Filesystem close");
    }

    /// Tests writing a partition image and installing a volume contained within.
    #[fuchsia::test(threads = 10)]
    async fn test_volume_installation() {
        let fixture = TestFixture::open(
            DeviceHolder::new(FakeDevice::new(2048, 4096)),
            TestFixtureOptions { format: true, encrypted: false, ..Default::default() },
        )
        .await;

        // Create a file "foo" in the existing volume "vol". This should be gone after installation.
        {
            let file = open_file_checked(
                fixture.root(),
                "foo",
                fio::Flags::PROTOCOL_FILE | fio::Flags::FLAG_MUST_CREATE | fio::PERM_WRITABLE,
                &Default::default(),
            )
            .await;
            file.write("Hello, world!".as_bytes()).await.unwrap().expect("write failed");
        };

        // Create another in-memory partition image with a different set of files.
        let image = {
            let inner_fixture = TestFixture::open(
                DeviceHolder::new(FakeDevice::new(512, 4096)),
                TestFixtureOptions { format: true, encrypted: false, ..Default::default() },
            )
            .await;
            let file = open_file_checked(
                inner_fixture.root(),
                "bar",
                fio::Flags::PROTOCOL_FILE | fio::Flags::FLAG_MUST_CREATE | fio::PERM_WRITABLE,
                &Default::default(),
            )
            .await;
            file.write("Well, this is new...".as_bytes()).await.unwrap().expect("write failed");
            file.close().await.unwrap().expect("close error");
            inner_fixture.close().await
        };

        // Write the partition image to a file "install" in a new volume called "src".
        {
            let (src_out_dir, server_end) = fidl::endpoints::create_proxy::<fio::DirectoryMarker>();
            fixture
                .volumes_directory()
                .create_and_serve_volume("src", server_end, Default::default(), Default::default())
                .await
                .unwrap();
            let src_root = open_dir_checked(
                &src_out_dir,
                "root",
                fio::PERM_READABLE | fio::PERM_WRITABLE,
                Default::default(),
            )
            .await;
            let file = open_file_checked(
                &src_root,
                "image",
                fio::Flags::PROTOCOL_FILE | fio::Flags::FLAG_MUST_CREATE | fio::PERM_WRITABLE,
                &Default::default(),
            )
            .await;
            write_image_to_file(image, file).await;
        };

        // Installation should not be possible yet since both volumes are still mounted.
        assert!(
            fixture.volumes_directory().install_volume("src", "image", "vol").await.is_err(),
            "volume installation should fail while either src/dst is still mounted"
        );

        // Now let's re-mount the filesystem manually without a fixture, install the volumes, and
        // spin up a new fixture to verify the result.
        let device = fixture.close().await;
        let fs = FxFilesystem::open(device).await.unwrap();
        {
            let root = root_volume(fs.clone()).await.unwrap();
            root.install_volume("src", "image", "vol").await.unwrap();
        }
        fs.close().await.unwrap();
        let device = fs.take_device().await;
        device.reopen(false);
        let fixture = TestFixture::open(
            device,
            TestFixtureOptions { encrypted: false, format: false, ..Default::default() },
        )
        .await;

        // Ensure that the "src" volume is now gone, and the old file "foo" is gone from "vol".
        assert!(
            fixture.volumes_directory().mount_volume("src", None, false).await.is_err(),
            "src volume should be deleted after installation"
        );
        assert!(
            testing::open_file(
                fixture.volume_out_dir(),
                "foo",
                fio::PERM_READABLE,
                &Default::default()
            )
            .await
            .is_err(),
            "foo should be deleted after installation"
        );

        // Check that we can find the contents of "vol" that we installed from the image.
        let file =
            open_file_checked(fixture.root(), "bar", fio::PERM_READABLE, &Default::default()).await;
        let data = file.read(fio::MAX_TRANSFER_SIZE).await.unwrap().expect("read failed");
        assert_eq!(String::from_utf8(data).unwrap(), "Well, this is new...");
        file.close().await.unwrap().unwrap();

        fixture.close().await;
    }

    #[fuchsia::test]
    async fn test_create_with_low_32_bit_ids() {
        let device = DeviceHolder::new(FakeDevice::new(8192, 512));
        let filesystem = FxFilesystem::new_empty(device).await.unwrap();
        let page_fault_counter =
            Arc::new(PageFaultCounter::new().expect("Failed to create PageFaultCounter"));

        {
            let volumes_directory = VolumesDirectory::new(
                root_volume(filesystem.clone()).await.unwrap(),
                Weak::new(),
                None,
                page_fault_counter,
                MemoryPressureConfig::default(),
            )
            .await
            .unwrap();

            let mut guard = volumes_directory.lock().await;

            let vol = guard
                .create_or_mount_volume(
                    "low_32",
                    None,
                    Mode::Create { guid: None, low_32_bit_object_ids: true },
                    false,
                )
                .await
                .expect("create volume failed");

            let root_dir = vol.volume().store().root_directory_object_id();
            let root_dir = fxfs::object_store::Directory::open(vol.volume().store(), root_dir)
                .await
                .expect("open failed");

            let mut transaction = filesystem
                .root_store()
                .new_transaction(
                    lock_keys![LockKey::object(
                        vol.volume().store().store_object_id(),
                        root_dir.object_id()
                    )],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");

            let object = root_dir
                .create_child_file(&mut transaction, "test")
                .await
                .expect("create_child_file failed");

            // We can't check LastObjectIdInfo as it is private, but we can verify behavior.
            assert!(object.object_id() < 1 << 32);
            transaction.commit().await.expect("commit failed");
        };

        filesystem.close().await.expect("close filesystem failed");

        // Reopen and verify persistence
        let device = filesystem.take_device().await;
        device.reopen(false);
        let filesystem = FxFilesystem::open(device).await.unwrap();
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

        // Mount the volume again, and check that new files are still created with expected IDs.
        {
            let mut guard = volumes_directory.lock().await;

            let vol = guard
                .create_or_mount_volume("low_32", None, Mode::Mount, false)
                .await
                .expect("mount volume failed");

            let root_dir = vol.volume().store().root_directory_object_id();
            let root_dir = fxfs::object_store::Directory::open(vol.volume().store(), root_dir)
                .await
                .expect("open failed");

            let mut transaction = filesystem
                .root_store()
                .new_transaction(
                    lock_keys![LockKey::object(
                        vol.volume().store().store_object_id(),
                        root_dir.object_id()
                    )],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");

            let object = root_dir
                .create_child_file(&mut transaction, "test2")
                .await
                .expect("create_child_file failed");

            assert!(object.object_id() < 1 << 32);
            transaction.commit().await.expect("commit failed");
        }

        filesystem.close().await.expect("close filesystem failed");
    }

    #[fuchsia::test(threads = 10)]
    async fn test_race_unmount_and_flush_with_crypt_error() {
        let device = DeviceHolder::new(FakeDevice::new(8192, 512));
        let filesystem = FxFilesystem::new_empty(device).await.unwrap();
        let page_fault_counter = Arc::new(PageFaultCounter::new().unwrap());
        let volumes_directory = VolumesDirectory::new(
            root_volume(filesystem.clone()).await.unwrap(),
            Weak::new(),
            None,
            page_fault_counter,
            MemoryPressureConfig::default(),
        )
        .await
        .unwrap();

        let crypt_service = Arc::new(fxfs_crypt::CryptService::new());
        crypt_service
            .add_wrapping_key(0, fxfs_insecure_crypto::DATA_KEY.to_vec())
            .expect("add_wrapping_key failed");
        crypt_service
            .add_wrapping_key(1, fxfs_insecure_crypto::METADATA_KEY.to_vec())
            .expect("add_wrapping_key failed");
        crypt_service.set_active_key(KeyPurpose::Data, 0).expect("set_active_key failed");
        crypt_service.set_active_key(KeyPurpose::Metadata, 1).expect("set_active_key failed");

        for _ in 0..20 {
            let (client, mut stream) = create_request_stream::<fidl_fuchsia_fxfs::CryptMarker>();
            let (close_tx, mut close_rx) = futures::channel::oneshot::channel::<()>();

            let crypt_task = fasync::Task::spawn(async move {
                loop {
                    futures::select! {
                        _ = close_rx => return, // Close signal
                        request = stream.try_next() => {
                            match request {
                                Ok(Some(CryptRequest::CreateKey { responder, .. })) => {
                                    let key = fxfs_crypto::derive_xts_key(&[0; 32]).unwrap();
                                    responder
                                        .send(Ok((&[0; 16], &[0; 48], key.as_slice())))
                                        .unwrap();
                                }
                                Ok(Some(CryptRequest::CreateKeyWithId {
                                    wrapping_key_id,
                                    responder,
                                    ..
                                })) => {
                                    let key = WrappedKey::Fxfs(FxfsKey {
                                        wrapping_key_id,
                                        wrapped_key: [0u8; 48],
                                    });
                                    let unwrapped = fxfs_crypto::derive_xts_key(&[0; 32]).unwrap();
                                    responder
                                        .send(Ok((&key, unwrapped.as_slice(), None)))
                                        .unwrap();
                                }
                                Ok(Some(CryptRequest::UnwrapKey {
                                    wrapped_key,
                                    responder,
                                    ..
                                })) => {
                                    if matches!(wrapped_key, WrappedKey::FxfsSingleKey(_)) {
                                        responder.send(Ok((&[0; 32], None))).unwrap();
                                    } else {
                                        let unwrapped =
                                            fxfs_crypto::derive_xts_key(&[0; 32]).unwrap();
                                        responder.send(Ok((unwrapped.as_slice(), None))).unwrap();
                                    }
                                }
                                _ => return,
                            }
                        }
                    }
                }
            });

            let volume = volumes_directory
                .create_and_mount_volume(
                    "encrypted",
                    Some(Arc::new(RemoteCrypt::new(client))),
                    false,
                    CreateOptions::default(),
                )
                .await
                .unwrap();

            // Write some data to dirty the journal.
            {
                let mut transaction = filesystem
                    .root_store()
                    .new_transaction(
                        lock_keys![LockKey::object(
                            volume.volume().store().store_object_id(),
                            volume.root_dir().directory().object_id()
                        )],
                        Options::default(),
                    )
                    .await
                    .unwrap();
                volume
                    .root_dir()
                    .directory()
                    .create_child_file(&mut transaction, "foo")
                    .await
                    .expect("create_child_file failed");
                transaction.commit().await.expect("commit failed");
            }

            let (dir_proxy, dir_server_end) =
                fidl::endpoints::create_proxy::<fio::DirectoryMarker>();
            volumes_directory.serve_volume(&volume, dir_server_end, false).unwrap();
            volumes_directory.lock().await.auto_unmount(volume.volume().store().store_object_id());

            // Kill crypt.  The next usage should be in flush.
            let _ = close_tx.send(());

            let filesystem_clone = filesystem.clone();
            let compact_task = fasync::Task::spawn(async move {
                // Flush should not fail, because that would close the journal for the rest of the
                // filesystem.  Instead, the volume should be force-locked and flushed (which
                // doesn't depend on crypt).
                filesystem_clone
                    .object_manager()
                    .flush(FlushReason::Journal(ForceMajor::False))
                    .await
                    .expect("flush failed");
            });

            // Trigger unmount.
            std::mem::drop(dir_proxy);

            // Wait for volume to be unmounted, so we can clean up for the next iteration.
            let store_id = volume.volume().store().store_object_id();
            loop {
                {
                    let guard = volumes_directory.lock().await;
                    if !guard.has_mount(store_id) {
                        break;
                    }
                }
                fasync::Timer::new(Duration::from_millis(10)).await;
            }

            join!(compact_task, crypt_task);
            volumes_directory.remove_volume("encrypted").await.expect("remove_volume failed");
        }
        volumes_directory.terminate().await;
        filesystem.close().await.expect("close filesystem failed");
    }

    async fn test_setup_with_blocks(block_count: u64) -> (OpenFxFilesystem, Arc<VolumesDirectory>) {
        let device = DeviceHolder::new(FakeDevice::new(block_count, 512));
        let filesystem = FxFilesystemBuilder::new()
            .driver_pager(Some(TestVmoDriverPager::new()))
            .format(device)
            .await
            .unwrap();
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
        (filesystem, volumes_directory)
    }

    async fn test_setup() -> (OpenFxFilesystem, Arc<VolumesDirectory>) {
        test_setup_with_blocks(8192).await
    }

    #[fuchsia::test]
    async fn test_mount_remote_volume_mounts_and_serves_remote_volume() {
        let (filesystem, volumes_directory) = test_setup().await;

        volumes_directory
            .root_volume
            .new_volume("remote_vol_test", NewChildStoreOptions::default())
            .await
            .expect("new_volume failed");

        let (remote_proxy, remote_server_end) =
            fidl::endpoints::create_proxy::<ffxfs::RemoteVolumeMarker>();

        let (info, initial_layers, _guid) = volumes_directory
            .mount_remote_volume("remote_vol_test", None, remote_server_end)
            .await
            .expect("mount_remote_volume failed");

        assert_ne!(info.root_directory_object_id, 0);
        assert_eq!(info.block_size, filesystem.block_size().get());

        // Even for a newly created volume, flushing the initial root and graveyard directory
        // mutations produces a persistent layer.
        assert!(!initial_layers.layers.is_empty());

        // Close remote volume.
        let close_res = remote_proxy.close().await.expect("close FIDL failed");
        assert!(close_res.is_ok());

        volumes_directory.terminate().await;
        filesystem.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_mount_remote_volume_query_filesystem() {
        const BYTES_LIMIT: u64 = 1_234_567;
        let (filesystem, volumes_directory) = test_setup().await;

        let store_id = volumes_directory
            .root_volume
            .new_volume("query_fs_vol", NewChildStoreOptions::default())
            .await
            .expect("new_volume failed")
            .store_object_id();
        // With a byte limit set, the volume's space accounting differs from the filesystem's,
        // which shows that the remote side reports the volume's view.
        volumes_directory.handle_set_limit(store_id, BYTES_LIMIT).await.expect("set_limit failed");

        let (remote_proxy, remote_server_end) =
            fidl::endpoints::create_proxy::<ffxfs::RemoteVolumeMarker>();
        let (volume_info, _initial_layers, _guid) = volumes_directory
            .mount_remote_volume("query_fs_vol", None, remote_server_end)
            .await
            .expect("mount_remote_volume failed");
        let reserved_fifo_credits = transaction_fifo::FifoWriter::<()>::new(
            volume_info.fifo,
            volume_info.fifo_capacity_slots,
        )
        .expect("FifoWriter::new failed")
        .available_metadata_space();
        assert!(reserved_fifo_credits > 0);

        let remote_info = remote_proxy
            .query_filesystem()
            .await
            .expect("query_filesystem FIDL failed")
            .map_err(Status::err_from_raw)
            .expect("query_filesystem failed");

        let expected_remote_info = {
            let mounted = volumes_directory.mounted_volumes.lock();
            match &mounted.get(&store_id).expect("volume not mounted").kind {
                super::MountedVolumeKind::Remote(remote) => remote.filesystem_info_for_volume(),
                super::MountedVolumeKind::Local(_) => panic!("expected remote volume mount"),
            }
        };
        assert_eq!(remote_info, expected_remote_info);
        assert_eq!(remote_info.total_bytes, BYTES_LIMIT);

        let close_res = remote_proxy.close().await.expect("close FIDL failed");
        assert!(close_res.is_ok());

        // Remount locally and verify the remote query matches what local
        // `fuchsia.io/Node.QueryFilesystem` reports, modulo the per-mount `fs_id` and the
        // per-store FIFO metadata credit reservation held while remotely mounted (and released
        // on `Close()`).
        let local_vol = volumes_directory
            .mount_volume("query_fs_vol", None, false)
            .await
            .expect("mount_volume failed");
        let local_info = local_vol.volume().filesystem_info_for_volume();
        assert_ne!(remote_info.fs_id, local_info.fs_id);
        assert_eq!(
            remote_info,
            fio::FilesystemInfo {
                fs_id: remote_info.fs_id,
                used_bytes: local_info.used_bytes + reserved_fifo_credits,
                ..local_info
            }
        );

        volumes_directory.terminate().await;
        filesystem.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_mount_remote_volume_prevents_duplicate_mounts() {
        let (filesystem, volumes_directory) = test_setup().await;

        volumes_directory
            .root_volume
            .new_volume("dup_vol_test", NewChildStoreOptions::default())
            .await
            .expect("new_volume failed");

        let (_remote_proxy1, remote_server_end1) =
            fidl::endpoints::create_proxy::<ffxfs::RemoteVolumeMarker>();
        let (_remote_proxy2, remote_server_end2) =
            fidl::endpoints::create_proxy::<ffxfs::RemoteVolumeMarker>();

        // First mount succeeds.
        volumes_directory
            .mount_remote_volume("dup_vol_test", None, remote_server_end1)
            .await
            .expect("first mount should succeed");

        // Second mount for the same volume while mounted must fail with AlreadyBound.
        let err = volumes_directory
            .mount_remote_volume("dup_vol_test", None, remote_server_end2)
            .await
            .expect_err("second mount must fail");
        assert!(FxfsError::AlreadyBound.matches(&err));

        volumes_directory.terminate().await;
        filesystem.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_mount_remote_volume_via_volume_request_mount_remote() {
        let (filesystem, volumes_directory) = test_setup().await;

        // Create volume through volumes_directory so it has an entry.
        {
            let (dir_proxy, dir_server_end) =
                fidl::endpoints::create_proxy::<fio::DirectoryMarker>();
            volumes_directory
                .create_and_serve_volume(
                    "vol_fidl_test",
                    dir_server_end,
                    MountOptions::default(),
                    CreateOptions::default(),
                )
                .await
                .expect("create_and_serve_volume failed");
            drop(dir_proxy);
        }

        // Wait for it to unmount.
        loop {
            {
                let guard = volumes_directory.lock().await;
                if guard.is_empty() {
                    break;
                }
            }
            fasync::Timer::new(Duration::from_millis(10)).await;
        }

        // Open volume directory node to send MountRemote.
        let (vol_proxy, vol_server_end) =
            fidl::endpoints::create_proxy::<fidl_fuchsia_fs_startup::VolumeMarker>();
        let (store_id, _, _) = volumes_directory
            .root_volume
            .volume_directory()
            .lookup("vol_fidl_test")
            .await
            .unwrap()
            .unwrap();
        let volumes_dir_clone = volumes_directory.clone();
        let _task = fasync::Task::spawn(async move {
            let _ = volumes_dir_clone
                .handle_volume_requests("vol_fidl_test", vol_server_end.into_stream(), store_id)
                .await;
        });

        let (remote_proxy, remote_server_end) =
            fidl::endpoints::create_proxy::<ffxfs::RemoteVolumeMarker>();
        let res = vol_proxy
            .mount_remote(MountOptions::default(), remote_server_end)
            .await
            .expect("mount_remote FIDL failed");
        assert!(res.is_ok());

        let close_res = remote_proxy.close().await.expect("close FIDL failed");
        assert!(close_res.is_ok());

        drop(vol_proxy);

        volumes_directory.terminate().await;
        filesystem.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_mount_remote_volume_unmount_on_close() {
        let (filesystem, volumes_directory) = test_setup().await;

        volumes_directory
            .root_volume
            .new_volume("unmount_test", NewChildStoreOptions::default())
            .await
            .expect("new_volume failed");

        let (remote_proxy, remote_server_end) =
            fidl::endpoints::create_proxy::<ffxfs::RemoteVolumeMarker>();

        let _ = volumes_directory
            .mount_remote_volume("unmount_test", None, remote_server_end)
            .await
            .expect("mount_remote_volume failed");

        let (store_id, _, _) = volumes_directory
            .root_volume
            .volume_directory()
            .lookup("unmount_test")
            .await
            .unwrap()
            .unwrap();

        // Volume is currently mounted.
        assert!(volumes_directory.lock().await.has_mount(store_id));

        // Call close on RemoteVolume proxy.
        let close_res = remote_proxy.close().await.expect("close FIDL failed");
        assert!(close_res.is_ok());

        // Wait for unmount to complete in VolumesDirectory.
        loop {
            {
                let guard = volumes_directory.lock().await;
                if !guard.has_mount(store_id) {
                    break;
                }
            }
            fasync::Timer::new(Duration::from_millis(10)).await;
        }

        volumes_directory.terminate().await;
        filesystem.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_mount_remote_volume_unmount_on_client_channel_drop() {
        let (filesystem, volumes_directory) = test_setup().await;

        volumes_directory
            .root_volume
            .new_volume("drop_test", NewChildStoreOptions::default())
            .await
            .expect("new_volume failed");

        let (remote_proxy, remote_server_end) =
            fidl::endpoints::create_proxy::<ffxfs::RemoteVolumeMarker>();

        let _ = volumes_directory
            .mount_remote_volume("drop_test", None, remote_server_end)
            .await
            .expect("mount_remote_volume failed");

        let (store_id, _, _) = volumes_directory
            .root_volume
            .volume_directory()
            .lookup("drop_test")
            .await
            .unwrap()
            .unwrap();

        // Volume is currently mounted.
        assert!(volumes_directory.lock().await.has_mount(store_id));

        // Drop the client proxy (simulates client disconnect / crash).
        drop(remote_proxy);

        // Wait for unmount to complete in VolumesDirectory.
        loop {
            {
                let guard = volumes_directory.lock().await;
                if !guard.has_mount(store_id) {
                    break;
                }
            }
            fasync::Timer::new(Duration::from_millis(10)).await;
        }

        volumes_directory.terminate().await;
        filesystem.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_mount_remote_volume_encrypted_lifecycle() {
        let (filesystem, volumes_directory) = test_setup().await;
        let crypt = Arc::new(new_insecure_crypt());

        let store_id = {
            let volume = volumes_directory
                .create_and_mount_volume(
                    "enc_remote_vol",
                    Some(crypt.clone()),
                    false,
                    CreateOptions::default(),
                )
                .await
                .expect("create_and_mount_volume failed");
            let store_id = volume.volume().store().store_object_id();
            volumes_directory.lock().await.unmount(store_id).await.expect("unmount failed");
            store_id
        };

        let store = filesystem.object_manager().store(store_id).unwrap();
        assert!(!store.is_unlocked());

        let (remote_proxy, remote_server_end) =
            fidl::endpoints::create_proxy::<ffxfs::RemoteVolumeMarker>();

        let (info, _initial_layers, _guid) = volumes_directory
            .mount_remote_volume("enc_remote_vol", Some(crypt.clone()), remote_server_end)
            .await
            .expect("mount_remote_volume failed");

        assert_ne!(info.root_directory_object_id, 0);
        assert!(store.is_unlocked());

        // Close remote volume.
        let close_res = remote_proxy.close().await.expect("close FIDL failed");
        assert!(close_res.is_ok());

        // Wait for unmount.
        loop {
            {
                let guard = volumes_directory.lock().await;
                if !guard.has_mount(store_id) {
                    break;
                }
            }
            fasync::Timer::new(Duration::from_millis(10)).await;
        }

        // Store should be locked after close.
        assert!(!store.is_unlocked());

        volumes_directory.terminate().await;
        filesystem.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_mount_remote_volume_flushes_journaled_mutations() {
        use fxfs::lsm_tree::persistent_layer::SyncPersistentLayer;
        use fxfs::lsm_tree::types::Layer;
        use fxfs::object_store::{DirType, ObjectKey, ObjectValue};
        use fxfs_insecure_crypto::new_insecure_crypt;
        use std::ops::Bound;
        use vmo_layer::VmoLayerObject;

        let crypt = Arc::new(new_insecure_crypt());
        let device = {
            let (filesystem, volumes_directory) = test_setup().await;
            {
                let volume = volumes_directory
                    .create_and_mount_volume(
                        "dirty_vol",
                        Some(crypt.clone()),
                        false,
                        CreateOptions::default(),
                    )
                    .await
                    .expect("create_and_mount_volume failed");

                let store_id = volume.volume().store().store_object_id();
                let root_dir_node = volume.root_dir();
                let root_dir = root_dir_node.directory();
                let mut transaction = filesystem
                    .root_store()
                    .new_transaction(
                        lock_keys![LockKey::object(store_id, root_dir.object_id())],
                        Options::default(),
                    )
                    .await
                    .expect("new_transaction failed");
                root_dir
                    .create_child_file(&mut transaction, "dirty_file")
                    .await
                    .expect("create_child_file failed");
                transaction.commit().await.expect("commit failed");
            }

            volumes_directory.terminate().await;
            std::mem::drop(volumes_directory);
            filesystem.close().await.expect("close failed");
            filesystem.take_device().await
        };

        // Reopen the filesystem; "dirty_file" is in the journal and not yet in a persistent layer.
        device.reopen(false);
        let filesystem = FxFilesystemBuilder::new()
            .driver_pager(Some(TestVmoDriverPager::new()))
            .open(device)
            .await
            .expect("open failed");
        let blob_resupplied_count =
            Arc::new(PageFaultCounter::new().expect("Failed to create PageFaultCounter"));
        let volumes_directory = VolumesDirectory::new(
            root_volume(filesystem.clone()).await.unwrap(),
            Weak::new(),
            None,
            blob_resupplied_count,
            MemoryPressureConfig::default(),
        )
        .await
        .unwrap();

        let (store_id, _, _) = volumes_directory
            .root_volume
            .volume_directory()
            .lookup("dirty_vol")
            .await
            .unwrap()
            .unwrap();
        assert!(filesystem.object_manager().needs_flush(store_id));

        let (remote_proxy, remote_server_end) =
            fidl::endpoints::create_proxy::<ffxfs::RemoteVolumeMarker>();
        let (info, initial_layers, _guid) = volumes_directory
            .mount_remote_volume("dirty_vol", Some(crypt), remote_server_end)
            .await
            .expect("mount_remote_volume failed");

        assert!(!filesystem.object_manager().needs_flush(store_id));
        assert!(!initial_layers.layers.is_empty());

        // Verify that "dirty_file" is present in the returned persistent layers.
        let key = ObjectKey::child(info.root_directory_object_id, "dirty_file", DirType::Normal);
        let mut found = false;
        for layer_file in initial_layers.layers {
            // SAFETY: `mount_remote_volume` returns read-only handles to immutable persistent layer
            // files whose contents are never mutated while mapped.
            let vmo_obj = Arc::new(
                unsafe {
                    VmoLayerObject::new(
                        layer_file.vmo,
                        layer_file.lease,
                        layer_file.object_id,
                        filesystem.block_size(),
                    )
                }
                .expect("VmoLayerObject::new failed"),
            );
            let layer: Arc<SyncPersistentLayer<ObjectKey, ObjectValue>> =
                SyncPersistentLayer::open(vmo_obj).expect("SyncPersistentLayer::open failed");
            let iter = layer.seek(Bound::Included(&key)).await.expect("seek failed");
            if let Some(item) = iter.get() {
                if item.key == &key && matches!(item.value, ObjectValue::Child(_)) {
                    found = true;
                    break;
                }
            }
        }
        assert!(found, "dirty_file not found in initial_layers");

        let close_res = remote_proxy.close().await.expect("close FIDL failed");
        assert!(close_res.is_ok());

        volumes_directory.terminate().await;
        filesystem.close().await.expect("close failed");
    }

    #[fuchsia::test(threads = 2)]
    async fn test_mount_remote_volume_flushes_graveyard_reap() {
        use fxfs::lsm_tree::persistent_layer::SyncPersistentLayer;
        use fxfs::lsm_tree::types::Layer;
        use fxfs::object_store::{HandleOptions, ObjectKey, ObjectValue};
        use fxfs_insecure_crypto::new_insecure_crypt;
        use std::ops::Bound;
        use vmo_layer::VmoLayerObject;

        let (filesystem, volumes_directory) = test_setup().await;
        let crypt = Arc::new(new_insecure_crypt());

        let (store_id, graveyard_obj_id) = {
            let volume = volumes_directory
                .create_and_mount_volume(
                    "graveyard_vol",
                    Some(crypt.clone()),
                    false,
                    CreateOptions::default(),
                )
                .await
                .expect("create_and_mount_volume failed");

            let store = volume.volume().store();
            let store_id = store.store_object_id();
            let mut transaction = store
                .new_transaction(lock_keys![], Options::default())
                .await
                .expect("new_transaction failed");
            let handle = ObjectStore::create_object(
                volume.volume(),
                &mut transaction,
                HandleOptions::default(),
                None,
            )
            .await
            .expect("create_object failed");
            let object_id = handle.object_id();
            store.add_to_graveyard(&mut transaction, object_id);
            transaction.commit().await.expect("commit failed");
            std::mem::drop(handle);

            // Flush the store before unmounting so the object and its graveyard entry are in a
            // persistent layer and `needs_flush` is false prior to `mount_remote_volume`.
            store
                .flush_with_reason(FlushReason::Journal(ForceMajor::False))
                .await
                .expect("flush failed");
            assert!(
                store
                    .tree()
                    .find(&ObjectKey::object(object_id))
                    .await
                    .expect("find failed")
                    .is_some(),
                "graveyard object should exist in persistent layer before unmount"
            );
            volumes_directory.lock().await.unmount(store_id).await.expect("unmount failed");
            (store_id, object_id)
        };

        let store = filesystem.object_manager().store(store_id).unwrap();
        assert!(!store.is_unlocked());
        assert!(!filesystem.object_manager().needs_flush(store_id));

        // Mount remotely: unlocking the encrypted store queues `graveyard_obj_id` onto the
        // background graveyard reaper task. `mount_remote_volume` must wait for the reaper to
        // finish before flushing the mutable layer to persistent layers.
        let (remote_proxy, remote_server_end) =
            fidl::endpoints::create_proxy::<ffxfs::RemoteVolumeMarker>();
        let (_info, initial_layers, _guid) = volumes_directory
            .mount_remote_volume("graveyard_vol", Some(crypt), remote_server_end)
            .await
            .expect("mount_remote_volume failed");

        filesystem.graveyard().flush().await;
        assert_eq!(store.tree().mutable_layer().len(), 0);
        assert!(!filesystem.object_manager().needs_flush(store_id));

        // Verify that the graveyard object was reaped and compacted out of `initial_layers`.
        let key = ObjectKey::object(graveyard_obj_id);
        for layer_file in initial_layers.layers {
            // SAFETY: `mount_remote_volume` returns read-only handles to immutable persistent layer
            // files whose contents are never mutated while mapped.
            let vmo_obj = Arc::new(
                unsafe {
                    VmoLayerObject::new(
                        layer_file.vmo,
                        layer_file.lease,
                        layer_file.object_id,
                        filesystem.block_size(),
                    )
                }
                .expect("VmoLayerObject::new failed"),
            );
            let layer: Arc<SyncPersistentLayer<ObjectKey, ObjectValue>> =
                SyncPersistentLayer::open(vmo_obj).expect("SyncPersistentLayer::open failed");
            let iter = layer.seek(Bound::Included(&key)).await.expect("seek failed");
            if let Some(item) = iter.get() {
                assert!(
                    item.key != &key || matches!(item.value, ObjectValue::None),
                    "graveyard object was not reaped before flushing initial_layers: {:?}",
                    item.value
                );
            }
        }

        let close_res = remote_proxy.close().await.expect("close FIDL failed");
        assert!(close_res.is_ok());

        volumes_directory.terminate().await;
        filesystem.close().await.expect("close failed");
    }

    #[fuchsia::test(threads = 4)]
    async fn test_remote_volume_unmount_under_critical_memory_pressure_does_not_deadlock() {
        use crate::fuchsia::memory_pressure::MemoryPressureMonitor;

        let device = DeviceHolder::new(FakeDevice::new(65536, 512));
        let filesystem = FxFilesystemBuilder::new()
            .driver_pager(Some(TestVmoDriverPager::new()))
            .format(device)
            .await
            .unwrap();
        let (mem_pressure_proxy, watcher_server) = create_proxy();
        let mem_monitor = MemoryPressureMonitor::try_from(watcher_server).unwrap();
        let page_fault_counter =
            Arc::new(PageFaultCounter::new().expect("Failed to create PageFaultCounter"));
        let volumes_directory = VolumesDirectory::new(
            root_volume(filesystem.clone()).await.unwrap(),
            Weak::new(),
            Some(mem_monitor),
            page_fault_counter,
            MemoryPressureConfig::default(),
        )
        .await
        .unwrap();

        mem_pressure_proxy
            .on_level_changed(MemoryPressureLevel::Critical)
            .await
            .expect("memory pressure FIDL");

        let (store_id, file_id) = {
            let vol = volumes_directory
                .create_and_mount_volume("crit_remote_vol", None, false, CreateOptions::default())
                .await
                .unwrap();
            let store = vol.volume().store();
            let store_id = store.store_object_id();
            let root_dir = vol.root_dir();
            let mut transaction = store
                .new_transaction(
                    lock_keys![LockKey::object(store_id, root_dir.directory().object_id())],
                    Options::default(),
                )
                .await
                .unwrap();
            let file_id = root_dir
                .directory()
                .create_child_file(&mut transaction, "f")
                .await
                .unwrap()
                .object_id();
            transaction.commit().await.unwrap();
            volumes_directory.lock().await.unmount(store_id).await.unwrap();
            (store_id, file_id)
        };

        // Case 1: Holding `mount_lock` (`volumes_directory.lock().await`) while a critical-pressure
        // `report_pager_dirty` flush runs must not deadlock, and calling `unmount` afterward works.
        {
            let (remote_proxy, remote_server) = create_proxy::<ffxfs::RemoteVolumeMarker>();
            volumes_directory
                .mount_remote_volume("crit_remote_vol", None, remote_server)
                .await
                .unwrap();

            remote_proxy.truncate(file_id, (page_size() * 2).into()).await.unwrap().unwrap();
            remote_proxy.sync(file_id, ffxfs::SyncMode::Full).await.unwrap().unwrap();
            let child_vmo = remote_proxy
                .get_backing_memory(file_id, fio::VmoFlags::READ | fio::VmoFlags::WRITE)
                .await
                .unwrap()
                .unwrap();

            volumes_directory.max_dirty_bytes_when_critical.store(1, Ordering::Relaxed);
            let mut mount_guard = volumes_directory.lock().await;
            unblock(move || child_vmo.write(&[0xab], 0)).await.unwrap();
            assert!(matches!(mount_guard.unmount(store_id).await.unwrap(), None));
            drop(remote_proxy);
        }

        // Case 2: Concurrent `report_pager_dirty` (holding `pager_scope` guard) and
        // `RemoteVolume.Close` (`unmount_remote_for_close`) must not deadlock.
        {
            let (remote_proxy, remote_server) = create_proxy::<ffxfs::RemoteVolumeMarker>();
            volumes_directory
                .mount_remote_volume("crit_remote_vol", None, remote_server)
                .await
                .unwrap();

            let child_vmo = remote_proxy
                .get_backing_memory(file_id, fio::VmoFlags::READ | fio::VmoFlags::WRITE)
                .await
                .unwrap()
                .unwrap();

            let (write_res, close_res) = join!(
                unblock(move || child_vmo.write(&[0xcd], page_size().get())),
                remote_proxy.close(),
            );
            assert!(
                write_res.is_ok() || matches!(write_res, Err(Status::BAD_STATE | Status::IO)),
                "unexpected write_res: {write_res:?}"
            );
            close_res.unwrap().unwrap();
            assert!(!volumes_directory.lock().await.has_mount(store_id));
        }

        volumes_directory.terminate().await;
        filesystem.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_mount_remote_volume_uses_standalone_remote_mount() {
        let (filesystem, volumes_directory) = test_setup_with_blocks(65536).await;
        let crypt = Arc::new(new_insecure_crypt());

        let store_id = {
            let volume = volumes_directory
                .create_and_mount_volume(
                    "standalone_remote_vol",
                    Some(crypt.clone()),
                    false,
                    CreateOptions::default(),
                )
                .await
                .expect("create_and_mount_volume failed");
            let store_id = volume.volume().store().store_object_id();
            assert!(matches!(
                volumes_directory.lock().await.unmount(store_id).await.expect("unmount failed"),
                Some(_)
            ));
            store_id
        };

        let (remote_proxy, remote_server_end) =
            fidl::endpoints::create_proxy::<ffxfs::RemoteVolumeMarker>();
        volumes_directory
            .mount_remote_volume("standalone_remote_vol", Some(crypt.clone()), remote_server_end)
            .await
            .expect("mount_remote_volume failed");

        assert_eq!(
            volumes_directory.delete_profile("standalone_remote_vol", "p").await,
            Err(zx::Status::NOT_SUPPORTED)
        );
        assert_eq!(
            volumes_directory
                .clone()
                .record_and_replay_profile(
                    Some("standalone_remote_vol".to_string()),
                    "p".to_string(),
                    10
                )
                .await,
            Err(zx::Status::NOT_SUPPORTED)
        );

        volumes_directory.clear_caches().await;
        assert!(matches!(
            volumes_directory.lock().await.unmount(store_id).await.expect("unmount failed"),
            None
        ));

        let store = filesystem.object_manager().store(store_id).unwrap();
        assert!(!store.is_unlocked());
        drop(remote_proxy);

        volumes_directory.terminate().await;
        filesystem.close().await.expect("close failed");
    }

    async fn create_and_unmount_volume(
        volumes_directory: &Arc<VolumesDirectory>,
        name: &str,
        crypt: Option<Arc<dyn Crypt>>,
        options: CreateOptions,
    ) -> u64 {
        let vol =
            volumes_directory.create_and_mount_volume(name, crypt, false, options).await.unwrap();
        let store_id = vol.volume().store().store_object_id();
        volumes_directory.lock().await.unmount(store_id).await.unwrap();
        store_id
    }

    async fn mount_encrypted_remote_client(
        volumes_directory: &Arc<VolumesDirectory>,
        name: &str,
        crypt: &Arc<dyn Crypt>,
    ) -> RemoteVolumeClient {
        let (proxy, server) = create_proxy::<ffxfs::RemoteVolumeMarker>();
        let (info, _layers, _guid) =
            volumes_directory.mount_remote_volume(name, Some(crypt.clone()), server).await.unwrap();
        RemoteVolumeClient::from_volume_info(proxy, info)
    }

    #[fuchsia::test]
    async fn test_mount_remote_volume_populates_volume_info_for_all_modes() {
        let (filesystem, volumes_directory) = test_setup_with_blocks(65536).await;
        let crypt: Arc<dyn Crypt> = Arc::new(new_insecure_crypt());

        // 1. Unencrypted volume.
        let unenc_store = volumes_directory
            .root_volume
            .new_volume("unenc_vol", NewChildStoreOptions::default())
            .await
            .unwrap();
        let unenc_base = unenc_store.last_object_id().unwrap();
        let (unenc_proxy, unenc_server) = create_proxy::<ffxfs::RemoteVolumeMarker>();
        let (unenc_info, _layers, _guid) = volumes_directory
            .mount_remote_volume("unenc_vol", None, unenc_server)
            .await
            .expect("mount unenc_vol");
        assert_eq!(unenc_info.store_object_id, unenc_store.store_object_id());
        assert_eq!(unenc_info.root_directory_object_id, unenc_store.root_directory_object_id());
        assert_eq!(
            unenc_info.graveyard_directory_object_id,
            unenc_store.graveyard_directory_object_id()
        );
        assert_eq!(unenc_info.fifo_capacity_slots, DEFAULT_FIFO_CAPACITY_SLOTS);
        assert!(!unenc_info.fifo.basic_info().unwrap().rights.contains(zx::Rights::SET_PROPERTY));
        let unenc_client = RemoteVolumeClient::from_volume_info(unenc_proxy, unenc_info);
        assert_eq!(
            unenc_client.alloc_object_ids(2).await.unwrap(),
            vec![unenc_base + 1, unenc_base + 2]
        );
        unenc_client.proxy.close().await.unwrap().unwrap();

        // 2. Encrypted volume.
        create_and_unmount_volume(
            &volumes_directory,
            "enc_vol",
            Some(crypt.clone()),
            CreateOptions::default(),
        )
        .await;
        let enc_client = mount_encrypted_remote_client(&volumes_directory, "enc_vol", &crypt).await;
        assert!(
            !enc_client.fifo_vmo.basic_info().unwrap().rights.contains(zx::Rights::SET_PROPERTY)
        );
        let enc_ids = enc_client.alloc_object_ids(2).await.unwrap();
        assert_eq!(enc_ids.len(), 2);
        assert_ne!(enc_ids[0], enc_ids[1]);
        assert!(enc_ids.iter().all(|&id| id != INVALID_OBJECT_ID));
        enc_client.proxy.close().await.unwrap().unwrap();

        // 3. Low32Bit volume.
        create_and_unmount_volume(
            &volumes_directory,
            "low32_vol",
            None,
            CreateOptions { restrict_inode_ids_to_32_bit: Some(true), ..Default::default() },
        )
        .await;
        let (low32_proxy, low32_server) = create_proxy::<ffxfs::RemoteVolumeMarker>();
        let (low32_info, _layers, _guid) = volumes_directory
            .mount_remote_volume("low32_vol", None, low32_server)
            .await
            .expect("mount low32_vol");
        assert!(!low32_info.fifo.basic_info().unwrap().rights.contains(zx::Rights::SET_PROPERTY));
        let low32_client = RemoteVolumeClient::from_volume_info(low32_proxy, low32_info);
        let low32_ids = low32_client.alloc_object_ids(2).await.unwrap();
        assert_eq!(low32_ids.len(), 2);
        assert_ne!(low32_ids[0], low32_ids[1]);
        assert!(low32_ids.iter().all(|&id| id != INVALID_OBJECT_ID && id <= u32::MAX as u64));
        low32_client.proxy.close().await.unwrap().unwrap();

        volumes_directory.terminate().await;
        filesystem.close().await.unwrap();
    }

    #[fuchsia::test]
    async fn test_remote_volume_profiles_and_install_collision() {
        let (filesystem, volumes_directory) = test_setup_with_blocks(65536).await;

        let local_vol = volumes_directory
            .create_and_mount_volume("local_vol", None, false, CreateOptions::default())
            .await
            .unwrap();
        let remote_id = {
            let vol = volumes_directory
                .create_and_mount_volume("remote_vol", None, false, CreateOptions::default())
                .await
                .unwrap();
            let id = vol.volume().store().store_object_id();
            volumes_directory.lock().await.unmount(id).await.unwrap();
            id
        };

        let (remote_proxy, remote_server) = create_proxy::<ffxfs::RemoteVolumeMarker>();
        volumes_directory.mount_remote_volume("remote_vol", None, remote_server).await.unwrap();

        // All-volume profiling skips remote mounts while recording local volumes.
        volumes_directory
            .clone()
            .record_and_replay_profile(None, "all_vols".to_string(), 600)
            .await
            .expect("all-volume record_and_replay_profile should skip remote mounts");
        volumes_directory.stop_profile_tasks().await;

        assert_eq!(
            volumes_directory.delete_profile("remote_vol", "all_vols").await,
            Err(zx::Status::NOT_SUPPORTED)
        );
        assert_eq!(
            volumes_directory
                .clone()
                .record_and_replay_profile(Some("remote_vol".to_string()), "p".to_string(), 10)
                .await,
            Err(zx::Status::NOT_SUPPORTED)
        );

        // `install_volume` collides with an active remote mount whether it is `src` or `dst`.
        let err_src = volumes_directory
            .install_volume("remote_vol", "img", "local_vol")
            .await
            .expect_err("install_volume with remote src must fail");
        assert_eq!(err_src.downcast_ref::<zx::Status>(), Some(&zx::Status::ALREADY_BOUND));

        let err_dst = volumes_directory
            .install_volume("local_vol", "img", "remote_vol")
            .await
            .expect_err("install_volume with remote dst must fail");
        assert_eq!(err_dst.downcast_ref::<zx::Status>(), Some(&zx::Status::ALREADY_BOUND));

        drop(local_vol);
        remote_proxy.close().await.unwrap().unwrap();
        assert!(!volumes_directory.lock().await.has_mount(remote_id));

        volumes_directory.terminate().await;
        filesystem.close().await.expect("close failed");
    }

    #[fuchsia::test(threads = 4)]
    async fn test_critical_pressure_flush_racing_sibling_encrypted_unmount() {
        use crate::fuchsia::memory_pressure::MemoryPressureMonitor;

        let device = DeviceHolder::new(FakeDevice::new(65536, 512));
        let filesystem = FxFilesystemBuilder::new()
            .driver_pager(Some(TestVmoDriverPager::new()))
            .format(device)
            .await
            .unwrap();
        let (mem_pressure_proxy, watcher_server) = create_proxy();
        let mem_monitor = MemoryPressureMonitor::try_from(watcher_server).unwrap();
        let page_fault_counter =
            Arc::new(PageFaultCounter::new().expect("Failed to create PageFaultCounter"));
        let volumes_directory = VolumesDirectory::new(
            root_volume(filesystem.clone()).await.unwrap(),
            Weak::new(),
            Some(mem_monitor),
            page_fault_counter,
            MemoryPressureConfig::default(),
        )
        .await
        .unwrap();

        mem_pressure_proxy
            .on_level_changed(MemoryPressureLevel::Critical)
            .await
            .expect("memory pressure FIDL");

        let crypt = Arc::new(new_insecure_crypt());

        // Remote trigger volume with a file ready for dirty writes.
        let (_remote_store_id, remote_file_id) = {
            let vol = volumes_directory
                .create_and_mount_volume("crit_trigger", None, false, CreateOptions::default())
                .await
                .unwrap();
            let store = vol.volume().store();
            let store_id = store.store_object_id();
            let root_dir = vol.root_dir();
            let mut transaction = store
                .new_transaction(
                    lock_keys![LockKey::object(store_id, root_dir.directory().object_id())],
                    Options::default(),
                )
                .await
                .unwrap();
            let file_id = root_dir
                .directory()
                .create_child_file(&mut transaction, "f")
                .await
                .unwrap()
                .object_id();
            transaction.commit().await.unwrap();
            volumes_directory.lock().await.unmount(store_id).await.unwrap();
            (store_id, file_id)
        };
        let (remote_proxy, remote_server) = create_proxy::<ffxfs::RemoteVolumeMarker>();
        volumes_directory.mount_remote_volume("crit_trigger", None, remote_server).await.unwrap();
        remote_proxy.truncate(remote_file_id, (page_size() * 4).into()).await.unwrap().unwrap();
        remote_proxy.sync(remote_file_id, ffxfs::SyncMode::Full).await.unwrap().unwrap();
        let remote_child_vmo = remote_proxy
            .get_backing_memory(remote_file_id, fio::VmoFlags::READ | fio::VmoFlags::WRITE)
            .await
            .unwrap()
            .unwrap();

        // Encrypted local sibling volume with dirty data in cache so `minimize_memory()` works on
        // it while `unmount()` awaits its scope and locks its encrypted store.
        volumes_directory.max_dirty_bytes_when_critical.store(1, Ordering::Relaxed);
        for iter in 0..4 {
            let enc_name = format!("enc_sibling_{iter}");
            let enc_vol = volumes_directory
                .create_and_mount_volume(
                    &enc_name,
                    Some(crypt.clone()),
                    false,
                    CreateOptions::default(),
                )
                .await
                .unwrap_or_else(|e| panic!("failed creating {enc_name}: {e:?}"));
            let enc_store_id = enc_vol.volume().store().store_object_id();
            let (out_dir, server_end) = create_proxy::<fio::DirectoryMarker>();
            volumes_directory.serve_volume(&enc_vol, server_end, false).unwrap();
            drop(enc_vol);
            let root = open_dir_checked(
                &out_dir,
                "root",
                fio::PERM_READABLE | fio::PERM_WRITABLE,
                Default::default(),
            )
            .await;
            let f = open_file_checked(
                &root,
                "dirty",
                fio::Flags::PROTOCOL_FILE
                    | fio::Flags::FLAG_MUST_CREATE
                    | fio::PERM_READABLE
                    | fio::PERM_WRITABLE,
                &Default::default(),
            )
            .await;
            f.write(&[0x5a; 4096]).await.unwrap().unwrap();
            close_file_checked(f).await;
            root.close().await.unwrap().unwrap();
            out_dir.close().await.unwrap().unwrap();

            let offset = (iter as u64) * page_size().get();
            let vmo_dup = remote_child_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
            let (write_res, unmount_res) =
                join!(unblock(move || vmo_dup.write(&[0xab], offset)), async {
                    volumes_directory.lock().await.unmount(enc_store_id).await
                });
            write_res.unwrap();
            let unmounted = unmount_res.unwrap().expect("expected local FxVolumeAndRoot");
            // Critical-pressure flush must hold an active guard on the sibling and drop `kind`
            // before releasing that guard so `FxVolume::try_unwrap()` succeeds.
            assert!(
                unmounted.into_volume().try_unwrap().is_some(),
                "FxVolume leaked outliving unmount on iteration {iter}"
            );
            assert!(!filesystem.object_manager().store(enc_store_id).unwrap().is_unlocked());
        }

        drop(remote_child_vmo);
        remote_proxy.close().await.unwrap().unwrap();
        volumes_directory.terminate().await;
        filesystem.close().await.expect("close failed");
    }

    #[fuchsia::test(threads = 10)]
    async fn test_admin_shutdown_concurrent_with_volume_lifecycle() {
        const NUM_VOLUMES: usize = 4;
        const ITERATIONS: usize = 40;
        // Rapid volume create/delete cycles pad the journal on each post-delete sync and transfer
        // tombstoned `StoreInfo` blocks and 4x journal reservations into `metadata_reservation`
        // until background compaction reconciles it. Use 16 MiB so foreground tasks cannot
        // transiently exhaust the device before `check_journal_space` throttles at
        // `2 * DEFAULT_RECLAIM_SIZE`.
        const BLOCK_COUNT: u64 = 32768;

        let (filesystem, volumes_directory) = test_setup_with_blocks(BLOCK_COUNT).await;
        let tasks = (0..NUM_VOLUMES).map(|i| {
            let volumes_directory = volumes_directory.clone();
            let name = format!("vol_{i}");
            fasync::Task::spawn(async move {
                for _ in 0..ITERATIONS {
                    let (dir_proxy, dir_server) = create_proxy::<fio::DirectoryMarker>();
                    volumes_directory
                        .create_and_serve_volume(
                            &name,
                            dir_server,
                            MountOptions::default(),
                            CreateOptions::default(),
                        )
                        .await
                        .expect("create_and_serve_volume failed");
                    let admin_proxy = connect_to_protocol_at_dir_svc::<AdminMarker>(&dir_proxy)
                        .expect("connect to Admin failed");
                    admin_proxy.shutdown().await.expect("shutdown failed");
                    drop((admin_proxy, dir_proxy));
                    volumes_directory.remove_volume(&name).await.expect("remove_volume failed");
                }
            })
        });

        join_all(tasks)
            .on_timeout(Duration::from_secs(60), || {
                panic!("Timed out waiting for concurrent Admin.Shutdown and volume lifecycle");
            })
            .await;

        volumes_directory.terminate().await;
        drop(volumes_directory);
        filesystem.close().await.expect("close filesystem failed");
        let device = filesystem.take_device().await;
        device.reopen(false);
        let filesystem = FxFilesystem::open(device).await.expect("reopen filesystem failed");
        fsck_with_options(
            filesystem.clone(),
            &FsckOptions { fail_on_warning: true, ..Default::default() },
        )
        .await
        .expect("fsck failed");
        filesystem.close().await.expect("close filesystem failed");
    }

    #[fuchsia::test]
    async fn test_profile_manager_rejects_and_skips_remotely_mounted_volumes() {
        let (filesystem, volumes_directory) = test_setup_with_blocks(65536).await;

        let local_vol = volumes_directory
            .create_and_mount_volume("local_vol", None, false, CreateOptions::default())
            .await
            .unwrap();
        let local_store = local_vol.volume().store().clone();

        let remote_store_1 = volumes_directory
            .root_volume
            .new_volume("remote_vol_1", NewChildStoreOptions::default())
            .await
            .unwrap();
        let remote_store_2 = volumes_directory
            .root_volume
            .new_volume("remote_vol_2", NewChildStoreOptions::default())
            .await
            .unwrap();
        let (baseline_1, baseline_2) =
            (remote_store_1.last_object_id(), remote_store_2.last_object_id());

        let (remote_proxy_1, remote_server_1) = create_proxy::<ffxfs::RemoteVolumeMarker>();
        volumes_directory.mount_remote_volume("remote_vol_1", None, remote_server_1).await.unwrap();

        // 1. Named profile operations targeting a remotely mounted volume fail with NOT_SUPPORTED.
        assert_eq!(
            volumes_directory
                .record_and_replay_profile(Some("remote_vol_1".to_string()), "boot".to_string(), 60)
                .await,
            Err(Status::NOT_SUPPORTED)
        );
        assert_eq!(
            volumes_directory
                .record_xor_replay_profile(
                    "remote_vol_1".to_string(),
                    ProfileIdentifier::ObjectId(remote_store_1.root_directory_object_id()),
                    60,
                )
                .await,
            Err(Status::NOT_SUPPORTED)
        );
        assert_eq!(
            volumes_directory.delete_profile("remote_vol_1", "boot").await,
            Err(Status::NOT_SUPPORTED)
        );

        // 2. Wildcard profiling profiles `local_vol` while skipping both existing and newly
        // mounted remote volumes.
        volumes_directory
            .record_and_replay_profile(None, "boot".to_string(), 60)
            .await
            .expect("wildcard record_and_replay_profile failed");

        let (remote_proxy_2, remote_server_2) = create_proxy::<ffxfs::RemoteVolumeMarker>();
        volumes_directory.mount_remote_volume("remote_vol_2", None, remote_server_2).await.unwrap();

        volumes_directory.stop_profile_tasks().await;

        assert_ne!(local_store.internal_directory_object_id(), INVALID_OBJECT_ID);
        for (store, baseline) in [(&remote_store_1, baseline_1), (&remote_store_2, baseline_2)] {
            assert_eq!(store.internal_directory_object_id(), INVALID_OBJECT_ID);
            assert_eq!(store.last_object_id(), baseline);
        }

        for proxy in [remote_proxy_1, remote_proxy_2] {
            proxy.close().await.unwrap().unwrap();
        }
        drop(local_vol);
        volumes_directory.terminate().await;
        filesystem.close().await.unwrap();
    }
    fn assert_volume_info_metadata_eq(lhs: &ffxfs::VolumeInfo, rhs: &ffxfs::VolumeInfo) {
        assert_eq!(lhs.store_object_id, rhs.store_object_id);
        assert_eq!(lhs.root_directory_object_id, rhs.root_directory_object_id);
        assert_eq!(lhs.graveyard_directory_object_id, rhs.graveyard_directory_object_id);
        assert_eq!(lhs.block_size, rhs.block_size);
        assert_eq!(lhs.fifo_capacity_slots, rhs.fifo_capacity_slots);
    }

    #[fuchsia::test]
    async fn test_create_and_mount_remote_volume_unencrypted_and_remount() {
        let (filesystem, volumes_directory) = test_setup_with_blocks(65536).await;

        let (remote_proxy, remote_server_end) =
            fidl::endpoints::create_proxy::<ffxfs::RemoteVolumeMarker>();
        let (info, initial_layers, guid) = volumes_directory
            .create_and_mount_remote_volume(
                "create_remote_vol",
                None,
                CreateOptions::default(),
                remote_server_end,
            )
            .await
            .expect("create_and_mount_remote_volume failed");

        assert_ne!(info.root_directory_object_id, 0);
        assert_eq!(info.block_size, filesystem.block_size().get());
        assert!(!initial_layers.layers.is_empty());
        assert!(volumes_directory.directory_node().get_entry("create_remote_vol").is_ok());

        // Creating a volume with the same name must fail with AlreadyExists.
        let (_dup_proxy, dup_server_end) =
            fidl::endpoints::create_proxy::<ffxfs::RemoteVolumeMarker>();
        let err = volumes_directory
            .create_and_mount_remote_volume(
                "create_remote_vol",
                None,
                CreateOptions::default(),
                dup_server_end,
            )
            .await
            .expect_err("duplicate create_and_mount_remote_volume must fail");
        assert!(FxfsError::AlreadyExists.matches(&err));

        let close_res = remote_proxy.close().await.expect("close FIDL failed");
        assert!(close_res.is_ok());

        // Remount via mount_remote_volume and verify identical metadata.
        let (remote_proxy2, remote_server_end2) =
            fidl::endpoints::create_proxy::<ffxfs::RemoteVolumeMarker>();
        let (info2, _initial_layers2, guid2) = volumes_directory
            .mount_remote_volume("create_remote_vol", None, remote_server_end2)
            .await
            .expect("mount_remote_volume failed");
        assert_volume_info_metadata_eq(&info2, &info);
        assert_eq!(guid2, guid);

        let close_res = remote_proxy2.close().await.expect("close FIDL failed");
        assert!(close_res.is_ok());

        volumes_directory.terminate().await;
        filesystem.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_create_and_mount_remote_volume_encrypted() {
        let (filesystem, volumes_directory) = test_setup_with_blocks(65536).await;
        let crypt = Arc::new(new_insecure_crypt());

        let (remote_proxy, remote_server_end) =
            fidl::endpoints::create_proxy::<ffxfs::RemoteVolumeMarker>();
        let (info, initial_layers, guid) = volumes_directory
            .create_and_mount_remote_volume(
                "enc_create_remote",
                Some(crypt.clone()),
                CreateOptions::default(),
                remote_server_end,
            )
            .await
            .expect("create_and_mount_remote_volume failed");

        assert_ne!(info.root_directory_object_id, 0);
        assert!(!initial_layers.layers.is_empty());
        assert!(volumes_directory.directory_node().get_entry("enc_create_remote").is_ok());

        let store = filesystem.object_manager().store(info.store_object_id).unwrap();
        assert!(store.is_unlocked());

        let close_res = remote_proxy.close().await.expect("close FIDL failed");
        assert!(close_res.is_ok());
        assert!(!store.is_unlocked());

        // Remount with the same crypt and verify the volume can be opened again.
        let (remote_proxy2, remote_server_end2) =
            fidl::endpoints::create_proxy::<ffxfs::RemoteVolumeMarker>();
        let (info2, _initial_layers2, guid2) = volumes_directory
            .mount_remote_volume("enc_create_remote", Some(crypt), remote_server_end2)
            .await
            .expect("mount_remote_volume failed");
        assert_volume_info_metadata_eq(&info2, &info);
        assert_eq!(guid2, guid);
        assert!(store.is_unlocked());

        let close_res = remote_proxy2.close().await.expect("close FIDL failed");
        assert!(close_res.is_ok());
        assert!(!store.is_unlocked());

        volumes_directory.terminate().await;
        filesystem.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_create_and_mount_remote_volume_options() {
        let (filesystem, volumes_directory) = test_setup_with_blocks(65536).await;
        let expected_guid = [0x42u8; 16];

        let (remote_proxy, remote_server_end) =
            fidl::endpoints::create_proxy::<ffxfs::RemoteVolumeMarker>();
        let (info, _initial_layers, guid) = volumes_directory
            .create_and_mount_remote_volume(
                "opts_remote_vol",
                None,
                CreateOptions {
                    guid: Some(expected_guid),
                    restrict_inode_ids_to_32_bit: Some(true),
                    ..Default::default()
                },
                remote_server_end,
            )
            .await
            .expect("create_and_mount_remote_volume failed");
        assert_eq!(guid, expected_guid);

        let store = filesystem.object_manager().store(info.store_object_id).unwrap();
        let inspector = fuchsia_inspect::Inspector::default();
        store.record_data(inspector.root());
        let hierarchy = fuchsia_inspect::reader::read(&inspector).await.unwrap();
        assert_eq!(
            hierarchy.get_property("low_32_bit_object_ids"),
            Some(&fuchsia_inspect::hierarchy::Property::Bool(
                "low_32_bit_object_ids".to_string(),
                true,
            )),
        );

        let close_res = remote_proxy.close().await.expect("close FIDL failed");
        assert!(close_res.is_ok());

        volumes_directory.terminate().await;
        filesystem.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_create_and_serve_remote_volume_rejects_as_blob() {
        let (filesystem, volumes_directory) = test_setup().await;

        let (_remote_proxy, remote_server_end) =
            fidl::endpoints::create_proxy::<ffxfs::RemoteVolumeMarker>();
        let err = volumes_directory
            .create_and_serve_remote_volume(
                "blob_remote_vol",
                MountOptions { as_blob: Some(true), ..Default::default() },
                CreateOptions::default(),
                remote_server_end,
            )
            .await
            .expect_err("as_blob must be rejected for remote create");
        assert!(FxfsError::NotSupported.matches(&err));
        assert!(volumes_directory.directory_node().get_entry("blob_remote_vol").is_err());

        volumes_directory.terminate().await;
        filesystem.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_mount_remote_volume_rejects_as_blob() {
        let (filesystem, volumes_directory) = test_setup_with_blocks(65536).await;

        let (remote_proxy, remote_server_end) =
            fidl::endpoints::create_proxy::<ffxfs::RemoteVolumeMarker>();
        volumes_directory
            .create_and_mount_remote_volume(
                "blob_mount_remote_vol",
                None,
                CreateOptions::default(),
                remote_server_end,
            )
            .await
            .expect("create_and_mount_remote_volume failed");
        assert!(remote_proxy.close().await.expect("close FIDL failed").is_ok());
        assert!(volumes_directory.lock().await.is_empty());

        let (volume_proxy, _scope) =
            serve_startup_volume_proxy(&volumes_directory, "blob_mount_remote_vol");
        let (_remote_proxy2, remote_server_end2) =
            fidl::endpoints::create_proxy::<ffxfs::RemoteVolumeMarker>();
        let res = volume_proxy
            .mount_remote(
                MountOptions { as_blob: Some(true), ..Default::default() },
                remote_server_end2,
            )
            .await
            .expect("mount_remote FIDL failed");
        assert_eq!(res, Err(Status::NOT_SUPPORTED.into_raw()));
        assert!(volumes_directory.lock().await.is_empty());

        drop(volume_proxy);
        volumes_directory.terminate().await;
        filesystem.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_create_remote_volume_rejects_invalid_name() {
        let (filesystem, volumes_directory) = test_setup().await;

        for invalid_name in ["", ".", "..", "bad/name"] {
            let (_remote_proxy, remote_server_end) =
                fidl::endpoints::create_proxy::<ffxfs::RemoteVolumeMarker>();
            let err = volumes_directory
                .create_and_mount_remote_volume(
                    invalid_name,
                    None,
                    CreateOptions::default(),
                    remote_server_end,
                )
                .await
                .expect_err("invalid volume name must be rejected");
            assert!(FxfsError::InvalidArgs.matches(&err));
        }

        volumes_directory.terminate().await;
        filesystem.close().await.expect("close failed");
    }

    // `VolumesDirectory::handle_check` takes a FIDL `ClientEnd<CryptMarker>` rather than an
    // `Arc<dyn Crypt>`, so serve an in-process `CryptService` with the insecure test keys.
    fn new_insecure_crypt_client() -> (fidl::endpoints::ClientEnd<CryptMarker>, fasync::Task<()>) {
        let crypt_service = fxfs_crypt::CryptService::new();
        crypt_service
            .add_wrapping_key(0, fxfs_insecure_crypto::DATA_KEY.to_vec())
            .expect("add_wrapping_key failed");
        crypt_service
            .add_wrapping_key(1, fxfs_insecure_crypto::METADATA_KEY.to_vec())
            .expect("add_wrapping_key failed");
        crypt_service.set_active_key(KeyPurpose::Data, 0).expect("set_active_key failed");
        crypt_service.set_active_key(KeyPurpose::Metadata, 1).expect("set_active_key failed");
        let (client, stream) = create_request_stream::<CryptMarker>();
        let task = fasync::Task::spawn(async move {
            let _ = crypt_service.handle_request(fxfs_crypt::Services::Crypt(stream)).await;
        });
        (client, task)
    }

    async fn create_encrypted_volume_with_warning(crypt: Arc<dyn Crypt>) -> (DeviceHolder, u64) {
        let device = DeviceHolder::new(FakeDevice::new(8192, 512));
        let filesystem = FxFilesystem::new_empty(device).await.expect("new_empty failed");
        let store_id = {
            let volumes_directory = VolumesDirectory::new(
                root_volume(filesystem.clone()).await.expect("root_volume failed"),
                Weak::new(),
                None,
                Arc::new(PageFaultCounter::new().expect("PageFaultCounter::new failed")),
                MemoryPressureConfig::default(),
            )
            .await
            .expect("VolumesDirectory::new failed");

            let vol = volumes_directory
                .create_and_mount_volume("enc_vol", Some(crypt), false, CreateOptions::default())
                .await
                .expect("create_and_mount_volume failed");
            let store = vol.volume().store();
            let store_id = store.store_object_id();
            let mut transaction =
                store.new_transaction(lock_keys![], Options::default()).await.expect("new_txn");
            transaction.merge_bytes_and_nodes(
                store_id,
                ObjectKey::project_usage(
                    store.root_directory_object_id(),
                    ProjectId::new(7).unwrap(),
                ),
                BytesAndNodes { bytes: 1024, nodes: 1 },
            );
            transaction.commit().await.expect("commit failed");
            volumes_directory.terminate().await;
            store_id
        };
        filesystem.close().await.expect("close failed");
        (filesystem.take_device().await, store_id)
    }

    #[fuchsia::test]
    async fn test_handle_check_skips_repair_when_read_only() {
        let crypt: Arc<dyn Crypt> = Arc::new(new_insecure_crypt());
        let (crypt_client, _crypt_task) = new_insecure_crypt_client();
        let (device, store_id) = create_encrypted_volume_with_warning(crypt.clone()).await;

        device.reopen(true);
        let read_only_fs = FxFilesystemBuilder::new()
            .read_only(true)
            .open(device)
            .await
            .expect("open read_only_fs failed");
        {
            let read_only_volumes = VolumesDirectory::new(
                root_volume(read_only_fs.clone()).await.expect("root_volume failed"),
                Weak::new(),
                None,
                Arc::new(PageFaultCounter::new().expect("PageFaultCounter::new failed")),
                MemoryPressureConfig::default(),
            )
            .await
            .expect("VolumesDirectory::new failed");
            read_only_volumes
                .handle_check(
                    "enc_vol",
                    store_id,
                    CheckOptions {
                        crypt: Some(crypt_client),
                        repair_warnings: Some(true),
                        ..Default::default()
                    },
                )
                .await
                .expect("read-only handle_check failed");
            read_only_volumes.terminate().await;
        }
        let fail_on_warning_options = FsckOptions { fail_on_warning: true, ..Default::default() };
        fsck_volume_with_options(
            read_only_fs.as_ref(),
            &fail_on_warning_options,
            store_id,
            Some(crypt),
        )
        .await
        .expect_err("read-only handle_check should not have repaired");
        read_only_fs.close().await.expect("close read_only_fs failed");
    }

    #[fuchsia::test]
    async fn test_handle_check_skips_repair_when_disabled() {
        let crypt: Arc<dyn Crypt> = Arc::new(new_insecure_crypt());
        let (device, store_id) = create_encrypted_volume_with_warning(crypt.clone()).await;

        device.reopen(false);
        let writable_fs = FxFilesystem::open(device).await.expect("open writable_fs failed");
        let fail_on_warning_options = FsckOptions { fail_on_warning: true, ..Default::default() };
        {
            let writable_volumes = VolumesDirectory::new(
                root_volume(writable_fs.clone()).await.expect("root_volume failed"),
                Weak::new(),
                None,
                Arc::new(PageFaultCounter::new().expect("PageFaultCounter::new failed")),
                MemoryPressureConfig::default(),
            )
            .await
            .expect("VolumesDirectory::new failed");
            let store = writable_fs.object_manager().store(store_id).unwrap();
            assert!(store.is_locked());

            // Default (unset) repair_warnings must not repair warnings.
            let (crypt_client, _crypt_task) = new_insecure_crypt_client();
            writable_volumes
                .handle_check(
                    "enc_vol",
                    store_id,
                    CheckOptions { crypt: Some(crypt_client), ..Default::default() },
                )
                .await
                .expect("handle_check with default repair_warnings failed");
            assert!(store.is_locked());
            fsck_volume_with_options(
                writable_fs.as_ref(),
                &fail_on_warning_options,
                store_id,
                Some(crypt.clone()),
            )
            .await
            .expect_err("default handle_check should not have repaired");

            // Explicit repair_warnings = false must not repair warnings.
            let (crypt_client, _crypt_task) = new_insecure_crypt_client();
            writable_volumes
                .handle_check(
                    "enc_vol",
                    store_id,
                    CheckOptions {
                        crypt: Some(crypt_client),
                        repair_warnings: Some(false),
                        ..Default::default()
                    },
                )
                .await
                .expect("handle_check with repair_warnings=false failed");
            assert!(store.is_locked());
            fsck_volume_with_options(
                writable_fs.as_ref(),
                &fail_on_warning_options,
                store_id,
                Some(crypt),
            )
            .await
            .expect_err("handle_check with repair_warnings=false should not have repaired");

            writable_volumes.terminate().await;
        }
        writable_fs.close().await.expect("close writable_fs failed");
    }

    #[fuchsia::test]
    async fn test_handle_check_repairs_locked_encrypted_volume() {
        let crypt: Arc<dyn Crypt> = Arc::new(new_insecure_crypt());
        let (crypt_client, _crypt_task) = new_insecure_crypt_client();
        let (device, store_id) = create_encrypted_volume_with_warning(crypt.clone()).await;

        device.reopen(false);
        let writable_fs = FxFilesystem::open(device).await.expect("open writable_fs failed");
        {
            let writable_volumes = VolumesDirectory::new(
                root_volume(writable_fs.clone()).await.expect("root_volume failed"),
                Weak::new(),
                None,
                Arc::new(PageFaultCounter::new().expect("PageFaultCounter::new failed")),
                MemoryPressureConfig::default(),
            )
            .await
            .expect("VolumesDirectory::new failed");
            let store = writable_fs.object_manager().store(store_id).unwrap();
            assert!(store.is_locked());
            writable_volumes
                .handle_check(
                    "enc_vol",
                    store_id,
                    CheckOptions {
                        crypt: Some(crypt_client),
                        repair_warnings: Some(true),
                        ..Default::default()
                    },
                )
                .await
                .expect("writable handle_check failed");
            assert!(store.is_locked());
            writable_volumes.terminate().await;
        }
        let fail_on_warning_options = FsckOptions { fail_on_warning: true, ..Default::default() };
        fsck_volume_with_options(
            writable_fs.as_ref(),
            &fail_on_warning_options,
            store_id,
            Some(crypt),
        )
        .await
        .expect("expected fsck to pass after handle_check repair");
        writable_fs.close().await.expect("close writable_fs failed");
    }

    #[fuchsia::test]
    async fn test_handle_check_records_inspect_with_warnings() {
        let crypt: Arc<dyn Crypt> = Arc::new(new_insecure_crypt());
        let (device, store_id) = create_encrypted_volume_with_warning(crypt.clone()).await;

        device.reopen(false);
        let writable_fs = FxFilesystem::open(device).await.expect("open writable_fs failed");
        let inspector = fuchsia_inspect::Inspector::default();
        let fsck_inspect = FsckInspect::new(inspector.root());
        {
            let writable_volumes = VolumesDirectory::new(
                root_volume(writable_fs.clone()).await.expect("root_volume failed"),
                Weak::new(),
                None,
                Arc::new(PageFaultCounter::new().expect("PageFaultCounter::new failed")),
                MemoryPressureConfig::default(),
            )
            .await
            .expect("VolumesDirectory::new failed");
            writable_volumes.set_fsck_inspect(fsck_inspect.clone());

            // Check without repair records the warning count and fragmentation stats.
            let (crypt_client, _crypt_task) = new_insecure_crypt_client();
            writable_volumes
                .handle_check(
                    "enc_vol",
                    store_id,
                    CheckOptions { crypt: Some(crypt_client), ..Default::default() },
                )
                .await
                .expect("handle_check without repair failed");
            assert_data_tree!(inspector, root: {
                fsck: {
                    volumes: {
                        enc_vol: {
                            warnings: 1u64,
                            fragmentation: {
                                extent_size: AnyProperty,
                                extra_extents: AnyProperty,
                                free_space: AnyProperty,
                                max_extra_extents: AnyProperty,
                                graveyard_objects: 0u64,
                                graveyard_extents: 0u64,
                            },
                        },
                    },
                },
            });

            // Repair warnings, then re-check and verify the Inspect node overwrites cleanly to 0.
            let (crypt_client, _crypt_task) = new_insecure_crypt_client();
            writable_volumes
                .handle_check(
                    "enc_vol",
                    store_id,
                    CheckOptions {
                        crypt: Some(crypt_client),
                        repair_warnings: Some(true),
                        ..Default::default()
                    },
                )
                .await
                .expect("handle_check with repair failed");

            let (crypt_client, _crypt_task) = new_insecure_crypt_client();
            writable_volumes
                .handle_check(
                    "enc_vol",
                    store_id,
                    CheckOptions { crypt: Some(crypt_client), ..Default::default() },
                )
                .await
                .expect("post-repair handle_check failed");
            assert_data_tree!(inspector, root: {
                fsck: {
                    volumes: {
                        enc_vol: {
                            warnings: 0u64,
                            fragmentation: {
                                extent_size: AnyProperty,
                                extra_extents: AnyProperty,
                                free_space: AnyProperty,
                                max_extra_extents: AnyProperty,
                                graveyard_objects: 0u64,
                                graveyard_extents: 0u64,
                            },
                        },
                    },
                },
            });

            writable_volumes.terminate().await;
        }
        writable_fs.close().await.expect("close writable_fs failed");
    }

    #[fuchsia::test(threads = 10)]
    async fn test_install_volume_clears_fsck_inspect() {
        let image = {
            let inner_fixture = TestFixture::open(
                DeviceHolder::new(FakeDevice::new(512, 4096)),
                TestFixtureOptions { format: true, encrypted: false, ..Default::default() },
            )
            .await;
            let file = open_file_checked(
                inner_fixture.root(),
                "bar",
                fio::Flags::PROTOCOL_FILE | fio::Flags::FLAG_MUST_CREATE | fio::PERM_WRITABLE,
                &Default::default(),
            )
            .await;
            file.write(b"replacement contents").await.unwrap().expect("write failed");
            file.close().await.unwrap().expect("close error");
            inner_fixture.close().await
        };

        let fixture = TestFixture::open(
            DeviceHolder::new(FakeDevice::new(2048, 4096)),
            TestFixtureOptions { format: true, encrypted: false, ..Default::default() },
        )
        .await;
        {
            let (src_out_dir, server_end) = fidl::endpoints::create_proxy::<fio::DirectoryMarker>();
            fixture
                .volumes_directory()
                .create_and_serve_volume("src", server_end, Default::default(), Default::default())
                .await
                .unwrap();
            let src_root = open_dir_checked(
                &src_out_dir,
                "root",
                fio::PERM_READABLE | fio::PERM_WRITABLE,
                Default::default(),
            )
            .await;
            let file = open_file_checked(
                &src_root,
                "image",
                fio::Flags::PROTOCOL_FILE | fio::Flags::FLAG_MUST_CREATE | fio::PERM_WRITABLE,
                &Default::default(),
            )
            .await;
            write_image_to_file(image, file).await;

            let (_keep_out_dir, keep_server_end) =
                fidl::endpoints::create_proxy::<fio::DirectoryMarker>();
            fixture
                .volumes_directory()
                .create_and_serve_volume(
                    "keep",
                    keep_server_end,
                    Default::default(),
                    Default::default(),
                )
                .await
                .unwrap();
        }
        let device = fixture.close().await;

        device.reopen(false);
        let fs = FxFilesystem::open(device).await.expect("open failed");
        let inspector = fuchsia_inspect::Inspector::default();
        let fsck_inspect = FsckInspect::new(inspector.root());
        {
            let volumes_directory = VolumesDirectory::new(
                root_volume(fs.clone()).await.expect("root_volume failed"),
                Weak::new(),
                None,
                Arc::new(PageFaultCounter::new().expect("PageFaultCounter::new failed")),
                MemoryPressureConfig::default(),
            )
            .await
            .expect("VolumesDirectory::new failed");
            volumes_directory.set_fsck_inspect(fsck_inspect.clone());

            volumes_directory.check_volume("src", None).await.expect("check_volume src failed");
            volumes_directory.check_volume("vol", None).await.expect("check_volume vol failed");
            volumes_directory.check_volume("keep", None).await.expect("check_volume keep failed");
            assert_data_tree!(inspector, root: {
                fsck: {
                    volumes: {
                        keep: contains { warnings: 0u64 },
                        src: contains { warnings: 0u64 },
                        vol: contains { warnings: 0u64 },
                    },
                },
            });

            volumes_directory
                .install_volume("src", "image", "vol")
                .await
                .expect("install_volume failed");
            assert_data_tree!(inspector, root: {
                fsck: {
                    volumes: {
                        keep: contains { warnings: 0u64 },
                    },
                },
            });

            // Re-checking the newly installed destination volume re-populates its Inspect node.
            volumes_directory
                .check_volume("vol", None)
                .await
                .expect("post-install check_volume vol failed");
            assert_data_tree!(inspector, root: {
                fsck: {
                    volumes: {
                        keep: contains { warnings: 0u64 },
                        vol: contains { warnings: 0u64 },
                    },
                },
            });

            volumes_directory.terminate().await;
        }
        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_remote_volume_teardown_drains_fifo_and_awaits_inflight_rpc() {
        let crypt: Arc<dyn Crypt> = Arc::new(new_insecure_crypt());
        let (filesystem, volumes_directory) = test_setup_with_blocks(65536).await;
        let store_id = create_and_unmount_volume(
            &volumes_directory,
            "teardown_vol",
            Some(crypt.clone()),
            CreateOptions::default(),
        )
        .await;

        let mut expected_ids = Vec::new();

        // 1. Channel EOF (dropping proxy without `Close()`) drains pending FIFO, signals closed,
        // and unmounts cleanly.
        {
            let remote =
                mount_encrypted_remote_client(&volumes_directory, "teardown_vol", &crypt).await;
            let file_id = remote.alloc_object_id().await;
            let tx = remote.make_create_encrypted_file_tx(crypt.as_ref(), file_id, "eof_f").await;
            remote.write_tx(&tx).unwrap();
            let RemoteVolumeClient { proxy, fifo_vmo, writer, .. } = remote;
            drop(proxy);
            fasync::OnSignals::new(&fifo_vmo, FIFO_CLOSED_SIGNAL).await.unwrap();
            assert_eq!(writer.lock().write_transaction(&tx.into()), Err(FifoError::BadState));
            while volumes_directory.lock().await.has_mount(store_id) {
                fasync::Timer::new(Duration::from_millis(5)).await;
            }
            expected_ids.push(file_id);
        }

        // 2. `unmount(store_id)` (with pipelined `Close()`) and `terminate()` both await an
        // in-flight `GetBackingMemory`, drain subsequent queued FIFO entries before `lock_mount`,
        // and signal `FIFO_CLOSED_SIGNAL`.
        for (is_terminate, name_a, name_b) in
            [(false, "file_a", "file_b"), (true, "file_c", "file_d")]
        {
            let remote =
                mount_encrypted_remote_client(&volumes_directory, "teardown_vol", &crypt).await;
            let (file_a, file_b) = (remote.alloc_object_id().await, remote.alloc_object_id().await);

            let remote_vol = {
                let mounted = volumes_directory.mounted_volumes.lock();
                match &mounted.get(&store_id).expect("volume not mounted").kind {
                    super::MountedVolumeKind::Remote(remote) => remote.clone(),
                    super::MountedVolumeKind::Local(_) => panic!("expected remote volume mount"),
                }
            };

            // Create and sync `file_a` first so it exists in the store, then hold a node-cache
            // `Placeholder` on `file_a` so `GetBackingMemory(file_a)` blocks in-flight inside
            // `request_scope`.
            let tx_a = remote.make_create_encrypted_file_tx(crypt.as_ref(), file_a, name_a).await;
            remote.write_tx(&tx_a).unwrap();
            remote.proxy.sync(file_a, ffxfs::SyncMode::Full).await.unwrap().unwrap();

            let pin_a = remote_vol.pin_object_for_test(file_a).await;

            let mut get_vmo_fut = remote
                .proxy
                .get_backing_memory(file_a, fio::VmoFlags::READ | fio::VmoFlags::WRITE)
                .fuse();
            while !remote_vol.has_placeholder_waiter_for_test(file_a) {
                if let Poll::Ready(early) = futures::poll!(&mut get_vmo_fut) {
                    panic!("GetBackingMemory({name_a}) completed early while pinned: {early:?}");
                }
                fasync::Timer::new(Duration::from_millis(1)).await;
            }
            assert!(futures::poll!(&mut get_vmo_fut).is_pending());

            let tx_b = remote.make_create_encrypted_file_tx(crypt.as_ref(), file_b, name_b).await;
            remote.write_tx(&tx_b).unwrap();

            let mut close_fut = (!is_terminate).then(|| remote.proxy.close().fuse());
            for _ in 0..5 {
                if let Some(cf) = close_fut.as_mut()
                    && !cf.is_terminated()
                {
                    let _ = futures::poll!(cf);
                }
                fasync::Timer::new(Duration::from_millis(2)).await;
            }

            let vd_clone = volumes_directory.clone();
            let mut teardown_fut = Box::pin(async move {
                if is_terminate {
                    vd_clone.terminate().await;
                } else {
                    vd_clone.lock().await.unmount(store_id).await.expect("unmount failed");
                }
            });
            assert!(futures::poll!(&mut teardown_fut).is_pending());

            drop(pin_a);
            let vmo_a = get_vmo_fut
                .await
                .expect("in-flight GetBackingMemory must not be aborted")
                .expect("GetBackingMemory failed");
            drop(vmo_a);

            teardown_fut.await;
            if let Some(cf) = close_fut {
                let _ = cf.await;
            }
            remote.wait_for_closed_signal().await;
            expected_ids.extend([file_a, file_b]);
        }

        drop(volumes_directory);
        filesystem.close().await.unwrap();
        let device = filesystem.take_device().await;
        device.reopen(false);
        let filesystem = FxFilesystemBuilder::new().open(device).await.unwrap();
        let root_vol = root_volume(filesystem.clone()).await.unwrap();
        let store = root_vol
            .volume(
                "teardown_vol",
                StoreOptions { crypt: Some(crypt.clone()), ..Default::default() },
            )
            .await
            .unwrap();
        for &oid in &expected_ids {
            assert!(
                store.tree().find(&ObjectKey::object(oid)).await.unwrap().is_some(),
                "file {oid} must survive teardown"
            );
        }
        fsck(filesystem.clone()).await.expect("fsck failed");
        fsck_volume(&filesystem, store_id, Some(crypt)).await.expect("fsck_volume failed");
        filesystem.close().await.unwrap();
    }

    #[fuchsia::test]
    async fn test_check_volume() {
        let crypt: Arc<dyn Crypt> = Arc::new(new_insecure_crypt());
        let device = DeviceHolder::new(FakeDevice::new(8192, 512));
        let filesystem = FxFilesystem::new_empty(device).await.expect("new_empty failed");
        let store_id = {
            let volumes_directory = VolumesDirectory::new(
                root_volume(filesystem.clone()).await.expect("root_volume failed"),
                Weak::new(),
                None,
                Arc::new(PageFaultCounter::new().expect("PageFaultCounter::new failed")),
                MemoryPressureConfig::default(),
            )
            .await
            .expect("VolumesDirectory::new failed");
            let vol = volumes_directory
                .create_and_mount_volume(
                    "enc_vol",
                    Some(crypt.clone()),
                    false,
                    CreateOptions::default(),
                )
                .await
                .expect("create_and_mount_volume failed");
            let store = vol.volume().store();
            let store_id = store.store_object_id();
            let mut transaction = store
                .new_transaction(lock_keys![], Options::default())
                .await
                .expect("new_transaction failed");
            let obj = ObjectStore::create_object(
                store,
                &mut transaction,
                fxfs::object_store::HandleOptions::default(),
                None,
            )
            .await
            .expect("create_object failed");
            store.add_to_graveyard(&mut transaction, obj.object_id());
            transaction.commit().await.expect("commit failed");
            volumes_directory.terminate().await;
            store_id
        };
        filesystem.close().await.expect("close failed");
        let mut device = filesystem.take_device().await;

        for read_only in [true, false] {
            device.reopen(read_only);
            let fs = FxFilesystemBuilder::new()
                .read_only(read_only)
                .open(device)
                .await
                .expect("open failed");
            {
                let volumes_directory = VolumesDirectory::new(
                    root_volume(fs.clone()).await.expect("root_volume failed"),
                    Weak::new(),
                    None,
                    Arc::new(PageFaultCounter::new().expect("PageFaultCounter::new failed")),
                    MemoryPressureConfig::default(),
                )
                .await
                .expect("VolumesDirectory::new failed");

                // Checking a missing volume succeeds silently.
                volumes_directory
                    .check_volume("nonexistent", Some(crypt.clone()))
                    .await
                    .expect("check_volume on missing volume failed");

                let store = fs.object_manager().store(store_id).unwrap();
                assert!(store.is_locked());

                // Missing `crypt` propagates an error without unlocking the volume.
                volumes_directory
                    .check_volume("enc_vol", None)
                    .await
                    .expect_err("check_volume without crypt should fail");
                assert!(store.is_locked());
                assert_eq!(store.graveyard_count(), 0);

                volumes_directory
                    .check_volume("enc_vol", Some(crypt.clone()))
                    .await
                    .expect("check_volume on encrypted volume failed");
                assert!(store.is_locked());
                assert_eq!(store.graveyard_count(), 0);

                // Checking an already-mounted volume succeeds and leaves it unlocked.
                let _vol = volumes_directory
                    .mount_volume("enc_vol", Some(crypt.clone()), false)
                    .await
                    .expect("mount_volume failed");
                assert!(!store.is_locked());
                volumes_directory
                    .check_volume("enc_vol", Some(crypt.clone()))
                    .await
                    .expect("check_volume on mounted volume failed");
                assert!(!store.is_locked());
                if !read_only {
                    fs.graveyard().flush().await;
                }
                assert_eq!(store.graveyard_count(), 0);

                volumes_directory.terminate().await;
            }
            fs.close().await.expect("close failed");
            device = fs.take_device().await;
        }
    }
}
