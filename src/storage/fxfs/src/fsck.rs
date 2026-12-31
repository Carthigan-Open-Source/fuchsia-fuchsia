// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::filesystem::FxFilesystem;
use crate::fsck::errors::{FsckError, FsckFatal, FsckIssue, FsckWarning};
use crate::log::*;
use crate::lsm_tree::Query;
use crate::lsm_tree::skip_list_layer::SkipListLayer;
use crate::lsm_tree::types::{
    BoxedLayerIterator, CoalescingIterator, ItemRef, Key, Layer, LayerIterator, LayerKey,
    MaybeContainsKey, Value,
};
use crate::object_handle::INVALID_OBJECT_ID;
use crate::object_store::allocator::{AllocatorKey, AllocatorValue};
use crate::object_store::journal::super_block::SuperBlockInstance;
use crate::object_store::transaction::{LockKey, Mutation, Options, lock_keys};
use crate::object_store::volume::root_volume;
use crate::object_store::{
    AttributeId, AttributeKey, BytesAndNodes, Extent, ExtentValue, ObjectKey, ObjectKeyData,
    ObjectKind, ObjectStore, ObjectValue, load_store_info,
};
use anyhow::{Context, Error, anyhow};
use fuchsia_inspect::{ExponentialHistogramParams, HistogramProperty as _, Node};
use fuchsia_sync::Mutex;
use futures::try_join;
use fxfs_crypto::Crypt;
use fxfs_trace::{TraceFutureExt, trace_future_args};
use rustc_hash::FxHashSet as HashSet;
use std::collections::BTreeMap;
use std::iter::zip;
use std::ops::Bound;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

pub mod errors;

mod store_scanner;

#[cfg(test)]
mod tests;

/// General stats about filesystem fragmentation
pub const NUM_FRAGMENTATION_HISTOGRAM_SLOTS: usize = 12;

/// Target extent size (512 KiB, matching `FLUSH_BATCH_SIZE`) at or above which extents are
/// treated as unfragmented when computing [`FragmentationStats::extra_extents`] and
/// [`FragmentationStats::max_extra_extents`].
pub const IDEAL_EXTENT_SIZE_BYTES: u64 = 512 * 1024;

/// Exponential histogram parameters matching [`FragmentationStats::extent_size`] and
/// [`FragmentationStats::free_space`] bucket boundaries in bytes:
/// `[0, 8 KiB), [8 KiB, 16 KiB), ..., [4 MiB, 8 MiB), [8 MiB, +inf)`.
pub const FRAGMENTATION_SIZE_HISTOGRAM_PARAMS: ExponentialHistogramParams<u64> =
    ExponentialHistogramParams {
        floor: 0,
        initial_step: 8192,
        step_multiplier: 2,
        buckets: NUM_FRAGMENTATION_HISTOGRAM_SLOTS - 1,
    };

/// Exponential histogram parameters matching [`FragmentationStats::extra_extents`] bucket
/// boundaries: `[0, 2), [2, 4), ..., [1024, 2048), [2048, +inf)`.
pub const FRAGMENTATION_COUNT_HISTOGRAM_PARAMS: ExponentialHistogramParams<u64> =
    ExponentialHistogramParams {
        floor: 0,
        initial_step: 2,
        step_multiplier: 2,
        buckets: NUM_FRAGMENTATION_HISTOGRAM_SLOTS - 1,
    };

#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub struct FragmentationStats {
    /// Histogram of extent size in bytes for multi-extent attributes (`> 1` allocated extent on
    /// the same `(object_id, attribute_id)`). Slot `i` covers `[2^i, 2^(i+1) - 1]` 4 KiB blocks
    /// (with slot 0 covering `<= 4 KiB` and slot 11 covering `>= 8 MiB`):
    /// `<=4 KiB, 8..12 KiB, 16..28 KiB, ..., 4..8 MiB, >=8 MiB`.
    /// Excludes unfragmented single-extent attributes (such as small 4 KiB files).
    pub extent_size: [u64; NUM_FRAGMENTATION_HISTOGRAM_SLOTS],
    /// Histogram of extra extents per attribute (`> 0`). Extents `>= IDEAL_EXTENT_SIZE_BYTES`
    /// (512 KiB) contribute 0 extra extents; smaller extents contribute
    /// `small_extents.saturating_sub(small_bytes.div_ceil(IDEAL_EXTENT_SIZE_BYTES))`.
    /// Slot `i` covers `[2^i, 2^(i+1) - 1]` extra extents: `1, 2..3, 4..7, ..., >=2048`.
    /// Excludes single-extent files and files composed solely of `>= 512 KiB` extents.
    pub extra_extents: [u64; NUM_FRAGMENTATION_HISTOGRAM_SLOTS],
    /// Histogram of free space in bytes, using the same bucket boundaries as `extent_size`.
    pub free_space: [u64; NUM_FRAGMENTATION_HISTOGRAM_SLOTS],
    /// Maximum number of extra extents observed on any single attribute.
    pub max_extra_extents: u64,
    /// Objects with a tombstone or pending-trim graveyard entry and at least one allocated extent.
    pub graveyard_objects: u64,
    /// Total allocated extents on those objects (excludes attribute-only graveyard entries).
    pub graveyard_extents: u64,
}

