// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::errors::FxfsError;
use crate::fsck::errors::FsckIssue;
use crate::fsck::{
    FsckOptions, FsckResult, fsck_volume_with_options, fsck_with_options, repair_warnings,
};
use crate::hooks::HooksHandle;
use crate::log::*;
use crate::metrics;
use crate::object_handle::LayerObject;
use crate::object_store::allocator::{Allocator, Reservation};
use crate::object_store::directory::Directory;
use crate::object_store::graveyard::Graveyard;
use crate::object_store::journal::super_block::{SuperBlockHeader, SuperBlockInstance};
use crate::object_store::journal::{self, Journal, JournalCheckpoint, JournalOptions};
use crate::object_store::object_manager::ObjectManager;
use crate::object_store::transaction::{
    self, AssocObj, LockKey, LockKeys, LockManager, Mutation, ObjectMutationIterator, Transaction,
    TransactionConcurrencyLimiter, TransactionSink, WriteGuard, lock_keys,
};
use crate::object_store::volume::{VOLUMES_DIRECTORY, root_volume};
use crate::object_store::{
    AttributeId, DataObjectHandle, NewChildStoreOptions, ObjectStore, StoreOptions,
};
use crate::range::RangeExt;
use crate::serialized_types::{LATEST_VERSION, Version};
use anyhow::{Context, Error, anyhow, bail, ensure};
use async_trait::async_trait;
use fuchsia_async as fasync;
use fuchsia_async::condition::Condition;
use fuchsia_inspect::{Inspector, LazyNode, NumericProperty as _, UintProperty};
use fuchsia_sync::Mutex;
use futures::future::BoxFuture;
use futures::stream::BoxStream;
use futures::{FutureExt, Stream};
use fxfs_crypto::{Crypt, XtsKey};
use fxfs_trace::{TraceFutureExt, trace_future_args};
use static_assertions::const_assert;
use std::any::Any;
use std::pin::pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::task::Poll;
use std::time::{Duration, Instant};
use storage_device::{Device, DeviceHolder};
use storage_units::BlockSize;

pub const MIN_BLOCK_SIZE: BlockSize = BlockSize::SIZE_4KIB;
pub const MAX_BLOCK_SIZE: BlockSize = BlockSize::SIZE_64KIB;

// Whilst Fxfs could support up to u64::MAX, off_t is i64 so allowing files larger than that becomes
// difficult to deal with via the POSIX APIs. Additionally, PagedObjectHandle only sees data get
// modified in page chunks so to prevent writes at i64::MAX the entire page containing i64::MAX
// needs to be excluded.
pub const MAX_FILE_SIZE: u64 = i64::MAX as u64 - 4095;
const_assert!(9223372036854771712 == MAX_FILE_SIZE);

use futures::stream::StreamExt;

// The maximum number of transactions that can be in-flight at any time.
pub(crate) const MAX_IN_FLIGHT_TRANSACTIONS: u64 = 4;

// Start trimming 1 hour after boot.  The idea here is to wait until the initial flurry of
// activity during boot is finished.  This is a rough heuristic and may need to change later if
// performance is affected.
const TRIM_AFTER_BOOT_TIMER: Duration = Duration::from_secs(60 * 60);

// After the initial trim, perform another trim every 24 hours.
const TRIM_INTERVAL_TIMER: Duration = Duration::from_secs(60 * 60 * 24);

// Batching bounds for periodic trim.  Each batch performs one allocator LSM-tree query, temporarily
// reserves at most `TRIM_MAX_BATCH_BYTES` (and at most `TRIM_MAX_EXTENTS_PER_BATCH` extents), and
// issues one device trim per extent of up to `TRIM_MAX_EXTENT_SIZE`.  `TRIM_MAX_EXTENT_SIZE` is
// kept at 4 MiB as a conservative unsplit UNMAP/TRIM request size until downstream block layers or
// drivers split trim requests by device limits; larger batches still cut LSM query overhead by up
// to 32x on large free regions while checking pause state between individual trim calls.
const TRIM_MAX_EXTENTS_PER_BATCH: usize = 128;
const TRIM_MAX_EXTENT_SIZE: u64 = 4 * 1024 * 1024;
const TRIM_MAX_BATCH_BYTES: u64 = 64 * 1024 * 1024;

/// How often to clean the transfer buffer.
// TODO(https://fxbug.dev/489725256) Configure the task to run when fxfs is idle.
const CLEAN_TRANSFER_BUFFER_INTERVAL: Duration = Duration::from_secs(60);

/// An opaque token representing an active wake lease. When held, it prevents the system from
/// suspending. Dropping this token releases the lease.
#[derive(Debug)]
pub struct WakeLease {
    #[cfg(target_os = "fuchsia")]
    _lease: zx::Handle,
}

#[cfg(target_os = "fuchsia")]
impl WakeLease {
    pub fn new<H: TryInto<zx::Handle>>(lease: H) -> Self
    where
        H::Error: std::fmt::Debug,
    {
        Self { _lease: lease.try_into().expect("lease handle must be valid") }
    }
}

#[derive(Debug)]
pub enum PowerSource {
    /// Connected to external power, with an optional unmonitored wake lease to hold while working.
    External(Option<WakeLease>),
    /// Running on battery power; pause background work and drop any previously held wake lease.
    Battery,
}

pub trait PowerManager: Send + Sync {
    /// Waits `delay` and returns a stream of external/battery power source updates.
    fn watch_power_source(self: Arc<Self>, delay: Duration) -> BoxStream<'static, PowerSource>;
}

/// Services registration of layer and fsverity files with a platform-specific block driver pager.
///
/// Extends [`Any`] so platform crates (`fxfs-platform`) can downcast to their concrete pager
/// implementation without exposing platform-specific types in `fxfs`.
#[async_trait]
pub trait DriverPager: Any + Send + Sync + 'static {
    /// Registers `handle` (and `unwrapped_key`, if encrypted) with the driver pager and returns a
    /// paged `LayerObject`.
    ///
    /// Returns `Ok(None)` if the layer is not eligible for paging (e.g. empty layers or layers
    /// whose block size exceeds the pager's supported block size), in which case the caller
    /// should fall back to reading directly from `handle`.
    async fn open_layer(
        &self,
        handle: &DataObjectHandle<ObjectStore>,
        unwrapped_key: Option<&XtsKey>,
    ) -> Result<Option<Arc<dyn LayerObject>>, Error>;

    async fn close(&self) {}
}

/// Holds information on an Fxfs Filesystem
pub struct Info {
    pub total_bytes: u64,
    pub used_bytes: u64,
}

pub type PostCommitHook = Option<Box<dyn Fn() -> BoxFuture<'static, ()> + Send + Sync>>;

pub struct Options {
    /// True if the filesystem is read-only.
    pub read_only: bool,

    /// Hooks for filesystem events (e.g. pre_commit, before_commit).
    pub hooks: Arc<HooksHandle>,

    /// A callback that runs after every transaction has been committed.  This will be called whilst
    /// a lock is held which will block more transactions from being committed.
    pub post_commit_hook: PostCommitHook,

    /// If true, don't do an initial reap of the graveyard at mount time.  This is useful for
    /// testing.
    pub skip_initial_reap: bool,

    // The first duration is how long after the filesystem has been mounted to perform an initial
    // trim.  The second is the interval to repeat trimming thereafter.  If set to None, no trimming
    // is done.
    // Default values are (5 minutes, 24 hours).
    pub trim_config: Option<(Duration, Duration)>,

    // If set, journal will not be used for writes. The user must call 'close' when finished.
    // The provided superblock instance will be written upon close().
    pub image_builder_mode: Option<SuperBlockInstance>,

    // If true, the filesystem will use the hardware's inline crypto engine to write encrypted
    // data. Requires the block device to support inline encryption and for `barriers_enabled` to
    // be true.
    // TODO(https://fxbug.dev/393196849): For now, this flag only prevents the filesystem from
    // computing checksums. Update this comment when the filesystem actually uses inline
    // encryption.
    pub inline_crypto_enabled: bool,

    // Configures the filesystem to use barriers instead of checksums to ensure consistency.
    // Checksums may be computed and stored in extent records but will no longer be stored in the
    // journal. The journal will use barriers to enforce proper ordering between data and metadata
    // writes. Must be true if `inline_crypto_enabled` is true.
    pub barriers_enabled: bool,

    /// If set, this will be used to check for charger status before trimming.
    pub power_manager: Option<Arc<dyn PowerManager>>,

    /// How long to wait after being placed on a charger before starting a trim.
    pub trim_charger_wait: Duration,

    /// If true, allows writing Type 3 delivery blobs.
    /// NOTE: Type 3 delivery blobs are currently UNSTABLE / EXPERIMENTAL and subject to change.
    pub allow_type3_blobs: bool,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            read_only: false,
            hooks: Arc::<HooksHandle>::default(),
            post_commit_hook: None,
            skip_initial_reap: false,
            trim_config: Some((TRIM_AFTER_BOOT_TIMER, TRIM_INTERVAL_TIMER)),
            image_builder_mode: None,
            inline_crypto_enabled: false,
            barriers_enabled: false,
            power_manager: None,
            trim_charger_wait: Duration::from_secs(10),
            allow_type3_blobs: false,
        }
    }
}

/// The context in which a transaction is being applied.
pub struct ApplyContext<'a, 'b> {
    /// The mode indicates whether the transaction is being replayed.
    pub mode: ApplyMode<'a, 'b>,

    /// The transaction checkpoint for this mutation.
    pub checkpoint: JournalCheckpoint,
}

/// A transaction can be applied during replay or on a live running system (in which case a
/// transaction object will be available).
pub enum ApplyMode<'a, 'b> {
    Replay,
    Live(&'a Transaction<'b>),
}

impl ApplyMode<'_, '_> {
    pub fn is_replay(&self) -> bool {
        matches!(self, ApplyMode::Replay)
    }

    pub fn is_live(&self) -> bool {
        matches!(self, ApplyMode::Live(_))
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ForceMajor {
    True,
    False,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum FlushReason {
    /// Journal memory or space pressure.
    Journal(ForceMajor),

    /// Clean up an encrypted mutations object after mount.
    EncryptedMutations,

    /// Upgrade old layer files to the latest version after mount. This performs a full compaction.
    UpgradeVersion,
}

/// Objects that use journaling to track mutations (`Allocator` and `ObjectStore`) implement this.
/// This is primarily used by `ObjectManager` and `SuperBlock` with flush calls used in a few tests.
#[async_trait]
pub trait JournalingObject: Send + Sync {
    /// This method get called when the transaction commits, which can either be during live
    /// operation (See `ObjectManager::apply_mutation`) or during journal replay, in which case
    /// transaction will be None (See `super_block::read`).
    fn apply_mutation(
        &self,
        mutation: Mutation,
        context: &ApplyContext<'_, '_>,
        assoc_obj: AssocObj<'_>,
    ) -> Result<(), Error>;

    /// Called when a transaction fails to commit.
    fn drop_mutation(&self, mutation: Mutation, transaction: &Transaction<'_>);

    /// Called before committing a transaction. Implementations can use this to acquire locks
    /// or resources (like keys) that must be held until the transaction is committed.
    async fn prepare_commit<'a>(
        &self,
        _filesystem: &'a FxFilesystem,
        _transaction: &Transaction<'_>,
    ) -> Result<Option<WriteGuard<'a>>, Error> {
        Ok(None)
    }

    /// Flushes in-memory changes to the device (to allow journal space to be freed).
    ///
    /// Also returns the earliest version of a struct in the filesystem.
    async fn flush(&self, reason: FlushReason) -> Result<Version, Error>;

    /// Writes mutations to the journal.  This allows objects to encrypt or otherwise modify what
    /// gets written to the journal.
    fn write_mutations(
        &self,
        mutations: ObjectMutationIterator<'_, '_>,
        mut writer: journal::Writer<'_>,
    ) {
        for mutation in mutations {
            writer.write(mutation.clone());
        }
    }
}

#[derive(Default)]
pub struct SyncOptions<'a> {
    /// If set, the journal will be flushed, as well as the underlying block device.  This is much
    /// more expensive, but ensures the contents of the journal are persisted (which also acts as a
    /// barrier, ensuring all previous journal writes are observable by future operations).
    /// Note that when this is not set, the journal is *not* synchronously flushed by the sync call,
    /// and it will return before the journal flush completes.  In other words, some journal
    /// mutations may still be buffered in memory after this call returns.
    pub flush_device: bool,

    /// When `flush_device` is false, allows deferring partial-block journal padding until the
    /// flush task's cooldown expires so nearby commits pack into the same 4 KiB block instead of
    /// padding immediately on each sync. When false, any incomplete journal block is padded
    /// synchronously before `sync` returns.
    pub defer_padding: bool,

    /// A precondition that is evaluated whilst a lock is held that determines whether or not the
    /// sync needs to proceed.
    pub precondition: Option<Box<dyn FnOnce() -> bool + 'a + Send>>,
}

pub struct OpenFxFilesystem(Arc<FxFilesystem>);

impl OpenFxFilesystem {
    /// Waits for filesystem to be dropped (so callers should ensure all direct and indirect
    /// references are dropped) and returns the device.  No attempt is made at a graceful shutdown.
    pub async fn take_device(self) -> DeviceHolder {
        let fut = self.device.take_when_dropped();
        std::mem::drop(self);
        debug_assert_not_too_long!(fut)
    }
}

impl From<Arc<FxFilesystem>> for OpenFxFilesystem {
    fn from(fs: Arc<FxFilesystem>) -> Self {
        Self(fs)
    }
}

impl Drop for OpenFxFilesystem {
    fn drop(&mut self) {
        if self.options.image_builder_mode.is_some()
            && self.journal().image_builder_mode().is_some()
        {
            error!("OpenFxFilesystem in image_builder_mode dropped without calling close().");
        }
        if !self.options.read_only && !self.closed.load(Ordering::SeqCst) {
            error!("OpenFxFilesystem dropped without first being closed. Data loss may occur.");
        }
    }
}

impl std::ops::Deref for OpenFxFilesystem {
    type Target = Arc<FxFilesystem>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

struct FsckBeforeOpen {
    on_error: Box<dyn Fn(&FsckIssue) + Send + Sync>,
    on_result: Option<Box<dyn FnOnce(&FsckResult) + Send>>,
}

pub struct FxFilesystemBuilder {
    trace: bool,
    options: Options,
    journal_options: JournalOptions,
    on_new_allocator: Option<Box<dyn Fn(Arc<Allocator>) + Send + Sync>>,
    on_new_store: Option<Box<dyn Fn(&ObjectStore) + Send + Sync>>,
    fsck_after_every_transaction: bool,
    fsck_before_open: Option<FsckBeforeOpen>,
    driver_pager: Option<Arc<dyn DriverPager>>,
}

impl FxFilesystemBuilder {
    pub fn new() -> Self {
        Self {
            trace: false,
            options: Options::default(),
            journal_options: JournalOptions::default(),
            on_new_allocator: None,
            on_new_store: None,
            fsck_after_every_transaction: false,
            fsck_before_open: None,
            driver_pager: None,
        }
    }

    /// Enables or disables trace level logging. Defaults to `false`.
    pub fn trace(mut self, trace: bool) -> Self {
        self.trace = trace;
        self
    }

    /// Sets whether the filesystem will be opened in read-only mode. Defaults to `false`.
    pub fn read_only(mut self, read_only: bool) -> Self {
        self.options.read_only = read_only;
        self
    }

    /// Sets whether Type 3 delivery blobs are allowed. Defaults to `false`.
    pub fn allow_type3_blobs(mut self, allow: bool) -> Self {
        self.options.allow_type3_blobs = allow;
        self
    }

    /// For image building and in-place migration.
    ///
    /// This mode avoids the initial write of super blocks and skips the journal for all
    /// transactions. The user *must* call `close()` before dropping the filesystem to trigger
    /// a compaction of in-memory data structures, a minimal journal and a write to one
    /// superblock (as specified).
    pub fn image_builder_mode(mut self, mode: Option<SuperBlockInstance>) -> Self {
        self.options.image_builder_mode = mode;
        self
    }

    /// Sets a callback that runs after every transaction has been committed. See
    /// `Options::post_commit_hook`.
    pub fn post_commit_hook(
        mut self,
        hook: impl Fn() -> futures::future::BoxFuture<'static, ()> + Send + Sync + 'static,
    ) -> Self {
        self.options.post_commit_hook = Some(Box::new(hook));
        self
    }

    /// Sets whether to do an initial reap of the graveyard at mount time. See
    /// `Options::skip_initial_reap`. Defaults to `false`.
    pub fn skip_initial_reap(mut self, skip_initial_reap: bool) -> Self {
        self.options.skip_initial_reap = skip_initial_reap;
        self
    }

    /// Sets the options for the journal.
    pub fn journal_options(mut self, journal_options: JournalOptions) -> Self {
        self.journal_options = journal_options;
        self
    }

    /// Sets a method to be called immediately after creating the allocator.
    pub fn on_new_allocator(
        mut self,
        on_new_allocator: impl Fn(Arc<Allocator>) + Send + Sync + 'static,
    ) -> Self {
        self.on_new_allocator = Some(Box::new(on_new_allocator));
        self
    }

    /// Sets a method to be called each time a new store is registered with `ObjectManager`.
    pub fn on_new_store(
        mut self,
        on_new_store: impl Fn(&ObjectStore) + Send + Sync + 'static,
    ) -> Self {
        self.on_new_store = Some(Box::new(on_new_store));
        self
    }

    /// Enables or disables running fsck after every transaction. Defaults to `false`.
    pub fn fsck_after_every_transaction(mut self, fsck_after_every_transaction: bool) -> Self {
        self.fsck_after_every_transaction = fsck_after_every_transaction;
        self
    }

    /// If set, `open` checks the filesystem after replaying the journal and fails if the check
    /// fails.  Nothing is written or flushed to the device before the check.  Defaults to `false`.
    pub fn fsck_before_open(mut self, fsck_before_open: bool) -> Self {
        self.fsck_before_open = fsck_before_open
            .then(|| FsckBeforeOpen { on_error: Box::new(FsckIssue::log), on_result: None });
        self
    }

    /// Enables `fsck_before_open` using `on_error` to handle any [`FsckIssue`]s encountered and
    /// `on_result` to observe the [`FsckResult`] when the check succeeds.
    pub fn fsck_before_open_with_callbacks(
        mut self,
        on_error: impl Fn(&FsckIssue) + Send + Sync + 'static,
        on_result: impl FnOnce(&FsckResult) + Send + 'static,
    ) -> Self {
        self.fsck_before_open = Some(FsckBeforeOpen {
            on_error: Box::new(on_error),
            on_result: Some(Box::new(on_result)),
        });
        self
    }

    pub fn trim_config(mut self, delay_and_interval: Option<(Duration, Duration)>) -> Self {
        self.options.trim_config = delay_and_interval;
        self
    }

    pub fn power_manager(mut self, power_manager: Arc<dyn PowerManager>) -> Self {
        self.options.power_manager = Some(power_manager);
        self
    }

    pub fn trim_charger_wait(mut self, wait: Duration) -> Self {
        self.options.trim_charger_wait = wait;
        self
    }

    /// Enables or disables inline encryption. Defaults to `false`.
    pub fn inline_crypto_enabled(mut self, inline_crypto_enabled: bool) -> Self {
        self.options.inline_crypto_enabled = inline_crypto_enabled;
        self
    }

    /// Enables or disables barriers in both the filesystem and journal options.
    /// Defaults to `false`.
    pub fn barriers_enabled(mut self, barriers_enabled: bool) -> Self {
        self.options.barriers_enabled = barriers_enabled;
        self.journal_options.barriers_enabled = barriers_enabled;
        self
    }

    pub fn hooks(mut self, hooks: Arc<crate::hooks::HooksHandle>) -> Self {
        self.options.hooks = hooks;
        self
    }

    pub fn driver_pager(mut self, driver_pager: Option<Arc<dyn DriverPager>>) -> Self {
        self.driver_pager = driver_pager;
        self
    }

    /// Opens an existing `FxFilesystem` object with the specified settings.
    pub async fn open(self, device: DeviceHolder) -> Result<OpenFxFilesystem, Error> {
        self.open_or_format(device, /* format: */ false).await
    }

    /// Formats a new `FxFilesystem` on `device` with the specified settings.
    pub async fn format(self, device: DeviceHolder) -> Result<OpenFxFilesystem, Error> {
        self.open_or_format(device, /* format: */ true).await
    }

    async fn open_or_format(
        self,
        device: DeviceHolder,
        format: bool,
    ) -> Result<OpenFxFilesystem, Error> {
        let read_only = self.options.read_only;
        if format && read_only {
            bail!("Cannot initialize a filesystem as read-only");
        }

        // Inline encryption requires barriers to be enabled.
        if self.options.inline_crypto_enabled && !self.options.barriers_enabled {
            bail!("A filesystem using inline encryption requires barriers");
        }

        ensure!(
            self.journal_options.reclaim_size >= journal::MIN_RECLAIM_SIZE,
            anyhow!(FxfsError::InvalidArgs).context(format!(
                "Journal reclaim_size ({}) must be at least {}",
                self.journal_options.reclaim_size,
                journal::MIN_RECLAIM_SIZE,
            ))
        );

        let device_block_size = BlockSize::new(device.block_size() as u64)
            .expect("Device block size is not a power of 2");
        // Journal and superblock I/O currently operate in fixed `journal::BLOCK_SIZE` (4 KiB)
        // blocks.
        ensure!(
            device_block_size <= journal::BLOCK_SIZE,
            anyhow!(FxfsError::NotSupported).context(format!(
                "Device block size ({}) must not exceed journal block size ({})",
                device_block_size.get(),
                journal::BLOCK_SIZE.get(),
            ))
        );

        let objects =
            Arc::new(ObjectManager::new(self.on_new_store, self.journal_options.reclaim_size));
        let journal = Arc::new(Journal::new(
            objects.clone(),
            self.journal_options,
            self.options.hooks.clone(),
        ));

        let image_builder_mode = self.options.image_builder_mode;

        let block_size = std::cmp::max(device_block_size, MIN_BLOCK_SIZE);
        assert!(block_size <= MAX_BLOCK_SIZE, "Max supported block size is 64KiB");

        let mut fsck_after_every_transaction = None;
        let mut filesystem_options = self.options;
        if self.fsck_after_every_transaction {
            let instance =
                FsckAfterEveryTransaction::new(filesystem_options.post_commit_hook.take());
            fsck_after_every_transaction = Some(instance.clone());
            filesystem_options.post_commit_hook =
                Some(Box::new(move || Box::pin(instance.clone().run())));
        }

        let filesystem = Arc::new_cyclic(|weak: &Weak<FxFilesystem>| {
            let weak = weak.clone();
            FxFilesystem {
                device,
                block_size,
                objects: objects.clone(),
                journal,
                commit_mutex: futures::lock::Mutex::new(()),
                lock_manager: LockManager::default(),
                flush_task: Mutex::new(None),
                background_tasks: fasync::Scope::new(),
                closed: AtomicBool::new(true),
                trace: self.trace,
                graveyard: Graveyard::new(weak.clone()),
                completed_transactions: metrics::detail().create_uint("completed_transactions", 0),
                options: filesystem_options,
                transaction_limiter: TransactionConcurrencyLimiter::new(MAX_IN_FLIGHT_TRANSACTIONS),
                driver_pager: self.driver_pager,
                _stores_node: metrics::register_fs(move || {
                    let weak = weak.clone();
                    Box::pin(async move {
                        if let Some(fs) = weak.upgrade() {
                            fs.populate_stores_node().await
                        } else {
                            Err(anyhow!("Filesystem has been dropped"))
                        }
                    })
                }),
            }
        });

        filesystem.journal().set_image_builder_mode(image_builder_mode);

        filesystem.journal.set_trace(self.trace);
        let mut fsck_warnings = Vec::new();
        if format {
            filesystem.journal.init_empty(filesystem.clone()).await?;
            if image_builder_mode.is_none() {
                // The filesystem isn't valid until superblocks are written but we want to defer
                // that until last when migrating filesystems or building system images.
                filesystem.journal.init_superblocks().await?;

                // Start the graveyard's background reaping task.
                filesystem.graveyard.clone().reap_async();
            }

            // Create the root volume directory.
            let root_store = filesystem.root_store();
            root_store.set_trace(self.trace);
            let root_directory =
                Directory::open(&root_store, root_store.root_directory_object_id())
                    .await
                    .context("Unable to open root volume directory")?;
            let mut transaction = root_store
                .new_transaction(
                    lock_keys![LockKey::object(
                        root_store.store_object_id(),
                        root_directory.object_id()
                    )],
                    transaction::Options::default(),
                )
                .await?;
            let volume_directory =
                root_directory.create_child_dir(&mut transaction, VOLUMES_DIRECTORY).await?;
            transaction.commit().await?;
            objects.set_volume_directory(volume_directory);
        } else {
            filesystem
                .journal
                .replay(filesystem.clone(), self.on_new_allocator)
                .await
                .context("Journal replay failed")?;
            filesystem.root_store().set_trace(self.trace);

            if let Some(FsckBeforeOpen { on_error, on_result }) = self.fsck_before_open {
                // Replay doesn't write to or flush the device, so check here, before anything
                // below touches it.  This leaves a filesystem that fails the check as it was
                // found.
                let result = fsck_with_options(
                    filesystem.clone(),
                    &FsckOptions { on_error, ..Default::default() },
                )
                .trace(trace_future_args!("fsck"))
                .await
                .context("Fsck failed")?;
                if let Some(on_result) = on_result {
                    on_result(&result);
                }
                fsck_warnings = result.warnings;
            }

            if !read_only {
                filesystem.allocator().init_free_space().await?;

                // This can fail if a filesystem is created and truncated to a size
                // that doesn't leave enough free space for metadata reservations.
                objects
                    .init_metadata_reservation()
                    .context("Insufficient free space for metadata reservation.")?;

                // See comment in JournalRecord::DidFlushDevice for why we need to flush the device
                // before writing anything (including zeroing the journal before the checkpoint).
                filesystem.device().flush().await.context("Device flush failed")?;

                // The device has now been flushed, so the replayed super-block is durable.
                // This won't panic because `replay` above succeeded and registered the root parent
                // store.
                filesystem.journal.zero_journal_before_checkpoint();

                // Queue all purged entries for tombstoning.  Don't start the reaper yet because
                // that can trigger a flush which can add more entries to the graveyard which might
                // get caught in the initial reap and cause objects to be prematurely tombstoned.
                for store in objects.unlocked_stores() {
                    filesystem.graveyard.initial_reap(&store).await?;
                }
            }
        }

        filesystem.closed.store(false, Ordering::SeqCst);

        if !read_only && image_builder_mode.is_none() && !fsck_warnings.is_empty() {
            repair_warnings(&filesystem.root_store(), None, &fsck_warnings).await;
        }

        // This must be after we've formatted the filesystem (it will fail during format otherwise)
        // and after warning repairs (since each repair commits a transaction while remaining
        // warnings are still pending).
        if let Some(fsck_after_every_transaction) = fsck_after_every_transaction {
            fsck_after_every_transaction
                .fs
                .set(Arc::downgrade(&filesystem))
                .unwrap_or_else(|_| unreachable!());
        }

        if !read_only && image_builder_mode.is_none() {
            // Start the background tasks.
            filesystem.graveyard.clone().reap_async();

            if filesystem.options.trim_config.is_some() {
                filesystem.start_trim_task();
            }
            filesystem.start_clean_transfer_buffer_task();
        }

        Ok(filesystem.into())
    }
}

pub struct FxFilesystem {
    block_size: BlockSize,
    objects: Arc<ObjectManager>,
    journal: Arc<Journal>,
    commit_mutex: futures::lock::Mutex<()>,
    lock_manager: LockManager,
    flush_task: Mutex<Option<fasync::Task<()>>>,
    background_tasks: fasync::Scope,
    closed: AtomicBool,
    // An event that is signalled when the filesystem starts to shut down.
    trace: bool,
    graveyard: Arc<Graveyard>,
    completed_transactions: UintProperty,
    options: Options,

    transaction_limiter: TransactionConcurrencyLimiter,

    // The "stores" node in the Inspect tree.
    _stores_node: LazyNode,

    driver_pager: Option<Arc<dyn DriverPager>>,

    // NOTE: This *must* go last so that when users take the device from a closed filesystem, the
    // filesystem has dropped all other members first (Rust drops members in declaration order).
    device: DeviceHolder,
}

#[fxfs_trace::trace]
impl FxFilesystem {
    pub async fn new_empty(device: DeviceHolder) -> Result<OpenFxFilesystem, Error> {
        FxFilesystemBuilder::new().format(device).await
    }

    pub async fn open(device: DeviceHolder) -> Result<OpenFxFilesystem, Error> {
        FxFilesystemBuilder::new().open(device).await
    }

    pub fn root_parent_store(&self) -> Arc<ObjectStore> {
        self.objects.root_parent_store()
    }

    pub fn driver_pager(&self) -> Option<&Arc<dyn DriverPager>> {
        self.driver_pager.as_ref()
    }

    pub async fn close(&self) -> Result<(), Error> {
        if self.journal().image_builder_mode().is_some() {
            self.journal().finalize_image_builder().await?;
        }
        assert_eq!(self.closed.swap(true, Ordering::SeqCst), false);
        debug_assert_not_too_long!(self.graveyard.wait_for_reap());
        debug_assert_not_too_long!(self.background_tasks.clone().cancel());
        self.journal.stop_compactions().await;
        let sync_status =
            if self.journal().image_builder_mode().is_some() || self.options().read_only {
                Ok(None)
            } else {
                self.journal.sync(SyncOptions { flush_device: true, ..Default::default() }).await
            };
        match &sync_status {
            Ok(None) => {}
            Ok(checkpoint) => info!(
                "Filesystem closed (checkpoint={}, metadata_reservation={:?}, \
                 reservation_required={}, borrowed={})",
                checkpoint.as_ref().unwrap().file_offset,
                self.object_manager().metadata_reservation(),
                self.object_manager().required_reservation(),
                self.object_manager().borrowed_metadata_space(),
            ),
            Err(e) => error!(error:? = e; "Failed to sync filesystem; data may be lost"),
        }
        self.journal.terminate();
        let flush_task = self.flush_task.lock().take();
        if let Some(task) = flush_task {
            debug_assert_not_too_long!(task);
        }
        if let Some(driver_pager) = &self.driver_pager {
            driver_pager.close().await;
        }

        // Regardless of whether sync succeeds, we should close the device, since otherwise we will
        // crash instead of exiting gracefully.
        self.device().close().await.context("Failed to close device")?;
        sync_status.map(|_| ())
    }

    pub fn device(&self) -> Arc<dyn Device> {
        Arc::clone(&self.device)
    }

    pub fn root_store(&self) -> Arc<ObjectStore> {
        self.objects.root_store()
    }

    pub fn allocator(&self) -> Arc<Allocator> {
        self.objects.allocator()
    }

    /// Enables allocations for the allocator.
    /// This is only used in image_builder_mode where it *must*
    /// be called before any allocations can take place.
    pub fn enable_allocations(&self) {
        self.allocator().enable_allocations();
    }

    pub fn object_manager(&self) -> &Arc<ObjectManager> {
        &self.objects
    }

    pub fn journal(&self) -> &Arc<Journal> {
        &self.journal
    }

    pub async fn sync(&self, options: SyncOptions<'_>) -> Result<(), Error> {
        self.journal.sync(options).await.map(|_| ())
    }

    pub fn block_size(&self) -> BlockSize {
        self.block_size
    }

    pub fn get_info(&self) -> Info {
        Info {
            total_bytes: self.device.size(),
            used_bytes: self.object_manager().allocator().get_used_bytes().0,
        }
    }

    pub fn super_block_header(&self) -> SuperBlockHeader {
        self.journal.super_block_header()
    }

    pub fn graveyard(&self) -> &Arc<Graveyard> {
        &self.graveyard
    }

    pub fn trace(&self) -> bool {
        self.trace
    }

    pub fn options(&self) -> &Options {
        &self.options
    }

    pub fn scope(&self) -> &fasync::Scope {
        &self.background_tasks
    }

    /// Returns a guard that must be taken before any transaction can commence.  This guard takes a
    /// shared lock on the filesystem.  `fsck` will take an exclusive lock so that it can get a
    /// consistent picture of the filesystem that it can verify.  It is important that this lock is
    /// acquired before *all* other locks.  It is also important that this lock is not taken twice
    /// by the same task since that can lead to deadlocks if another task tries to take a write
    /// lock.
    pub async fn lock_commits(&self) -> futures::lock::MutexGuard<'_, ()> {
        self.commit_mutex.lock().await
    }

    #[trace]
    pub async fn commit_transaction<R: Send>(
        &self,
        transaction: &mut Transaction<'_>,
        callback: impl FnOnce(u64) -> R + Send,
    ) -> Result<R, Error> {
        self.hooks().on_pre_commit(transaction)?;
        debug_assert_not_too_long!(self.lock_manager.commit_prepare(&transaction));

        // Call prepare_commit on all unique objects involved in the transaction.
        // We must hold the returned guards until the transaction is committed.
        // Since transaction.mutations() is sorted by object_id, we can deduplicate
        // on-the-fly.
        let mut guards = Vec::new();
        let mut last_object_id = 0;
        for mutation in transaction.mutations() {
            let object_id = mutation.object_id;

            // We don't need to prepare commits (which reserves keys) for flush mutations.
            if matches!(mutation.mutation, Mutation::BeginFlush | Mutation::EndFlush(_)) {
                continue;
            }

            if object_id == last_object_id {
                continue;
            }
            assert!(object_id > last_object_id);
            last_object_id = object_id;

            if let Some(obj) = self.object_manager().journaling_object(object_id) {
                if let Some(guard) = obj.prepare_commit(self, transaction).await? {
                    guards.push(guard);
                }
            }
        }

        self.maybe_start_flush_task();

        self.hooks().on_before_commit().await;

        let _guard = debug_assert_not_too_long!(self.commit_mutex.lock());
        let journal_offset = if self.journal().image_builder_mode().is_some() {
            let journal_checkpoint =
                JournalCheckpoint { file_offset: 0, checksum: 0, version: LATEST_VERSION };
            self.object_manager()
                .apply_transaction(transaction, &journal_checkpoint)
                .expect("Transactions must not fail in image_builder_mode");
            // Checksums are not journaled in `image_builder_mode`, so discard them here so
            // `CommittedTransaction::continue_transaction` sees a clean transaction state.
            let _ = transaction.take_checksums();
            self.object_manager().did_commit_transaction(transaction, 0, &[]);
            0
        } else {
            self.journal.commit(transaction).await?
        };
        transaction.mark_committed();

        std::mem::drop(guards);
        self.completed_transactions.add(1);

        // For now, call the callback whilst holding the lock.  Technically, we don't need to do
        // that except if there's a post-commit-hook (which there usually won't be).  We can
        // consider changing this if we need to for performance, but we'd need to double check that
        // callers don't depend on this.
        let result = callback(journal_offset);

        self.hooks().on_post_commit();
        if let Some(hook) = self.options.post_commit_hook.as_ref() {
            hook().await;
        }

        Ok(result)
    }

    pub fn lock_manager(&self) -> &LockManager {
        &self.lock_manager
    }

    pub fn hooks(&self) -> &Arc<HooksHandle> {
        &self.options.hooks
    }