impl FragmentationStats {
    /// Returns the histogram bucket for extent_size and free_space given size in bytes.
    pub fn get_histogram_bucket_for_size(size: u64) -> usize {
        return Self::get_histogram_bucket_for_count(size / 4096);
    }
    /// Returns the histogram bucket for extra_extents.
    pub fn get_histogram_bucket_for_count(count: u64) -> usize {
        let log_count = (64 - count.leading_zeros()) as usize;
        return log_count.clamp(1, NUM_FRAGMENTATION_HISTOGRAM_SLOTS) - 1;
    }
    /// Records a graveyard object's total allocated extent count.
    fn record_graveyard_object(&mut self, extents: u64) {
        if extents > 0 {
            self.graveyard_objects += 1;
            self.graveyard_extents += extents;
        }
    }

    /// Records a multi-extent attribute's extra-extent count when non-zero.
    fn record_extra_extents(&mut self, extra_extents: u64) {
        if extra_extents > 0 {
            self.extra_extents[Self::get_histogram_bucket_for_count(extra_extents)] += 1;
            self.max_extra_extents = self.max_extra_extents.max(extra_extents);
        }
    }

    /// Records these fragmentation statistics into the given Inspect `node`.
    pub fn record_inspect(&self, node: &Node) {
        record_fragmentation_histogram(
            node,
            "extent_size",
            FRAGMENTATION_SIZE_HISTOGRAM_PARAMS,
            &self.extent_size,
            4096,
        );
        record_fragmentation_histogram(
            node,
            "extra_extents",
            FRAGMENTATION_COUNT_HISTOGRAM_PARAMS,
            &self.extra_extents,
            1,
        );
        record_fragmentation_histogram(
            node,
            "free_space",
            FRAGMENTATION_SIZE_HISTOGRAM_PARAMS,
            &self.free_space,
            4096,
        );
        node.record_uint("max_extra_extents", self.max_extra_extents);
        node.record_uint("graveyard_objects", self.graveyard_objects);
        node.record_uint("graveyard_extents", self.graveyard_extents);
    }
}

fn record_fragmentation_histogram(
    node: &Node,
    name: &str,
    params: ExponentialHistogramParams<u64>,
    buckets: &[u64; NUM_FRAGMENTATION_HISTOGRAM_SLOTS],
    base_value: u64,
) {
    let histogram = node.create_uint_exponential_histogram(name, params);
    for (i, &count) in buckets.iter().enumerate() {
        if count > 0 {
            histogram
                .insert_multiple(base_value << i, usize::try_from(count).unwrap_or(usize::MAX));
        }
    }
    node.record(histogram);
}

/// Filesystem statistics and warnings gathered during an fsck run.
#[derive(Default, Debug)]
pub struct FsckResult {
    pub fragmentation: FragmentationStats,
    /// Warnings detected during the fsck run.
    pub warnings: Vec<FsckWarning>,
}

/// Records an fsck warning count and fragmentation summary into the given Inspect `node`.
pub fn record_fsck_inspect(node: &Node, warnings: u64, fragmentation: &FragmentationStats) {
    node.record_uint("warnings", warnings);
    node.record_child("fragmentation", |n| fragmentation.record_inspect(n));
}

pub struct FsckOptions<'a> {
    /// Whether to fail fsck if any warnings are encountered.
    pub fail_on_warning: bool,
    // Whether to halt after the first error encountered (fatal or not).
    pub halt_on_error: bool,
    /// Whether to perform slower, more complete checks.
    pub do_slow_passes: bool,
    /// A callback to be invoked for each detected error, e.g. to log the error.
    pub on_error: Box<dyn Fn(&FsckIssue) + Send + Sync + 'a>,
    /// If true, suppress informational messages.
    pub quiet: bool,
    /// Whether to be noisy as we do checks.
    pub verbose: bool,
    /// Don't take the write lock. The caller needs to guarantee the filesystem isn't changing.
    pub no_lock: bool,
}

impl Default for FsckOptions<'_> {
    fn default() -> Self {
        Self {
            fail_on_warning: false,
            halt_on_error: false,
            do_slow_passes: true,
            on_error: Box::new(FsckIssue::log),
            quiet: false,
            verbose: false,
            no_lock: false,
        }
    }
}

/// Verifies the integrity of Fxfs.  See errors.rs for a list of checks performed.
// TODO(https://fxbug.dev/42168496): add checks for:
//  + The root parent object store ID and root object store ID must not conflict with any other
//    stores or the allocator.
//
// TODO(https://fxbug.dev/294055545): This currently takes a write lock on the filesystem.  It would
// be nice if we could take a snapshot.
pub async fn fsck(filesystem: Arc<FxFilesystem>) -> Result<FsckResult, Error> {
    fsck_with_options(filesystem, &FsckOptions::default()).await
}

pub async fn fsck_with_options(
    filesystem: Arc<FxFilesystem>,
    options: &FsckOptions<'_>,
) -> Result<FsckResult, Error> {
    let mut result = FsckResult::default();

    if !options.quiet {
        info!("Starting fsck");
    }

    let _guard = if options.no_lock { None } else { Some(filesystem.lock_commits().await) };

    let mut fsck = Fsck::new(options);

    let object_manager = filesystem.object_manager();
    let super_block_header = filesystem.super_block_header();

    // Keep track of all things that might exist in journal checkpoints so we can check for
    // unexpected entries.
    let mut journal_checkpoint_ids: HashSet<u64> = HashSet::default();
    journal_checkpoint_ids.insert(super_block_header.allocator_object_id);
    journal_checkpoint_ids.insert(super_block_header.root_store_object_id);

    // Scan the root parent object store.
    let mut root_objects =
        vec![super_block_header.root_store_object_id, super_block_header.journal_object_id];
    root_objects.append(&mut object_manager.root_store().parent_objects());
    fsck.verbose("Scanning root parent store...");
    store_scanner::scan_store(
        &fsck,
        object_manager.root_parent_store().as_ref(),
        &root_objects,
        &mut result,
    )
    .trace(trace_future_args!("fsck::scan_root_parent_store"))
    .await?;
    fsck.verbose("Scanning root parent store done");

    let root_store = &object_manager.root_store();
    let mut root_store_root_objects = Vec::new();
    root_store_root_objects.append(&mut vec![
        super_block_header.allocator_object_id,
        SuperBlockInstance::A.object_id(),
        SuperBlockInstance::B.object_id(),
    ]);
    root_store_root_objects.append(&mut root_store.root_objects());

    let root_volume = root_volume(filesystem.clone()).await?;
    let volume_directory = root_volume.volume_directory();
    let layer_set = volume_directory.store().tree().layer_set();
    let mut merger = layer_set.merger();
    let mut iter = volume_directory.iter(&mut merger).await?;

    // TODO(https://fxbug.dev/294074635): We could maybe iterate over stores concurrently.
    while let Some((_, store_id, _)) = iter.get() {
        journal_checkpoint_ids.insert(store_id);
        fsck.check_child_store_metadata(
            filesystem.as_ref(),
            store_id,
            &mut root_store_root_objects,
        )
        .await?;
        iter.advance().await?;
    }

    let allocator = filesystem.allocator();
    root_store_root_objects.append(&mut allocator.parent_objects());

    if fsck.options.do_slow_passes {
        // Scan each layer file for the root store.
        let layer_set = root_store.tree().immutable_layer_set();
        fsck.verbose(format!("Checking {} layers for root store...", layer_set.layers.len()));
        for layer in layer_set.layers {
            if let Some(handle) = layer.handle() {
                fsck.verbose(format!(
                    "Layer file {} for root_store is {} bytes",
                    handle.object_id(),
                    handle.get_size()
                ));
            }
            fsck.check_layer_file_contents(
                root_store.store_object_id(),
                layer.handle().map(|h| h.object_id()).unwrap_or(INVALID_OBJECT_ID),
                layer.clone(),
            )
            .trace(trace_future_args!("fsck::check_layer_file_contents"))
            .await?;
        }

        // Scan each layer file for the allocator.
        let layer_set = allocator.tree().immutable_layer_set();
        fsck.verbose(format!("Checking {} layers for allocator...", layer_set.layers.len()));
        for layer in layer_set.layers {
            if let Some(handle) = layer.handle() {
                fsck.verbose(format!(
                    "Layer file {} for allocator is {} bytes",
                    handle.object_id(),
                    handle.get_size()
                ));
            }
            fsck.check_layer_file_contents(
                allocator.object_id(),
                layer.handle().map(|h| h.object_id()).unwrap_or(INVALID_OBJECT_ID),
                layer.clone(),
            )
            .trace(trace_future_args!("fsck::check_layer_file_contents"))
            .await?;
        }
        fsck.verbose("Checking layers done");
    }

    // Finally scan the root object store.
    fsck.verbose("Scanning root object store...");
    store_scanner::scan_store(&fsck, root_store.as_ref(), &root_store_root_objects, &mut result)
        .trace(trace_future_args!("fsck::scan_root_store"))
        .await?;
    fsck.verbose("Scanning root object store done");

    fsck.check_super_block_extents(root_store.as_ref()).await?;

    // Now compare our regenerated allocation map with what we actually have.
    fsck.verbose("Verifying allocations...");
    let mut store_ids = HashSet::default();
    store_ids.insert(root_store.store_object_id());
    store_ids.insert(object_manager.root_parent_store().store_object_id());
    fsck.verify_allocations(filesystem.as_ref(), &store_ids, &mut result)
        .trace(trace_future_args!("fsck::verify_allocations"))
        .await?;
    fsck.verbose("Verifying allocations done");

    // Every key in journal_file_offsets should map to an lsm tree (ObjectStore or Allocator).
    // Excess entries mean we won't be able to reap the journal to free space.
    // Missing entries are OK. Entries only exist if there is data for the store that hasn't been
    // flushed yet.
    for object_id in object_manager.journal_file_offsets().0.keys() {
        if !journal_checkpoint_ids.contains(object_id) {
            fsck.error(FsckError::UnexpectedJournalFileOffset(*object_id))?;
        }
    }

    let errors = fsck.errors();
    result.warnings = fsck.take_warnings();
    let warnings = result.warnings.len();
    if errors > 0 || (fsck.options.fail_on_warning && warnings > 0) {
        Err(anyhow!("Fsck encountered {} errors, {} warnings", errors, warnings))
    } else {
        if warnings > 0 {
            warn!(count = warnings; "Fsck encountered warnings");
        } else {
            if !options.quiet {
                info!("No issues detected");
            }
        }
        Ok(result)
    }
}