    pub(crate) fn drop_transaction(&self, transaction: &mut Transaction<'_>) {
        self.objects.drop_transaction(transaction);
        self.lock_manager.drop_transaction(transaction);
    }
}

#[async_trait]
pub trait Filesystem: TransactionSink + Send + Sync + 'static {
    /// Returns true if the filesystem is remote.  Some functionality is not supported in this case
    /// (e.g. the allocator, graveyard, or journal).
    fn is_remote(&self) -> bool {
        true
    }

    /// Returns a reference to the local `FxFilesystem` instance.
    ///
    /// Panics if called on a remote filesystem.
    fn ensure_local(&self) -> &FxFilesystem {
        panic!("not a local filesystem");
    }

    /// Returns the driver pager if one is configured for this filesystem.
    fn driver_pager(&self) -> Option<&Arc<dyn DriverPager>> {
        None
    }

    /// Queues a graveyard object for tombstoning.
    fn queue_tombstone_object(&self, store_object_id: u64, object_id: u64);

    /// Tombstones a graveyard object synchronously.
    async fn tombstone_object(
        &self,
        store_object_id: u64,
        object_id: u64,
        truncate_guard: Option<&TruncateGuard<'_>>,
    ) -> Result<(), Error>;

    /// Returns the options used to configure the filesystem.
    fn options(&self) -> &Options;

    /// Returns the block size of the underlying device.
    fn block_size(&self) -> BlockSize;

    /// Returns info about the filesystem.
    fn get_info(&self) -> Info;

    /// Syncs the filesystem.
    async fn sync(&self, options: SyncOptions<'_>) -> Result<(), Error>;

    /// Takes a truncate guard for the given store and object.
    async fn truncate_guard(&self, store_id: u64, object_id: u64) -> TruncateGuard<'_> {
        let keys = lock_keys![LockKey::truncate(store_id, object_id)];
        TruncateGuard(self.lock_manager().write_lock(keys).await)
    }

    /// Returns the hooks handle for this filesystem.
    fn hooks(&self) -> &Arc<HooksHandle> {
        &self.options().hooks
    }
}

impl dyn Filesystem {
    pub async fn truncate_guard_owned(
        self: &Arc<Self>,
        store_id: u64,
        object_id: u64,
    ) -> TruncateGuard<'static> {
        self.truncate_guard(store_id, object_id).await.into_owned(self.clone())
    }
}

#[async_trait]
impl TransactionSink for FxFilesystem {
    async fn new_transaction<'a>(
        self: Arc<Self>,
        txn_locks: LockKeys,
        options: transaction::Options<'a>,
    ) -> Result<Transaction<'a>, Error> {
        Transaction::new(self, options, txn_locks).await
    }

    async fn check_space(&self) -> Result<(), Error> {
        if self.options.image_builder_mode.is_none() {
            self.maybe_start_flush_task();
            self.journal.check_journal_space().await?;
        }
        Ok(())
    }

    fn reserve(&self, owner_object_id: Option<u64>, amount: u64) -> Option<Reservation> {
        self.allocator().reserve(owner_object_id, amount)
    }

    fn image_builder_mode(&self) -> bool {
        self.options.image_builder_mode.is_some()
    }

    async fn commit(&self, transaction: &mut Transaction<'_>) -> Result<u64, Error> {
        self.commit_transaction(transaction, |x| x).await
    }

    async fn commit_with_callback<'a>(
        &self,
        transaction: &mut Transaction<'_>,
        callback: Box<dyn FnOnce(u64) + Send + 'a>,
    ) -> Result<u64, Error> {
        let mut journal_offset = 0;
        self.commit_transaction(transaction, |offset| {
            journal_offset = offset;
            callback(offset);
        })
        .await?;
        Ok(journal_offset)
    }

    fn downgrade_locks(&self, lock_keys: &LockKeys) {
        self.lock_manager().downgrade_locks(lock_keys);
    }

    fn drop_transaction(&self, transaction: &mut Transaction<'_>) {
        FxFilesystem::drop_transaction(self, transaction);
    }

    fn lock_manager(&self) -> &LockManager {
        self.lock_manager()
    }

    fn transaction_limiter(&self) -> &TransactionConcurrencyLimiter {
        &self.transaction_limiter
    }

    fn metadata_reservation(&self) -> Option<&Reservation> {
        Some(self.object_manager().metadata_reservation())
    }

    fn is_system_store(&self, store_id: u64) -> bool {
        self.object_manager().is_system_store(store_id)
    }
}

#[async_trait]
impl Filesystem for FxFilesystem {
    fn is_remote(&self) -> bool {
        false
    }

    fn ensure_local(&self) -> &FxFilesystem {
        self
    }

    fn driver_pager(&self) -> Option<&Arc<dyn DriverPager>> {
        self.driver_pager()
    }

    fn queue_tombstone_object(&self, store_object_id: u64, object_id: u64) {
        self.graveyard().queue_tombstone_object(store_object_id, object_id);
    }

    async fn tombstone_object(
        &self,
        store_object_id: u64,
        object_id: u64,
        truncate_guard: Option<&TruncateGuard<'_>>,
    ) -> Result<(), Error> {
        FxFilesystem::tombstone_object(self, store_object_id, object_id, truncate_guard).await
    }

    fn block_size(&self) -> BlockSize {
        self.block_size()
    }

    fn get_info(&self) -> Info {
        FxFilesystem::get_info(self)
    }

    async fn sync(&self, options: SyncOptions<'_>) -> Result<(), Error> {
        FxFilesystem::sync(self, options).await
    }

    fn options(&self) -> &Options {
        &self.options
    }
}

#[fxfs_trace::trace]
impl FxFilesystem {
    fn maybe_start_flush_task(&self) {
        if self.journal.image_builder_mode().is_some() {
            return;
        }
        let mut flush_task = self.flush_task.lock();
        if flush_task.is_none() {
            let journal = self.journal.clone();
            *flush_task = Some(fasync::Task::spawn(
                journal.flush_task().trace(trace_future_args!("Journal::flush_task")),
            ));
        }
    }

    fn start_trim_task(self: &Arc<Self>) {
        if !self.device.supports_trim() {
            info!("Device does not support trim; not scheduling trimming");
            return;
        }
        let this = self.clone();
        self.background_tasks
            .spawn(this.trim_task().trace(trace_future_args!("Filesystem::trim_task")));
    }

    async fn trim_task(self: Arc<Self>) {
        // This task will be cancelled when the filesystem is closed.
        let Some((mut next_timer, _)) = self.options.trim_config else { return };
        loop {
            let mut start: Option<Instant> = None;
            let result = if let Some(pm) = &self.options.power_manager {
                let mut watcher = pm.clone().watch_power_source(next_timer);

                // The pauser starts paused.
                let pauser = Pauser::new(self.options.trim_charger_wait);

                let mut pause_future = pin!(
                    async {
                        let mut wake_lease: Option<WakeLease> = None;
                        loop {
                            let Some(source) = watcher.next_latest().await else {
                                // If we lose the connection to the watcher, unpause and do not
                                // worry about monitoring the power source.
                                start.get_or_insert_with(Instant::now);
                                pauser.set_pause(false);
                                drop(wake_lease); // Silence the compiler warnings.
                                return;
                            };

                            match source {
                                PowerSource::External(new_lease) => {
                                    // Hold onto the unmonitored wake lease (if provided) while on
                                    // an external power source.
                                    start.get_or_insert_with(Instant::now);
                                    wake_lease = new_lease;
                                    pauser.set_pause(false);
                                }
                                PowerSource::Battery => {
                                    // Pause trimming and drop the wake lease as soon as notified
                                    // off charger.
                                    pauser.set_pause(true);
                                    wake_lease = None;
                                }
                            }
                        }
                    }
                    .fuse()
                );

                let mut do_trim = pin!(self.do_trim(Some(&pauser)).fuse());

                loop {
                    futures::select! {
                        _ = pause_future => {}
                        result = do_trim => break result,
                    }
                }

                // Now that trim has completed, we don't need to watch the power source any more, so
                // we just drop the pauser and the future monitoring the power source.
            } else {
                fasync::Timer::new(next_timer.clone()).await;
                start = Some(Instant::now());
                self.do_trim(None).await
            };

            let duration = start.map_or(Duration::ZERO, |s| s.elapsed());
            match result {
                Ok(bytes_trimmed) => info!(
                    "Trimmed {bytes_trimmed} bytes in {duration:?}.  Next trim in \
                     {next_timer:?}",
                ),
                Err(error) => error!(error:?; "Failed to trim"),
            }

            let Some((_, interval)) = self.options.trim_config else { return };
            next_timer = interval;
            if next_timer.is_zero() {
                fasync::yield_now().await;
            }
        }
    }

    // Returns the number of bytes trimmed.
    #[trace]
    async fn do_trim(&self, pauser: Option<&Pauser>) -> Result<u64, Error> {
        let mut offset = 0;
        let mut bytes_trimmed = 0;
        loop {
            let allocator = self.allocator();
            if let Some(pauser) = pauser {
                pauser.maybe_pause().await;
            }
            let trimmable_extents = allocator
                .take_for_trimming(
                    offset,
                    TRIM_MAX_EXTENT_SIZE,
                    TRIM_MAX_EXTENTS_PER_BATCH,
                    TRIM_MAX_BATCH_BYTES,
                )
                .await?;
            if trimmable_extents.extents().is_empty() {
                break;
            }
            for device_range in trimmable_extents.extents() {
                if pauser.is_some_and(Pauser::is_paused) {
                    // Drop `trimmable_extents` before pausing on the next iteration so paused
                    // trim does not hold space reservations, and resume from `offset`.
                    break;
                }
                let len = device_range.length()?;
                self.device
                    .trim(device_range.clone())
                    .trace(trace_future_args!("FxFilesystem::device_trim", "len" => len))
                    .await?;
                bytes_trimmed += len;
                offset = device_range.end;
            }
        }
        Ok(bytes_trimmed)
    }

    fn start_clean_transfer_buffer_task(self: &Arc<Self>) {
        let this = self.clone();
        self.background_tasks.spawn(
            async move {
                loop {
                    fasync::Timer::new(CLEAN_TRANSFER_BUFFER_INTERVAL).await;
                    this.device().clean_transfer_buffer();
                }
            }
            .trace(trace_future_args!("Filesystem::clean_transfer_buffer_task")),
        );
    }

    pub async fn truncate_guard(&self, store_id: u64, object_id: u64) -> TruncateGuard<'_> {
        let keys = lock_keys![LockKey::truncate(store_id, object_id,)];
        TruncateGuard(self.lock_manager().write_lock(keys).await)
    }

    pub async fn truncate_guard_owned(
        self: &Arc<Self>,
        store_id: u64,
        object_id: u64,
    ) -> TruncateGuard<'static> {
        self.truncate_guard(store_id, object_id).await.into_owned(self.clone())
    }

    /// Immediately tombstones (purges) an object in the graveyard, deallocating its extents,
    /// removing its graveyard entry, and inserting an LSM-tree tombstone record
    /// (`ObjectValue::None`) that deletes all remaining records for the object during compaction.
    ///
    /// Use this when space should be reclaimed immediately (e.g. when deleting a volume or
    /// unlinking a file with no open references) or when the background graveyard reaper is not
    /// running. Use [`Graveyard::queue_tombstone_object`] instead when tombstoning from a
    /// non-async context (such as `Drop`) or when work can be deferred to the background (such as
    /// initial mount-time reaping).
    pub async fn tombstone_object(
        &self,
        store_id: u64,
        object_id: u64,
        truncate_guard: Option<&TruncateGuard<'_>>,
    ) -> Result<(), Error> {
        let store = self
            .objects
            .store(store_id)
            .with_context(|| format!("Failed to get store {}", store_id))?;
        store
            .tombstone_object(
                object_id,
                transaction::Options {
                    reservation: transaction::ReservationOptions::Borrowed,
                    ..Default::default()
                },
                truncate_guard,
            )
            .await
    }

    /// Immediately tombstones (purges) an attribute in the graveyard, deallocating its extents,
    /// removing its graveyard entry, and inserting an LSM-tree tombstone record
    /// (`ObjectValue::None`) that deletes the attribute record during compaction.
    ///
    /// See [`FxFilesystem::tombstone_object`] for when to use this vs.
    /// [`Graveyard::queue_tombstone_attribute`].
    pub async fn tombstone_attribute(
        &self,
        store_id: u64,
        object_id: u64,
        attribute_id: AttributeId,
    ) -> Result<(), Error> {
        let store = self
            .objects
            .store(store_id)
            .with_context(|| format!("Failed to get store {}", store_id))?;
        store
            .tombstone_attribute(
                object_id,
                attribute_id,
                transaction::Options {
                    reservation: transaction::ReservationOptions::Borrowed,
                    ..Default::default()
                },
            )
            .await
    }

    async fn populate_stores_node(&self) -> Result<Inspector, Error> {
        let inspector = fuchsia_inspect::Inspector::default();
        let root = inspector.root();
        root.record_child("__root", |n| self.root_store().record_data(n));
        root.record_child("__root_parent", |n| self.root_parent_store().record_data(n));
        let object_manager = self.object_manager();
        let volume_directory = object_manager.volume_directory();
        let layer_set = volume_directory.store().tree().layer_set();
        let mut merger = layer_set.merger();
        let mut iter = volume_directory.iter(&mut merger).await?;
        while let Some((name, id, _)) = iter.get() {
            if let Some(store) = object_manager.store(id) {
                root.record_child(String::from_utf8_lossy(name).into_owned(), |n| {
                    store.record_data(n)
                });
            }
            iter.advance().await?;
        }
        Ok(inspector)
    }
}

/// A wrapper around a guard that needs to be taken when truncating an object.
#[allow(dead_code)]
pub struct TruncateGuard<'a>(WriteGuard<'a>);

impl<'a> TruncateGuard<'a> {
    pub fn into_owned(self, fs: Arc<dyn Filesystem>) -> TruncateGuard<'static> {
        TruncateGuard(self.0.into_owned(fs))
    }
}

/// Helper method for making a new filesystem.
pub async fn mkfs(device: DeviceHolder) -> Result<DeviceHolder, Error> {
    let fs = FxFilesystem::new_empty(device).await?;
    fs.close().await?;
    Ok(fs.take_device().await)
}

/// Helper method for making a new filesystem with a single named volume.
/// This shouldn't be used in production; instead volumes should be created with the Volumes
/// protocol.
pub async fn mkfs_with_volume(
    device: DeviceHolder,
    volume_name: &str,
    crypt: Option<Arc<dyn Crypt>>,
) -> Result<DeviceHolder, Error> {
    let fs = FxFilesystem::new_empty(device).await?;
    {
        // expect instead of propagating errors here, since otherwise we could drop |fs| before
        // close is called, which leads to confusing and unrelated error messages.
        let root_volume = root_volume(fs.clone()).await.expect("Open root_volume failed");
        root_volume
            .new_volume(
                volume_name,
                NewChildStoreOptions {
                    options: StoreOptions { crypt, ..StoreOptions::default() },
                    ..Default::default()
                },
            )
            .await
            .expect("Create volume failed");
    }
    fs.close().await?;
    Ok(fs.take_device().await)
}

struct FsckAfterEveryTransaction {
    fs: OnceLock<Weak<FxFilesystem>>,
    old_hook: PostCommitHook,
}

impl FsckAfterEveryTransaction {
    fn new(old_hook: PostCommitHook) -> Arc<Self> {
        Arc::new(Self { fs: OnceLock::new(), old_hook })
    }

    async fn run(self: Arc<Self>) {
        if let Some(fs) = self.fs.get().and_then(Weak::upgrade) {
            let options = FsckOptions {
                fail_on_warning: true,
                no_lock: true,
                quiet: true,
                ..Default::default()
            };
            fsck_with_options(fs.clone(), &options).await.expect("fsck failed");
            let object_manager = fs.object_manager();
            for store in object_manager.unlocked_stores() {
                let store_id = store.store_object_id();
                if !object_manager.is_system_store(store_id) {
                    fsck_volume_with_options(fs.as_ref(), &options, store_id, None)
                        .await
                        .expect("fsck_volume_with_options failed");
                }
            }
        }
        if let Some(old_hook) = self.old_hook.as_ref() {
            old_hook().await;
        }
    }
}

struct Pauser {
    pause: Condition<bool>,
    bounce_delay: Duration,
}

impl Pauser {
    /// Returns a new Pauser which starts paused.
    fn new(bounce_delay: Duration) -> Self {
        Self { pause: Condition::new(true), bounce_delay }
    }

    async fn maybe_pause(&self) {
        loop {
            if !*self.pause.lock() {
                return;
            }
            self.pause.when(|p| if **p { Poll::Pending } else { Poll::Ready(()) }).await;
            fasync::Timer::new(self.bounce_delay).await;
        }
    }

    fn is_paused(&self) -> bool {
        *self.pause.lock()
    }

    fn set_pause(&self, v: bool) {
        let mut guard = self.pause.lock();
        if *guard == v {
            return;
        }
        *guard = v;
        for waker in guard.drain_wakers() {
            waker.wake();
        }
    }
}

trait NextLatest: Stream + Unpin {
    /// Gets the next item from the stream, but if multiple items are ready, returns the latest.
    async fn next_latest(&mut self) -> Option<Self::Item> {
        let Some(mut next) = self.next().await else { return None };

        // Coalesce with any subsequent items that are ready.
        loop {
            match self.next().now_or_never() {
                None => return Some(next),
                Some(None) => return None,
                Some(Some(n)) => next = n,
            }
        }
    }
}

impl<T: ?Sized + Unpin> NextLatest for T where T: Stream {}