/// Verifies the integrity of a volume within Fxfs.  See errors.rs for a list of checks performed.
// TODO(https://fxbug.dev/294055545): This currently takes a write lock on the filesystem.  It would
// be nice if we could take a snapshot.
pub async fn fsck_volume(
    filesystem: &FxFilesystem,
    store_id: u64,
    crypt: Option<Arc<dyn Crypt>>,
) -> Result<FsckResult, Error> {
    fsck_volume_with_options(filesystem, &FsckOptions::default(), store_id, crypt).await
}

pub async fn fsck_volume_with_options(
    filesystem: &FxFilesystem,
    options: &FsckOptions<'_>,
    store_id: u64,
    crypt: Option<Arc<dyn Crypt>>,
) -> Result<FsckResult, Error> {
    let mut result = FsckResult::default();
    if !options.quiet {
        info!(store_id:?; "Starting volume fsck");
    }

    let store = filesystem.object_manager().store(store_id).context("open_store failed").unwrap();

    let _relock_guard;
    if store.is_locked() {
        let crypt = crypt.ok_or_else(|| anyhow!("Invalid key"))?;
        store.unlock_read_only(crypt).await?;
        _relock_guard = scopeguard::guard(store.clone(), |store| {
            store.lock_read_only();
        });
    }

    let _guard = if options.no_lock { None } else { Some(filesystem.lock_commits().await) };

    let mut fsck = Fsck::new(options);
    fsck.check_child_store(store.as_ref(), &mut result)
        .trace(trace_future_args!("fsck::check_child_store", "store_id" => store_id))
        .await?;
    let mut store_ids = HashSet::default();
    store_ids.insert(store_id);
    fsck.verify_allocations(filesystem, &store_ids, &mut result)
        .trace(trace_future_args!("fsck::verify_allocations", "store_id" => store_id))
        .await?;

    let errors = fsck.errors();
    result.warnings = fsck.take_warnings();
    let warnings = result.warnings.len();
    if errors > 0 || (fsck.options.fail_on_warning && warnings > 0) {
        Err(anyhow!("Volume fsck encountered {} errors, {} warnings", errors, warnings))
    } else {
        if warnings > 0 {
            warn!(count = warnings; "Volume fsck encountered warnings");
        } else {
            if !options.quiet {
                info!("No issues detected");
            }
        }
        Ok(result)
    }
}

enum RepairOutcome {
    Repaired,
    PartiallyRepaired,
    NoAction,
}

async fn repair_quota_usage(
    store: &ObjectStore,
    key_data: ObjectKeyData,
    (stored_bytes, stored_nodes): (i64, i64),
    (used_bytes, used_nodes): (i64, i64),
) -> Result<RepairOutcome, Error> {
    let store_id = store.store_object_id();
    let clamp_delta = |used: i64, stored: i64| -> (i64, bool) {
        (used.saturating_sub(stored), used.checked_sub(stored).is_none())
    };
    let (bytes, bytes_clamped) = clamp_delta(used_bytes, stored_bytes);
    let (nodes, nodes_clamped) = clamp_delta(used_nodes, stored_nodes);
    let partial = bytes_clamped || nodes_clamped;
    if partial {
        warn!(
            store_id,
            key_data:?,
            stored_bytes,
            stored_nodes,
            used_bytes,
            used_nodes;
            "Quota repair delta exceeded i64; applying maximum adjustment"
        );
    }

    let mut transaction = store.new_transaction(lock_keys![], Options::default()).await?;
    transaction.merge_bytes_and_nodes(
        store_id,
        ObjectKey { object_id: store.root_directory_object_id(), data: key_data },
        BytesAndNodes { bytes, nodes },
    );
    transaction.commit().await?;
    Ok(if partial { RepairOutcome::PartiallyRepaired } else { RepairOutcome::Repaired })
}

async fn repair_orphaned_keys(store: &ObjectStore, object_id: u64) -> Result<RepairOutcome, Error> {
    let store_id = store.store_object_id();
    let mut transaction = store
        .new_transaction(lock_keys![LockKey::object(store_id, object_id)], Options::default())
        .await?;

    // Re-verify under the object lock that no live Object record exists and that an orphaned Keys
    // record is still present before tombstoning only the Keys key (which preserves object_count).
    if store.tree().exists(&ObjectKey::object(object_id)).await?
        || !store.tree().exists(&ObjectKey::keys(object_id)).await?
    {
        return Ok(RepairOutcome::NoAction);
    }

    transaction.add(
        store_id,
        Mutation::replace_or_insert_object(ObjectKey::keys(object_id), ObjectValue::None),
    );
    transaction.commit().await?;
    Ok(RepairOutcome::Repaired)
}

async fn repair_warning(
    store: &ObjectStore,
    warning: &FsckWarning,
) -> Result<RepairOutcome, Error> {
    let store_id = store.store_object_id();
    match warning {
        FsckWarning::ProjectUsageInconsistent(warn_store_id, project_id, stored, used)
            if *warn_store_id == store_id =>
        {
            repair_quota_usage(store, ObjectKeyData::project_usage(*project_id), *stored, *used)
                .await
        }
        FsckWarning::OrphanedKeys(warn_store_id, object_id) if *warn_store_id == store_id => {
            repair_orphaned_keys(store, *object_id).await
        }
        FsckWarning::PosixOwnerUsageInconsistent(warn_store_id, owner, stored, used)
            if *warn_store_id == store_id =>
        {
            repair_quota_usage(store, ObjectKeyData::posix_owner_usage(*owner), *stored, *used)
                .await
        }
        _ => Ok(RepairOutcome::NoAction),
    }
}

/// Best-effort repair of repairable `FsckWarning`s on `store` (when mounted writable).
/// Callers must ensure exclusive access (no concurrent writers) to `store` while repairing.
/// Unrecognized warnings are ignored; individual repair failures (e.g. `NoSpace`) are logged and
/// stop further repairs. Re-lock failures are also logged rather than failing the check.
pub async fn repair_warnings(
    store: &Arc<ObjectStore>,
    crypt: Option<Arc<dyn Crypt>>,
    warnings: &[FsckWarning],
) {
    if warnings.is_empty() || store.filesystem().options().read_only {
        return;
    }

    let store_id = store.store_object_id();
    // Unlocks even if no warnings are actionable; avoiding that isn't worth the extra complexity
    // for an edge case.
    let was_locked = store.is_locked();
    if was_locked {
        let Some(crypt) = crypt else {
            warn!(store_id; "Cannot repair warnings on locked store without crypt");
            return;
        };
        // If we're unlocking for repair, don't perform background processing of the graveyard,
        // we're going to have exclusive access until we lock it again.
        if let Err(error) = store.unlock_without_reap(crypt).await {
            warn!(store_id, error:?; "Failed to unlock store for warning repair");
            return;
        }
    } else if !store.can_flush_unlocked() {
        warn!(store_id; "Cannot repair warnings on store that is not unlocked for writing");
        return;
    }

    let mut repaired = 0usize;
    let mut partially_repaired = 0usize;
    for warning in warnings {
        match repair_warning(store, warning).await {
            Ok(RepairOutcome::Repaired) => repaired += 1,
            Ok(RepairOutcome::PartiallyRepaired) => partially_repaired += 1,
            Ok(RepairOutcome::NoAction) => {}
            Err(error) => {
                warn!(
                    store_id,
                    repaired,
                    partially_repaired,
                    error:?;
                    "Failed to repair fsck warning"
                );
                break;
            }
        }
    }

    if repaired > 0 || partially_repaired > 0 {
        info!(store_id, repaired, partially_repaired; "Repaired fsck warnings");
    }

    if was_locked {
        if let Err(error) = store.lock().await {
            warn!(store_id, error:?; "Failed to re-lock store after warning repair");
        }
    }
}