#[cfg(test)]
mod tests {
    use super::{
        FlushReason, ForceMajor, FxFilesystem, FxFilesystemBuilder, Pauser, SyncOptions,
        TRIM_MAX_BATCH_BYTES, TRIM_MAX_EXTENT_SIZE,
    };
    use crate::errors::FxfsError;
    use crate::fsck::{fsck, fsck_volume};
    use crate::hooks::Hooks;
    use crate::log::*;
    use crate::lsm_tree::Operation;
    use crate::lsm_tree::persistent_layer::PersistentLayerWriter;
    use crate::lsm_tree::types::{Item, LayerWriter};
    use crate::object_handle::{INVALID_OBJECT_ID, ObjectHandle, WriteObjectHandle};
    use crate::object_store::allocator::Allocator;
    use crate::object_store::data_object_handle::WRITE_ATTR_BATCH_SIZE;
    use crate::object_store::directory::{Directory, replace_child};
    use crate::object_store::journal::JournalOptions;
    use crate::object_store::journal::super_block::SuperBlockInstance;
    use crate::object_store::transaction::{LockKey, Mutation, Options, lock_keys};
    use crate::object_store::volume::root_volume;
    use crate::object_store::{
        DirectWriter, HandleOptions, NewChildStoreOptions, ObjectDescriptor, ObjectKey,
        ObjectStore, ObjectValue, StoreOptions,
    };
    use crate::range::RangeExt;
    use crate::serialized_types::{EARLIEST_SUPPORTED_VERSION, LATEST_VERSION, VersionedLatest};
    use crate::testing::AsyncPausePoint;
    use fuchsia_async as fasync;
    use fuchsia_sync::Mutex;
    #[cfg(target_os = "fuchsia")]
    use futures::StreamExt;
    use futures::channel::oneshot;
    use futures::future::{Shared, join_all};
    use futures::stream::{FuturesUnordered, TryStreamExt};
    use futures::{FutureExt, poll};
    use fxfs_insecure_crypto::new_insecure_crypt;
    use rustc_hash::FxHashMap as HashMap;
    use std::ops::Range;
    use std::pin::pin;
    use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
    use std::sync::{Arc, OnceLock};
    use std::time::Duration;
    use storage_device::buffer::{BufferFuture, BufferRef, MutableBufferRef};
    use storage_device::fake_device::{self, FakeDevice};
    use storage_device::{Device, DeviceHolder, ReadOptions, WriteOptions};
    use test_case::test_case;

    const TEST_DEVICE_BLOCK_SIZE: u32 = 512;