struct Fsck<'a> {
    options: &'a FsckOptions<'a>,
    // A list of allocations generated based on all extents found across all scanned object stores.
    allocations: Arc<SkipListLayer<AllocatorKey, AllocatorValue>>,
    errors: AtomicU64,
    warnings: Mutex<Vec<FsckWarning>>,
}

impl<'a> Fsck<'a> {
    fn new(options: &'a FsckOptions<'a>) -> Self {
        Fsck {
            options,
            allocations: SkipListLayer::new(),
            errors: AtomicU64::new(0),
            warnings: Mutex::new(Vec::new()),
        }
    }

    // Log if in verbose mode.
    fn verbose(&self, message: impl AsRef<str>) {
        if self.options.verbose {
            info!(message = message.as_ref(); "fsck");
        }
    }

    fn errors(&self) -> u64 {
        self.errors.load(Ordering::Relaxed)
    }

    fn take_warnings(&self) -> Vec<FsckWarning> {
        std::mem::take(&mut *self.warnings.lock())
    }

    fn assert<V>(&self, res: Result<V, Error>, error: FsckFatal) -> Result<V, Error> {
        if res.is_err() {
            (self.options.on_error)(&FsckIssue::Fatal(error.clone()));
            return Err(anyhow!("{:?}", error)).context(res.err().unwrap());
        }
        res
    }

    fn warning(&self, error: FsckWarning) -> Result<(), Error> {
        (self.options.on_error)(&FsckIssue::Warning(error.clone()));
        self.warnings.lock().push(error);
        Ok(())
    }

    fn error(&self, error: FsckError) -> Result<(), Error> {
        (self.options.on_error)(&FsckIssue::Error(error.clone()));
        self.errors.fetch_add(1, Ordering::Relaxed);
        if self.options.halt_on_error { Err(anyhow!("{:?}", error)) } else { Ok(()) }
    }

    fn fatal(&self, error: FsckFatal) -> Result<(), Error> {
        (self.options.on_error)(&FsckIssue::Fatal(error.clone()));
        Err(anyhow!("{:?}", error))
    }

    // Does not actually verify the inner contents of the store; for that, use check_child_store.
    async fn check_child_store_metadata(
        &mut self,
        filesystem: &FxFilesystem,
        store_id: u64,
        root_store_root_objects: &mut Vec<u64>,
    ) -> Result<(), Error> {
        let root_store = filesystem.root_store();

        // Manually open the StoreInfo so we can validate it without unlocking the store.
        let info = self.assert(
            load_store_info(&root_store, store_id).await,
            FsckFatal::MalformedStore(store_id),
        )?;
        root_store_root_objects.append(&mut info.parent_objects());
        Ok(())
    }

    async fn check_child_store(
        &mut self,
        store: &ObjectStore,
        result: &mut FsckResult,
    ) -> Result<(), Error> {
        let store_id = store.store_object_id();
        if self.options.do_slow_passes {
            let layer_set = store.tree().immutable_layer_set();
            for layer in layer_set.layers {
                let (layer_object_id, layer_size) = if let Some(h) = layer.handle() {
                    (h.object_id(), h.get_size())
                } else {
                    (0, 0)
                };
                self.verbose(format!(
                    "Layer file {} for store {} is {} bytes",
                    layer_object_id, store_id, layer_size,
                ));
                self.check_layer_file_contents(store_id, layer_object_id, layer.clone()).await?
            }
        }

        store_scanner::scan_store(self, store, &store.root_objects(), result)
            .await
            .context("scan_store failed")
    }

    async fn check_layer_file_contents<K: Key + LayerKey, V: Value>(
        &self,
        // This is the object ID of the store or allocator that the layer files belong to.
        allocator_or_store_object_id: u64,
        layer_file_object_id: u64,
        layer: Arc<dyn Layer<K, V>>,
    ) -> Result<(), Error> {
        let mut iter: BoxedLayerIterator<'_, K, V> = self.assert(
            layer.seek(Bound::Unbounded).await,
            FsckFatal::MalformedLayerFile(allocator_or_store_object_id, layer_file_object_id),
        )?;

        let mut last_key: Option<K> = None;
        while let Some(item) = iter.get() {
            if let Some(last) = last_key {
                if !last.cmp_upper_bound(item.key).is_le() {
                    self.fatal(FsckFatal::MisOrderedLayerFile(
                        allocator_or_store_object_id,
                        layer_file_object_id,
                    ))?;
                }
                if last.overlaps(item.key) {
                    self.fatal(FsckFatal::OverlappingKeysInLayerFile(
                        allocator_or_store_object_id,
                        layer_file_object_id,
                        item.into(),
                        (&last).into(),
                    ))?;
                }
            }
            if layer.maybe_contains_key(item.key) == MaybeContainsKey::False {
                // Key reported as not existing in filter
                self.fatal(FsckFatal::InvalidBloomFilter(
                    allocator_or_store_object_id,
                    layer_file_object_id,
                    item.into(),
                ))?;
            }
            last_key = Some(item.key.clone());
            self.assert(
                iter.advance().await,
                FsckFatal::MalformedLayerFile(allocator_or_store_object_id, layer_file_object_id),
            )?;
        }
        Ok(())
    }

    /// Verifies that the first extent of each super-block lies at its fixed device offset.
    async fn check_super_block_extents(&self, root_store: &ObjectStore) -> Result<(), Error> {
        let layer_set = root_store.tree().layer_set();
        for instance in [SuperBlockInstance::A, SuperBlockInstance::B] {
            let object_id = instance.object_id();
            // Check that the super-block object is live before seeking to its extents: an object
            // tombstone (`ObjectKeyData::Object -> ObjectValue::None`) sorts before `Attribute`
            // keys and does not emit per-extent tombstones, so seeking directly to `Attribute`
            // would skip past a newer-layer tombstone and read stale extents from an older layer.
            let is_live = layer_set
                .find_map(&ObjectKey::object(object_id), |item| {
                    matches!(item.value, ObjectValue::Object { kind: ObjectKind::File { .. }, .. })
                })
                .await?
                .unwrap_or(false);
            if !is_live {
                self.error(FsckError::InvalidSuperBlockFirstExtent(instance, None))?;
                continue;
            }
            let expected = instance.first_extent();
            let search_key = ObjectKey::attribute(
                object_id,
                AttributeId::DATA,
                AttributeKey::Extent(Extent::search_key_from_offset(0)),
            );
            let mut merger = layer_set.merger();
            let mut iter = merger.query(Query::FullRange(&search_key)).await?;
            let mut observed = None;
            while let Some(ItemRef {
                key:
                    ObjectKey {
                        object_id: id,
                        data: ObjectKeyData::Attribute(attr_id, AttributeKey::Extent(extent_key)),
                    },
                value: ObjectValue::Extent(extent_value),
                ..
            }) = iter.get()
            {
                if *id != object_id || *attr_id != AttributeId::DATA {
                    break;
                }
                match extent_value {
                    ExtentValue::None => {}
                    ExtentValue::Some { device_offset, .. } => {
                        if extent_key.start == 0 {
                            observed = device_offset
                                .checked_add(extent_key.end)
                                .map(|end| *device_offset..end);
                        }
                        break;
                    }
                }
                iter.advance().await?;
            }
            // The first extent may be coalesced with subsequent contiguous extents, so verify it
            // starts at `expected.start` and covers at least `expected`.
            let valid = observed.as_ref().is_some_and(|device_range| {
                device_range.start == expected.start && device_range.end >= expected.end
            });
            if !valid {
                self.error(FsckError::InvalidSuperBlockFirstExtent(instance, observed))?;
            }
        }
        Ok(())
    }

    // Assumes that every store in `store_object_ids` has been previously scanned.
    async fn verify_allocations(
        &self,
        filesystem: &FxFilesystem,
        store_object_ids: &HashSet<u64>,
        result: &mut FsckResult,
    ) -> Result<(), Error> {
        let allocator = filesystem.allocator();
        let layer_set = allocator.tree().layer_set();
        let mut merger = layer_set.merger();
        let mut stored_allocations = CoalescingIterator::new(
            allocator.filter(merger.query(Query::FullScan).await?, true).await?,
        )
        .await
        .expect("filter failed");
        let mut observed_allocations =
            CoalescingIterator::new(self.allocations.seek(Bound::Unbounded)).await?;
        let mut observed_owner_allocated_bytes: BTreeMap<u64, u64> = BTreeMap::new();
        let mut extra_allocations: Vec<errors::Allocation> = vec![];
        let bs = filesystem.block_size();
        let device_size = filesystem.device().size();
        let mut previous_allocation_end = 0;
        while let Some(allocation) = stored_allocations.get() {
            let r = &allocation.key.device_range;
            if !bs.is_aligned(r) {
                self.error(FsckError::MisalignedAllocation(allocation.into()))?;
            }
            if r.start >= r.end || r.end > device_size {
                self.error(FsckError::MalformedAllocation(allocation.into()))?;
                if r.start >= r.end {
                    stored_allocations.advance().await?;
                    continue;
                }
            }
            let owner_object_id = match allocation.value {
                AllocatorValue::None => INVALID_OBJECT_ID,
                AllocatorValue::Abs { owner_object_id, .. } => *owner_object_id,
            };

            // 'None' allocator values represent free space so should be ignored here.
            if allocation.value != &AllocatorValue::None {
                let start = r.start.min(device_size);
                if start > previous_allocation_end {
                    let size = start - previous_allocation_end;
                    result.fragmentation.free_space
                        [FragmentationStats::get_histogram_bucket_for_size(size)] += 1;
                }
                previous_allocation_end = r.end.min(device_size).max(previous_allocation_end);
            }

            let entry = observed_owner_allocated_bytes.entry(owner_object_id).or_insert(0);
            *entry = entry.saturating_add(r.end - r.start);
            if !store_object_ids.contains(&owner_object_id) {
                if filesystem.object_manager().store(owner_object_id).is_none() {
                    self.error(FsckError::AllocationForNonexistentOwner(allocation.into()))?;
                }
                stored_allocations.advance().await?;
                continue;
            }
            // Cross-reference allocations against the ones we observed.
            match observed_allocations.get() {
                None => extra_allocations.push(allocation.into()),
                Some(observed_allocation) => {
                    if allocation.key.device_range.end <= observed_allocation.key.device_range.start
                    {
                        extra_allocations.push(allocation.into());
                        stored_allocations.advance().await?;
                        continue;
                    }
                    if observed_allocation.key.device_range.end <= allocation.key.device_range.start
                    {
                        self.error(FsckError::MissingAllocation(observed_allocation.into()))?;
                        observed_allocations.advance().await?;
                        continue;
                    }
                    // We can only reconstruct the key/value fields of Item.
                    if allocation.key != observed_allocation.key
                        || allocation.value != observed_allocation.value
                    {
                        self.error(FsckError::AllocationMismatch(
                            observed_allocation.into(),
                            allocation.into(),
                        ))?;
                        stored_allocations.advance().await?;
                        continue;
                    }
                }
            }
            try_join!(stored_allocations.advance(), observed_allocations.advance())?;
        }
        if previous_allocation_end < device_size {
            let size = device_size - previous_allocation_end;
            result.fragmentation.free_space
                [FragmentationStats::get_histogram_bucket_for_size(size)] += 1;
        }
        while let Some(allocation) = observed_allocations.get() {
            self.error(FsckError::MissingAllocation(allocation.into()))?;
            observed_allocations.advance().await?;
            continue;
        }
        let expected_allocated_bytes =
            observed_owner_allocated_bytes.values().copied().fold(0u64, u64::saturating_add);
        self.verbose(format!(
            "Found {} bytes allocated (expected {} bytes). Total device size is {} bytes.",
            allocator.get_allocated_bytes(),
            expected_allocated_bytes,
            device_size,
        ));
        if !extra_allocations.is_empty() {
            self.error(FsckError::ExtraAllocations(extra_allocations))?;
        }
        // NB: If the allocator returns a value of 0 for a store, it just means the store has no
        // data that it owns.  Fsck wouldn't have observed any allocations for these, so filter them
        // out.
        let owner_allocated_bytes = allocator
            .get_owner_allocated_bytes()
            .into_iter()
            .filter(|(_, v)| *v > 0)
            .collect::<BTreeMap<_, _>>();
        if expected_allocated_bytes != allocator.get_allocated_bytes()
            || observed_owner_allocated_bytes.len() != owner_allocated_bytes.len()
            || zip(observed_owner_allocated_bytes.iter(), owner_allocated_bytes.iter())
                .filter(|((k1, v1), (k2, v2))| (*k1, *v1) != (*k2, *v2))
                .count()
                != 0
        {
            self.error(FsckError::AllocatedBytesMismatch(
                observed_owner_allocated_bytes.iter().map(|(k, v)| (*k, *v)).collect(),
                owner_allocated_bytes.iter().map(|(k, v)| (*k, *v)).collect(),
            ))?;
        }
        for (k, v) in allocator.owner_byte_limits() {
            if !owner_allocated_bytes.contains_key(&k) {
                self.warning(FsckWarning::LimitForNonExistentStore(k, v))?;
            }
        }
        Ok(())
    }
}