    #[fuchsia::test(threads = 10)]
    async fn test_compaction() {
        let device = DeviceHolder::new(FakeDevice::new(8192, TEST_DEVICE_BLOCK_SIZE));

        // If compaction is not working correctly, this test will run out of space.
        let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
        let root_store = fs.root_store();
        let root_directory = Directory::open(&root_store, root_store.root_directory_object_id())
            .await
            .expect("open failed");

        let mut tasks = Vec::new();
        for i in 0..2 {
            let mut transaction = fs
                .root_store()
                .new_transaction(
                    lock_keys![LockKey::object(
                        root_store.store_object_id(),
                        root_directory.object_id()
                    )],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            let handle = root_directory
                .create_child_file(&mut transaction, &format!("{}", i))
                .await
                .expect("create_child_file failed");
            transaction.commit().await.expect("commit failed");
            tasks.push(fasync::Task::spawn(async move {
                const TEST_DATA: &[u8] = b"hello";
                let mut buf = handle.allocate_buffer(TEST_DATA.len()).await;
                buf.copy_from_slice(TEST_DATA);
                for _ in 0..1500 {
                    handle.write_or_append(Some(0), buf.as_ref()).await.expect("write failed");
                }
            }));
        }
        join_all(tasks).await;
        fs.sync(SyncOptions::default()).await.expect("sync failed");

        fsck(fs.clone()).await.expect("fsck failed");
        fs.close().await.expect("Close failed");
    }

    #[fuchsia::test]
    async fn test_enable_allocations() {
        // 1. enable_allocations() has no impact if image_builder_mode is not used.
        {
            let device = DeviceHolder::new(FakeDevice::new(8192, TEST_DEVICE_BLOCK_SIZE));
            let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
            fs.enable_allocations();
            let root_store = fs.root_store();
            let root_directory =
                Directory::open(&root_store, root_store.root_directory_object_id())
                    .await
                    .expect("open failed");
            let mut transaction = fs
                .root_store()
                .new_transaction(
                    lock_keys![LockKey::object(
                        root_store.store_object_id(),
                        root_directory.object_id()
                    )],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            root_directory
                .create_child_file(&mut transaction, "test")
                .await
                .expect("create_child_file failed");
            transaction.commit().await.expect("commit failed");
            fs.close().await.expect("close failed");
        }

        // 2. Allocations blow up if done before this call (in image_builder_mode), but work after
        {
            let device = DeviceHolder::new(FakeDevice::new(8192, TEST_DEVICE_BLOCK_SIZE));
            let fs = FxFilesystemBuilder::new()
                .image_builder_mode(Some(SuperBlockInstance::A))
                .format(device)
                .await
                .expect("format failed");
            let root_store = fs.root_store();
            let root_directory =
                Directory::open(&root_store, root_store.root_directory_object_id())
                    .await
                    .expect("open failed");

            let mut transaction = fs
                .root_store()
                .new_transaction(
                    lock_keys![LockKey::object(
                        root_store.store_object_id(),
                        root_directory.object_id()
                    )],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            let handle = root_directory
                .create_child_file(&mut transaction, "test_fail")
                .await
                .expect("create_child_file failed");
            transaction.commit().await.expect("commit failed");

            // Allocations should fail before enable_allocations()
            assert!(
                FxfsError::Unavailable
                    .matches(&handle.allocate(0..4096).await.expect_err("allocate should fail"))
            );

            // Allocations should work after enable_allocations()
            fs.enable_allocations();
            handle.allocate(0..4096).await.expect("allocate should work after enable_allocations");

            // 3. finalize() works regardless of whether enable_allocations() is called.
            // (We already called it above, so this verifies it works after it was called).

            fs.close().await.expect("close failed");
        }
        // TODO(https://fxbug.dev/467401079): Add a failure test where we close without
        // enabling allocations. (Trivial to do, but causes error logs, which are interpreted as
        // test failures and only seem controllable at the BUILD target level).
    }

    #[fuchsia::test(threads = 10)]
    async fn test_replay_is_identical() {
        let device = DeviceHolder::new(FakeDevice::new(8192, TEST_DEVICE_BLOCK_SIZE));
        let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");

        // Reopen the store, but stop compactions so the journal does not flush and we can track all
        // the mutations to the store.
        fs.close().await.expect("close failed");
        let device = fs.take_device().await;
        device.reopen(false);

        struct Mutations<K, V>(Mutex<Vec<(Operation, Item<K, V>)>>);

        impl<K: Clone, V: Clone> Mutations<K, V> {
            fn new() -> Self {
                Mutations(Mutex::new(Vec::new()))
            }

            fn push(&self, operation: Operation, item: &Item<K, V>) {
                self.0.lock().push((operation, item.clone()));
            }
        }

        let open_fs = |device,
                       object_mutations: Arc<Mutex<HashMap<_, _>>>,
                       allocator_mutations: Arc<Mutations<_, _>>| async {
            let fs = FxFilesystemBuilder::new()
                .on_new_allocator(move |allocator| {
                    let allocator_mutations = allocator_mutations.clone();
                    allocator.tree().set_mutation_callback(Some(Box::new(move |op, item| {
                        allocator_mutations.push(op, item)
                    })));
                })
                .on_new_store(move |store| {
                    let mutations = Arc::new(Mutations::new());
                    object_mutations.lock().insert(store.store_object_id(), mutations.clone());
                    store.tree().set_mutation_callback(Some(Box::new(move |op, item| {
                        mutations.push(op, item)
                    })));
                })
                .open(device)
                .await
                .expect("open failed");
            fs.journal().stop_compactions().await;
            fs
        };

        let allocator_mutations = Arc::new(Mutations::new());
        let object_mutations = Arc::new(Mutex::new(HashMap::default()));
        let fs = open_fs(device, object_mutations.clone(), allocator_mutations.clone()).await;

        let root_store = fs.root_store();
        let root_directory = Directory::open(&root_store, root_store.root_directory_object_id())
            .await
            .expect("open failed");

        let mut transaction = fs
            .root_store()
            .new_transaction(
                lock_keys![LockKey::object(
                    root_store.store_object_id(),
                    root_directory.object_id()
                )],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        let object = root_directory
            .create_child_file(&mut transaction, "test")
            .await
            .expect("create_child_file failed");
        transaction.commit().await.expect("commit failed");

        // Append some data.
        let buf = object.allocate_buffer(10000).await;
        object.write_or_append(Some(0), buf.as_ref()).await.expect("write failed");

        // Overwrite some data.
        object.write_or_append(Some(5000), buf.as_ref()).await.expect("write failed");

        // Truncate.
        object.truncate(3000).await.expect("truncate failed");

        // Delete the object.
        let mut transaction = fs
            .root_store()
            .new_transaction(
                lock_keys![
                    LockKey::object(root_store.store_object_id(), root_directory.object_id()),
                    LockKey::object(root_store.store_object_id(), object.object_id()),
                ],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");

        replace_child(&mut transaction, None, (&root_directory, "test"))
            .await
            .expect("replace_child failed");

        transaction.commit().await.expect("commit failed");

        // Finally tombstone the object.
        root_store
            .tombstone_object(object.object_id(), Options::default(), None)
            .await
            .expect("tombstone failed");

        // Now reopen and check that replay produces the same set of mutations.
        fs.close().await.expect("close failed");

        let metadata_reservation_amount = fs.object_manager().metadata_reservation().amount();

        let device = fs.take_device().await;
        device.reopen(false);

        let replayed_object_mutations = Arc::new(Mutex::new(HashMap::default()));
        let replayed_allocator_mutations = Arc::new(Mutations::new());
        let fs = open_fs(
            device,
            replayed_object_mutations.clone(),
            replayed_allocator_mutations.clone(),
        )
        .await;

        let m1 = object_mutations.lock();
        let m2 = replayed_object_mutations.lock();
        assert_eq!(m1.len(), m2.len());
        for (store_id, mutations) in &*m1 {
            let mutations = mutations.0.lock();
            let replayed = m2.get(&store_id).expect("Found unexpected store").0.lock();
            assert_eq!(mutations.len(), replayed.len());
            for ((op1, i1), (op2, i2)) in mutations.iter().zip(replayed.iter()) {
                assert_eq!(op1, op2);
                assert_eq!(i1.key, i2.key);
                assert_eq!(i1.value, i2.value);
            }
        }

        let a1 = allocator_mutations.0.lock();
        let a2 = replayed_allocator_mutations.0.lock();
        assert_eq!(a1.len(), a2.len());
        for ((op1, i1), (op2, i2)) in a1.iter().zip(a2.iter()) {
            assert_eq!(op1, op2);
            assert_eq!(i1.key, i2.key);
            assert_eq!(i1.value, i2.value);
        }

        assert_eq!(
            fs.object_manager().metadata_reservation().amount(),
            metadata_reservation_amount
        );
    }

    #[fuchsia::test]
    async fn test_max_in_flight_transactions() {
        let device = DeviceHolder::new(FakeDevice::new(8192, TEST_DEVICE_BLOCK_SIZE));
        let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");

        let store = fs.root_store();
        let transactions = FuturesUnordered::new();
        for _ in 0..super::MAX_IN_FLIGHT_TRANSACTIONS {
            transactions.push(store.new_transaction(lock_keys![], Options::default()));
        }
        let mut transactions: Vec<_> = transactions.try_collect().await.unwrap();

        // Trying to create another one should be blocked.
        let mut fut = std::pin::pin!(store.new_transaction(lock_keys![], Options::default()));
        assert!(futures::poll!(&mut fut).is_pending());

        // Dropping one should allow it to proceed.
        transactions.pop();

        assert!(futures::poll!(&mut fut).is_ready());
    }

    // If run on a single thread, the trim tasks starve out other work.
    #[fuchsia::test(threads = 10)]
    async fn test_continuously_trim() {
        let device = DeviceHolder::new(FakeDevice::new(8192, TEST_DEVICE_BLOCK_SIZE));
        let fs = FxFilesystemBuilder::new()
            .trim_config(Some((Duration::ZERO, Duration::ZERO)))
            .format(device)
            .await
            .expect("format failed");
        // Do a small sleep so trim has time to get going.
        fasync::Timer::new(Duration::from_millis(10)).await;

        // Create and delete a bunch of files whilst trim is ongoing.  This just ensures that
        // regular usage isn't affected by trim.
        let root_store = fs.root_store();
        let root_directory = Directory::open(&root_store, root_store.root_directory_object_id())
            .await
            .expect("open failed");
        for _ in 0..100 {
            let mut transaction = fs
                .root_store()
                .new_transaction(
                    lock_keys![LockKey::object(
                        root_store.store_object_id(),
                        root_directory.object_id()
                    )],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            let object = root_directory
                .create_child_file(&mut transaction, "test")
                .await
                .expect("create_child_file failed");
            transaction.commit().await.expect("commit failed");

            {
                let buf = object.allocate_buffer(1024).await;
                object.write_or_append(Some(0), buf.as_ref()).await.expect("write failed");
            }
            std::mem::drop(object);

            let mut transaction = root_directory
                .acquire_context_for_replace(None, "test", true, &[])
                .await
                .expect("acquire_context_for_replace failed")
                .transaction;
            replace_child(&mut transaction, None, (&root_directory, "test"))
                .await
                .expect("replace_child failed");
            transaction.commit().await.expect("commit failed");
        }
        fs.close().await.expect("close failed");
    }

    #[test_case(true; "test power fail with barriers")]
    #[test_case(false; "test power fail with checksums")]
    #[fuchsia::test]
    async fn test_power_fail(barriers_enabled: bool) {
        // This test randomly discards blocks, so we run it a few times to increase the chances
        // of catching an issue in a single run.
        for _ in 0..10 {
            let (store_id, device, test_file_object_id) = {
                let device = DeviceHolder::new(FakeDevice::new(8192, 4096));
                let fs = if barriers_enabled {
                    FxFilesystemBuilder::new()
                        .barriers_enabled(true)
                        .format(device)
                        .await
                        .expect("new filesystem failed")
                } else {
                    FxFilesystem::new_empty(device).await.expect("new_empty failed")
                };
                let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");

                fs.sync(SyncOptions { flush_device: true, ..SyncOptions::default() })
                    .await
                    .expect("sync failed");

                let store = root_volume
                    .new_volume(
                        "test",
                        NewChildStoreOptions {
                            options: StoreOptions {
                                crypt: Some(Arc::new(new_insecure_crypt())),
                                ..StoreOptions::default()
                            },
                            ..Default::default()
                        },
                    )
                    .await
                    .expect("new_volume failed");
                let root_directory = Directory::open(&store, store.root_directory_object_id())
                    .await
                    .expect("open failed");

                // Create a number of files with the goal of using up more than one journal block.
                async fn create_files(store: &Arc<ObjectStore>, prefix: &str) {
                    let fs = store.filesystem();
                    let root_directory = Directory::open(store, store.root_directory_object_id())
                        .await
                        .expect("open failed");
                    for i in 0..100 {
                        let mut transaction = fs
                            .ensure_local()
                            .root_store()
                            .new_transaction(
                                lock_keys![LockKey::object(
                                    store.store_object_id(),
                                    store.root_directory_object_id()
                                )],
                                Options::default(),
                            )
                            .await
                            .expect("new_transaction failed");
                        root_directory
                            .create_child_file(&mut transaction, &format!("{prefix} {i}"))
                            .await
                            .expect("create_child_file failed");
                        transaction.commit().await.expect("commit failed");
                    }
                }

                // Create one batch of files.
                create_files(&store, "A").await;

                // Create a file and write something to it.  This will make sure there's a
                // transaction present that includes a checksum.
                let mut transaction = fs
                    .root_store()
                    .new_transaction(
                        lock_keys![LockKey::object(
                            store.store_object_id(),
                            store.root_directory_object_id()
                        )],
                        Options::default(),
                    )
                    .await
                    .expect("new_transaction failed");
                let object = root_directory
                    .create_child_file(&mut transaction, "test")
                    .await
                    .expect("create_child_file failed");
                transaction.commit().await.expect("commit failed");

                let mut transaction =
                    object.new_transaction().await.expect("new_transaction failed");
                let mut buffer = object.allocate_buffer(4096).await;
                buffer.fill(0xed);
                object
                    .txn_write(&mut transaction, 0, buffer.as_ref())
                    .await
                    .expect("txn_write failed");
                transaction.commit().await.expect("commit failed");

                // Create another batch of files.
                create_files(&store, "B").await;

                // Sync the device, but don't flush the device. We want to do this so we can
                // randomly discard blocks below.
                fs.sync(SyncOptions::default()).await.expect("sync failed");

                // When we call `sync` above on the filesystem, it will pad the journal so that it
                // will get written, but it doesn't wait for the write to occur.  We wait for a
                // short time here to give allow time for the journal to be written.  Adding timers
                // isn't great, but this test already isn't deterministic since we randomly discard
                // blocks.
                fasync::Timer::new(Duration::from_millis(10)).await;

                (
                    store.store_object_id(),
                    fs.device().snapshot().expect("snapshot failed"),
                    object.object_id(),
                )
            };

            // Randomly discard blocks since the last flush.  This simulates what might happen in
            // the case of power-loss.  This will be an uncontrolled unmount.
            device
                .discard_random_since_last_flush()
                .expect("discard_random_since_last_flush failed");

            let fs = FxFilesystem::open(device).await.expect("open failed");
            fsck(fs.clone()).await.expect("fsck failed");

            let mut check_test_file = false;

            // If we replayed and the store exists (i.e. the transaction that created the store
            // made it out), start by running fsck on it.
            let object_id = if fs.object_manager().store(store_id).is_some() {
                fsck_volume(&fs, store_id, Some(Arc::new(new_insecure_crypt())))
                    .await
                    .expect("fsck_volume failed");

                // Now we want to create another file, unmount cleanly, and then finally check that
                // the new file exists.  This checks that we can continue to use the filesystem
                // after an unclean unmount.
                let store = root_volume(fs.clone())
                    .await
                    .expect("root_volume failed")
                    .volume(
                        "test",
                        StoreOptions {
                            crypt: Some(Arc::new(new_insecure_crypt())),
                            ..StoreOptions::default()
                        },
                    )
                    .await
                    .expect("volume failed");

                let root_directory = Directory::open(&store, store.root_directory_object_id())
                    .await
                    .expect("open failed");

                let mut transaction = fs
                    .root_store()
                    .new_transaction(
                        lock_keys![LockKey::object(
                            store.store_object_id(),
                            store.root_directory_object_id()
                        )],
                        Options::default(),
                    )
                    .await
                    .expect("new_transaction failed");
                let object = root_directory
                    .create_child_file(&mut transaction, &format!("C"))
                    .await
                    .expect("create_child_file failed");
                transaction.commit().await.expect("commit failed");

                // Write again to the test file if it exists.
                if let Ok(test_file) =
                    ObjectStore::open_object(&store, test_file_object_id, HandleOptions::default())
                        .await
                {
                    // Check it has the contents we expect.
                    let mut buffer = test_file.allocate_buffer(4096).await;
                    let bytes =
                        test_file.read_aligned(0, buffer.as_mut()).await.expect("read failed");
                    if bytes == 4096 {
                        let expected = [0xed; 4096];
                        assert_eq!(buffer.to_vec(), expected);
                    } else {
                        // If the write didn't make it, the file should have zero bytes.
                        assert_eq!(bytes, 0);
                    }

                    // Modify the test file.
                    let mut transaction =
                        test_file.new_transaction().await.expect("new_transaction failed");
                    buffer.fill(0x37);
                    test_file
                        .txn_write(&mut transaction, 0, buffer.as_ref())
                        .await
                        .expect("txn_write failed");
                    transaction.commit().await.expect("commit failed");
                    check_test_file = true;
                }

                object.object_id()
            } else {
                INVALID_OBJECT_ID
            };

            // This will do a controlled unmount.
            fs.close().await.expect("close failed");
            let device = fs.take_device().await;
            device.reopen(false);

            let fs = FxFilesystem::open(device).await.expect("open failed");
            fsck(fs.clone()).await.expect("fsck failed");

            // As mentioned above, make sure that the object we created before the clean unmount
            // exists.
            if object_id != INVALID_OBJECT_ID {
                fsck_volume(&fs, store_id, Some(Arc::new(new_insecure_crypt())))
                    .await
                    .expect("fsck_volume failed");

                let store = root_volume(fs.clone())
                    .await
                    .expect("root_volume failed")
                    .volume(
                        "test",
                        StoreOptions {
                            crypt: Some(Arc::new(new_insecure_crypt())),
                            ..StoreOptions::default()
                        },
                    )
                    .await
                    .expect("volume failed");
                // We should be able to open the C object.
                ObjectStore::open_object(&store, object_id, HandleOptions::default())
                    .await
                    .expect("open_object failed");

                // If we made the modification to the test file, check it.
                if check_test_file {
                    info!("Checking test file for modification");
                    let test_file = ObjectStore::open_object(
                        &store,
                        test_file_object_id,
                        HandleOptions::default(),
                    )
                    .await
                    .expect("open_object failed");
                    let mut buffer = test_file.allocate_buffer(4096).await;
                    assert_eq!(
                        test_file.read_aligned(0, buffer.as_mut()).await.expect("read failed"),
                        4096
                    );
                    let expected = [0x37; 4096];
                    let data = buffer.to_vec();
                    assert_eq!(data, expected);
                }
            }

            fs.close().await.expect("close failed");
        }
    }

    #[fuchsia::test]
    async fn test_barrier_not_emitted_when_transaction_has_no_data() {
        let barrier_count = Arc::new(AtomicU32::new(0));

        struct Observer(Arc<AtomicU32>);

        impl fake_device::Observer for Observer {
            fn barrier(&self) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }

        let mut fake_device = FakeDevice::new(8192, 4096);
        fake_device.set_observer(Box::new(Observer(barrier_count.clone())));
        let device = DeviceHolder::new(fake_device);
        let fs = FxFilesystemBuilder::new()
            .barriers_enabled(true)
            .format(device)
            .await
            .expect("new filesystem failed");

        {
            let root_vol = root_volume(fs.clone()).await.expect("root_volume failed");
            root_vol
                .new_volume(
                    "test",
                    NewChildStoreOptions {
                        options: StoreOptions {
                            crypt: Some(Arc::new(new_insecure_crypt())),
                            ..StoreOptions::default()
                        },
                        ..NewChildStoreOptions::default()
                    },
                )
                .await
                .expect("there is no test volume");
            fs.close().await.expect("close failed");
        }
        // Remount the filesystem to ensure that the journal flushes and we can get a reliable
        // measure of the number of barriers issued during setup.
        let device = fs.take_device().await;
        device.reopen(false);
        let fs = FxFilesystemBuilder::new()
            .barriers_enabled(true)
            .open(device)
            .await
            .expect("new filesystem failed");
        let expected_barrier_count = barrier_count.load(Ordering::Relaxed);

        let root_vol = root_volume(fs.clone()).await.expect("root_volume failed");
        let store = root_vol
            .volume(
                "test",
                StoreOptions {
                    crypt: Some(Arc::new(new_insecure_crypt())),
                    ..StoreOptions::default()
                },
            )
            .await
            .expect("there is no test volume");

        // Create a number of files with the goal of using up more than one journal block.
        let root_directory =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open failed");
        for i in 0..100 {
            let mut transaction = fs
                .root_store()
                .new_transaction(
                    lock_keys![LockKey::object(
                        store.store_object_id(),
                        store.root_directory_object_id()
                    )],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            root_directory
                .create_child_file(&mut transaction, &format!("A {i}"))
                .await
                .expect("create_child_file failed");
            transaction.commit().await.expect("commit failed");
        }

        // Unmount the filesystem to ensure that the journal flushes.
        fs.close().await.expect("close failed");
        // Ensure that no barriers were emitted while creating files, as no data was written.
        assert_eq!(expected_barrier_count, barrier_count.load(Ordering::Relaxed));
    }

    #[fuchsia::test]
    async fn test_barrier_emitted_when_transaction_includes_data() {
        let barrier_count = Arc::new(AtomicU32::new(0));

        struct Observer(Arc<AtomicU32>);

        impl fake_device::Observer for Observer {
            fn barrier(&self) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }

        let mut fake_device = FakeDevice::new(8192, 4096);
        fake_device.set_observer(Box::new(Observer(barrier_count.clone())));
        let device = DeviceHolder::new(fake_device);
        let fs = FxFilesystemBuilder::new()
            .barriers_enabled(true)
            .format(device)
            .await
            .expect("new filesystem failed");

        {
            let root_vol = root_volume(fs.clone()).await.expect("root_volume failed");
            root_vol
                .new_volume(
                    "test",
                    NewChildStoreOptions {
                        options: StoreOptions {
                            crypt: Some(Arc::new(new_insecure_crypt())),
                            ..StoreOptions::default()
                        },
                        ..NewChildStoreOptions::default()
                    },
                )
                .await
                .expect("there is no test volume");
            fs.close().await.expect("close failed");
        }
        // Remount the filesystem to ensure that the journal flushes and we can get a reliable
        // measure of the number of barriers issued during setup.
        let device = fs.take_device().await;
        device.reopen(false);
        let fs = FxFilesystemBuilder::new()
            .barriers_enabled(true)
            .open(device)
            .await
            .expect("new filesystem failed");
        let expected_barrier_count = barrier_count.load(Ordering::Relaxed);

        let root_vol = root_volume(fs.clone()).await.expect("root_volume failed");
        let store = root_vol
            .volume(
                "test",
                StoreOptions {
                    crypt: Some(Arc::new(new_insecure_crypt())),
                    ..StoreOptions::default()
                },
            )
            .await
            .expect("there is no test volume");

        // Create a file and write something to it. This should cause a barrier to be emitted.
        let root_directory =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open failed");

        let mut transaction = fs
            .root_store()
            .new_transaction(
                lock_keys![LockKey::object(
                    store.store_object_id(),
                    store.root_directory_object_id()
                )],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        let object = root_directory
            .create_child_file(&mut transaction, "test")
            .await
            .expect("create_child_file failed");
        transaction.commit().await.expect("commit failed");

        let mut transaction = object.new_transaction().await.expect("new_transaction failed");
        let mut buffer = object.allocate_buffer(4096).await;
        buffer.fill(0xed);
        object.txn_write(&mut transaction, 0, buffer.as_ref()).await.expect("txn_write failed");
        transaction.commit().await.expect("commit failed");

        // Unmount the filesystem to ensure that the journal flushes.
        fs.close().await.expect("close failed");
        // Ensure that a barrier was emitted while writing to the file.
        assert!(expected_barrier_count < barrier_count.load(Ordering::Relaxed));
    }

    #[test_case(true; "fail when original filesystem has barriers enabled")]
    #[test_case(false; "fail when original filesystem has barriers disabled")]
    #[fuchsia::test]
    async fn test_switching_barrier_mode_on_existing_filesystem(original_barrier_mode: bool) {
        let crypt = Some(Arc::new(new_insecure_crypt()) as Arc<dyn fxfs_crypto::Crypt>);
        let fake_device = FakeDevice::new(8192, 4096);
        let device = DeviceHolder::new(fake_device);
        let fs: super::OpenFxFilesystem = FxFilesystemBuilder::new()
            .barriers_enabled(original_barrier_mode)
            .format(device)
            .await
            .expect("new filesystem failed");

        // Create a volume named test with a file inside it called file.
        {
            let root_vol = root_volume(fs.clone()).await.expect("root_volume failed");
            let store = root_vol
                .new_volume(
                    "test",
                    NewChildStoreOptions {
                        options: StoreOptions { crypt: crypt.clone(), ..Default::default() },
                        ..Default::default()
                    },
                )
                .await
                .expect("creating test volume");
            let root_dir = Directory::open(&store, store.root_directory_object_id())
                .await
                .expect("open failed");
            let mut transaction = fs
                .root_store()
                .new_transaction(
                    lock_keys![LockKey::object(
                        store.store_object_id(),
                        store.root_directory_object_id()
                    )],
                    Default::default(),
                )
                .await
                .expect("new_transaction failed");
            let object = root_dir
                .create_child_file(&mut transaction, "file")
                .await
                .expect("create_child_file failed");
            transaction.commit().await.expect("commit failed");
            let mut buffer = object.allocate_buffer(4096).await;
            buffer.fill(0xA7);
            let new_size = object.write_or_append(None, buffer.as_ref()).await.unwrap();
            assert_eq!(new_size, 4096);
        }

        // Remount the filesystem with the opposite barrier mode and write more data to our file.
        fs.close().await.expect("close failed");
        let device = fs.take_device().await;
        device.reopen(false);
        let fs = FxFilesystemBuilder::new()
            .barriers_enabled(!original_barrier_mode)
            .open(device)
            .await
            .expect("new filesystem failed");
        {
            let root_vol = root_volume(fs.clone()).await.expect("root_volume failed");
            let store = root_vol
                .volume("test", StoreOptions { crypt: crypt.clone(), ..Default::default() })
                .await
                .expect("opening test volume");
            let root_dir = Directory::open(&store, store.root_directory_object_id())
                .await
                .expect("open failed");
            let (object_id, _, _) =
                root_dir.lookup("file").await.expect("lookup failed").expect("missing file");
            let test_file = ObjectStore::open_object(&store, object_id, Default::default())
                .await
                .expect("open failed");
            // Write some more data.
            let mut buffer = test_file.allocate_buffer(4096).await;
            buffer.fill(0xA8);
            let new_size = test_file.write_or_append(None, buffer.as_ref()).await.unwrap();
            assert_eq!(new_size, 8192);
        }

        // Lastly, remount the filesystems with the original barrier mode and make sure everything
        // can be read from the file as expected.
        fs.close().await.expect("close failed");
        let device = fs.take_device().await;
        device.reopen(false);
        let fs = FxFilesystemBuilder::new()
            .barriers_enabled(original_barrier_mode)
            .open(device)
            .await
            .expect("new filesystem failed");
        {
            let root_vol = root_volume(fs.clone()).await.expect("root_volume failed");
            let store = root_vol
                .volume("test", StoreOptions { crypt: crypt.clone(), ..Default::default() })
                .await
                .expect("opening test volume");
            let root_dir = Directory::open(&store, store.root_directory_object_id())
                .await
                .expect("open failed");
            let (object_id, _, _) =
                root_dir.lookup("file").await.expect("lookup failed").expect("missing file");
            let test_file = ObjectStore::open_object(&store, object_id, Default::default())
                .await
                .expect("open failed");
            let mut buffer = test_file.allocate_buffer(8192).await;
            assert_eq!(
                test_file.read_aligned(0, buffer.as_mut()).await.expect("read failed"),
                8192,
                "short read"
            );
            let data = buffer.to_vec();
            assert_eq!(data[0..4096], [0xA7; 4096]);
            assert_eq!(data[4096..8192], [0xA8; 4096]);
        }
        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_image_builder_mode_no_early_writes() {
        const BLOCK_SIZE: u32 = 4096;
        let device = DeviceHolder::new(FakeDevice::new(2048, BLOCK_SIZE));
        device.reopen(true);
        let fs = FxFilesystemBuilder::new()
            .image_builder_mode(Some(SuperBlockInstance::A))
            .format(device)
            .await
            .expect("format failed");
        fs.enable_allocations();
        // fs.close() now performs compaction (writing superblock), so device must be writable.
        fs.device().reopen(false);
        fs.close().await.expect("closed");
    }

    #[fuchsia::test]
    async fn test_image_builder_mode() {
        const BLOCK_SIZE: u32 = 4096;
        const EXISTING_FILE_RANGE: Range<u64> = 4096 * 1024..4096 * 1025;
        let device = DeviceHolder::new(FakeDevice::new(2048, BLOCK_SIZE));

        // Write some fake file data at an offset in the image and confirm it as an fxfs file below.
        {
            let mut write_buf =
                device.allocate_buffer(EXISTING_FILE_RANGE.length().unwrap() as usize).await;
            write_buf.fill(0xf0);
            device.write(EXISTING_FILE_RANGE.start, write_buf.as_ref()).await.expect("write");
        }

        device.reopen(true);

        let device = {
            let fs = FxFilesystemBuilder::new()
                .image_builder_mode(Some(SuperBlockInstance::B))
                .format(device)
                .await
                .expect("format failed");
            fs.enable_allocations();
            {
                let root_store = fs.root_store();
                let root_directory =
                    Directory::open(&root_store, root_store.root_directory_object_id())
                        .await
                        .expect("open failed");
                // Create a file referencing existing data on device.
                let handle;
                {
                    let mut transaction = fs
                        .root_store()
                        .new_transaction(
                            lock_keys![LockKey::object(
                                root_directory.store().store_object_id(),
                                root_directory.object_id()
                            )],
                            Options::default(),
                        )
                        .await
                        .expect("new transaction");
                    handle = root_directory
                        .create_child_file(&mut transaction, "test")
                        .await
                        .expect("create file");
                    handle.extend(&mut transaction, EXISTING_FILE_RANGE).await.expect("extend");
                    transaction.commit().await.expect("commit");
                }
            }
            fs.device().reopen(false);
            fs.close().await.expect("close");
            fs.take_device().await
        };
        device.reopen(false);
        let fs = FxFilesystem::open(device).await.expect("open failed");
        fsck(fs.clone()).await.expect("fsck failed");

        // Confirm that the test file points at the correct data.
        let root_store = fs.root_store();
        let root_directory = Directory::open(&root_store, root_store.root_directory_object_id())
            .await
            .expect("open failed");
        let (object_id, descriptor, _) =
            root_directory.lookup("test").await.expect("lookup failed").unwrap();
        assert_eq!(descriptor, ObjectDescriptor::File);
        let test_file = ObjectStore::open_object(&root_store, object_id, HandleOptions::default())
            .await
            .expect("open failed");
        let mut read_buf =
            test_file.allocate_buffer(EXISTING_FILE_RANGE.length().unwrap() as usize).await;
        test_file.read_aligned(0, read_buf.as_mut()).await.expect("read failed");
        let data = read_buf.to_vec();
        assert_eq!(data, [0xf0; 4096]);
        fs.close().await.expect("closed");
    }

    #[fuchsia::test]
    async fn test_image_builder_mode_multi_batch_write_attr() {
        const BLOCK_SIZE: u32 = 4096;
        // 8 MiB device to hold a multi-batch `BLOB_METADATA` attribute (> `WRITE_ATTR_BATCH_SIZE`).
        let device = DeviceHolder::new(FakeDevice::new(2048, BLOCK_SIZE));
        let attr_data: Vec<u8> =
            (0..(2 * WRITE_ATTR_BATCH_SIZE + 123)).map(|i| (i % 251) as u8).collect();
        let uncompressed_size = 64 * 1024 * 1024u64;

        let device = {
            let fs = FxFilesystemBuilder::new()
                .image_builder_mode(Some(SuperBlockInstance::A))
                .format(device)
                .await
                .expect("format failed");
            fs.enable_allocations();
            {
                let root_store = fs.root_store();
                let root_directory =
                    Directory::open(&root_store, root_store.root_directory_object_id())
                        .await
                        .expect("open failed");
                let mut transaction = root_store
                    .new_transaction(
                        lock_keys![LockKey::object(
                            root_store.store_object_id(),
                            root_directory.object_id()
                        )],
                        Options::default(),
                    )
                    .await
                    .expect("new transaction");
                let handle = root_directory
                    .create_child_file(&mut transaction, "blob")
                    .await
                    .expect("create file");
                transaction.commit().await.expect("commit");
                handle
                    .write_new_blob_metadata_attr(&attr_data, uncompressed_size)
                    .await
                    .expect("write_new_blob_metadata_attr failed");
            }
            fs.close().await.expect("close");
            fs.take_device().await
        };

        device.reopen(false);
        let fs = FxFilesystem::open(device).await.expect("open failed");
        fsck(fs.clone()).await.expect("fsck failed");
        let root_store = fs.root_store();
        let root_directory = Directory::open(&root_store, root_store.root_directory_object_id())
            .await
            .expect("open failed");
        let (object_id, descriptor, _) =
            root_directory.lookup("blob").await.expect("lookup failed").unwrap();
        assert_eq!(descriptor, ObjectDescriptor::File);
        let handle = ObjectStore::open_object(&root_store, object_id, HandleOptions::default())
            .await
            .expect("open failed");
        let (read_data, read_size) = handle
            .read_blob_metadata_attr()
            .await
            .expect("read_blob_metadata_attr failed")
            .expect("BLOB_METADATA should exist");
        assert_eq!(read_data.as_ref(), attr_data.as_slice());
        assert_eq!(read_size, Some(uncompressed_size));
        fs.close().await.expect("close");
    }

    #[fuchsia::test]
    async fn test_image_builder_mode_large_store_can_major_compact() {
        const BLOCK_SIZE: u32 = 4096;
        let device = DeviceHolder::new(FakeDevice::new(8192, BLOCK_SIZE));
        let device = {
            let fs = FxFilesystemBuilder::new()
                .image_builder_mode(Some(SuperBlockInstance::A))
                .format(device)
                .await
                .expect("format failed");
            fs.enable_allocations();
            {
                let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");
                let store = root_volume
                    .new_volume("vol", NewChildStoreOptions::default())
                    .await
                    .expect("new_volume failed");
                let root_dir = Directory::open(&store, store.root_directory_object_id())
                    .await
                    .expect("open failed");
                let handle = {
                    let mut transaction = store
                        .new_transaction(
                            lock_keys![LockKey::object(
                                store.store_object_id(),
                                root_dir.object_id()
                            )],
                            Options::default(),
                        )
                        .await
                        .expect("new_transaction failed");
                    let handle = root_dir
                        .create_child_file(&mut transaction, "file")
                        .await
                        .expect("create_child_file failed");
                    transaction.commit().await.expect("commit failed");
                    handle
                };

                // Populate enough metadata so that `vol`'s store reservation exceeds the initial
                // `journal::reserved_space`.
                for batch in 0..64 {
                    let mut transaction = store
                        .new_transaction(
                            lock_keys![LockKey::object(
                                store.store_object_id(),
                                handle.object_id()
                            )],
                            Options::default(),
                        )
                        .await
                        .expect("new_transaction failed");
                    for j in 0..20 {
                        let idx = batch * 20 + j;
                        transaction.add(
                            store.store_object_id(),
                            Mutation::replace_or_insert_object(
                                ObjectKey::extended_attribute(
                                    handle.object_id(),
                                    format!("attr_{idx:04}").into_bytes(),
                                ),
                                ObjectValue::inline_extended_attribute(vec![0xaa; 1024]),
                            ),
                        );
                    }
                    transaction.commit().await.expect("commit failed");
                }
            }
            fs.close().await.expect("close failed");
            fs.take_device().await
        };
        device.reopen(false);

        let fs = FxFilesystem::open(device).await.expect("open failed");
        let object_manager = fs.object_manager();
        assert!(
            object_manager.metadata_reservation().amount()
                >= object_manager.max_store_reservation(),
            "metadata reservation ({}) is smaller than max store reservation ({}); borrowed={}",
            object_manager.metadata_reservation().amount(),
            object_manager.max_store_reservation(),
            object_manager.borrowed_metadata_space(),
        );

        // Dirty `vol`, reserve all remaining unreserved disk space, and verify that a forced major
        // compaction succeeds using only `metadata_reservation`.
        {
            let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");
            let store =
                root_volume.volume("vol", StoreOptions::default()).await.expect("volume failed");
            let root_dir = Directory::open(&store, store.root_directory_object_id())
                .await
                .expect("open failed");
            let mut transaction = store
                .new_transaction(
                    lock_keys![LockKey::object(store.store_object_id(), root_dir.object_id())],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            root_dir.create_child_file(&mut transaction, "extra").await.expect("create failed");
            transaction.commit().await.expect("commit failed");
        }
        let _hold = fs.allocator().reserve_with(None, |limit| limit);
        object_manager
            .flush(FlushReason::Journal(ForceMajor::True))
            .await
            .expect("forced major compaction failed");
        std::mem::drop(_hold);
        fsck(fs.clone()).await.expect("fsck failed");
        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_mount_on_full_filesystem() {
        let device = DeviceHolder::new(FakeDevice::new(8192, TEST_DEVICE_BLOCK_SIZE));
        let fs = FxFilesystemBuilder::new().format(device).await.expect("new_empty failed");
        let root_store = fs.root_store();
        let root_directory = Directory::open(&root_store, root_store.root_directory_object_id())
            .await
            .expect("open failed");

        let mut transaction = fs
            .root_store()
            .new_transaction(
                lock_keys![LockKey::object(
                    root_store.store_object_id(),
                    root_directory.object_id()
                )],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        let handle = root_directory
            .create_child_file(&mut transaction, "test")
            .await
            .expect("create_child_file failed");
        transaction.commit().await.expect("commit failed");

        let mut buf = handle.allocate_buffer(4096).await;
        buf.fill(0xaa);
        loop {
            if handle.write_or_append(None, buf.as_ref()).await.is_err() {
                break;
            }
        }

        let max_offset = fs.allocator().maximum_offset();
        fs.close().await.expect("Close failed");

        let device = fs.take_device().await;
        device.reopen(false);
        let mut buffer = device
            .allocate_buffer(
                crate::round::round_up(max_offset, TEST_DEVICE_BLOCK_SIZE).unwrap() as usize
            )
            .await;
        device.read(0, buffer.as_mut()).await.expect("read failed");

        let image_data = buffer.to_vec();
        let new_device = || {
            DeviceHolder::new(
                FakeDevice::from_image(image_data.as_slice(), TEST_DEVICE_BLOCK_SIZE)
                    .expect("from_image failed"),
            )
        };

        // A writable mount needs free space.
        let error = FxFilesystemBuilder::new()
            .open(new_device())
            .await
            .map(|_| ())
            .expect_err("writable open succeeded on a full filesystem");
        assert!(FxfsError::Inconsistent.matches(&error), "{error:?}");

        let fs = FxFilesystemBuilder::new()
            .read_only(true)
            .open(new_device())
            .await
            .expect("open failed");
        fs.close().await.expect("Close failed");
    }

    #[test_case(SuperBlockInstance::A; "Superblock instance A")]
    #[test_case(SuperBlockInstance::B; "Superblock instance B")]
    #[fuchsia::test]
    async fn test_image_builder_mode_flush_on_close_sb_a(target_sb: SuperBlockInstance) {
        const BLOCK_SIZE: u32 = 4096;
        let device = DeviceHolder::new(FakeDevice::new(2048, BLOCK_SIZE));

        // 1. Initialize in image_builder_mode
        device.reopen(true);
        let fs = FxFilesystemBuilder::new()
            .image_builder_mode(Some(target_sb))
            .format(device)
            .await
            .expect("format failed");

        fs.enable_allocations();

        // 2. Finalize logic (via close)
        fs.device().reopen(false);

        // 3. Write data
        {
            let root_store = fs.root_store();
            let root_directory =
                Directory::open(&root_store, root_store.root_directory_object_id())
                    .await
                    .expect("open failed");

            let mut transaction = fs
                .root_store()
                .new_transaction(
                    lock_keys![LockKey::object(
                        root_directory.store().store_object_id(),
                        root_directory.object_id()
                    )],
                    Options::default(),
                )
                .await
                .expect("new transaction");
            let handle = root_directory
                .create_child_file(&mut transaction, "post_finalize_file")
                .await
                .expect("create file");
            transaction.commit().await.expect("commit");

            let mut buf = handle.allocate_buffer(BLOCK_SIZE as usize).await;
            buf.fill(0xaa);
            handle.write_or_append(None, buf.as_ref()).await.expect("write failed");
        }

        // 4. Close. Should flush to `target_sb` only.
        fs.close().await.expect("close failed");

        let other_sb = target_sb.next();

        // 5. Verify `target_sb` is valid and `other_sb` is empty.
        let device = fs.take_device().await;
        device.reopen(true); // Read-only is fine for verifying.
        let mut buf = device.allocate_buffer(BLOCK_SIZE as usize).await;

        device.read(target_sb.first_extent().start, buf.as_mut()).await.expect("read target_sb");
        let data = buf.to_vec();
        assert_eq!(&data[..8], b"FxfsSupr", "target_sb should have magic bytes");

        buf.fill(0); // Clear buffer
        device.read(other_sb.first_extent().start, buf.as_mut()).await.expect("read other_sb");
        // Expecting all zeros for `other_sb`
        let data2 = buf.to_vec();
        assert_eq!(data2, &[0; 4096], "other_sb should be zeroed");
    }

    #[cfg(target_os = "fuchsia")]
    struct MockPowerManager {
        on_battery: Mutex<bool>,
        disconnected: AtomicBool,
        grant_wake_lease: bool,
        event: event_listener::Event,
        wake_lease: Mutex<Option<zx::EventPair>>,
        observed_delays: Mutex<Vec<Duration>>,
    }

    #[cfg(target_os = "fuchsia")]
    impl MockPowerManager {
        fn new(grant_wake_lease: bool) -> Self {
            Self {
                on_battery: Mutex::new(false),
                disconnected: AtomicBool::new(false),
                grant_wake_lease,
                event: event_listener::Event::new(),
                wake_lease: Mutex::new(None),
                observed_delays: Mutex::new(Vec::new()),
            }
        }

        fn set_on_battery(&self, v: bool) {
            *self.on_battery.lock() = v;
            self.event.notify(usize::MAX);
        }

        fn disconnect(&self) {
            self.disconnected.store(true, Ordering::SeqCst);
            self.event.notify(usize::MAX);
        }

        fn is_disconnected(&self) -> bool {
            self.disconnected.load(Ordering::SeqCst)
        }

        fn observed_delays(&self) -> Vec<Duration> {
            self.observed_delays.lock().clone()
        }

        fn is_lease_held(&self) -> bool {
            self.wake_lease.lock().as_ref().is_some_and(|handle| {
                handle
                    .wait_one(
                        zx::Signals::EVENTPAIR_PEER_CLOSED,
                        zx::MonotonicInstant::INFINITE_PAST,
                    )
                    .is_err()
            })
        }
    }

    #[cfg(target_os = "fuchsia")]
    impl super::PowerManager for MockPowerManager {
        fn watch_power_source(
            self: Arc<Self>,
            delay: Duration,
        ) -> futures::stream::BoxStream<'static, super::PowerSource> {
            self.observed_delays.lock().push(delay);
            futures::stream::unfold(true, move |first| {
                let this = self.clone();
                async move {
                    if first {
                        fasync::Timer::new(delay).await;
                    } else {
                        let listener = this.event.listen();
                        if this.is_disconnected() {
                            return None;
                        }
                        listener.await;
                    }
                    if this.is_disconnected() {
                        return None;
                    }
                    let on_battery = *this.on_battery.lock();
                    let source = if on_battery {
                        super::PowerSource::Battery
                    } else if this.grant_wake_lease {
                        let (lease_token, lease_peer) = zx::EventPair::create();
                        *this.wake_lease.lock() = Some(lease_peer);
                        super::PowerSource::External(Some(super::WakeLease::new(lease_token)))
                    } else {
                        super::PowerSource::External(None)
                    };
                    Some((source, false))
                }
            })
            .boxed()
        }
    }

    #[cfg(target_os = "fuchsia")]
    struct TrimTrackingDevice {
        inner: DeviceHolder,
        trim_count: Arc<AtomicU32>,
        power_manager: Arc<MockPowerManager>,
        trim_pause: AsyncPausePoint,
    }

    #[cfg(target_os = "fuchsia")]
    #[async_trait::async_trait]
    impl storage_device::Device for TrimTrackingDevice {
        fn allocate_buffer(&self, size: usize) -> storage_device::buffer::BufferFuture<'_> {
            self.inner.allocate_buffer(size)
        }
        fn block_size(&self) -> u32 {
            self.inner.block_size()
        }
        fn block_count(&self) -> u64 {
            self.inner.block_count()
        }
        async fn read_with_opts(
            &self,
            offset: u64,
            buffer: storage_device::buffer::MutableBufferRef<'_>,
            opts: storage_device::ReadOptions,
        ) -> Result<(), anyhow::Error> {
            self.inner.read_with_opts(offset, buffer, opts).await
        }
        async fn write_with_opts(
            &self,
            offset: u64,
            buffer: storage_device::buffer::BufferRef<'_>,
            opts: storage_device::WriteOptions,
        ) -> Result<(), anyhow::Error> {
            self.inner.write_with_opts(offset, buffer, opts).await
        }
        async fn trim(&self, range: std::ops::Range<u64>) -> Result<(), anyhow::Error> {
            if self.power_manager.grant_wake_lease && !self.power_manager.is_disconnected() {
                assert!(self.power_manager.is_lease_held());
            }
            self.trim_count.fetch_add(1, Ordering::SeqCst);
            self.trim_pause.pause().await;
            self.inner.trim(range).await
        }
        async fn flush(&self) -> Result<(), anyhow::Error> {
            self.inner.flush().await
        }
        async fn close(&self) -> Result<(), anyhow::Error> {
            self.inner.close().await
        }
        fn supports_trim(&self) -> bool {
            true
        }
        fn is_read_only(&self) -> bool {
            self.inner.is_read_only()
        }
        fn snapshot(&self) -> Result<DeviceHolder, anyhow::Error> {
            Ok(DeviceHolder::new(TrimTrackingDevice {
                inner: self.inner.snapshot()?,
                trim_count: self.trim_count.clone(),
                power_manager: self.power_manager.clone(),
                trim_pause: self.trim_pause.clone(),
            }))
        }
        fn reopen(&self, read_only: bool) {
            self.inner.reopen(read_only)
        }
    }

    #[cfg(target_os = "fuchsia")]
    const TRIM_TEST_INITIAL_DELAY: Duration = Duration::from_millis(50);
    #[cfg(target_os = "fuchsia")]
    const TRIM_TEST_INTERVAL: Duration = Duration::from_millis(100);
    #[cfg(target_os = "fuchsia")]
    const TRIM_TEST_CHARGER_WAIT: Duration = Duration::from_millis(10);

    #[cfg(target_os = "fuchsia")]
    async fn setup_trim_test_fs(
        pm: Arc<MockPowerManager>,
    ) -> (super::OpenFxFilesystem, Arc<AtomicU32>, AsyncPausePoint) {
        fasync::TestExecutor::advance_to(fasync::MonotonicInstant::ZERO).await;

        let trim_count = Arc::new(AtomicU32::new(0));
        let trim_pause = AsyncPausePoint::default();

        let fake_device = FakeDevice::new(8192, TEST_DEVICE_BLOCK_SIZE);
        let device = DeviceHolder::new(TrimTrackingDevice {
            inner: DeviceHolder::new(fake_device),
            trim_count: trim_count.clone(),
            power_manager: pm.clone(),
            trim_pause: trim_pause.clone(),
        });

        let fs = FxFilesystemBuilder::new()
            .power_manager(pm)
            .trim_config(Some((TRIM_TEST_INITIAL_DELAY, TRIM_TEST_INTERVAL)))
            .trim_charger_wait(TRIM_TEST_CHARGER_WAIT)
            .format(device)
            .await
            .expect("format failed");

        (fs, trim_count, trim_pause)
    }

    #[cfg(target_os = "fuchsia")]
    async fn advance_by(duration: Duration) {
        fasync::TestExecutor::advance_to(fasync::MonotonicInstant::after(duration.into())).await;
    }

    #[cfg(target_os = "fuchsia")]
    #[test_case(true; "with_wake_lease")]
    #[test_case(false; "without_wake_lease")]
    #[fuchsia::test(allow_stalls = false)]
    async fn test_trim_with_power_manager(grant_wake_lease: bool) {
        let pm = Arc::new(MockPowerManager::new(grant_wake_lease));
        // Start on battery.
        pm.set_on_battery(true);
        let (fs, trim_count, trim_pause) = setup_trim_test_fs(pm.clone()).await;

        // Initially on battery, so no trim should happen even past `TRIM_TEST_INITIAL_DELAY`.
        let _ = fasync::TestExecutor::poll_until_stalled(std::future::pending::<()>()).await;
        assert_eq!(pm.observed_delays(), vec![TRIM_TEST_INITIAL_DELAY]);

        advance_by(Duration::from_millis(500)).await;
        assert_eq!(trim_count.load(Ordering::SeqCst), 0);

        // Arm a pause point on the first extent so we can unplug mid-trim.
        let (mut trim_paused, resume_trim) = trim_pause.arm();

        // Put on external power source.
        pm.set_on_battery(false);

        // Trim should start after `TRIM_TEST_CHARGER_WAIT` and pause inside the first extent.
        advance_by(TRIM_TEST_CHARGER_WAIT).await;

        assert_eq!(trim_paused.try_recv(), Ok(Some(())));
        assert_eq!(trim_count.load(Ordering::SeqCst), 1);
        if grant_wake_lease {
            assert!(pm.is_lease_held());
        }

        // Unplug mid-trim: any held wake lease must be dropped immediately.
        pm.set_on_battery(true);
        let _ = fasync::TestExecutor::poll_until_stalled(std::future::pending::<()>()).await;
        if grant_wake_lease {
            assert!(!pm.is_lease_held());
        }

        // Release the in-flight trim extent. `do_trim` pauses before the next extent while on
        // battery.
        resume_trim.send(()).unwrap();
        let _ = fasync::TestExecutor::poll_until_stalled(std::future::pending::<()>()).await;
        let count_while_paused = trim_count.load(Ordering::SeqCst);
        assert_eq!(count_while_paused, 1);

        advance_by(Duration::from_millis(500)).await;
        assert_eq!(trim_count.load(Ordering::SeqCst), count_while_paused);
        if grant_wake_lease {
            assert!(!pm.is_lease_held());
        }

        // Plug back in: trimming resumes and finishes the remaining extents, releases any held
        // wake lease upon completion, and schedules the second cycle with `TRIM_TEST_INTERVAL`.
        pm.set_on_battery(false);
        advance_by(TRIM_TEST_CHARGER_WAIT).await;

        let count_after_first_cycle = trim_count.load(Ordering::SeqCst);
        assert!(count_after_first_cycle > count_while_paused);
        if grant_wake_lease {
            assert!(!pm.is_lease_held());
        }
        assert_eq!(pm.observed_delays(), vec![TRIM_TEST_INITIAL_DELAY, TRIM_TEST_INTERVAL]);

        // Second cycle: verify `watch_power_source` waits for `TRIM_TEST_INTERVAL` before
        // starting, then finishes and reschedules with `TRIM_TEST_INTERVAL`.
        advance_by(TRIM_TEST_INTERVAL - Duration::from_millis(1)).await;
        assert_eq!(trim_count.load(Ordering::SeqCst), count_after_first_cycle);

        advance_by(Duration::from_millis(1) + TRIM_TEST_CHARGER_WAIT).await;

        assert!(trim_count.load(Ordering::SeqCst) > count_after_first_cycle);
        if grant_wake_lease {
            assert!(!pm.is_lease_held());
        }
        assert_eq!(
            pm.observed_delays(),
            vec![TRIM_TEST_INITIAL_DELAY, TRIM_TEST_INTERVAL, TRIM_TEST_INTERVAL]
        );

        fs.close().await.expect("close failed");
    }

    #[cfg(target_os = "fuchsia")]
    #[fuchsia::test(allow_stalls = false)]
    async fn test_trim_watcher_fallback_initial_disconnect() {
        let pm = Arc::new(MockPowerManager::new(true));
        pm.disconnect();
        let (fs, trim_count, _trim_pause) = setup_trim_test_fs(pm.clone()).await;

        // Before `TRIM_TEST_INITIAL_DELAY` elapses, no trim runs.
        advance_by(TRIM_TEST_INITIAL_DELAY - Duration::from_millis(1)).await;
        assert_eq!(trim_count.load(Ordering::SeqCst), 0);

        // Once the disconnected watcher ends (`None`), `trim_task` unpauses, trims without a
        // wake lease, and schedules the next cycle with `TRIM_TEST_INTERVAL`.
        advance_by(Duration::from_millis(1) + TRIM_TEST_CHARGER_WAIT).await;

        assert!(trim_count.load(Ordering::SeqCst) > 0);
        assert_eq!(pm.observed_delays(), vec![TRIM_TEST_INITIAL_DELAY, TRIM_TEST_INTERVAL]);

        fs.close().await.expect("close failed");
    }

    #[cfg(target_os = "fuchsia")]
    #[test_case(false; "while_external")]
    #[test_case(true; "while_paused_on_battery")]
    #[fuchsia::test(allow_stalls = false)]
    async fn test_trim_watcher_fallback_mid_trim_disconnect(pause_on_battery_first: bool) {
        let pm = Arc::new(MockPowerManager::new(true));
        let (fs, trim_count, trim_pause) = setup_trim_test_fs(pm.clone()).await;

        let (mut trim_paused, resume_trim) = trim_pause.arm();
        advance_by(TRIM_TEST_INITIAL_DELAY + TRIM_TEST_CHARGER_WAIT).await;

        assert_eq!(trim_paused.try_recv(), Ok(Some(())));
        assert_eq!(trim_count.load(Ordering::SeqCst), 1);
        assert!(pm.is_lease_held());

        if pause_on_battery_first {
            // Pause on battery first, then verify a watcher disconnect unpauses and finishes trim.
            pm.set_on_battery(true);
            let _ = fasync::TestExecutor::poll_until_stalled(std::future::pending::<()>()).await;
            assert!(!pm.is_lease_held());

            resume_trim.send(()).unwrap();
            let _ = fasync::TestExecutor::poll_until_stalled(std::future::pending::<()>()).await;
            assert_eq!(trim_count.load(Ordering::SeqCst), 1);

            pm.disconnect();
            advance_by(TRIM_TEST_CHARGER_WAIT).await;
        } else {
            // Disconnecting mid-trim while holding a wake lease must drop the lease immediately
            // and allow the remaining extents to complete unpaused.
            pm.disconnect();
            let _ = fasync::TestExecutor::poll_until_stalled(std::future::pending::<()>()).await;
            assert!(!pm.is_lease_held());

            resume_trim.send(()).unwrap();
            let _ = fasync::TestExecutor::poll_until_stalled(std::future::pending::<()>()).await;
        }

        assert!(trim_count.load(Ordering::SeqCst) > 1);
        assert_eq!(pm.observed_delays(), vec![TRIM_TEST_INITIAL_DELAY, TRIM_TEST_INTERVAL]);

        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_concurrent_do_trim_returns_error() {
        let device = DeviceHolder::new(FakeDevice::new(8192, TEST_DEVICE_BLOCK_SIZE));
        let fs = FxFilesystemBuilder::new()
            .trim_config(None)
            .format(device)
            .await
            .expect("format failed");

        let max_extent_size = fs.device().size();
        const EXTENTS_PER_BATCH: usize = usize::MAX;

        // Hold onto trimmable extents to simulate an in-flight trim operation.
        let allocator = fs.allocator();
        let _trimmable_extents = allocator
            .take_for_trimming(0, max_extent_size, EXTENTS_PER_BATCH, u64::MAX)
            .await
            .expect("take_for_trimming failed");

        // Attempting to run do_trim concurrently while a trim is in-flight
        // should return FxfsError::AlreadyBound rather than panicking.
        let res = fs.do_trim(None).await;
        assert!(matches!(res, Err(e) if FxfsError::AlreadyBound.matches(&e)));

        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_do_trim_batches_large_free_region() {
        /// Wraps a small `FakeDevice` while reporting a larger virtual block count so tests can
        /// exercise multi-batch, multi-MiB trims without allocating hundreds of MiB of RAM.
        struct VirtualSizeTrimDevice {
            inner: FakeDevice,
            virtual_block_count: u64,
            trimmed_ranges: Arc<Mutex<Vec<Range<u64>>>>,
            allocator: Arc<OnceLock<Arc<Allocator>>>,
            peak_reserved_bytes: Arc<AtomicU64>,
        }

        #[async_trait::async_trait]
        impl Device for VirtualSizeTrimDevice {
            fn allocate_buffer(&self, size: usize) -> BufferFuture<'_> {
                self.inner.allocate_buffer(size)
            }
            fn block_size(&self) -> u32 {
                self.inner.block_size()
            }
            fn block_count(&self) -> u64 {
                self.virtual_block_count
            }
            async fn read_with_opts(
                &self,
                offset: u64,
                buffer: MutableBufferRef<'_>,
                opts: ReadOptions,
            ) -> Result<(), anyhow::Error> {
                self.inner.read_with_opts(offset, buffer, opts).await
            }
            async fn write_with_opts(
                &self,
                offset: u64,
                buffer: BufferRef<'_>,
                opts: WriteOptions,
            ) -> Result<(), anyhow::Error> {
                self.inner.write_with_opts(offset, buffer, opts).await
            }
            async fn trim(&self, range: Range<u64>) -> Result<(), anyhow::Error> {
                if let Some(allocator) = self.allocator.get() {
                    let reserved = allocator.trim_reserved_bytes();
                    assert!(
                        reserved > 0 && reserved <= TRIM_MAX_BATCH_BYTES,
                        "trim_reserved_bytes {reserved} out of expected (0, {TRIM_MAX_BATCH_BYTES}]"
                    );
                    self.peak_reserved_bytes.fetch_max(reserved, Ordering::SeqCst);
                }
                let inner_size = self.inner.size();
                if range.start < inner_size {
                    let backed_end = std::cmp::min(range.end, inner_size);
                    self.inner.trim(range.start..backed_end).await?;
                }
                self.trimmed_ranges.lock().push(range);
                Ok(())
            }
            async fn close(&self) -> Result<(), anyhow::Error> {
                self.inner.close().await
            }
            async fn flush(&self) -> Result<(), anyhow::Error> {
                self.inner.flush().await
            }
            fn is_read_only(&self) -> bool {
                self.inner.is_read_only()
            }
            fn supports_trim(&self) -> bool {
                true
            }
        }

        const BLOCK_SIZE: u32 = 4096;
        // 8 MiB backed storage for superblocks/journal/metadata, 160 MiB virtual device size so
        // `do_trim` spans multiple `TRIM_MAX_BATCH_BYTES` (64 MiB) batches and
        // `TRIM_MAX_EXTENT_SIZE` (4 MiB) extents.
        const BACKED_BLOCKS: u64 = (8 * 1024 * 1024) / BLOCK_SIZE as u64;
        const VIRTUAL_BLOCKS: u64 = (160 * 1024 * 1024) / BLOCK_SIZE as u64;
        let trimmed_ranges = Arc::new(Mutex::new(Vec::new()));
        let allocator_slot = Arc::new(OnceLock::new());
        let peak_reserved_bytes = Arc::new(AtomicU64::new(0));
        let device = DeviceHolder::new(VirtualSizeTrimDevice {
            inner: FakeDevice::new(BACKED_BLOCKS, BLOCK_SIZE),
            virtual_block_count: VIRTUAL_BLOCKS,
            trimmed_ranges: trimmed_ranges.clone(),
            allocator: allocator_slot.clone(),
            peak_reserved_bytes: peak_reserved_bytes.clone(),
        });

        let fs = FxFilesystemBuilder::new()
            .trim_config(None)
            .format(device)
            .await
            .expect("format failed");
        let _ = allocator_slot.set(fs.allocator());

        let bytes_trimmed = fs.do_trim(None).await.expect("do_trim failed");
        let ranges = trimmed_ranges.lock().clone();
        assert!(!ranges.is_empty());

        let mut total = 0u64;
        let mut prev_end = 0u64;
        let mut max_seen_extent = 0u64;
        for range in &ranges {
            assert!(range.start >= prev_end, "non-monotonic trim range: {range:?} < {prev_end}");
            let len = range.length().expect("invalid range");
            assert!(len > 0 && len <= TRIM_MAX_EXTENT_SIZE);
            assert!(fs.block_size().is_aligned(range.start));
            assert!(fs.block_size().is_aligned(len));
            max_seen_extent = max_seen_extent.max(len);
            total += len;
            prev_end = range.end;
        }
        assert_eq!(bytes_trimmed, total);
        assert_eq!(max_seen_extent, TRIM_MAX_EXTENT_SIZE);
        assert_eq!(peak_reserved_bytes.load(Ordering::SeqCst), TRIM_MAX_BATCH_BYTES);
        assert_eq!(fs.allocator().trim_reserved_bytes(), 0);
        // With 4 MiB extents on a ~158 MiB free tail, trimming must take far fewer RPCs than the
        // old 256 KiB cap (~630 RPCs) and span multiple 64 MiB batches.
        assert!(ranges.len() <= 48, "expected coalesced large trim extents, got {}", ranges.len());
        assert!(bytes_trimmed > 2 * TRIM_MAX_BATCH_BYTES);

        // Verify live filesystem metadata within the backed 8 MiB region was untouched.
        fsck(fs.clone()).await.expect("fsck failed after trim");
        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_do_trim_pauses_mid_batch_and_releases_reservation() {
        struct PauseOnFirstTrimDevice {
            inner: FakeDevice,
            pauser: Arc<Pauser>,
            trimmed_ranges: Arc<Mutex<Vec<Range<u64>>>>,
        }

        #[async_trait::async_trait]
        impl Device for PauseOnFirstTrimDevice {
            fn allocate_buffer(&self, size: usize) -> BufferFuture<'_> {
                self.inner.allocate_buffer(size)
            }
            fn block_size(&self) -> u32 {
                self.inner.block_size()
            }
            fn block_count(&self) -> u64 {
                self.inner.block_count()
            }
            async fn read_with_opts(
                &self,
                offset: u64,
                buffer: MutableBufferRef<'_>,
                opts: ReadOptions,
            ) -> Result<(), anyhow::Error> {
                self.inner.read_with_opts(offset, buffer, opts).await
            }
            async fn write_with_opts(
                &self,
                offset: u64,
                buffer: BufferRef<'_>,
                opts: WriteOptions,
            ) -> Result<(), anyhow::Error> {
                self.inner.write_with_opts(offset, buffer, opts).await
            }
            async fn trim(&self, range: Range<u64>) -> Result<(), anyhow::Error> {
                self.inner.trim(range.clone()).await?;
                let mut trimmed = self.trimmed_ranges.lock();
                trimmed.push(range);
                if trimmed.len() == 1 {
                    self.pauser.set_pause(true);
                }
                Ok(())
            }
            async fn close(&self) -> Result<(), anyhow::Error> {
                self.inner.close().await
            }
            async fn flush(&self) -> Result<(), anyhow::Error> {
                self.inner.flush().await
            }
            fn is_read_only(&self) -> bool {
                self.inner.is_read_only()
            }
            fn supports_trim(&self) -> bool {
                true
            }
        }

        let pauser = Arc::new(Pauser::new(Duration::ZERO));
        pauser.set_pause(false);
        let trimmed_ranges = Arc::new(Mutex::new(Vec::new()));
        let device = DeviceHolder::new(PauseOnFirstTrimDevice {
            inner: FakeDevice::new(8192, TEST_DEVICE_BLOCK_SIZE),
            pauser: pauser.clone(),
            trimmed_ranges: trimmed_ranges.clone(),
        });
        let fs = FxFilesystemBuilder::new()
            .trim_config(None)
            .format(device)
            .await
            .expect("format failed");

        // Create multiple non-adjacent free extents so a single batch contains multiple extents.
        let bs = fs.block_size().get();
        let allocator = fs.allocator();
        let allocated_range = {
            let mut txn = fs
                .root_store()
                .new_transaction(lock_keys![], Options::default())
                .await
                .expect("new_transaction failed");
            let r = allocator
                .allocate(&mut txn, fs.root_store().store_object_id(), 16 * bs)
                .await
                .expect("allocate failed");
            txn.commit().await.expect("commit failed");
            r
        };
        {
            let mut txn = fs
                .root_store()
                .new_transaction(lock_keys![], Options::default())
                .await
                .expect("new_transaction failed");
            for i in (0..16).step_by(2) {
                let start = allocated_range.start + i * bs;
                allocator
                    .deallocate(&mut txn, fs.root_store().store_object_id(), start..start + bs)
                    .await
                    .expect("deallocate failed");
            }
            txn.commit().await.expect("commit failed");
        }
        fs.sync(SyncOptions { flush_device: true, ..Default::default() })
            .await
            .expect("sync failed");

        let mut trim_fut = pin!(fs.do_trim(Some(&pauser)));
        assert!(poll!(trim_fut.as_mut()).is_pending());

        // Switching to battery during the first extent must stop before the second extent and drop
        // `TrimmableExtents` so no space remains reserved while paused.
        let first_range = {
            let trimmed = trimmed_ranges.lock();
            assert_eq!(trimmed.len(), 1);
            trimmed[0].clone()
        };
        assert_eq!(allocator.trim_reserved_bytes(), 0);

        // Resuming must continue from `first_range.end` without re-trimming `first_range`.
        pauser.set_pause(false);
        let bytes_trimmed = trim_fut.await.expect("do_trim failed");
        let ranges = trimmed_ranges.lock().clone();
        assert!(ranges.len() > 1);
        assert_eq!(ranges[0], first_range);
        assert!(ranges[1].start >= first_range.end);
        let total: u64 = ranges.iter().map(|r| r.length().unwrap()).sum();
        assert_eq!(bytes_trimmed, total);
        assert_eq!(allocator.trim_reserved_bytes(), 0);

        fs.close().await.expect("close failed");
    }

    /// Wraps a `FakeDevice` with async pause points on device flushes and super-block writes,
    /// plus an optional gate that holds non-super-block writes (such as journal flushes) until
    /// released.
    struct PausingDevice {
        inner: FakeDevice,
        flush_pause: AsyncPausePoint,
        super_block_write_pause: AsyncPausePoint,
        non_super_block_write_gate: Arc<Mutex<Option<Shared<oneshot::Receiver<()>>>>>,
    }

    #[async_trait::async_trait]
    impl Device for PausingDevice {
        fn allocate_buffer(&self, size: usize) -> BufferFuture<'_> {
            self.inner.allocate_buffer(size)
        }

        fn block_size(&self) -> u32 {
            self.inner.block_size()
        }

        fn block_count(&self) -> u64 {
            self.inner.block_count()
        }

        async fn read_with_opts(
            &self,
            offset: u64,
            buffer: MutableBufferRef<'_>,
            read_opts: ReadOptions,
        ) -> Result<(), anyhow::Error> {
            self.inner.read_with_opts(offset, buffer, read_opts).await
        }

        async fn write_with_opts(
            &self,
            offset: u64,
            buffer: BufferRef<'_>,
            write_opts: WriteOptions,
        ) -> Result<(), anyhow::Error> {
            // Super-blocks start at one of these fixed extents. In this test the super-block fits
            // within `first_extent()` (`MIN_SUPER_BLOCK_SIZE`), so matching `first_extent().start`
            // identifies the complete super-block write.
            let is_super_block = [SuperBlockInstance::A, SuperBlockInstance::B]
                .iter()
                .any(|instance| instance.first_extent().start == offset);
            if !is_super_block {
                let gate = self.non_super_block_write_gate.lock().clone();
                if let Some(gate) = gate {
                    let _ = gate.await;
                }
            }
            self.inner.write_with_opts(offset, buffer, write_opts).await?;
            if is_super_block {
                self.super_block_write_pause.pause().await;
            }
            Ok(())
        }

        async fn trim(&self, range: Range<u64>) -> Result<(), anyhow::Error> {
            self.inner.trim(range).await
        }

        async fn close(&self) -> Result<(), anyhow::Error> {
            self.inner.close().await
        }

        async fn flush(&self) -> Result<(), anyhow::Error> {
            self.flush_pause.pause().await;
            self.inner.flush().await
        }

        fn reopen(&self, read_only: bool) {
            self.inner.reopen(read_only);
        }

        fn is_read_only(&self) -> bool {
            self.inner.is_read_only()
        }

        fn supports_trim(&self) -> bool {
            self.inner.supports_trim()
        }

        fn snapshot(&self) -> Result<DeviceHolder, anyhow::Error> {
            self.inner.snapshot()
        }
    }

    /// Formats `device` with empty `"filler"` and `"target"` volumes, appends an empty
    /// `EARLIEST_SUPPORTED_VERSION` layer to `"target"`, and closes and reopens `device` so the
    /// test can mount it via public APIs as if opening an image from an older Fxfs version.
    ///
    /// Using internal layer/`StoreInfo` APIs (`PersistentLayerWriter::new_with_version` and
    /// writing `StoreInfo` in `root_store`) is unavoidable here because public APIs only write
    /// layers at `LATEST_VERSION`.
    async fn format_with_old_version_target_volume(device: DeviceHolder) -> DeviceHolder {
        let fs = FxFilesystemBuilder::new().format(device).await.expect("format failed");
        {
            let volumes = root_volume(fs.clone()).await.expect("root_volume failed");
            volumes
                .new_volume("filler", NewChildStoreOptions::default())
                .await
                .expect("new_volume failed");
            let target = volumes
                .new_volume("target", NewChildStoreOptions::default())
                .await
                .expect("new_volume failed");
            // Flush `target` so its root directory is persisted in its base layer and `target` has
            // no journal mutations left to replay on remount.
            target.flush().await.expect("flush failed");

            let root_store = fs.root_store();
            let mut transaction = root_store
                .new_transaction(lock_keys![], Options::default())
                .await
                .expect("new_transaction failed");
            let old_layer = ObjectStore::create_object(
                &root_store,
                &mut transaction,
                HandleOptions::default(),
                None,
            )
            .await
            .expect("create_object failed");
            transaction.commit().await.expect("commit failed");

            let writer = PersistentLayerWriter::<_, ObjectKey, ObjectValue>::new_with_version(
                DirectWriter::new(&old_layer, Options::default()).await,
                None,
                fs.block_size(),
                EARLIEST_SUPPORTED_VERSION,
            )
            .await
            .expect("new_with_version failed");
            writer.complete().await.expect("complete failed");

            let store_info_handle = ObjectStore::open_object(
                &root_store,
                target.store_info_handle_object_id().unwrap(),
                HandleOptions::default(),
            )
            .await
            .expect("open_object failed");
            let mut store_info = target.store_info().unwrap();
            store_info.layers.push(old_layer.object_id());
            let mut serialized_info = Vec::new();
            store_info.serialize_with_version(&mut serialized_info).expect("serialize failed");
            let mut buf = store_info_handle.allocate_buffer(serialized_info.len()).await;
            buf.copy_from_slice(&serialized_info);
            let mut transaction =
                store_info_handle.new_transaction().await.expect("new_transaction failed");
            store_info_handle
                .txn_write(&mut transaction, 0, buf.as_ref())
                .await
                .expect("txn_write");
            transaction.commit().await.expect("commit failed");
        }
        fs.close().await.expect("close failed");
        let device = fs.take_device().await;
        device.reopen(false);
        device
    }

    async fn create_file(store: &Arc<ObjectStore>, name: &str) {
        let root_directory =
            Directory::open(store, store.root_directory_object_id()).await.expect("open failed");
        let mut transaction = store
            .new_transaction(
                lock_keys![LockKey::object(
                    store.store_object_id(),
                    store.root_directory_object_id()
                )],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        root_directory.create_child_file(&mut transaction, name).await.expect("create failed");
        transaction.commit().await.expect("commit failed");
    }

    async fn has_file(fs: &Arc<FxFilesystem>, volume: &str, name: &str) -> bool {
        let store = root_volume(fs.clone())
            .await
            .expect("root_volume failed")
            .volume(volume, StoreOptions::default())
            .await
            .expect("volume failed");
        let root_directory =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open failed");
        root_directory.lookup(name).await.expect("lookup failed").is_some()
    }

    #[fuchsia::test]
    async fn test_store_flushed_during_compaction_survives_crash() {
        if LATEST_VERSION == EARLIEST_SUPPORTED_VERSION {
            return;
        }
        const RECLAIM_SIZE: u64 = 32768;
        let device_flush = AsyncPausePoint::default();
        let super_block_written = AsyncPausePoint::default();
        let non_super_block_write_gate: Arc<Mutex<Option<Shared<oneshot::Receiver<()>>>>> =
            Arc::new(Mutex::new(None));
        let device = PausingDevice {
            inner: FakeDevice::new(16384, TEST_DEVICE_BLOCK_SIZE),
            flush_pause: device_flush.clone(),
            super_block_write_pause: super_block_written.clone(),
            non_super_block_write_gate: non_super_block_write_gate.clone(),
        };
        let device = format_with_old_version_target_volume(DeviceHolder::new(device)).await;

        // Async test hooks (`Hooks::set_before_commit` and `PausingDevice`) are used solely to
        // deterministically order the concurrent background compaction and `UpgradeVersion` tasks
        // without timing sleeps or blocking executor threads.
        let before_commit = AsyncPausePoint::default();
        let wait_for_end_flush = Arc::new(AtomicBool::new(false));
        let pending_write_gate: Arc<Mutex<Option<Shared<oneshot::Receiver<()>>>>> =
            Arc::new(Mutex::new(None));
        let (mut hooks, hooks_handle) = Hooks::new();
        hooks.set_pre_commit({
            let wait_for_end_flush = wait_for_end_flush.clone();
            let pending_write_gate = pending_write_gate.clone();
            let non_super_block_write_gate = non_super_block_write_gate.clone();
            move |tx| {
                if tx.mutations().iter().any(|m| matches!(m.mutation, Mutation::EndFlush(_))) {
                    if wait_for_end_flush.swap(false, Ordering::Relaxed) {
                        return Ok(());
                    }
                    if let Some(gate) = pending_write_gate.lock().take() {
                        *non_super_block_write_gate.lock() = Some(gate);
                    }
                }
                Ok(())
            }
        });
        hooks.set_before_commit({
            let before_commit = before_commit.clone();
            let wait_for_end_flush = wait_for_end_flush.clone();
            move || {
                let before_commit = before_commit.clone();
                let should_pause = !wait_for_end_flush.load(Ordering::Relaxed);
                async move {
                    if should_pause {
                        before_commit.pause().await;
                    }
                }
            }
        });
        let fs = FxFilesystemBuilder::new()
            .hooks(hooks_handle)
            .journal_options(JournalOptions { reclaim_size: RECLAIM_SIZE, ..Default::default() })
            .open(device)
            .await
            .expect("open failed");
        let volumes = root_volume(fs.clone()).await.expect("root_volume failed");
        let filler =
            volumes.volume("filler", StoreOptions::default()).await.expect("volume failed");

        wait_for_end_flush.store(true, Ordering::Relaxed);
        let (compaction_held, resume_compaction) = before_commit.arm();

        // Write files to `filler` just until journal usage crosses `RECLAIM_SIZE` (32 KiB), so
        // background compaction starts with ~32 KiB of headroom below `2 * RECLAIM_SIZE` (64 KiB).
        // `target` has no journal checkpoint, so compaction skips it and pauses at `filler`'s
        // `EndFlush` commit before `write_super_block`.
        let sb_offset = fs.super_block_header().journal_checkpoint.file_offset;
        let mut i = 0;
        while fs.object_manager().last_end_offset() - sb_offset <= RECLAIM_SIZE {
            create_file(&filler, &format!("file {i}")).await;
            i += 1;
        }
        compaction_held.await.expect("compaction didn't flush filler");

        // Opening `target` via `volumes.volume` sees the older-version layer, spawns a background
        // `UpgradeVersion` flush on the filesystem scope, and returns `target` immediately. Hold
        // that flush right before `BeginFlush`, then create `foo` in `target` and `bar` in `filler`
        // so both are journaled before compaction's super-block offset.
        let (upgrade_flush_paused, resume_upgrade_flush) = before_commit.arm();
        let target =
            volumes.volume("target", StoreOptions::default()).await.expect("volume failed");
        upgrade_flush_paused.await.expect("UpgradeVersion flush didn't reach BeginFlush");
        create_file(&target, "foo").await;
        create_file(&filler, "bar").await;

        // Finish `target`'s `UpgradeVersion` flush whilst compaction's `write_super_block` awaits
        // `flush_device` without holding `writer_mutex`.
        let (super_block_flush, resume_super_block) = device_flush.arm();
        resume_compaction.send(()).unwrap();
        super_block_flush.await.expect("device flush not reached");

        // Hold non-super-block writes once `target`'s `EndFlush` starts committing so
        // `Journal::flush_task` cannot flush `target`'s buffered `EndFlush` records to disk
        // while compaction is paused asynchronously in `PausingDevice::flush`.
        let (release_writes, writes_released) = oneshot::channel();
        *pending_write_gate.lock() = Some(writes_released.shared());
        let (target_flush_done_tx, target_flush_done) = oneshot::channel();
        let target_flush_done_tx = Mutex::new(Some(target_flush_done_tx));
        target.set_flush_callback(move |_| {
            if let Some(tx) = target_flush_done_tx.lock().take() {
                let _ = tx.send(());
            }
        });
        resume_upgrade_flush.send(()).unwrap();
        target_flush_done.await.expect("target flush didn't finish");
        assert!(pending_write_gate.lock().is_none(), "EndFlush did not arm write gate");

        // Pause right after the new super-block hits the device, while `target`'s buffered
        // `EndFlush` journal records are still held off disk.
        let (super_block_written, resume_super_block_write) = super_block_written.arm();
        resume_super_block.send(()).unwrap();
        super_block_written.await.expect("super-block not written");

        let snapshot = fs.device().snapshot().expect("snapshot failed");
        *non_super_block_write_gate.lock() = None;
        let _ = release_writes.send(());
        resume_super_block_write.send(()).unwrap();
        fs.close().await.expect("close failed");
        std::mem::drop(hooks);

        let fs = FxFilesystem::open(snapshot).await.expect("open failed");
        let has_bar = has_file(&fs, "filler", "bar").await;
        let has_foo = has_file(&fs, "target", "foo").await;
        fsck(fs.clone()).await.expect("fsck failed");
        fs.close().await.expect("close failed");
        assert!(has_bar, "bar wasn't replayed");
        assert!(has_foo, "foo was lost but bar, created after it, survived");
    }

    #[fuchsia::test]
    async fn test_mount_truncated_and_grown_device() {
        const ORIGINAL_BLOCKS: u64 = 16384; // 8 MiB at 512 B blocks.
        let device = DeviceHolder::new(FakeDevice::new(ORIGINAL_BLOCKS, TEST_DEVICE_BLOCK_SIZE));
        let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
        let block_size = fs.block_size().get();

        let (high_object_id, high_range) = {
            let root_store = fs.root_store();
            let root_dir = Directory::open(&root_store, root_store.root_directory_object_id())
                .await
                .expect("open root dir");
            let mut txn = root_store
                .new_transaction(
                    lock_keys![LockKey::object(root_store.store_object_id(), root_dir.object_id())],
                    Options::default(),
                )
                .await
                .expect("new_transaction");
            let spacer = root_dir.create_child_file(&mut txn, "spacer").await.expect("spacer");
            let high = root_dir.create_child_file(&mut txn, "high").await.expect("high");
            txn.commit().await.expect("commit");

            // Push `high`'s extent past the first 3 MiB, then truncate `spacer` so total
            // `allocated_bytes` is well below the shrunk device size while `high` lives past it.
            let mut spacer_buf = spacer.allocate_buffer(64 * 1024).await;
            spacer_buf.fill(0x11);
            for _ in 0..48 {
                spacer.write_or_append(None, spacer_buf.as_ref()).await.expect("write spacer");
            }
            let mut high_buf = high.allocate_buffer(64 * 1024).await;
            high_buf.fill(0x5a);
            high.write_or_append(None, high_buf.as_ref()).await.expect("write high");
            spacer.truncate(0).await.expect("truncate spacer");
            fs.sync(SyncOptions { flush_device: true, ..Default::default() }).await.expect("sync");
            // Compact so `high`'s extent and allocation live in persisted layer files rather than
            // pending journal `DataChecksums` records, exercising `Allocator::rebuild_strategy`
            // and `fsck` on mount.
            fs.journal().force_compact().await.expect("force_compact");

            let extents = high.device_extents().await.expect("device_extents");
            let range = extents
                .iter()
                .max_by_key(|e| e.device_range().end)
                .expect("high has extent")
                .device_range()
                .clone();
            assert!(range.end - range.start >= 2 * block_size);
            (high.object_id(), range)
        };

        let allocated_bytes = fs.allocator().get_allocated_bytes();
        let max_offset = fs.allocator().maximum_offset();
        fs.close().await.expect("close failed");

        let device = fs.take_device().await;
        device.reopen(false);
        let original_size = device.size();
        let mut full_buf = device.allocate_buffer(original_size as usize).await;
        device.read(0, full_buf.as_mut()).await.expect("read device");
        let full_image = full_buf.to_vec();

        // Confirm `allocated_bytes` fits comfortably within the truncated sizes below so this
        // specifically exercises out-of-bounds extent rejection rather than total-bytes overflow.
        let shrunk_before_high = high_range.start - block_size;
        let shrunk_straddle_high = high_range.start + block_size;
        assert!(
            allocated_bytes < shrunk_before_high,
            "expected allocated_bytes ({allocated_bytes}) < shrunk_before_high ({shrunk_before_high})"
        );
        assert!(shrunk_straddle_high < high_range.end);

        let device_from_bytes = |bytes: &[u8]| {
            DeviceHolder::new(
                FakeDevice::from_image(bytes, TEST_DEVICE_BLOCK_SIZE).expect("from_image"),
            )
        };

        // 1. Shrinking the device before or across a live allocated extent must fail writable
        // mount cleanly with `FxfsError::Inconsistent`, and must fail `fsck_before_open` and
        // read-only `fsck`.
        for shrunk_size in [shrunk_before_high, shrunk_straddle_high] {
            let truncated = &full_image[..shrunk_size as usize];

            let err = FxFilesystem::open(device_from_bytes(truncated))
                .await
                .map(|_| ())
                .expect_err("writable open should reject truncated device");
            assert!(FxfsError::Inconsistent.matches(&err), "unexpected error: {err:?}");

            let err = FxFilesystemBuilder::new()
                .fsck_before_open(true)
                .open(device_from_bytes(truncated))
                .await
                .map(|_| ())
                .expect_err("fsck_before_open should reject truncated device");
            assert!(err.to_string().contains("Fsck failed"), "unexpected error: {err:?}");

            let ro_fs = FxFilesystemBuilder::new()
                .read_only(true)
                .open(device_from_bytes(truncated))
                .await
                .expect("read-only open for fsck");
            fsck(ro_fs.clone()).await.expect_err("fsck should reject truncated device");
            ro_fs.close().await.expect("close ro_fs");
        }

        // 2. Truncating unused tail past all allocations (as `make-blob-image` does) must still
        // mount and pass fsck.
        let trimmed_size = max_offset + 1024 * 1024;
        assert!(trimmed_size < original_size);
        {
            let trimmed_fs =
                FxFilesystem::open(device_from_bytes(&full_image[..trimmed_size as usize]))
                    .await
                    .expect("open trimmed unused-tail image failed");
            fsck(trimmed_fs.clone()).await.expect("fsck trimmed image failed");
            let handle = ObjectStore::open_object(
                &trimmed_fs.root_store(),
                high_object_id,
                HandleOptions::default(),
            )
            .await
            .expect("open high");
            let data = handle.contents(64 * 1024).await.expect("read high");
            assert_eq!(data.len(), 64 * 1024);
            assert!(data.iter().all(|&b| b == 0x5a));
            trimmed_fs.close().await.expect("close trimmed_fs");
        }

        // 3. Growing the block device must still mount, expose the new capacity, allow writes,
        // and pass fsck.
        let grown_size = original_size + 4 * 1024 * 1024;
        let mut grown_image = full_image;
        grown_image.resize(grown_size as usize, 0);
        {
            let grown_fs =
                FxFilesystem::open(device_from_bytes(&grown_image)).await.expect("open grown fs");
            assert_eq!(grown_fs.get_info().total_bytes, grown_size);
            let root_store = grown_fs.root_store();
            let root_dir = Directory::open(&root_store, root_store.root_directory_object_id())
                .await
                .expect("open root dir");
            let mut txn = root_store
                .new_transaction(
                    lock_keys![LockKey::object(root_store.store_object_id(), root_dir.object_id())],
                    Options::default(),
                )
                .await
                .expect("new_transaction");
            let extra = root_dir.create_child_file(&mut txn, "extra").await.expect("extra");
            txn.commit().await.expect("commit");
            let mut buf = extra.allocate_buffer(64 * 1024).await;
            buf.fill(0xa5);
            // Write enough data (8 MiB) to exceed the original device capacity and allocate into
            // the newly grown region.
            for _ in 0..128 {
                extra.write_or_append(None, buf.as_ref()).await.expect("write extra");
            }
            let extra_extents = extra.device_extents().await.expect("extra device_extents");
            assert!(
                extra_extents.iter().any(|e| e.device_range().end > original_size),
                "expected writes to allocate into grown region past {original_size}: \
                 {extra_extents:?}"
            );
            fsck(grown_fs.clone()).await.expect("fsck grown fs failed");
            grown_fs.close().await.expect("close grown_fs");
        }
    }
}
