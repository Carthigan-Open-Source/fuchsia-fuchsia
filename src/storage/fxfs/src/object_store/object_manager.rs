// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! # Metadata Reservations in Fxfs
//!
//! Fxfs maintains a metadata reservation (`M_total`) in the allocator so that space-freeing
//! operations and journal compactions can proceed even when the filesystem has zero free space:
//! - **Funded transactions**: Normal transactions reserve metadata space from the allocator up
//!   front (`4x` their journal byte size) and transfer that reservation into `M_total` on commit.
//! - **Borrowing transactions**: Operations that free space (such as unlinking files, purging
//!   graveyard tombstones, or trimming extents) must succeed even when the disk is full, so they
//!   borrow from `M_total` (`Borrowed`) instead of reserving
//!   from the allocator.
//! - **Minor vs. Major Compaction**: Flushing an object store normally performs a *minor
//!   compaction*, writing recent journal mutations (including deletion tombstones) into a new small
//!   layer file stacked on top of existing immutable layers. Minor compactions *consume* blocks
//!   from `M_total` to write the new layer file and do not free older layers. Borrowed metadata
//!   space is only reclaimed when a store performs a *major compaction*, which merges all layers
//!   into a single base layer, drops all tombstones, and deletes the old layer files. To prevent
//!   repeated minor compactions from draining `M_total`, Fxfs forces a major compaction once
//!   borrowed space reaches `50%` of the available borrowing headroom.
//!
//! ## Why Per-Store Borrowing Tracking Is Required (and the Locked-Store Problem)
//!
//! Encrypted volumes can be locked (`ObjectStore::lock`), dropping their decryption keys from
//! memory. If a locked store has unflushed journal mutations when the journal compacts,
//! `ObjectStore::flush_locked` appends them to a sidecar `encrypted_mutations` file in
//! `root_store`; critically, a locked store cannot decrypt and merge its layers to perform a major
//! compaction until it is unlocked again.
//!
//! If borrowed space and major-compaction thresholds were tracked as a single global scalar across
//! the entire filesystem (`borrowed = R_total - M_total >= R_total / 2`, as Fxfs did prior to V61),
//! a locked store could tie up the filesystem's metadata space in two ways:
//! 1. **Consuming other stores' headroom before locking**: Because a global `R_total / 2` threshold
//!    includes `journal::RESERVED_SPACE` plus `1.5 * L` for `root_store`, the `allocator`, and
//!    *all* child volumes, a single volume `S_locked` could perform many borrowing deletions and
//!    minor compactions while unlocked without ever crossing global `R_total / 2`, borrowing far
//!    more than its own `0.5 * L` headroom and eating into the reservations of other volumes and
//!    `root_store`. If `S_locked` was then locked, all of that borrowed space remained frozen in
//!    its unmerged layers while locked.
//! 2. **Starving other stores and forcing endless major compactions**: With `S_locked` tying up
//!    most of global `R_total / 2`, any small borrow by an active unlocked store `S_active` or
//!    `root_store` pushed global `borrowed` past `R_total / 2`. Every subsequent journal flush then
//!    forced a major compaction on *every* unlocked store (`S_active` and `root_store`) even when
//!    they had no tombstones to reclaim, while `S_locked` (the store actually holding the debt) was
//!    locked and skipped (or worse, exhausted `M_total` altogether).
//!
//! Assigning each tree `S` its own borrowing headroom `h_S` and borrowed counter `B_S` prevents
//! both failure modes:
//! - While `S_locked` is unlocked, it is forced to major-compact as soon as its own borrowing
//!   reaches `B_S > h_S / 2` (resetting `B_S = 0` and freeing its tombstone layers), regardless
//!   of how large other stores are. When `S_locked` is locked, the uncompacted debt it can hold is
//!   strictly bounded by its own `h_S` (which `S_locked` itself funded when its layers were
//!   created) and can never dip into other trees' headroom or `req_sys`.
//! - While `S_locked` is locked, each unlocked tree `S_active` (including `root_store` and the
//!   allocator) is evaluated solely against its own `B_{S_active} > h_{S_active} / 2`, and
//!   `S_locked` is ignored by compactions until unlocked.
//!
//! ## Reservation Model
//!
//! Each LSM tree (the allocator, the root store, and each child volume) with total layer size `L`
//! has a target reservation budget of `1.5 * L`, which decomposes into:
//! - **Compaction scratch space (`1.0 * L`)**: Worst-case temporary space needed to write a new
//!   compacted layer file before tombstoning the old layer files. Because only one tree is
//!   compacted at a time, this scratch space is shared across all trees (`max(L)` across all
//!   trees).
//! - **Borrowing and system headroom (`0.5 * L`)**: Space that can be borrowed across compactions
//!   (e.g. unmerged minor layers of deletion tombstones, or `encrypted_mutations` in a locked
//!   volume) before a major compaction is required to reclaim it.
//!
//! To isolate borrowing between trees while sharing compaction scratch space, `ObjectManager`
//! computes required reservations as:
//!
//! 1. **System Requirement (`req_sys`)**: Covers shared compaction scratch space across all trees
//!    (`max(L)`), unflushed journal usage (`4 * J_total`), and `journal::reserved_space`.
//! 2. **Per-Tree Headroom (`0.5 * L_S`)**: For `root_store`, the allocator, and each child volume
//!    `S`. Every tree sets aside `1/8 * L_S` of it for the `root_store` and allocator records of its
//!    own layer files. The rest is the tree's borrowing headroom `h_S = 3/8 * L_S`.
//! 3. **Total Required Reservation (`R_total`)**: `req_sys + sum(0.5 * L_S)`.
//!
//! Rather than partitioning the physical reservation `M_total` (`metadata_reservation.amount()`)
//! into per-store balances (which would require scaling per-store balances down whenever `M_total`
//! has a shortfall and could cause repeated major compactions on subsequent transactions),
//! `ObjectManager` tracks:
//! - **`M_total`**: The total physical bytes currently held in `metadata_reservation`.
//! - **`tree_borrowed[S]`**: The metadata space borrowed by each persistent-layer tree `S`'s
//!   flushed non-base layers (or `encrypted_mutations`), while `journal_checkpoints[S]` tracks
//!   unflushed journal borrowing before (`Old`) and after (`Current`) `BeginFlush`. Tree `S`'s
//!   total borrowed space is `B_S = tree_borrowed[S] + 4 * journal_checkpoints[S].borrowed_usage()`.
//!
//! ## Accounting Lifecycle
//!
//! - **Transaction Commit**: Non-borrowing transactions (`New` / `Hold`) transfer `4 * txn_size`
//!   into `M_total` and record `usage` in `journal_checkpoints[S]`. Borrowing transactions
//!   (`Borrowed`) transfer nothing into `M_total` and record both `usage` and
//!   `borrowed_usage` in `journal_checkpoints[S]` for each mutated tree `S`.
//! - **Tree Compaction (`BeginFlush` & `EndFlush`)**: When `BeginFlush` is applied to tree
//!   `S`, `journal_checkpoints[S]` moves `Current` into `Old` so any concurrent transactions
//!   between `BeginFlush` and `EndFlush` accumulate into a fresh `Current` span. At
//!   `EndFlush(borrowed)`, `Old` is removed (leaving only any post-`BeginFlush` borrowing in
//!   `Current`) and `tree_borrowed[S]` is set to `borrowed` (`0` for a full compaction, or the
//!   updated flushed layer borrowing computed by `tree_borrowed_for_flush` for a minor or locked
//!   flush).
//! - **Major Compaction**: Each persistent-layer tree `S` (`root_store`, the allocator, and each
//!   child store) independently forces a major compaction when its borrowed space exceeds half of
//!   its layer borrowing headroom (`B_S > h_S / 2`) and the tree can be compacted (`needs_flush(S)`
//!   or `layers.len() > 1`). Because a full compaction of `S` unconditionally resets
//!   `tree_borrowed[S] = 0` and drops `Checkpoints::Old` even when `M_total < R_total`, a single
//!   subsequent transaction on `S` will not trigger another major compaction.
//!
//! ## Journal Replay and Software Upgrades
//!
//! The target reservation formulas (such as `journal::reserved_space` or the layer/journal
//! multipliers) can change between software versions, and during journal replay the full set of
//! child volumes and their layer sizes are not yet known. If the super-block only recorded global
//! borrowed space `B` and computed the mount-time reservation as `R_total - B`, any software update
//! that increased `R_total` would try to reserve *more* space from the allocator at mount time than
//! was actually set aside before the unmount or crash, which could fail with `NoSpace` on a nearly
//! full filesystem.
//!
//! Instead, `SuperBlockHeader::reserved_metadata_space` records `M_total` at key `0` and each tree's
//! flushed layer borrowing `tree_borrowed[S]` at key `S` as of
//! `super_block_journal_file_offset`, and the journal distinguishes non-borrowing (`Commit`) from
//! borrowing (`CommitBorrowed(u64)`) transactions:
//!
//! 1. **Seeding from the Super-Block**: `init_replay_metadata_reservation` seeds `M_total` from key
//!    `0` and `tree_borrowed[S]` from each `store_id != 0`.
//! 2. **Replaying Journal Transactions (`replay_mutations`)**:
//!    - All mutations in `transactions` (which `Journal::read_transactions` already filtered to
//!      those unflushed as of `super_block.journal_file_offsets`) run through
//!      `Inner::apply_mutation` and `record_journal_usage`, taking `journal_checkpoints` and
//!      `tree_borrowed` through the same `BeginFlush` -> `Old` -> `EndFlush(borrowed)` state
//!      transitions as live mode.
//!    - For transactions after `super_block_journal_file_offset`:
//!      - `Commit` (non-borrowing): Adds `4 * txn_size` to `M_total`.
//!      - `CommitBorrowed(reserved)` (borrowing): Updates `M_total` to `reserved` (the
//!        post-`apply_transaction` `metadata_reservation.amount()` recorded in live mode).
//! 3. **Reconciling with Current Software Requirements (`on_replay_complete` /
//!    `init_metadata_reservation`)**: Once replay completes and all child volumes are opened,
//!    `on_replay_complete` reconciles the replayed reservation state in memory (migrating `< V61`
//!    super-blocks and pruning removed stores from `tree_borrowed`), while
//!    `total_tree_borrowed` clamps each `tree_borrowed[S]` to `h_S` on read. When formatting or
//!    mounting writable, `init_metadata_reservation` then reserves `min(M_total, R_total)` from
//!    the allocator:
//!    - **If required reservations increased** (`M_total < R_total`): Only `M_total` is reserved
//!      from the allocator at mount time, never asking for extra space.
//!    - **If required reservations decreased** (`M_total > R_total`): The reservation is capped
//!      at `R_total`, leaving the excess unreserved in the allocator.
//!    - **Legacy (< V61) migration**: Pre-V61 super-blocks only recorded global borrowed space `B`
//!      computed against the legacy required reservation (`legacy_required = max(1.5 * L_i) + 4 *
//!      J_total + reserved_space`), so `M_total = min(legacy_required - B, R_total)` is reserved
//!      and any non-journal deficit is distributed proportionally across each tree's layer
//!      headroom to seed `tree_borrowed[S]`.

use crate::errors::FxfsError;
use crate::filesystem::{ApplyContext, ApplyMode, FlushReason, ForceMajor, JournalingObject};
use crate::log::*;
use crate::metrics;
use crate::object_handle::{INVALID_OBJECT_ID, ReadObjectHandle};
use crate::object_store::allocator::{Allocator, Reservation};
use crate::object_store::directory::Directory;
use crate::object_store::journal::{self, BorrowedMetadata, JournalCheckpoint};
use crate::object_store::transaction::{
    AssocObj, AssociatedObject, MetadataReservation, Mutation, ObjectMutationIterator, Transaction,
    TxnMutation,
};
use crate::object_store::tree_cache::TreeCache;
use crate::object_store::volume::{VOLUMES_DIRECTORY, list_volumes};
use crate::object_store::{ObjectDescriptor, ObjectStore};
use crate::round::round_div;
use crate::serialized_types::{LATEST_VERSION, Version};
use anyhow::{Context, Error, anyhow, bail, ensure};
use fuchsia_inspect::{Property as _, UintProperty};
use fuchsia_sync::RwLock;
use futures::FutureExt as _;
use rustc_hash::FxHashMap as HashMap;
use std::cmp::Reverse;
use std::collections::hash_map::Entry;
use std::num::Saturating;
use std::sync::{Arc, OnceLock};

// Data written to the journal eventually needs to be flushed somewhere (typically into layer
// files).  Here we conservatively assume that could take up to four times as much space as it does
// in the journal.  In the layer file, it'll take up at least as much, but we must reserve the same
// again that so that there's enough space for compactions, and then we need some spare for
// overheads.
//
// TODO(https://fxbug.dev/294075733): We should come up with a better way of determining what the
// multiplier should be here.  2x was too low, as it didn't cover any space for metadata.  4x might
// be too much.
pub const fn reserved_space_from_journal_usage(journal_usage: u64) -> u64 {
    journal_usage.saturating_mul(4)
}

/// Tracks the metadata reservation state during journal replay before `init_metadata_reservation`
/// initializes the live `Reservation`.
#[derive(Clone, Copy, Debug)]
pub enum ReplayMetadataReservation {
    /// Legacy super-blocks (< V61) track borrowed space.
    Borrowed(u64),

    /// V61+ super-blocks (and newly formatted filesystems, initialized to `u64::MAX`) track the
    /// actual reserved metadata space.
    Reserved(u64),
}

/// ObjectManager is a global loading cache for object stores and other special objects.
pub struct ObjectManager {
    inner: RwLock<Inner>,
    metadata_reservation: OnceLock<Reservation>,
    volume_directory: OnceLock<Directory<ObjectStore>>,
    on_new_store: Option<Box<dyn Fn(&ObjectStore) + Send + Sync>>,
}

// Tracks the earliest unflushed journal checkpoint for an object alongside the journal bytes
// written for that object since the checkpoint.
#[derive(Clone, Debug)]
struct CheckpointUsage {
    checkpoint: JournalCheckpoint,

    // Total journal bytes (excluding `BeginFlush`/`EndFlush`/`DeleteVolume`) written for this
    // object in this checkpoint span.
    usage: u64,

    // Subset of `usage` written by transactions that borrowed metadata space (`CommitBorrowed` /
    // `LegacyUpdateBorrowed`).
    borrowed_usage: u64,
}

impl CheckpointUsage {
    fn new(checkpoint: JournalCheckpoint) -> Self {
        Self { checkpoint, usage: 0, borrowed_usage: 0 }
    }
}

// Whilst we are flushing we need to keep track of the old checkpoint that we are hoping to flush,
// and a new one that should apply if we successfully finish the flush.
#[derive(Debug)]
enum Checkpoints {
    Current(CheckpointUsage),
    Old(CheckpointUsage),
    Both(/* old: */ CheckpointUsage, /* current: */ CheckpointUsage),
}

impl Checkpoints {
    // Returns the earliest checkpoint (which will always be the old one if present).
    fn earliest(&self) -> &JournalCheckpoint {
        match self {
            Checkpoints::Old(x) | Checkpoints::Both(x, _) | Checkpoints::Current(x) => {
                &x.checkpoint
            }
        }
    }

    // Returns the total unflushed journal bytes for this object across both `Old` and `Current`
    // checkpoint spans.
    #[cfg(test)]
    fn usage(&self) -> u64 {
        match self {
            Checkpoints::Current(x) | Checkpoints::Old(x) => {
                debug_assert!(x.borrowed_usage <= x.usage);
                x.usage
            }
            Checkpoints::Both(x, y) => {
                debug_assert!(x.borrowed_usage <= x.usage);
                debug_assert!(y.borrowed_usage <= y.usage);
                x.usage.saturating_add(y.usage)
            }
        }
    }

    // Returns the unflushed journal bytes from borrowing transactions for this object.
    fn borrowed_usage(&self) -> u64 {
        match self {
            Checkpoints::Current(x) | Checkpoints::Old(x) => {
                debug_assert!(x.borrowed_usage <= x.usage);
                x.borrowed_usage
            }
            Checkpoints::Both(x, y) => {
                debug_assert!(x.borrowed_usage <= x.usage);
                debug_assert!(y.borrowed_usage <= y.usage);
                x.borrowed_usage.saturating_add(y.borrowed_usage)
            }
        }
    }

    // Adds `amount` of journal bytes to the active (`Current`) checkpoint span.
    fn add_usage(&mut self, amount: u64, is_borrowed: bool) {
        match self {
            Checkpoints::Current(x) | Checkpoints::Both(_, x) => {
                x.usage = x.usage.saturating_add(amount);
                if is_borrowed {
                    x.borrowed_usage = x.borrowed_usage.saturating_add(amount);
                }
                debug_assert!(x.borrowed_usage <= x.usage);
            }

            // Any non-flush mutation applied while in `Checkpoints::Old` transitions the state to
            // `Checkpoints::Both` in `ObjectManager::apply_mutation` before `add_usage` is called,
            // and flush mutations (`BeginFlush`/`EndFlush`) are excluded by
            // `Mutation::counts_towards_object_journal_usage`.
            Checkpoints::Old(_) => unreachable!(),
        }
    }
}

// We currently maintain strong references to all stores that have been opened, but there's no
// currently no mechanism for releasing stores that aren't being used.
struct Inner {
    stores: HashMap<u64, Arc<ObjectStore>>,
    root_parent_store_object_id: u64,
    root_store_object_id: u64,
    allocator_object_id: u64,
    allocator: Option<Arc<Allocator>>,

    // Records dependencies on the journal for objects i.e. an entry for object ID 1, would mean it
    // has a dependency on journal records from that offset.
    journal_checkpoints: HashMap<u64, Checkpoints>,

    // Mappings from object-id to total tree layer size (including any encrypted mutations
    // estimate).
    layer_sizes: HashMap<u64, u64>,

    // Mappings from persistent-layer object-id (all stores except `root_parent_store`, plus the
    // allocator) to the metadata space borrowed by that object's flushed non-base layers (or
    // `encrypted_mutations`).
    tree_borrowed: HashMap<u64, u64>,

    // The last journal end offset for a transaction that has been applied.  This is not necessarily
    // the same as the start offset for the next transaction because of padding.
    last_end_offset: u64,

    // Tracks metadata reservation state during journal replay (and for read-only mounts).
    replay_metadata_reservation: ReplayMetadataReservation,

    // The maximum transaction size that has been encountered so far.
    max_transaction_size: (u64, UintProperty),

    // See the comment for reclaim_size in JournalOptions.
    journal_reclaim_size: u64,

    // Additional per-compaction-window journal bytes reserved for subsystems that bypass
    // `check_journal_space()` (doubled internally by `journal::reserved_space_with_extra`).
    extra_journal_bytes: u64,
}

impl Inner {
    // Returns the temporary scratch space needed to write out a new compacted layer file before
    // the old layers can be freed.
    fn tree_scratch(layer_size: u64) -> u64 {
        layer_size
    }

    // Returns the headroom above `layer_size` reserved for a tree to cover metadata growth between
    // major compactions.
    fn tree_headroom(layer_size: u64) -> u64 {
        layer_size / 2
    }

    // Returns the part of a tree's headroom that it can borrow against between major compactions.
    // The rest (`layer_size / 8`) is set aside for the `root_store` and allocator records of the
    // tree's own layer files.
    fn borrowing_headroom(layer_size: u64) -> u64 {
        (layer_size / 8) * 3
    }

    // Returns the total reservation for a tree with `layer_size`.
    fn tree_reservation(layer_size: u64) -> u64 {
        Self::tree_scratch(layer_size).saturating_add(Self::tree_headroom(layer_size))
    }

    fn is_system_store(&self, store_id: u64) -> bool {
        store_id == self.root_store_object_id || store_id == self.root_parent_store_object_id
    }

    fn earliest_journal_offset(&self) -> Option<u64> {
        self.journal_checkpoints.values().map(|c| c.earliest().file_offset).min()
    }

    // Because only one tree is compacted at a time, a single scratch allocation equal to the
    // largest tree suffices for any compaction across the filesystem.
    fn max_tree_scratch(&self) -> u64 {
        self.layer_sizes.values().copied().map(Self::tree_scratch).max().unwrap_or(0)
    }

    // Returns the byte span of the journal that still contains unflushed mutations for any object.
    fn total_journal_usage(&self) -> u64 {
        self.earliest_journal_offset().map_or(0, |o| self.last_end_offset.saturating_sub(o))
    }

    // Returns the required reservation for `store_id`.
    #[cfg(test)]
    fn required_store_reservation(&self, store_id: u64) -> u64 {
        let layer_size = self.layer_sizes.get(&store_id).copied().unwrap_or(0);
        let journal_usage = self.journal_checkpoints.get(&store_id).map_or(0, |c| c.usage());
        Self::borrowing_headroom(layer_size)
            .saturating_add(reserved_space_from_journal_usage(journal_usage))
    }

    // Returns the total metadata space (`B_S`) currently borrowed by `store_id` across its flushed
    // non-base layers (`tree_borrowed`, clamped to its borrowing headroom) and its unflushed
    // journal checkpoints.
    fn total_tree_borrowed(&self, store_id: u64) -> u64 {
        let layer_size = self.layer_sizes.get(&store_id).copied().unwrap_or(0);
        let max_layer_borrowed = Self::borrowing_headroom(layer_size);
        let layer_borrowed = std::cmp::min(
            self.tree_borrowed.get(&store_id).copied().unwrap_or(0),
            max_layer_borrowed,
        );
        let journal_borrowed = reserved_space_from_journal_usage(
            self.journal_checkpoints.get(&store_id).map_or(0, |c| c.borrowed_usage()),
        );
        layer_borrowed.saturating_add(journal_borrowed)
    }

    // Removes `tree_borrowed` entries for trees that no longer exist.
    fn prune_tree_borrowed(&mut self) {
        self.tree_borrowed.retain(|&id, _| {
            id != self.root_parent_store_object_id
                && (self.stores.contains_key(&id) || id == self.allocator_object_id)
        });
    }

    // Returns the total required size of the metadata reservation assuming that no space has been
    // borrowed.
    fn required_reservation(&self) -> u64 {
        let tree_headroom = self
            .layer_sizes
            .values()
            .copied()
            .map(Self::tree_headroom)
            .fold(0, u64::saturating_add);
        self.max_tree_scratch()
            .saturating_add(journal::reserved_space_with_extra(
                self.journal_reclaim_size,
                self.extra_journal_bytes,
            ))
            .saturating_add(tree_headroom)
            .saturating_add(reserved_space_from_journal_usage(self.total_journal_usage()))
    }

    // Returns the total borrowed metadata space, using the live reservation if initialized or
    // `replay_metadata_reservation` during journal replay / read-only mounts.
    fn borrowed_metadata_space(&self, required: u64, metadata_reservation: Option<u64>) -> u64 {
        if let Some(reserved) = metadata_reservation {
            required.saturating_sub(reserved)
        } else {
            match self.replay_metadata_reservation {
                ReplayMetadataReservation::Borrowed(borrowed) => borrowed,
                ReplayMetadataReservation::Reserved(reserved) => required.saturating_sub(reserved),
            }
        }
    }

    // Updates per-store journal checkpoint usage.
    fn record_journal_usage(&mut self, object_usages: &[(u64, u64)], is_borrowed: bool) {
        for &(object_id, bytes) in object_usages {
            if let Some(checkpoint) = self.journal_checkpoints.get_mut(&object_id) {
                checkpoint.add_usage(bytes, is_borrowed);
            }
        }
    }

    // Returns true if `object_id` has unflushed journal mutations or pending remote transactions
    // that can be flushed now.
    fn store_needs_flush(&self, object_id: u64) -> bool {
        self.journal_checkpoints.contains_key(&object_id)
            || self
                .stores
                .get(&object_id)
                .is_some_and(|s| s.can_flush_unlocked() && s.has_pending_remote_transactions())
    }

    // Returns true if `object_id` has unflushed journal mutations, pending remote transactions, or
    // multiple immutable layers that can be merged by a major compaction.
    fn can_compact(&self, object_id: u64) -> bool {
        self.store_needs_flush(object_id)
            || (object_id == self.allocator_object_id
                && self.allocator.as_ref().is_some_and(|a| a.tree().immutable_layer_count() > 1))
            || self
                .stores
                .get(&object_id)
                .is_some_and(|s| s.can_flush_unlocked() && s.tree().immutable_layer_count() > 1)
    }

    // Determines whether `object_id` should be forced to perform a major compaction during a
    // journal flush.
    fn should_force_major_compaction(&self, object_id: u64) -> ForceMajor {
        // Force a major compaction of `object_id` when its borrowed space `B_S` exceeds half of its
        // borrowing headroom. Excluding journal usage ensures that unflushed journal writes do not
        // inflate the threshold and allow `B_S` to exceed the tree's borrowing headroom.
        let layer_size = self.layer_sizes.get(&object_id).copied().unwrap_or(0);
        let headroom = Self::borrowing_headroom(layer_size);
        if self.total_tree_borrowed(object_id) > headroom / 2 && self.can_compact(object_id) {
            ForceMajor::True
        } else {
            ForceMajor::False
        }
    }

    fn journaling_object(&self, object_id: u64) -> Option<Arc<dyn JournalingObject>> {
        if object_id == self.allocator_object_id {
            Some(self.allocator.clone().unwrap() as Arc<dyn JournalingObject>)
        } else {
            self.stores.get(&object_id).map(|x| x.clone() as Arc<dyn JournalingObject>)
        }
    }

    // Removes the pre-`BeginFlush` (`Old`) checkpoint span for `object_id`.
    fn end_flush_checkpoints(&mut self, object_id: u64) {
        if let Entry::Occupied(mut o) = self.journal_checkpoints.entry(object_id) {
            match o.get_mut() {
                Checkpoints::Old(_) => {
                    o.remove();
                }
                Checkpoints::Both(_, current) => {
                    *o.get_mut() = Checkpoints::Current(current.clone());
                }
                Checkpoints::Current(_) => {}
            }
        }
    }

    // Updates `ObjectManager`'s checkpoint and reservation state for `mutation`. Returns `Ok(false)`
    // if the mutation is `DeleteVolume` (which is handled entirely by `ObjectManager`).
    fn apply_mutation(
        &mut self,
        object_id: u64,
        mutation: &Mutation,
        context: &ApplyContext<'_, '_>,
    ) -> Result<bool, Error> {
        match mutation {
            Mutation::BeginFlush => {
                if let Some(entry) = self.journal_checkpoints.get_mut(&object_id) {
                    match entry {
                        Checkpoints::Current(x) => {
                            *entry = Checkpoints::Old(x.clone());
                        }

                        // If a previous flush failed or was aborted before `EndFlush`, merge the
                        // two checkpoint spans into `Old`.
                        Checkpoints::Both(x, y) => {
                            *entry = Checkpoints::Old(CheckpointUsage {
                                checkpoint: x.checkpoint.clone(),
                                usage: x.usage.saturating_add(y.usage),
                                borrowed_usage: x.borrowed_usage.saturating_add(y.borrowed_usage),
                            });
                        }
                        Checkpoints::Old(_) => {}
                    }
                }
            }
            Mutation::EndFlush(borrowed) => {
                self.end_flush_checkpoints(object_id);
                // During journal replay, `tree_borrowed` is seeded from the super-block at
                // `super_block_journal_file_offset` (stored in `self.last_end_offset`), so any
                // `EndFlush` prior to `self.last_end_offset` is already reflected in
                // `tree_borrowed`.
                if context.checkpoint.file_offset >= self.last_end_offset {
                    self.tree_borrowed.insert(object_id, *borrowed);
                }
            }
            Mutation::DeleteVolume => {
                ensure!(
                    object_id != INVALID_OBJECT_ID
                        && !self.is_system_store(object_id)
                        && object_id != self.allocator_object_id,
                    anyhow!(FxfsError::Inconsistent)
                        .context(format!("Invalid object_id {object_id} for DeleteVolume"))
                );
                if let Some(store) = self.stores.remove(&object_id) {
                    store.mark_deleted();
                }
                self.layer_sizes.remove(&object_id);
                self.tree_borrowed.remove(&object_id);
                self.journal_checkpoints.remove(&object_id);
                return Ok(false);
            }
            _ => {
                if object_id != self.root_parent_store_object_id {
                    self.journal_checkpoints
                        .entry(object_id)
                        .and_modify(|entry| {
                            if let Checkpoints::Old(x) = entry {
                                *entry = Checkpoints::Both(
                                    x.clone(),
                                    CheckpointUsage::new(context.checkpoint.clone()),
                                );
                            }
                        })
                        .or_insert_with(|| {
                            Checkpoints::Current(CheckpointUsage::new(context.checkpoint.clone()))
                        });
                }
            }
        }
        Ok(true)
    }
}

impl ObjectManager {
    pub fn new(
        on_new_store: Option<Box<dyn Fn(&ObjectStore) + Send + Sync>>,
        journal_reclaim_size: u64,
    ) -> ObjectManager {
        ObjectManager {
            inner: RwLock::new(Inner {
                stores: HashMap::default(),
                root_parent_store_object_id: INVALID_OBJECT_ID,
                root_store_object_id: INVALID_OBJECT_ID,
                allocator_object_id: INVALID_OBJECT_ID,
                allocator: None,
                journal_checkpoints: HashMap::default(),
                layer_sizes: HashMap::default(),
                tree_borrowed: HashMap::default(),
                last_end_offset: 0,
                replay_metadata_reservation: ReplayMetadataReservation::Reserved(u64::MAX),
                max_transaction_size: (0, metrics::detail().create_uint("max_transaction_size", 0)),
                journal_reclaim_size,
                extra_journal_bytes: 0,
            }),
            metadata_reservation: OnceLock::new(),
            volume_directory: OnceLock::new(),
            on_new_store,
        }
    }

    pub fn required_reservation(&self) -> u64 {
        self.inner.read().required_reservation()
    }

    /// Returns the total reservation for a tree with `layer_size`.
    pub fn tree_reservation(layer_size: u64) -> u64 {
        Inner::tree_reservation(layer_size)
    }

    pub fn root_parent_store_object_id(&self) -> u64 {
        self.inner.read().root_parent_store_object_id
    }

    /// Returns the root parent store.
    ///
    /// # Panics
    ///
    /// Panics if called before `set_root_parent_store`.
    pub fn root_parent_store(&self) -> Arc<ObjectStore> {
        let inner = self.inner.read();
        // This won't panic once `set_root_parent_store` has been called because neither
        // `Inner::apply_mutation` (`Mutation::DeleteVolume`) nor `forget_store` allows removing a
        // system store from `inner.stores`.
        inner.stores.get(&inner.root_parent_store_object_id).unwrap().clone()
    }

    pub fn set_root_parent_store(&self, store: Arc<ObjectStore>) {
        if let Some(on_new_store) = &self.on_new_store {
            on_new_store(&store);
        }
        let mut inner = self.inner.write();
        let store_id = store.store_object_id();
        inner.stores.insert(store_id, store);
        inner.root_parent_store_object_id = store_id;
    }

    pub fn root_store_object_id(&self) -> u64 {
        self.inner.read().root_store_object_id
    }

    /// Returns the root store.
    ///
    /// # Panics
    ///
    /// Panics if called before `set_root_store`.
    pub fn root_store(&self) -> Arc<ObjectStore> {
        let inner = self.inner.read();
        // This won't panic once `set_root_store` has been called because neither
        // `Inner::apply_mutation` (`Mutation::DeleteVolume`) nor `forget_store` allows removing a
        // system store from `inner.stores`.
        inner.stores.get(&inner.root_store_object_id).unwrap().clone()
    }

    pub fn set_root_store(&self, store: Arc<ObjectStore>) {
        if let Some(on_new_store) = &self.on_new_store {
            on_new_store(&store);
        }
        let mut inner = self.inner.write();
        let store_id = store.store_object_id();
        inner.stores.insert(store_id, store);
        inner.root_store_object_id = store_id;
        inner.tree_borrowed.entry(store_id).or_default();
    }

    /// Returns true if `store_id` is a system store (`root_store` or `root_parent_store`).
    pub fn is_system_store(&self, store_id: u64) -> bool {
        self.inner.read().is_system_store(store_id)
    }

    /// Returns the store which might or might not be locked.
    pub fn store(&self, store_object_id: u64) -> Option<Arc<ObjectStore>> {
        self.inner.read().stores.get(&store_object_id).cloned()
    }

    /// Returns the total bytes written to the LSM trees in the allocator and all object stores
    /// during compaction operations.
    pub fn compaction_bytes_written(&self) -> u64 {
        let inner = self.inner.read();
        let mut total = 0;
        if let Some(allocator) = &inner.allocator {
            total += allocator.tree().compaction_bytes_written();
        }
        for store in inner.stores.values() {
            total += store.tree().compaction_bytes_written();
        }
        total
    }

    /// This is not thread-safe: it assumes that a store won't be forgotten whilst the loop is
    /// running.  This is to be used after replaying the journal.
    pub async fn on_replay_complete(&self) -> Result<(), Error> {
        let root_store = self.root_store();

        let root_directory = Directory::open(&root_store, root_store.root_directory_object_id())
            .await
            .context("Unable to open root volume directory")?;

        match root_directory.lookup(VOLUMES_DIRECTORY).await? {
            None => bail!("Root directory not found"),
            Some((object_id, ObjectDescriptor::Directory, _)) => {
                let volume_directory = Directory::open(&root_store, object_id)
                    .await
                    .context("Unable to open volumes directory")?;
                self.volume_directory.set(volume_directory).unwrap();
            }
            _ => {
                bail!(
                    anyhow!(FxfsError::Inconsistent)
                        .context("Unexpected type for volumes directory")
                )
            }
        }

        let object_ids = list_volumes(self.volume_directory.get().unwrap())
            .await
            .context("Failed to list volumes")?;

        for store_id in object_ids {
            self.open_store(&root_store, store_id).await?;
        }

        let legacy_required = if matches!(
            self.inner.read().replay_metadata_reservation,
            ReplayMetadataReservation::Borrowed(_)
        ) {
            Some(self.legacy_required_reservation().await?)
        } else {
            None
        };
        let mut inner = self.inner.write();
        match inner.replay_metadata_reservation {
            // When migrating from a `< V61` super-block, only a single global `borrowed` scalar is
            // known, which was computed against `legacy_required_reservation()`. Recover
            // `M_total = min(legacy_required - legacy_borrowed, required)`, subtract any unflushed
            // journal borrowing already tracked in `journal_checkpoints`, and distribute the
            // remaining non-journal deficit proportionally across each tree's layer headroom
            // using u128 arithmetic to avoid overflow.
            ReplayMetadataReservation::Borrowed(legacy_borrowed) => {
                let legacy_required = legacy_required.unwrap();
                ensure!(legacy_required >= legacy_borrowed, FxfsError::Inconsistent);
                let required = inner.required_reservation();
                let amount = std::cmp::min(legacy_required - legacy_borrowed, required);
                let borrowed = required - amount;
                let max_scratch = inner.max_tree_scratch();
                let total_journal_space =
                    reserved_space_from_journal_usage(inner.total_journal_usage());
                let flushed_headroom =
                    required.saturating_sub(max_scratch.saturating_add(total_journal_space));
                let total_unflushed_borrowed: u64 = inner
                    .journal_checkpoints
                    .values()
                    .map(|c| reserved_space_from_journal_usage(c.borrowed_usage()))
                    .fold(0u64, u64::saturating_add);
                let flushed_borrowed = borrowed.saturating_sub(total_unflushed_borrowed);
                inner.tree_borrowed.clear();
                let mut store_ids: Vec<u64> = inner.stores.keys().copied().collect();
                store_ids.push(inner.allocator_object_id);
                for id in store_ids {
                    let layer_size = inner.layer_sizes.get(&id).copied().unwrap_or(0);
                    let h_s = Inner::borrowing_headroom(layer_size);
                    let layer_borrowed = if flushed_headroom > 0 {
                        std::cmp::min(
                            h_s,
                            ((h_s as u128 * flushed_borrowed as u128) / flushed_headroom as u128)
                                as u64,
                        )
                    } else {
                        0
                    };
                    inner.tree_borrowed.insert(id, layer_borrowed);
                }
                inner.prune_tree_borrowed();
                inner.replay_metadata_reservation = ReplayMetadataReservation::Reserved(amount);
            }

            ReplayMetadataReservation::Reserved(_) => {
                for id in [inner.root_store_object_id, inner.allocator_object_id] {
                    inner.tree_borrowed.entry(id).or_default();
                }
                inner.prune_tree_borrowed();
            }
        }

        Ok(())
    }

    pub fn volume_directory(&self) -> &Directory<ObjectStore> {
        self.volume_directory.get().unwrap()
    }

    pub fn set_volume_directory(&self, volume_directory: Directory<ObjectStore>) {
        self.volume_directory.set(volume_directory).unwrap();
    }

    pub fn add_store(&self, store: Arc<ObjectStore>) {
        if let Some(on_new_store) = &self.on_new_store {
            on_new_store(&store);
        }
        let mut inner = self.inner.write();
        let store_object_id = store.store_object_id();
        assert_ne!(store_object_id, inner.root_parent_store_object_id);
        assert_ne!(store_object_id, inner.root_store_object_id);
        assert_ne!(store_object_id, inner.allocator_object_id);
        inner.stores.insert(store_object_id, store);
        inner.tree_borrowed.entry(store_object_id).or_default();
    }

    /// Unregisters a store previously registered with `add_store`.
    ///
    /// # Panics
    ///
    /// Panics if `store_object_id` is a system store or the allocator.
    pub fn forget_store(&self, store_object_id: u64) {
        let mut inner = self.inner.write();
        assert!(!inner.is_system_store(store_object_id));
        assert_ne!(store_object_id, inner.allocator_object_id);
        inner.stores.remove(&store_object_id);
        inner.layer_sizes.remove(&store_object_id);
        inner.tree_borrowed.remove(&store_object_id);
        inner.journal_checkpoints.remove(&store_object_id);
    }

    pub fn set_allocator(&self, allocator: Arc<Allocator>) {
        let mut inner = self.inner.write();
        assert!(!inner.stores.contains_key(&allocator.object_id()));
        inner.allocator_object_id = allocator.object_id();
        inner.tree_borrowed.entry(allocator.object_id()).or_default();
        inner.allocator = Some(allocator);
    }

    pub fn allocator(&self) -> Arc<Allocator> {
        self.inner.read().allocator.clone().unwrap()
    }

    /// Applies `mutation` to `object` with `context`.
    pub fn apply_mutation(
        &self,
        object_id: u64,
        mutation: Mutation,
        context: &ApplyContext<'_, '_>,
        associated_object: AssocObj<'_>,
    ) -> Result<(), Error> {
        debug!(oid = object_id, mutation:?; "applying mutation");
        associated_object.map(|o| o.will_apply_mutation(&mutation, object_id, self));
        let object = {
            let mut inner = self.inner.write();
            if !inner.apply_mutation(object_id, &mutation, context)? {
                return Ok(());
            }
            inner.journaling_object(object_id).unwrap()
        };
        object.apply_mutation(mutation, context, associated_object)
    }

    /// Records the journal usage of replayed mutations for `object_id` in a single transaction.
    pub fn record_replayed_journal_usage(
        &self,
        object_id: u64,
        journal_usage: u64,
        borrowed_metadata: BorrowedMetadata,
    ) {
        let is_borrowed = !matches!(borrowed_metadata, BorrowedMetadata::None);
        self.inner.write().record_journal_usage(&[(object_id, journal_usage)], is_borrowed);
    }

    /// Replays `mutations` for a single transaction.  `journal_offsets` contains the per-object
    /// starting offsets; if the current transaction offset precedes an offset, the mutations for
    /// that object are ignored.  `context` contains the location in the journal file for this
    /// transaction and `end_offset` is the ending journal offset for this transaction.
    pub async fn replay_mutations(
        &self,
        mutations: Vec<(u64, Mutation)>,
        object_journal_usage: &[(u64, u64)],
        journal_offsets: &HashMap<u64, u64>,
        context: &ApplyContext<'_, '_>,
        end_offset: u64,
        borrowed_metadata: BorrowedMetadata,
    ) -> Result<(), Error> {
        debug!(checkpoint = context.checkpoint.file_offset; "REPLAY");
        let allocator_object_id = self.inner.read().allocator_object_id;

        for (object_id, mutation) in mutations {
            // If this transaction precedes the object's last flush (or the volume was later
            // deleted), the object's on-disk layers already reflect it, so only update
            // `ObjectManager`'s checkpoint state without opening or mutating the object itself.
            if let Some(&offset) = journal_offsets.get(&object_id)
                && context.checkpoint.file_offset < offset
            {
                self.inner.write().apply_mutation(object_id, &mutation, context)?;
                continue;
            }

            // If this is the first time we've encountered this store, we'll need to open it.
            if object_id != allocator_object_id {
                self.open_store(&self.root_store(), object_id).await?;
            }

            self.apply_mutation(object_id, mutation, context, AssocObj::None)?;
        }

        let mut inner = self.inner.write();
        let is_borrowed = !matches!(borrowed_metadata, BorrowedMetadata::None);
        inner.record_journal_usage(object_journal_usage, is_borrowed);

        if end_offset > inner.last_end_offset {
            let old_last_end_offset = std::mem::replace(&mut inner.last_end_offset, end_offset);
            let txn_space = inner.earliest_journal_offset().map_or(0, |min| {
                reserved_space_from_journal_usage(
                    end_offset.saturating_sub(std::cmp::max(old_last_end_offset, min)),
                )
            });
            match borrowed_metadata {
                BorrowedMetadata::None => {
                    if let ReplayMetadataReservation::Reserved(ref mut reserved) =
                        inner.replay_metadata_reservation
                    {
                        *reserved = reserved
                            .checked_add(txn_space)
                            .ok_or(FxfsError::Inconsistent)
                            .context("reserved overflow on funded txn")?;
                    }
                }
                BorrowedMetadata::Borrowed(reserved) => {
                    inner.replay_metadata_reservation =
                        ReplayMetadataReservation::Reserved(reserved);
                }
                BorrowedMetadata::LegacyBorrowed(borrowed) => {
                    match inner.replay_metadata_reservation {
                        ReplayMetadataReservation::Borrowed(ref mut b) => {
                            *b = borrowed
                                .checked_add(txn_space)
                                .ok_or(FxfsError::Inconsistent)
                                .context("legacy borrowed overflow")?;
                        }
                        ReplayMetadataReservation::Reserved(_) => {
                            bail!(
                                anyhow!(FxfsError::Inconsistent)
                                    .context("unexpected LegacyBorrowed in Reserved mode")
                            );
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Opens the specified store if it isn't already.  This is *not* thread-safe.
    async fn open_store(&self, parent: &Arc<ObjectStore>, object_id: u64) -> Result<(), Error> {
        if self.inner.read().stores.contains_key(&object_id) {
            return Ok(());
        }
        let store = ObjectStore::open(parent, object_id, Some(Box::new(TreeCache::new())))
            .await
            .with_context(|| format!("Failed to open store {object_id}"))?;
        if let Some(on_new_store) = &self.on_new_store {
            on_new_store(&store);
        }
        let mut inner = self.inner.write();
        assert!(inner.stores.insert(object_id, store).is_none());
        inner.tree_borrowed.entry(object_id).or_default();
        Ok(())
    }

    /// Called by the journaling system to apply a transaction.  `checkpoint` indicates the location
    /// in the journal file for this transaction.
    pub fn apply_transaction(
        &self,
        transaction: &mut Transaction<'_>,
        checkpoint: &JournalCheckpoint,
    ) -> Result<(), Error> {
        // Record old values so we can see if anything changes as a result of this transaction.
        #[cfg(debug_assertions)]
        let old_values = (!transaction.metadata_reservation.is_borrowed()).then(|| {
            (self.metadata_reservation().amount(), self.inner.read().required_reservation())
        });

        debug!(checkpoint = checkpoint.file_offset; "BEGIN TXN");
        let mutations = transaction.take_mutations();
        let context =
            ApplyContext { mode: ApplyMode::Live(transaction), checkpoint: checkpoint.clone() };
        for TxnMutation { object_id, mutation, associated_object, .. } in mutations {
            self.apply_mutation(object_id, mutation, &context, associated_object)?;
        }
        debug!("END TXN");

        #[cfg(debug_assertions)]
        if let Some((old_amount, old_required)) = old_values {
            // This transaction should have had no impact on the metadata reservation or the
            // amount we need to reserve.
            debug_assert_eq!(self.metadata_reservation().amount(), old_amount);
            debug_assert_eq!(self.inner.read().required_reservation(), old_required);
        }

        Ok(())
    }

    /// Called by the journaling system after a transaction has been written providing the end
    /// offset for the transaction so that we can adjust metadata reservations accordingly.
    pub fn did_commit_transaction(
        &self,
        transaction: &mut Transaction<'_>,
        end_offset: u64,
        object_usages: &[(u64, u64)],
    ) {
        let reservation = self.metadata_reservation();
        let mut inner = self.inner.write();
        let old_last_end_offset = std::mem::replace(&mut inner.last_end_offset, end_offset);
        let journal_usage = end_offset - old_last_end_offset;

        if journal_usage > inner.max_transaction_size.0 {
            inner.max_transaction_size.0 = journal_usage;
            inner.max_transaction_size.1.set(journal_usage);
        }

        let txn_space = inner.earliest_journal_offset().map_or(0, |min| {
            reserved_space_from_journal_usage(
                end_offset.saturating_sub(std::cmp::max(old_last_end_offset, min)),
            )
        });
        let is_borrowed = transaction.metadata_reservation.is_borrowed();
        match &mut transaction.metadata_reservation {
            MetadataReservation::Borrowed => {}
            MetadataReservation::Hold(hold) => {
                // Transfer reserved space into the metadata reservation.
                let txn_reservation = *hold.owner();
                assert_ne!(
                    txn_reservation as *const _, reservation as *const _,
                    "MetadataReservation::Borrowed should be used."
                );
                txn_reservation.commit(txn_space);
                if txn_reservation.owner_object_id() != reservation.owner_object_id() {
                    assert_eq!(
                        reservation.owner_object_id(),
                        None,
                        "Should not be mixing attributed owners."
                    );
                    inner
                        .allocator
                        .as_ref()
                        .unwrap()
                        .disown_reservation(txn_reservation.owner_object_id(), txn_space);
                }
                assert!(
                    hold.amount() >= txn_space,
                    "Transaction was larger than metadata reservation"
                );
                hold.forget_some(txn_space);
                reservation.add(txn_space);
            }
            MetadataReservation::Reservation(txn_reservation) => {
                // Transfer reserved space into the metadata reservation.
                txn_reservation.move_to(reservation, txn_space);
            }
        }
        inner.record_journal_usage(object_usages, is_borrowed);
    }

    /// Drops a transaction.  This is called automatically when a transaction is dropped.  If the
    /// transaction has been committed, it should contain no mutations and so nothing will get
    /// rolled back.  For each mutation, drop_mutation is called to allow for roll back (e.g. the
    /// allocator will unreserve allocations).
    pub fn drop_transaction(&self, transaction: &mut Transaction<'_>) {
        for TxnMutation { object_id, mutation, .. } in transaction.take_mutations() {
            self.journaling_object(object_id).map(|o| o.drop_mutation(mutation, transaction));
        }
    }

    /// Returns the journal file offsets that each object depends on and the checkpoint for the
    /// minimum offset.
    pub fn journal_file_offsets(&self) -> (HashMap<u64, u64>, Option<JournalCheckpoint>) {
        let inner = self.inner.read();
        let mut min_checkpoint = None;
        let mut offsets = HashMap::default();
        for (&object_id, checkpoint) in &inner.journal_checkpoints {
            let checkpoint = checkpoint.earliest();
            match &mut min_checkpoint {
                None => min_checkpoint = Some(checkpoint),
                Some(min_checkpoint) => {
                    if checkpoint.file_offset < min_checkpoint.file_offset {
                        *min_checkpoint = checkpoint;
                    }
                }
            }
            offsets.insert(object_id, checkpoint.file_offset);
        }
        (offsets, min_checkpoint.cloned())
    }

    /// Returns the checkpoint into the journal that the object depends on, or None if the object
    /// has no journaled updates.
    pub fn journal_checkpoint(&self, object_id: u64) -> Option<JournalCheckpoint> {
        self.inner
            .read()
            .journal_checkpoints
            .get(&object_id)
            .map(|checkpoints| checkpoints.earliest().clone())
    }

    /// Returns true if the object identified by `object_id` has updates recorded in the journal
    /// or pending remote transactions that need to be flushed.
    pub fn needs_flush(&self, object_id: u64) -> bool {
        self.inner.read().store_needs_flush(object_id)
    }

    /// Flushes changes to device with the given reason.
    /// Also returns the earliest known version of a struct on the filesystem.
    pub async fn flush(&self, reason: FlushReason) -> Result<Version, Error> {
        let objects = {
            let inner = self.inner.read();
            let mut objects = Vec::new();
            let candidate_ids = inner
                .stores
                .keys()
                .copied()
                .filter(|&id| id != inner.root_parent_store_object_id)
                .chain(std::iter::once(inner.allocator_object_id));
            for object_id in candidate_ids {
                let has_checkpoint = inner.journal_checkpoints.contains_key(&object_id);
                let object_reason = match reason {
                    FlushReason::Journal(ForceMajor::False) => {
                        let force_major = inner.should_force_major_compaction(object_id);
                        if !inner.store_needs_flush(object_id) && force_major == ForceMajor::False {
                            continue;
                        }
                        FlushReason::Journal(force_major)
                    }
                    FlushReason::Journal(ForceMajor::True) => {
                        if !inner.can_compact(object_id) {
                            continue;
                        }
                        FlushReason::Journal(ForceMajor::True)
                    }
                    other => {
                        if !has_checkpoint {
                            continue;
                        }
                        other
                    }
                };
                objects.push((
                    object_id,
                    inner.journaling_object(object_id).unwrap(),
                    object_reason,
                ));
            }

            // Process objects in reverse sorted order so that, when `root_store` and the allocator
            // are also being flushed, they are compacted last and include the metadata from the
            // compactions of other objects. The objects are chosen up front, so `root_store` and the
            // allocator are skipped if they had nothing to flush at the start. Choosing per object
            // instead would make idle compactions keep flushing both, since flushing each writes to
            // the other.
            objects.sort_unstable_by_key(|(oid, _, _)| Reverse(*oid));
            objects
        };

        // As we iterate, keep track of the earliest version used by structs in these objects
        let mut earliest_version: Version = LATEST_VERSION;
        for (object_id, object, object_reason) in objects {
            let object_earliest_version = object
                .flush(object_reason)
                .await
                .with_context(|| format!("Failed to flush oid {object_id}"))?;
            if object_earliest_version < earliest_version {
                earliest_version = object_earliest_version;
            }
        }

        Ok(earliest_version)
    }

    pub fn journaling_object(&self, object_id: u64) -> Option<Arc<dyn JournalingObject>> {
        self.inner.read().journaling_object(object_id)
    }

    // Computes the `< V61` required metadata reservation from first principles so that `< V61`
    // migration remains fixed even if `layer_sizes`, `tree_headroom`,
    // `layer_size_from_encrypted_mutations_size`, `reserved_space_from_journal_usage`, or
    // `journal::RESERVED_SPACE` change in future versions.
    async fn legacy_required_reservation(&self) -> Result<u64, Error> {
        const LEGACY_RESERVED_SPACE: u64 = 1_048_576;

        let (stores, allocator, total_journal_usage) = {
            let inner = self.inner.read();
            (
                inner.stores.values().cloned().collect::<Vec<_>>(),
                inner.allocator.clone().unwrap(),
                inner.total_journal_usage(),
            )
        };

        let mut max_tree_reservation = allocator
            .tree()
            .immutable_layer_set()
            .layers
            .iter()
            .map(|l| l.handle().map(ReadObjectHandle::get_size).unwrap_or(0))
            .sum::<u64>()
            * 3
            / 2;

        for store in stores {
            let total_layer_size = if store.is_locked() {
                let info = store.load_store_info().await?;
                let parent_store = store.parent_store().unwrap();
                let mut size = 0;
                for &oid in &info.layers {
                    size += parent_store.get_file_size(oid).await?;
                }
                if info.encrypted_mutations_object_id != INVALID_OBJECT_ID {
                    size +=
                        parent_store.get_file_size(info.encrypted_mutations_object_id).await? * 3;
                }
                size
            } else {
                store
                    .tree()
                    .immutable_layer_set()
                    .layers
                    .iter()
                    .map(|l| l.handle().map(ReadObjectHandle::get_size).unwrap_or(0))
                    .sum()
            };
            max_tree_reservation = std::cmp::max(max_tree_reservation, total_layer_size * 3 / 2);
        }

        Ok(max_tree_reservation
            .saturating_add(reserved_space_from_journal_usage(total_journal_usage))
            .saturating_add(LEGACY_RESERVED_SPACE))
    }

    /// Reserves the live `metadata_reservation` from the allocator when formatting, or when
    /// mounting writable after `on_replay_complete`.
    pub fn init_metadata_reservation(&self) -> Result<(), Error> {
        let (amount, required, replay_state, allocator) = {
            let inner = self.inner.read();
            let required = inner.required_reservation();
            let replay_state = inner.replay_metadata_reservation;
            let ReplayMetadataReservation::Reserved(reserved_total) = replay_state else {
                unreachable!("on_replay_complete reconciles Borrowed into Reserved");
            };
            // Reserve `min(reserved_total, required)` so that if a software update increased
            // `required_reservation()`, we never attempt to reserve more from the allocator at
            // mount time than was previously held on disk (and on format `reserved_total` starts
            // at `u64::MAX`).
            let amount = std::cmp::min(reserved_total, required);
            (amount, required, replay_state, inner.allocator.as_ref().cloned().unwrap())
        };
        self.metadata_reservation
            .set(allocator.clone().reserve(None, amount).with_context(|| {
                format!(
                    "Failed to reserve {} bytes (required: {}, replay: {:?}), free={}, \
                             owner_bytes={}",
                    amount,
                    required,
                    replay_state,
                    Saturating(allocator.get_disk_bytes()) - allocator.get_used_bytes(),
                    allocator.owner_bytes_debug(),
                )
            })?)
            .unwrap();
        Ok(())
    }

    pub fn metadata_reservation(&self) -> &Reservation {
        self.metadata_reservation.get().unwrap()
    }

    pub fn is_metadata_reservation(&self, reservation: &Reservation) -> bool {
        self.metadata_reservation.get().is_some_and(|r| std::ptr::eq(r, reservation))
    }

    /// Reconciles the metadata reservation at `checkpoint_offset` (returning any excess over
    /// `required_reservation()` to the allocator) and returns the map to persist in the
    /// super-block (key 0 for `M_total`, and non-zero keys for each tree's flushed
    /// `tree_borrowed`).
    pub fn reconcile_metadata_reservation(&self, checkpoint_offset: u64) -> HashMap<u64, u64> {
        let reservation = self.metadata_reservation();
        let mut inner = self.inner.write();
        inner.last_end_offset = checkpoint_offset;
        let required = inner.required_reservation();
        inner.prune_tree_borrowed();
        let mut result = inner.tree_borrowed.clone();

        // Cap `M_total` at `required` (`R_total`) and return any excess to the allocator. Note
        // that we do not subtract `sum(B_S)` here because after a minor compaction or locked
        // flush, `B_S` can differ from the exact global deficit (`R_total - M_total`).
        let to_give_back = reservation.amount().saturating_sub(required);
        if to_give_back > 0 {
            reservation.give_back(to_give_back);
        }
        result.insert(0, reservation.amount());
        result
    }

    // Callers of `add_extra_journal_space` and `release_extra_journal_space` must hold
    // `Journal::writer_mutex` so `apply_transaction` assertions and
    // `reconcile_metadata_reservation` cannot observe mid-update changes. Returns the registered
    // byte count (`0` when `bytes == 0` or before `metadata_reservation` is initialized).
    pub(super) fn add_extra_journal_space(&self, bytes: u64) -> Result<u64, Error> {
        if bytes == 0 {
            return Ok(0);
        }
        let Some(reservation) = self.metadata_reservation.get() else {
            return Ok(0);
        };
        let mut inner = self.inner.write();
        let old_required = inner.required_reservation();
        let old_extra = inner.extra_journal_bytes;
        inner.extra_journal_bytes = old_extra.checked_add(bytes).ok_or(FxfsError::NoSpace)?;
        let new_required = inner.required_reservation();
        let delta = new_required.saturating_sub(old_required);
        // Reuse any unreclaimed excess already held in `metadata_reservation` (e.g. from a prior
        // unmount before the next compaction) without double-reserving, while still funding
        // `delta` when borrowed metadata debt already exists.
        let to_reserve = new_required.saturating_sub(reservation.amount()).min(delta);
        if to_reserve > 0 {
            let Some(acquired) = inner
                .allocator
                .as_ref()
                .expect("allocator initialized before metadata_reservation")
                .clone()
                .reserve(None, to_reserve)
            else {
                inner.extra_journal_bytes = old_extra;
                bail!(FxfsError::NoSpace);
            };
            reservation.add(acquired.forget());
        }
        Ok(bytes)
    }

    pub(super) fn release_extra_journal_space(&self, bytes: u64) {
        if bytes == 0 {
            return;
        }
        if self.metadata_reservation.get().is_none() {
            return;
        }
        let mut inner = self.inner.write();
        inner.extra_journal_bytes =
            inner.extra_journal_bytes.checked_sub(bytes).expect("extra_journal_bytes underflow");
        // Defer shrinking `metadata_reservation` to `reconcile_metadata_reservation()` so
        // persisted/replayed `M_total` never exceeds actual unallocated reservation bytes.
    }

    /// Sets the tree layer size (`layer_size`) for `object_id`.
    pub fn update_layer_size(&self, object_id: u64, layer_size: u64) {
        self.inner.write().layer_sizes.insert(object_id, layer_size);
    }

    /// Returns the new flushed layer borrowing (`tree_borrowed`) for `object_id` when a minor or
    /// locked flush changes its layer size from `old_size` to `new_size` (with total layer size
    /// `total_layer_size`).
    pub fn tree_borrowed_for_flush(
        &self,
        object_id: u64,
        old_size: u64,
        new_size: u64,
        total_layer_size: u64,
    ) -> u64 {
        let inner = self.inner.read();
        let current = inner.tree_borrowed.get(&object_id).copied().unwrap_or(0);
        let updated = if new_size >= old_size {
            let borrowed_usage = match inner.journal_checkpoints.get(&object_id) {
                Some(Checkpoints::Old(old) | Checkpoints::Both(old, _)) => old.borrowed_usage,
                _ => 0,
            };
            let added = std::cmp::min(
                reserved_space_from_journal_usage(borrowed_usage),
                Inner::tree_reservation(new_size - old_size),
            );
            current.saturating_add(added)
        } else {
            let released = Inner::tree_reservation(old_size - new_size);
            current.saturating_sub(released)
        };
        std::cmp::min(updated, Inner::borrowing_headroom(total_layer_size))
    }

    pub fn reservation(&self, object_id: u64) -> Option<u64> {
        self.inner.read().layer_sizes.get(&object_id).copied().map(Inner::tree_reservation)
    }

    /// Returns the maximum layer reservation held by any object.
    pub fn max_store_reservation(&self) -> u64 {
        self.inner
            .read()
            .layer_sizes
            .values()
            .copied()
            .map(Inner::tree_reservation)
            .max()
            .unwrap_or(0)
    }

    pub fn journal_reclaim_size(&self) -> u64 {
        self.inner.read().journal_reclaim_size
    }

    pub fn last_end_offset(&self) -> u64 {
        self.inner.read().last_end_offset
    }

    pub fn set_last_end_offset(&self, v: u64) {
        self.inner.write().last_end_offset = v;
    }

    /// Returns the total borrowed metadata space.
    pub fn borrowed_metadata_space(&self) -> u64 {
        let inner = self.inner.read();
        inner.borrowed_metadata_space(
            inner.required_reservation(),
            self.metadata_reservation.get().map(Reservation::amount),
        )
    }

    /// Returns the total borrowed metadata space for each persistent-layer tree.
    pub fn trees_borrowed(&self) -> HashMap<u64, u64> {
        let inner = self.inner.read();
        inner.tree_borrowed.keys().map(|&id| (id, inner.total_tree_borrowed(id))).collect()
    }

    /// Initializes the replay metadata reservation state from the super-block header before
    /// replaying the journal. For `< V61` super-blocks, key `0` holds the legacy `borrowed`
    /// scalar; for `>= V61` super-blocks, key `0` holds `M_total` and non-zero keys hold each
    /// tree's flushed `tree_borrowed`.
    pub fn init_replay_metadata_reservation(&self, version: Version, reserved: &HashMap<u64, u64>) {
        let mut inner = self.inner.write();
        inner.tree_borrowed.clear();
        if version.major < 61 {
            inner.replay_metadata_reservation =
                ReplayMetadataReservation::Borrowed(reserved.get(&0).copied().unwrap_or(0));
        } else {
            let total = reserved.get(&0).copied().unwrap_or(0);
            for (&object_id, &amount) in reserved {
                if object_id != 0 {
                    inner.tree_borrowed.insert(object_id, amount);
                }
            }
            inner.replay_metadata_reservation = ReplayMetadataReservation::Reserved(total);
        }
    }

    pub fn write_mutations(
        &self,
        object_id: u64,
        mutations: ObjectMutationIterator<'_, '_>,
        writer: journal::Writer<'_>,
    ) {
        self.journaling_object(object_id).unwrap().write_mutations(mutations, writer);
    }

    pub fn unlocked_stores(&self) -> Vec<Arc<ObjectStore>> {
        let inner = self.inner.read();
        let mut stores = Vec::new();
        for store in inner.stores.values() {
            if !store.is_locked() {
                stores.push(store.clone());
            }
        }
        stores
    }

    /// Creates a lazy inspect node named `str` under `parent` which will yield statistics for the
    /// object manager when queried.
    pub fn track_statistics(self: &Arc<Self>, parent: &fuchsia_inspect::Node, name: &str) {
        let this = Arc::downgrade(self);
        parent.record_lazy_child(name, move || {
            let this_clone = this.clone();
            async move {
                let inspector = fuchsia_inspect::Inspector::default();
                if let Some(this) = this_clone.upgrade() {
                    let (
                        metadata_reservation,
                        required,
                        borrowed,
                        earliest_checkpoint,
                        allocator_object_id,
                        tree_borrowed,
                    ) = {
                        // TODO(https://fxbug.dev/293978046): Push-back or rate-limit to prevent
                        // DoS.
                        let inner = this.inner.read();
                        let metadata_reservation =
                            this.metadata_reservation.get().map(Reservation::amount);
                        let required = inner.required_reservation();
                        let borrowed =
                            inner.borrowed_metadata_space(required, metadata_reservation);
                        let tree_borrowed: Vec<(u64, u64)> = inner
                            .tree_borrowed
                            .keys()
                            .filter_map(|&id| {
                                let amount = inner.total_tree_borrowed(id);
                                (amount > 0).then_some((id, amount))
                            })
                            .collect();
                        (
                            metadata_reservation,
                            required,
                            borrowed,
                            inner.earliest_journal_offset(),
                            inner.allocator_object_id,
                            tree_borrowed,
                        )
                    };
                    let root = inspector.root();
                    if let Some(metadata_reservation) = metadata_reservation {
                        root.record_uint("metadata_reservation", metadata_reservation);
                    }
                    root.record_uint("required_reservation", required);
                    root.record_uint("borrowed_reservation", borrowed);
                    if let Some(earliest_checkpoint) = earliest_checkpoint {
                        root.record_uint("earliest_checkpoint", earliest_checkpoint);
                    }
                    if !tree_borrowed.is_empty() {
                        root.record_child("tree_borrowed", move |node| {
                            for (id, amount) in tree_borrowed {
                                if id == allocator_object_id {
                                    node.record_uint("allocator", amount);
                                } else {
                                    node.record_uint(id.to_string(), amount);
                                }
                            }
                        });
                    }

                    // TODO(https://fxbug.dev/300178931): Post-compute rather than manually
                    // computing metrics.
                    if let Some(x) = round_div(100u64.saturating_mul(borrowed), required) {
                        root.record_uint("borrowed_to_required_reservation_percent", x);
                    }
                }
                Ok(inspector)
            }
            .boxed()
        });
    }

    /// Normally, we make new transactions pay for overheads incurred by the journal, such as
    /// checksums and padding, but if the journal has discarded a significant amount after a replay,
    /// we run the risk of there not being enough reserved.  To handle this, if the amount is
    /// significant, we force the journal to borrow the space (using a journal created transaction).
    ///
    /// Up to `BLOCK_SIZE` bytes are allowed before borrowing, enough for a full block of padding
    /// (from `pad_to_block` or `skip_to_end_of_block`). Pending `RESET` version, `Discard` and
    /// `DidFlushDevice` records are excluded: `write_and_apply_mutations` writes them after this
    /// check, immediately before the next transaction it writes, so they are charged to
    /// `pre_commit`'s borrowed transaction when one runs, or else to the committing transaction.
    pub fn needs_borrow_for_journal(&self, checkpoint: u64) -> bool {
        let inner = self.inner.read();
        !inner.journal_checkpoints.is_empty()
            && checkpoint.checked_sub(inner.last_end_offset).unwrap() > journal::BLOCK_SIZE.get()
    }

    #[cfg(test)]
    pub fn tree_borrowed(&self, store_id: u64) -> Option<(u64, u64)> {
        let inner = self.inner.read();
        inner.tree_borrowed.contains_key(&store_id).then(|| {
            (inner.total_tree_borrowed(store_id), inner.required_store_reservation(store_id))
        })
    }

    #[cfg(test)]
    pub fn set_tree_borrowed(&self, store_id: u64, amount: u64) {
        let mut inner = self.inner.write();
        let unflushed_borrowed = reserved_space_from_journal_usage(
            inner.journal_checkpoints.get(&store_id).map_or(0, |c| c.borrowed_usage()),
        );
        inner.tree_borrowed.insert(store_id, amount.saturating_sub(unflushed_borrowed));
    }

    #[cfg(test)]
    pub fn reserved_metadata_space(&self) -> HashMap<u64, u64> {
        let inner = self.inner.read();
        let required = inner.required_reservation();
        let total = self.metadata_reservation.get().map_or(0, |r| r.amount());
        let mut result = HashMap::default();
        for &id in inner.tree_borrowed.keys() {
            result.insert(id, inner.total_tree_borrowed(id));
        }
        result.insert(0, std::cmp::min(total, required));
        result
    }
}

/// `ReservationUpdate` is an associated object attached to `Mutation::EndFlush` that updates the
/// tree layer size (`layer_size`) for an object.
pub struct ReservationUpdate(u64);

impl ReservationUpdate {
    pub fn new(layer_size: u64) -> Self {
        Self(layer_size)
    }
}

impl AssociatedObject for ReservationUpdate {
    fn will_apply_mutation(&self, _mutation: &Mutation, object_id: u64, manager: &ObjectManager) {
        manager.update_layer_size(object_id, self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::{ForceMajor, ObjectManager};
    use crate::errors::FxfsError;
    use crate::filesystem::{FxFilesystem, FxFilesystemBuilder, SyncOptions};
    use crate::fsck::{FsckOptions, fsck_volume_with_options, fsck_with_options};
    use crate::object_handle::{ObjectHandle, WriteObjectHandle};
    use crate::object_store::directory::replace_child;
    use crate::object_store::journal::JournalOptions;
    use crate::object_store::transaction::{
        AssocObj, AssociatedObject, LockKey, Mutation, Options, ReservationOptions, lock_keys,
    };
    use crate::object_store::volume::root_volume;
    use crate::object_store::{
        Directory, FlushReason, HandleOptions, INVALID_OBJECT_ID, NewChildStoreOptions, ObjectKey,
        ObjectStore, ObjectValue, StoreOptions,
    };
    use event_listener::Event;
    use fuchsia_inspect::Inspector;
    use fuchsia_inspect::reader::{DiagnosticsHierarchy, Property, read};
    use fxfs_crypto::Crypt;
    use fxfs_insecure_crypto::new_insecure_crypt;
    use rand::rngs::SmallRng;
    use rand::{RngExt, SeedableRng};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant;
    use storage_device::DeviceHolder;
    use storage_device::fake_device::{FakeDevice, Observer};

    // Runs a randomized stress test exercising per-store metadata reservations, borrowing,
    // minor/major compactions, locked flushes, dynamic volume creation/deletion, and remounts
    // under tight disk-space headroom.
    //
    // By default (in CQ), this runs a single 160-step episode with a random seed. It can also be
    // run manually for extended stress testing or failure reproduction using environment variables:
    //   - `FXFS_STRESS_SECS=<seconds>`: run episodes continuously for the given duration.
    //   - `FXFS_STRESS_SEED=<u64>`: start from a specific RNG seed.
    #[fuchsia::test(threads = 4)]
    async fn test_metadata_reservation_stress() {
        struct VolState {
            name: String,
            store_id: u64,
            crypt: Option<Arc<dyn Crypt>>,
            permanent: bool,
            churn_cursor: usize,
            churn_gen: Vec<u64>,
        }

        async fn check_all_volumes(fs: &Arc<FxFilesystem>, vols: &[VolState]) {
            fs.graveyard().flush().await;
            let options = FsckOptions {
                fail_on_warning: true,
                halt_on_error: true,
                do_slow_passes: true,
                quiet: true,
                ..Default::default()
            };
            fsck_with_options(fs.clone(), &options).await.expect("fsck failed");
            for vol in vols {
                if fs.object_manager().store(vol.store_id).is_some() {
                    fsck_volume_with_options(
                        fs.as_ref(),
                        &options,
                        vol.store_id,
                        vol.crypt.clone(),
                    )
                    .await
                    .expect("fsck_volume failed");
                }
            }
        }

        async fn list_dir_files(store: &Arc<ObjectStore>) -> Vec<(String, u64)> {
            let root_dir = Directory::open(store, store.root_directory_object_id())
                .await
                .expect("open root_dir failed");
            let layer_set = store.tree().layer_set();
            let mut merger = layer_set.merger();
            let mut iter = root_dir.iter(&mut merger).await.expect("iter failed");
            let mut files = Vec::new();
            while let Some((name, object_id, _)) = iter.get() {
                if name != b"filler" {
                    files.push((std::str::from_utf8(name).unwrap().to_string(), object_id));
                }
                iter.advance().await.expect("advance failed");
            }
            files
        }

        // `vol_2` and `vol_3` are permanent and unencrypted, so at least 2 volumes are always
        // unlocked.
        fn pick_unlocked_volume(
            fs: &FxFilesystem,
            vols: &[VolState],
            rng: &mut SmallRng,
        ) -> Arc<ObjectStore> {
            let unlocked: Vec<usize> = (0..vols.len())
                .filter(|&i| {
                    fs.object_manager().store(vols[i].store_id).is_some_and(|s| !s.is_locked())
                })
                .collect();
            let idx = unlocked[rng.random_range(0..unlocked.len())];
            fs.object_manager().store(vols[idx].store_id).unwrap()
        }

        async fn unlink_and_tombstone_file(
            fs: &FxFilesystem,
            store: &Arc<ObjectStore>,
            fname: &str,
            oid: u64,
            immediate: bool,
        ) {
            let root_dir = Directory::open(store, store.root_directory_object_id())
                .await
                .expect("open root_dir failed");
            let ctx = root_dir
                .acquire_context_for_replace(None, fname, true, &[])
                .await
                .expect("acquire_context_for_replace failed");
            let mut txn = ctx.transaction;
            let truncate_guard = ctx.truncate_guard;
            replace_child(&mut txn, None, (&root_dir, fname)).await.expect("replace_child failed");
            txn.commit().await.expect("commit unlink failed");
            if immediate {
                fs.tombstone_object(store.store_object_id(), oid, truncate_guard.as_ref())
                    .await
                    .expect("tombstone_object failed");
            } else {
                std::mem::drop(truncate_guard);
                fs.graveyard().queue_tombstone_object(store.store_object_id(), oid);
            }
        }

        let stress_secs =
            std::env::var("FXFS_STRESS_SECS").ok().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
        let base_seed = std::env::var("FXFS_STRESS_SEED")
            .ok()
            .map(|s| {
                if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
                    u64::from_str_radix(hex, 16)
                } else {
                    s.parse::<u64>()
                }
                .expect("invalid FXFS_STRESS_SEED")
            })
            .unwrap_or_else(rand::random);

        let start_time = Instant::now();
        let mut episode = 0u64;

        loop {
            let seed = base_seed.wrapping_add(episode);
            let mut rng = SmallRng::seed_from_u64(seed);
            let steps_per_episode = if stress_secs > 0 { 400 } else { 160 };
            if episode == 0 || (stress_secs > 0 && episode % 25 == 0) {
                eprintln!(
                    "[stress] episode {episode} (seed={seed:#x}, elapsed={:?})",
                    start_time.elapsed()
                );
            }

            let reclaim_size = if rng.random_bool(0.5) { 16384 } else { 32768 };
            let device = DeviceHolder::new(FakeDevice::new(65536, 4096));
            let mut fs = FxFilesystemBuilder::new()
                .journal_options(JournalOptions { reclaim_size, ..Default::default() })
                .format(device)
                .await
                .expect("format failed");

            let mut vols = Vec::new();
            {
                let root_vol = root_volume(fs.clone()).await.expect("root_volume failed");
                for i in 0..4 {
                    let encrypted = i < 2;
                    let crypt: Option<Arc<dyn Crypt>> =
                        encrypted.then(|| Arc::new(new_insecure_crypt()) as _);
                    let name = format!("vol_{i}");
                    let store = root_vol
                        .new_volume(
                            &name,
                            NewChildStoreOptions {
                                options: StoreOptions {
                                    crypt: crypt.clone(),
                                    ..StoreOptions::default()
                                },
                                ..NewChildStoreOptions::default()
                            },
                        )
                        .await
                        .expect("new_volume failed");
                    let store_id = store.store_object_id();
                    let root_dir_id = store.root_directory_object_id();

                    // Pre-populate `vol_0` (encrypted) with > 512 KiB
                    // (`tree::MINOR_COMPACTION_MERGE_THRESHOLD`) of base-layer metadata (`vol_2` and
                    // `vol_3` get > 512 KiB from `filler` below) so minor compactions keep their base
                    // layer instead of collapsing into full compactions.
                    let base_count = if i == 0 {
                        1400
                    } else if i == 2 {
                        100
                    } else {
                        0
                    };
                    // Use 25-entry batches so each transaction stays well within
                    // `TRANSACTION_MAX_JOURNAL_USAGE` (24 KiB) even when concurrent compaction pads
                    // up to a full journal block (`BLOCK_SIZE = 4 KiB`).
                    for batch in 0..(base_count / 25) {
                        let mut txn = store
                            .new_transaction(
                                lock_keys![LockKey::object(store_id, root_dir_id)],
                                Options::default(),
                            )
                            .await
                            .expect("new_transaction failed");
                        for j in 0..25 {
                            let idx = batch * 25 + j;
                            txn.add(
                                store_id,
                                Mutation::replace_or_insert_object(
                                    ObjectKey::extended_attribute(
                                        root_dir_id,
                                        format!("churn_{idx:04}_gen_0_{:<190}", idx).into_bytes(),
                                    ),
                                    ObjectValue::inline_extended_attribute(vec![0x55; 200]),
                                ),
                            );
                        }
                        txn.commit().await.expect("commit failed");
                    }
                    if base_count > 0 {
                        store
                            .flush_with_reason(FlushReason::Journal(ForceMajor::True))
                            .await
                            .expect("initial major flush failed");
                    }

                    vols.push(VolState {
                        name,
                        store_id,
                        crypt,
                        permanent: true,
                        churn_cursor: 0,
                        churn_gen: vec![0; base_count],
                    });
                }

                // Pre-populate `filler` files in `vol_2` and `vol_3` with alternating 1-block
                // extents so the allocator's base layer exceeds `MINOR_COMPACTION_MERGE_THRESHOLD`
                // and minor compactions keep the allocator's base layer, then write 64 KiB chunks
                // to `vol_3`'s `filler` until remaining free space is tight (<= 1.25 MiB). Any
                // failure to major-compact dead base-layer records or any reservation leak will
                // exhaust this headroom and cause funded operations below to panic with `NoSpace`.
                let mut filler_files = Vec::new();
                for &vol_idx in &[2usize, 3usize] {
                    let store = fs.object_manager().store(vols[vol_idx].store_id).unwrap();
                    let root_dir = Directory::open(&store, store.root_directory_object_id())
                        .await
                        .expect("open root_dir failed");
                    let mut txn = store
                        .new_transaction(
                            lock_keys![LockKey::object(
                                vols[vol_idx].store_id,
                                root_dir.object_id()
                            )],
                            Options::default(),
                        )
                        .await
                        .expect("new_transaction failed");
                    let file = root_dir
                        .create_child_file(&mut txn, "filler")
                        .await
                        .expect("create filler failed");
                    txn.commit().await.expect("commit filler failed");
                    filler_files.push(file);
                }
                fs.journal().pause_compactions().await;
                for batch in 0..300u64 {
                    let mut txn = fs
                        .root_store()
                        .new_transaction(
                            lock_keys![
                                LockKey::object(vols[2].store_id, filler_files[0].object_id()),
                                LockKey::object(vols[3].store_id, filler_files[1].object_id()),
                            ],
                            Options { skip_journal_checks: true, ..Default::default() },
                        )
                        .await
                        .expect("new_transaction failed");
                    for i in 0..100u64 {
                        let off = (batch * 100 + i) * 4096;
                        for file in &filler_files {
                            file.preallocate_range(&mut txn, &mut (off..off + 4096))
                                .await
                                .expect("preallocate_range failed");
                        }
                    }
                    txn.commit().await.expect("commit preallocate failed");
                }
                fs.journal().force_compact().await.expect("force_compact failed");
                fs.journal().resume_compactions();
                let filler = &filler_files[1];
                let chunk = filler.allocate_buffer(65536).await;
                let mut offset = 300 * 100 * 4096;
                while fs
                    .allocator()
                    .get_disk_bytes()
                    .saturating_sub(fs.allocator().get_used_bytes().0)
                    > 1280 * 1024
                {
                    filler
                        .write_or_append(Some(offset), chunk.as_ref())
                        .await
                        .expect("write filler failed");
                    offset += 65536;
                }
                fs.journal().force_compact().await.expect("force_compact failed");
                fs.journal().force_compact().await.expect("force_compact failed");
                fs.object_manager()
                    .flush(FlushReason::Journal(ForceMajor::True))
                    .await
                    .expect("initial full flush failed");
                assert!(
                    fs.allocator()
                        .tree()
                        .immutable_layer_set()
                        .layers
                        .last()
                        .map_or(0, |l| l.handle().map_or(0, |h| h.get_size()))
                        > crate::object_store::tree::MINOR_COMPACTION_MERGE_THRESHOLD
                );
                assert_eq!(fs.allocator().tree().immutable_layer_count(), 1);
                fs.sync(SyncOptions { flush_device: true, ..Default::default() })
                    .await
                    .expect("sync failed");
            }

            let mut saw_allocator_minor_compaction = false;
            let mut truncated = false;
            let mut next_id = 0u64;
            for _step in 0..steps_per_episode {
                if stress_secs > 0 && start_time.elapsed().as_secs() >= stress_secs {
                    truncated = true;
                    break;
                }
                next_id += 1;
                let op = rng.random_range(0..100);

                if op < 18 {
                    // 1) Create and write a file in a random unlocked volume (capping live user
                    // files per volume at 3 so live data stays bounded).
                    let store = pick_unlocked_volume(&fs, &vols, &mut rng);
                    let existing = list_dir_files(&store).await;
                    if existing.len() >= 3 {
                        let (ref old_name, old_oid) = existing[0];
                        unlink_and_tombstone_file(&fs, &store, old_name, old_oid, true).await;
                    }
                    fs.graveyard().flush().await;
                    let root_dir = Directory::open(&store, store.root_directory_object_id())
                        .await
                        .expect("open failed");
                    let name = format!("f_{next_id}");
                    let mut txn = store
                        .new_transaction(
                            lock_keys![LockKey::object(
                                store.store_object_id(),
                                root_dir.object_id()
                            )],
                            Options::default(),
                        )
                        .await
                        .unwrap_or_else(|e| panic!("new_transaction failed (seed={seed:#x}): {e}"));
                    let handle = root_dir
                        .create_child_file(&mut txn, &name)
                        .await
                        .expect("create_child_file failed");
                    txn.commit().await.expect("commit create_child_file failed");
                    let blocks = rng.random_range(1..=2);
                    let mut buf = handle.allocate_buffer(blocks * 4096).await;
                    buf.fill((next_id & 0xff) as u8);
                    handle
                        .write_or_append(Some(0), buf.as_ref())
                        .await
                        .unwrap_or_else(|e| panic!("write_or_append failed (seed={seed:#x}): {e}"));
                } else if op < 32 {
                    // 2) Overwrite or truncate an existing file in a random unlocked volume.
                    let store = pick_unlocked_volume(&fs, &vols, &mut rng);
                    let files = list_dir_files(&store).await;
                    if files.is_empty() {
                        continue;
                    }
                    let (_, oid) = files[rng.random_range(0..files.len())];
                    let handle = ObjectStore::open_object(&store, oid, HandleOptions::default())
                        .await
                        .expect("open_object failed");
                    if rng.random_bool(0.5) {
                        if rng.random_bool(0.5) {
                            handle
                                .truncate_with_options(
                                    Options {
                                        reservation: ReservationOptions::Borrowed,
                                        ..Default::default()
                                    },
                                    0,
                                )
                                .await
                                .expect("borrowed truncate failed");
                        } else {
                            let new_size = rng.random_range(0..=4096);
                            handle.truncate(new_size).await.expect("truncate failed");
                        }
                    } else {
                        let mut buf = handle.allocate_buffer(4096).await;
                        buf.fill(0x5a);
                        let offset = rng.random_range(0..=1) * 4096;
                        handle
                            .write_or_append(Some(offset), buf.as_ref())
                            .await
                            .expect("write_or_append failed");
                    }
                } else if op < 40 {
                    // 3) Unlink and tombstone a file in a random unlocked volume.
                    let store = pick_unlocked_volume(&fs, &vols, &mut rng);
                    let files = list_dir_files(&store).await;
                    if files.is_empty() {
                        continue;
                    }
                    let (ref fname, oid) = files[rng.random_range(0..files.len())];
                    let immediate = rng.random_bool(0.7);
                    unlink_and_tombstone_file(&fs, &store, fname, oid, immediate).await;
                } else if op < 54 {
                    // 4) Insert or delete (via Borrowed) extended attributes on root_dir.
                    let store = pick_unlocked_volume(&fs, &vols, &mut rng);
                    let store_id = store.store_object_id();
                    let root_dir_id = store.root_directory_object_id();
                    let attr_idx = rng.random_range(0..32);
                    let key_name = format!("xattr_{attr_idx:02}_{:<120}", attr_idx).into_bytes();
                    if rng.random_bool(0.45) {
                        let mut txn = store
                            .new_transaction(
                                lock_keys![LockKey::object(store_id, root_dir_id)],
                                Options::default(),
                            )
                            .await
                            .expect("funded xattr txn failed");
                        let len = rng.random_range(64..=256);
                        txn.add(
                            store_id,
                            Mutation::replace_or_insert_object(
                                ObjectKey::extended_attribute(root_dir_id, key_name),
                                ObjectValue::inline_extended_attribute(vec![0x77; len]),
                            ),
                        );
                        txn.commit().await.expect("funded xattr commit failed");
                    } else {
                        let mut txn = store
                            .new_transaction(
                                lock_keys![LockKey::object(store_id, root_dir_id)],
                                Options {
                                    skip_journal_checks: true,
                                    reservation: ReservationOptions::Borrowed,
                                    ..Default::default()
                                },
                            )
                            .await
                            .expect("borrowed txn failed");
                        txn.add(
                            store_id,
                            Mutation::replace_or_insert_object(
                                ObjectKey::extended_attribute(root_dir_id, key_name),
                                ObjectValue::None,
                            ),
                        );
                        txn.commit().await.expect("borrowed commit failed");
                    }
                } else if op < 74 {
                    // 5) Base-layer delete + create churn on a volume with a > 512 KiB base layer
                    // (`vol_2` is permanent and unencrypted, so `candidates` is never empty):
                    // delete a batch of existing entries (using `Borrowed`) and insert an
                    // equal number of new-generation entries (using a funded transaction). Because
                    // the live entry count stays constant while dead records accumulate, major
                    // compaction must trigger automatically to reclaim space.
                    let candidates: Vec<usize> = (0..vols.len())
                        .filter(|&i| {
                            !vols[i].churn_gen.is_empty()
                                && fs
                                    .object_manager()
                                    .store(vols[i].store_id)
                                    .is_some_and(|s| !s.is_locked())
                        })
                        .collect();
                    let idx = candidates[rng.random_range(0..candidates.len())];
                    let store = fs.object_manager().store(vols[idx].store_id).unwrap();
                    let store_id = store.store_object_id();
                    let root_dir_id = store.root_directory_object_id();

                    // Perform two 25-entry sub-batches per step so each transaction stays well
                    // within `TRANSACTION_MAX_JOURNAL_USAGE` (24 KiB) while generating enough
                    // churn (50 entries per step) to require major compactions in a 160-step run.
                    let churn_len = vols[idx].churn_gen.len();
                    for _ in 0..2 {
                        let start = vols[idx].churn_cursor;
                        vols[idx].churn_cursor = (start + 25) % churn_len;

                        let mut del_txn = store
                            .new_transaction(
                                lock_keys![LockKey::object(store_id, root_dir_id)],
                                Options {
                                    skip_journal_checks: true,
                                    reservation: ReservationOptions::Borrowed,
                                    ..Default::default()
                                },
                            )
                            .await
                            .expect("borrowed base delete txn failed");
                        for offset in 0..25 {
                            let j = (start + offset) % churn_len;
                            let old_gen = vols[idx].churn_gen[j];
                            del_txn.add(
                                store_id,
                                Mutation::replace_or_insert_object(
                                    ObjectKey::extended_attribute(
                                        root_dir_id,
                                        format!("churn_{j:04}_gen_{old_gen}_{:<190}", j)
                                            .into_bytes(),
                                    ),
                                    ObjectValue::None,
                                ),
                            );
                        }
                        del_txn.commit().await.expect("borrowed base delete commit failed");

                        let mut ins_txn = store
                            .new_transaction(
                                lock_keys![LockKey::object(store_id, root_dir_id)],
                                Options::default(),
                            )
                            .await
                            .unwrap_or_else(|e| {
                                panic!("funded base replacement txn failed (seed={seed:#x}): {e}")
                            });
                        for offset in 0..25 {
                            let j = (start + offset) % churn_len;
                            let new_gen = vols[idx].churn_gen[j] + 1;
                            vols[idx].churn_gen[j] = new_gen;
                            ins_txn.add(
                                store_id,
                                Mutation::replace_or_insert_object(
                                    ObjectKey::extended_attribute(
                                        root_dir_id,
                                        format!("churn_{j:04}_gen_{new_gen}_{:<190}", j)
                                            .into_bytes(),
                                    ),
                                    ObjectValue::inline_extended_attribute(vec![0x66; 200]),
                                ),
                            );
                        }
                        ins_txn.commit().await.expect("funded base replacement commit failed");
                    }
                } else if op < 84 {
                    // 6) Lock / unlock / flush-while-locked an encrypted volume (`vol_0` and
                    // `vol_1` are permanent and encrypted, so `encrypted` is never empty).
                    let encrypted: Vec<usize> =
                        (0..vols.len()).filter(|&i| vols[i].crypt.is_some()).collect();
                    let idx = encrypted[rng.random_range(0..encrypted.len())];
                    let crypt = vols[idx].crypt.clone().unwrap();
                    let store = fs.object_manager().store(vols[idx].store_id).unwrap();
                    if store.is_locked() {
                        match rng.random_range(0..3) {
                            0 => {
                                store.flush().await.expect("locked flush failed");
                            }
                            1 => {
                                store
                                    .unlock_read_only(crypt)
                                    .await
                                    .expect("unlock_read_only failed");
                                store.lock_read_only();
                            }
                            _ => {
                                store.unlock(crypt).await.expect("unlock failed");
                            }
                        }
                    } else {
                        fs.graveyard().flush().await;
                        store.lock().await.expect("lock failed");
                        if rng.random_bool(0.5) {
                            store.flush().await.expect("locked flush failed");
                        }
                    }
                } else if op < 91 {
                    // 7) Explicit minor flush (`ForceMajor::False`) or journal compaction. Never
                    // pass `ForceMajor::True` here so major compaction is only triggered when
                    // `should_force_major_compaction` decides it is required.
                    fs.journal().pause_compactions().await;
                    let idx = rng.random_range(0..vols.len());
                    let store = fs.object_manager().store(vols[idx].store_id).unwrap();
                    match rng.random_range(0..3) {
                        0 => {
                            store
                                .flush_with_reason(FlushReason::Journal(ForceMajor::False))
                                .await
                                .expect("minor flush failed");
                        }
                        1 => {
                            fs.object_manager()
                                .flush(FlushReason::Journal(ForceMajor::False))
                                .await
                                .expect("object_manager flush failed");
                        }
                        _ => {
                            fs.journal().force_compact().await.expect("force_compact failed");
                        }
                    }
                    fs.journal().resume_compactions();
                } else if op < 95 {
                    // 8) Dynamically create or delete a child volume (at most 1 dynamic volume at
                    // a time so volume reservations stay within the tight disk headroom).
                    let root_vol = root_volume(fs.clone()).await.expect("root_volume failed");
                    let dynamic_indices: Vec<usize> =
                        (0..vols.len()).filter(|&i| !vols[i].permanent).collect();
                    if dynamic_indices.is_empty() {
                        let encrypted = rng.random_bool(0.5);
                        let crypt: Option<Arc<dyn Crypt>> =
                            encrypted.then(|| Arc::new(new_insecure_crypt()) as _);
                        let name = format!("dyn_{next_id}");
                        let store = root_vol
                            .new_volume(
                                &name,
                                NewChildStoreOptions {
                                    options: StoreOptions {
                                        crypt: crypt.clone(),
                                        ..StoreOptions::default()
                                    },
                                    ..NewChildStoreOptions::default()
                                },
                            )
                            .await
                            .expect("dynamic new_volume failed");
                        let store_id = store.store_object_id();
                        let root_dir_id = store.root_directory_object_id();
                        let mut txn = store
                            .new_transaction(
                                lock_keys![LockKey::object(store_id, root_dir_id)],
                                Options::default(),
                            )
                            .await
                            .expect("dynamic volume txn failed");
                        txn.add(
                            store_id,
                            Mutation::replace_or_insert_object(
                                ObjectKey::extended_attribute(root_dir_id, b"dyn_attr".to_vec()),
                                ObjectValue::inline_extended_attribute(vec![0x33; 256]),
                            ),
                        );
                        txn.commit().await.expect("dynamic volume commit failed");
                        vols.push(VolState {
                            name,
                            store_id,
                            crypt,
                            permanent: false,
                            churn_cursor: 0,
                            churn_gen: Vec::new(),
                        });
                    } else {
                        fs.graveyard().flush().await;
                        let idx = dynamic_indices[rng.random_range(0..dynamic_indices.len())];
                        let vol = vols.remove(idx);
                        let (_, delete_txn) = root_vol
                            .acquire_transaction_for_remove_volume(
                                &vol.name,
                                [],
                                true,
                                Options {
                                    reservation: ReservationOptions::Borrowed,
                                    ..Default::default()
                                },
                            )
                            .await
                            .expect("acquire_transaction_for_remove_volume failed");
                        root_vol
                            .delete_volume(&vol.name, delete_txn, || {})
                            .await
                            .expect("delete_volume failed");
                        assert!(fs.object_manager().tree_borrowed(vol.store_id).is_none());
                    }
                } else {
                    // 9) Remount (clean close, synced snapshot replay, or power-fail discard).
                    fs.graveyard().flush().await;
                    let remount_kind = rng.random_range(0..3);
                    if remount_kind == 0 {
                        // Power-fail snapshot with random discarded blocks since last flush.
                        fs.journal().pause_compactions().await;
                        fs.sync(SyncOptions::default()).await.expect("sync failed");
                        let snapshot = fs.device().snapshot().expect("snapshot failed");
                        fs.journal().resume_compactions();
                        snapshot
                            .discard_random_since_last_flush()
                            .expect("discard_random_since_last_flush failed");
                        let pf_fs = FxFilesystem::open(snapshot).await.expect("open pf_fs failed");
                        check_all_volumes(&pf_fs, &vols).await;
                        pf_fs.close().await.expect("close pf_fs failed");
                    } else {
                        if remount_kind == 1 {
                            // Unclean synced snapshot remount (replays unflushed journal
                            // transactions, locked flushes, and compactions) and continues on the
                            // replayed fs.
                            fs.journal().stop_compactions().await;
                            fs.sync(SyncOptions { flush_device: true, ..Default::default() })
                                .await
                                .expect("sync failed");
                            let snapshot = fs.device().snapshot().expect("snapshot failed");
                            let expected_reserved = fs.object_manager().reserved_metadata_space();
                            fs.close().await.expect("close old fs failed");
                            fs = FxFilesystemBuilder::new()
                                .journal_options(JournalOptions {
                                    reclaim_size,
                                    ..Default::default()
                                })
                                .open(snapshot)
                                .await
                                .expect("open snapshot failed");
                            assert_eq!(
                                fs.object_manager().reserved_metadata_space(),
                                expected_reserved,
                                "replayed reserved_metadata_space mismatch on snapshot remount \
                                 (seed={seed:#x})"
                            );
                        } else {
                            // Clean close and remount.
                            fs.close().await.expect("close failed");
                            let device = fs.take_device().await;
                            device.reopen(false);
                            fs = FxFilesystemBuilder::new()
                                .journal_options(JournalOptions {
                                    reclaim_size,
                                    ..Default::default()
                                })
                                .open(device)
                                .await
                                .expect("open failed");
                        }
                        check_all_volumes(&fs, &vols).await;
                        for vol in &vols {
                            if let Some(crypt) = &vol.crypt
                                && rng.random_bool(0.5)
                            {
                                let store = fs.object_manager().store(vol.store_id).unwrap();
                                store.unlock(crypt.clone()).await.expect("unlock failed");
                            }
                        }
                    }
                }
                saw_allocator_minor_compaction |= fs.allocator().tree().immutable_layer_count() > 1;
            }

            // End-of-episode full compaction & invariant verification.
            fs.graveyard().flush().await;
            fs.journal().pause_compactions().await;
            for vol in &vols {
                if let Some(crypt) = &vol.crypt {
                    let store = fs.object_manager().store(vol.store_id).unwrap();
                    if store.is_locked() {
                        store.unlock(crypt.clone()).await.expect("unlock failed");
                    }
                }
            }
            // A timed run can cut its last episode short before any allocator minor compaction.
            assert!(
                truncated || saw_allocator_minor_compaction,
                "Allocator minor compactions were not exercised"
            );
            fs.journal().force_compact().await.expect("force_compact failed");
            fs.journal().force_compact().await.expect("force_compact failed");
            fs.object_manager()
                .flush(FlushReason::Journal(ForceMajor::True))
                .await
                .expect("full flush failed");
            assert_eq!(fs.allocator().tree().immutable_layer_count(), 1);
            let mut layers_before = Vec::with_capacity(vols.len());
            for vol in &vols {
                let store = fs.object_manager().store(vol.store_id).unwrap();
                let info = store.load_store_info().await.unwrap();
                assert!(info.layers.len() <= 1);
                assert_eq!(info.encrypted_mutations_object_id, INVALID_OBJECT_ID);
                let (b, _) = fs.object_manager().tree_borrowed(vol.store_id).unwrap();
                assert_eq!(b, 0);
                layers_before.push((vol.store_id, info.layers));
            }
            fs.object_manager()
                .flush(FlushReason::Journal(ForceMajor::False))
                .await
                .expect("noop flush failed");
            for (store_id, expected_layers) in layers_before {
                let store = fs.object_manager().store(store_id).unwrap();
                assert_eq!(store.load_store_info().await.unwrap().layers, expected_layers);
            }
            check_all_volumes(&fs, &vols).await;
            fs.close().await.expect("close failed");

            episode += 1;
            if stress_secs == 0 || start_time.elapsed().as_secs() >= stress_secs {
                break;
            }
        }
    }

    #[fuchsia::test]
    async fn test_required_reservation_earliest_offset_saturating_sub() {
        struct CheckRequiredReservation;
        impl AssociatedObject for CheckRequiredReservation {
            fn will_apply_mutation(
                &self,
                _mutation: &Mutation,
                _object_id: u64,
                manager: &ObjectManager,
            ) {
                let earliest_offset = manager.inner.read().earliest_journal_offset().unwrap();
                assert!(earliest_offset > manager.last_end_offset());
                let _ = manager.borrowed_metadata_space();
            }
        }

        let device = DeviceHolder::new(FakeDevice::new(8192, 512));
        let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");

        fs.journal().force_compact().await.expect("compact");
        let allocator_id = fs.allocator().object_id();
        assert!(!fs.object_manager().needs_flush(fs.root_store().store_object_id()));

        // Clear allocator (5) from `journal_checkpoints` via BeginFlush + EndFlush (simulating a
        // clean superblock with empty `journal_file_offsets`).
        let txn_opts = Options {
            skip_journal_checks: true,
            reservation: ReservationOptions::Borrowed,
            ..Default::default()
        };
        for mutation in [Mutation::BeginFlush, Mutation::EndFlush(0)] {
            let mut transaction =
                fs.root_store().new_transaction(lock_keys![], txn_opts).await.expect("new_txn");
            transaction.add(allocator_id, mutation);
            transaction.commit().await.expect("commit");
        }
        assert!(
            !fs.object_manager().needs_flush(allocator_id),
            "journal_checkpoints should now be completely empty"
        );

        // Pad the journal to the next 4 KiB block boundary via `sync()`. Because
        // `journal_checkpoints` is empty, `needs_borrow_for_journal` must return `false` even
        // when the checkpoint advances by more than a block, leaving `last_end_offset` prior to
        // the padded block boundary (`checkpoint.file_offset > last_end_offset`).
        let checkpoint_before_pad =
            fs.journal().sync(SyncOptions::default()).await.expect("sync").unwrap();
        let next_block_offset = checkpoint_before_pad.file_offset.next_multiple_of(4096);
        assert!(
            !fs.object_manager().needs_borrow_for_journal(next_block_offset + 8192),
            "needs_borrow_for_journal should return false when journal_checkpoints is empty"
        );

        let reserved_before = fs.object_manager().metadata_reservation().amount();
        let borrowed_before = fs.object_manager().borrowed_metadata_space();
        let required_before = reserved_before + borrowed_before;

        // Committing a transaction when `min > self.last_end_offset` must not underflow in
        // `ObjectManager::Inner::total_journal_usage` and must only charge `txn_space` for journal
        // bytes at or after `min`.
        let check_obj = CheckRequiredReservation;
        let mut transaction =
            fs.root_store().new_transaction(lock_keys![], Options::default()).await.expect("txn");
        let handle1 = ObjectStore::create_object(
            &fs.root_store(),
            &mut transaction,
            HandleOptions::default(),
            None,
        )
        .await
        .expect("create_object");
        let handle2 = ObjectStore::create_object(
            &fs.root_store(),
            &mut transaction,
            HandleOptions::default(),
            None,
        )
        .await
        .expect("create_object");
        let second_id = std::cmp::max(handle1.object_id(), handle2.object_id());
        transaction.add_with_object(
            fs.root_store().store_object_id(),
            Mutation::merge_object(ObjectKey::object(second_id), ObjectValue::None),
            AssocObj::Borrowed(&check_obj),
        );
        transaction.commit().await.expect("commit");

        let reserved_after = fs.object_manager().metadata_reservation().amount();
        let borrowed_after = fs.object_manager().borrowed_metadata_space();
        let required_after = reserved_after + borrowed_after;
        assert_eq!(
            reserved_after - reserved_before,
            required_after - required_before,
            "Non-borrowed transaction should increase metadata_reservation by the exact increase in required_reservation"
        );

        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_sync_padding_paid_by_next_transaction() {
        let device = DeviceHolder::new(FakeDevice::new(8192, 512));
        let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
        fs.journal().force_compact().await.expect("compact");

        // Commit a small funded transaction so `root_store` has an active entry in
        // `journal_checkpoints` and the journal writer is near the start of a 4 KiB block.
        let mut transaction =
            fs.root_store().new_transaction(lock_keys![], Options::default()).await.expect("txn");
        let handle = ObjectStore::create_object(
            &fs.root_store(),
            &mut transaction,
            HandleOptions::default(),
            None,
        )
        .await
        .expect("create_object");
        transaction.commit().await.expect("commit");
        let borrowed_before = fs.object_manager().borrowed_metadata_space();

        // `sync()` pads the remainder of the 4 KiB journal block (> 256 bytes) and queues a
        // `DidFlushDevice` record. The next funded transaction should pay for this padding and
        // overhead rather than `pre_commit` borrowing it from `b_sys`.
        let checkpoint_before_pad = fs
            .journal()
            .sync(SyncOptions { flush_device: true, ..Default::default() })
            .await
            .expect("sync")
            .unwrap();
        let padded_bytes = checkpoint_before_pad.file_offset.next_multiple_of(4096)
            - checkpoint_before_pad.file_offset;
        assert!(padded_bytes > 256, "expected > 256 bytes of block padding, got {padded_bytes}");

        let mut transaction = fs
            .root_store()
            .new_transaction(
                lock_keys![LockKey::object(fs.root_store().store_object_id(), handle.object_id())],
                Options::default(),
            )
            .await
            .expect("txn");
        transaction.add(
            fs.root_store().store_object_id(),
            Mutation::merge_object(ObjectKey::object(handle.object_id()), ObjectValue::None),
        );
        transaction.commit().await.expect("commit");

        let borrowed_after = fs.object_manager().borrowed_metadata_space();
        assert_eq!(
            borrowed_after, borrowed_before,
            "Funded transaction after sync() should pay for block padding rather than borrowing from metadata_reservation"
        );

        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_discard_over_block_size_borrows_from_metadata_reservation() {
        struct WriteObserver {
            bytes_written: Arc<AtomicUsize>,
            event: Arc<Event>,
        }
        impl Observer for WriteObserver {
            fn write(&self, _offset: u64, len: usize) {
                self.bytes_written.fetch_add(len, Ordering::SeqCst);
                self.event.notify(usize::MAX);
            }
        }

        let bytes_written = Arc::new(AtomicUsize::new(0));
        let event = Arc::new(Event::new());
        let mut fake_device = FakeDevice::new(8192, 4096);
        fake_device.set_observer(Box::new(WriteObserver {
            bytes_written: bytes_written.clone(),
            event: event.clone(),
        }));

        let (snapshot, handle_id, end_t1, block_start) = {
            let fs =
                FxFilesystem::new_empty(DeviceHolder::new(fake_device)).await.expect("new_empty");
            let mut transaction = fs
                .root_store()
                .new_transaction(lock_keys![], Options::default())
                .await
                .expect("txn");
            let handle = ObjectStore::create_object(
                &fs.root_store(),
                &mut transaction,
                HandleOptions::default(),
                None,
            )
            .await
            .expect("create_object");
            transaction.commit().await.expect("commit");

            // Pad and flush the journal to a 4 KiB block boundary without compacting, so
            // `super_block_header.journal_checkpoint.file_offset` stays 0 and `zero_offset` stays
            // `None` on remount.
            let sync_cp = fs
                .journal()
                .sync(SyncOptions { flush_device: true, ..Default::default() })
                .await
                .expect("sync")
                .unwrap();
            let block_start = sync_cp.file_offset.next_multiple_of(4096);
            bytes_written.store(0, Ordering::SeqCst);

            // Commit `T1` so that it ends in the last 64 bytes of the block
            // `[block_start, block_start + 4096)`.
            let mut t1 = fs
                .root_store()
                .new_transaction(
                    lock_keys![LockKey::object(
                        fs.root_store().store_object_id(),
                        handle.object_id()
                    )],
                    Options::default(),
                )
                .await
                .expect("t1");
            t1.add(
                fs.root_store().store_object_id(),
                Mutation::replace_or_insert_object(
                    ObjectKey::extended_attribute(handle.object_id(), b"a".to_vec()),
                    ObjectValue::inline_extended_attribute(vec![0x11; 4040]),
                ),
            );
            t1.commit().await.expect("t1 commit");
            let end_t1 = fs.object_manager().last_end_offset();
            let tail_rem = (block_start + 4096) - end_t1;
            assert!((1..=64).contains(&tail_rem), "expected 1..=64 tail bytes, got {tail_rem}");

            // Commit `T2` across `[block_start, block_start + 8192)` into a third block. Its first
            // mutation moves replay into the second block, while the tail of its second mutation
            // and its `Commit` record stay unflushed in memory in the third block.
            let mut t2 = fs
                .root_store()
                .new_transaction(
                    lock_keys![LockKey::object(
                        fs.root_store().store_object_id(),
                        handle.object_id()
                    )],
                    Options::default(),
                )
                .await
                .expect("t2");
            t2.add(
                fs.root_store().store_object_id(),
                Mutation::replace_or_insert_object(
                    ObjectKey::extended_attribute(handle.object_id(), b"b1".to_vec()),
                    ObjectValue::inline_extended_attribute(vec![0x22; 2100]),
                ),
            );
            t2.add(
                fs.root_store().store_object_id(),
                Mutation::replace_or_insert_object(
                    ObjectKey::extended_attribute(handle.object_id(), b"b2".to_vec()),
                    ObjectValue::inline_extended_attribute(vec![0x33; 2100]),
                ),
            );
            t2.commit().await.expect("t2 commit");

            while bytes_written.load(Ordering::SeqCst) < 8192 {
                let listener = event.listen();
                if bytes_written.load(Ordering::SeqCst) >= 8192 {
                    break;
                }
                listener.await;
            }
            assert_eq!(bytes_written.load(Ordering::SeqCst), 8192);

            (fs.device().snapshot().expect("snapshot"), handle.object_id(), end_t1, block_start)
        };

        let fs = FxFilesystem::open(snapshot).await.expect("open failed");
        assert_eq!(fs.object_manager().last_end_offset(), end_t1);
        let discard_gap = (block_start + 8192) - end_t1;
        assert!(
            (4097..=4160).contains(&discard_gap),
            "expected discard gap in 4097..=4160, got {discard_gap}"
        );

        let borrowed_before = fs.object_manager().borrowed_metadata_space();
        let mut t3 = fs
            .root_store()
            .new_transaction(
                lock_keys![LockKey::object(fs.root_store().store_object_id(), handle_id)],
                Options::default(),
            )
            .await
            .expect("t3");
        t3.add(
            fs.root_store().store_object_id(),
            Mutation::merge_object(ObjectKey::object(handle_id), ObjectValue::None),
        );
        t3.commit().await.expect("t3 commit");

        let borrowed_after = fs.object_manager().borrowed_metadata_space();
        assert!(
            borrowed_after - borrowed_before
                > super::reserved_space_from_journal_usage(discard_gap),
            "pre_commit should borrow to absorb > BLOCK_SIZE discard gap ({borrowed_after} vs {borrowed_before})"
        );

        fs.close().await.expect("close failed");
    }

    // Contrived: no real filesystem has `u64::MAX`-sized layers or reclaim size. This only checks
    // that the reservation math saturates instead of overflowing.
    #[fuchsia::test]
    async fn test_reservation_saturation() {
        assert_eq!(super::reserved_space_from_journal_usage(u64::MAX), u64::MAX);
        assert_eq!(super::Inner::borrowing_headroom(u64::MAX), (u64::MAX / 8) * 3,);

        let device = DeviceHolder::new(FakeDevice::new(4096, 4096));
        let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
        root_volume(fs.clone())
            .await
            .expect("root_volume failed")
            .new_volume("child", NewChildStoreOptions::default())
            .await
            .expect("new_volume failed");
        fs.journal().force_compact().await.expect("force_compact failed");
        fs.close().await.expect("close failed");

        let device = fs.take_device().await;
        device.reopen(false);
        let fs = FxFilesystemBuilder::new()
            .journal_options(JournalOptions { reclaim_size: u64::MAX, ..Default::default() })
            .open(device)
            .await
            .expect("open with saturated reclaim_size failed");
        assert_eq!(fs.object_manager().required_reservation(), u64::MAX);
        assert_eq!(ObjectManager::tree_reservation(u64::MAX), u64::MAX);
        fs.journal().force_compact().await.expect("force_compact failed");
        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_root_store_and_allocator_borrowed_before_first_flush() {
        let device = DeviceHolder::new(FakeDevice::new(8192, 4096));
        let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
        fs.journal().stop_compactions().await;
        let om = fs.object_manager();
        let root_store = fs.root_store();
        let root_id = root_store.store_object_id();
        let root_dir_id = root_store.root_directory_object_id();
        let allocator = fs.allocator();
        let allocator_id = allocator.object_id();

        let mut transaction = root_store
            .new_transaction(lock_keys![], Options::default())
            .await
            .expect("new_transaction failed");
        let range = allocator
            .allocate(&mut transaction, root_id, fs.block_size().get())
            .await
            .expect("allocate failed");
        transaction.commit().await.expect("commit failed");

        // Neither `root_store` nor the allocator has been flushed yet, but both are tracked.
        let (root_before, _) = om.tree_borrowed(root_id).expect("root_store not tracked");
        let (allocator_before, _) = om.tree_borrowed(allocator_id).expect("allocator not tracked");

        let mut transaction = root_store
            .new_transaction(
                lock_keys![LockKey::object(root_id, root_dir_id)],
                Options {
                    skip_journal_checks: true,
                    reservation: ReservationOptions::Borrowed,
                    ..Default::default()
                },
            )
            .await
            .expect("new_transaction failed");
        allocator.deallocate(&mut transaction, root_id, range).await.expect("deallocate failed");
        transaction.add(
            root_id,
            Mutation::replace_or_insert_object(
                ObjectKey::extended_attribute(root_dir_id, b"attr".to_vec()),
                ObjectValue::None,
            ),
        );
        transaction.commit().await.expect("commit failed");
        let (root_borrowed, _) = om.tree_borrowed(root_id).unwrap();
        let (allocator_borrowed, _) = om.tree_borrowed(allocator_id).unwrap();
        assert!(root_borrowed > root_before);
        assert!(allocator_borrowed > allocator_before);

        // The unflushed borrowing is also recovered by journal replay.
        fs.sync(SyncOptions { flush_device: true, ..Default::default() })
            .await
            .expect("sync failed");
        let fs_replay =
            FxFilesystem::open(fs.device().snapshot().expect("snapshot failed")).await.unwrap();
        assert_eq!(fs_replay.object_manager().tree_borrowed(root_id).unwrap().0, root_borrowed);
        assert_eq!(
            fs_replay.object_manager().tree_borrowed(allocator_id).unwrap().0,
            allocator_borrowed
        );
        fs_replay.close().await.expect("close failed");
        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_metadata_reservation_inspect_telemetry() {
        fn get_uint(node: &DiagnosticsHierarchy, name: &str) -> u64 {
            match node.get_property(name) {
                Some(Property::Uint(_, val)) => *val,
                other => panic!("Unexpected property {name}: {other:?}"),
            }
        }

        fn get_bool(node: &DiagnosticsHierarchy, name: &str) -> bool {
            match node.get_property(name) {
                Some(Property::Bool(_, val)) => *val,
                other => panic!("Unexpected property {name}: {other:?}"),
            }
        }

        async fn read_store_inspect(store: &Arc<ObjectStore>) -> DiagnosticsHierarchy {
            let inspector = Inspector::default();
            store.record_data(inspector.root());
            read(&inspector).await.expect("read store inspect failed")
        }

        async fn read_om_inspect(om: &Arc<ObjectManager>) -> DiagnosticsHierarchy {
            let inspector = Inspector::default();
            om.track_statistics(inspector.root(), "object_manager");
            let root = read(&inspector).await.expect("read object_manager inspect failed");
            root.get_child("object_manager").expect("missing object_manager node").clone()
        }

        fn tree_borrowed_for(om_node: &DiagnosticsHierarchy, key: &str) -> Option<u64> {
            let prop = om_node.get_child("tree_borrowed")?.get_property(key)?;
            match prop {
                Property::Uint(_, val) => Some(*val),
                other => panic!("Unexpected property {key}: {other:?}"),
            }
        }

        assert!(
            read_om_inspect(&Arc::new(ObjectManager::new(None, 0)))
                .await
                .get_child("tree_borrowed")
                .is_none()
        );

        let device = DeviceHolder::new(FakeDevice::new(8192, 4096));
        let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");

        let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");
        let crypt: Arc<dyn Crypt> = Arc::new(new_insecure_crypt());
        let vol = root_volume
            .new_volume(
                "vol",
                NewChildStoreOptions {
                    options: StoreOptions { crypt: Some(crypt.clone()), ..StoreOptions::default() },
                    ..NewChildStoreOptions::default()
                },
            )
            .await
            .unwrap();
        let vol_dir_id = vol.root_directory_object_id();

        let mut txn = vol
            .new_transaction(
                lock_keys![LockKey::object(vol.store_object_id(), vol_dir_id)],
                Options::default(),
            )
            .await
            .unwrap();
        txn.add(
            vol.store_object_id(),
            Mutation::replace_or_insert_object(
                ObjectKey::extended_attribute(vol_dir_id, b"attr_base".to_vec()),
                ObjectValue::inline_extended_attribute(vec![0u8; 64]),
            ),
        );
        txn.commit().await.unwrap();

        let root_id = fs.root_store().store_object_id();
        let mut alloc_txn =
            fs.root_store().new_transaction(lock_keys![], Options::default()).await.unwrap();
        let range =
            fs.allocator().allocate(&mut alloc_txn, root_id, fs.block_size().get()).await.unwrap();
        alloc_txn.commit().await.unwrap();

        fs.journal().force_compact().await.expect("force_compact failed");
        let om_before = read_om_inspect(fs.object_manager()).await;
        let vol_key = vol.store_object_id().to_string();
        let root_parent_key = fs.root_parent_store().store_object_id().to_string();
        assert!(tree_borrowed_for(&om_before, &vol_key).is_none());
        let alloc_borrowed_before = tree_borrowed_for(&om_before, "allocator").unwrap_or(0);
        assert!(!get_bool(&read_store_inspect(&vol).await, "locked"));
        assert!(!get_bool(&read_store_inspect(&fs.root_store()).await, "locked"));

        fs.journal().pause_compactions().await;
        let mut borrowed_txn = vol
            .new_transaction(
                lock_keys![LockKey::object(vol.store_object_id(), vol_dir_id)],
                Options { reservation: ReservationOptions::Borrowed, ..Default::default() },
            )
            .await
            .unwrap();
        borrowed_txn.add(
            vol.store_object_id(),
            Mutation::replace_or_insert_object(
                ObjectKey::extended_attribute(vol_dir_id, b"attr_borrowed".to_vec()),
                ObjectValue::inline_extended_attribute(vec![1u8; 64]),
            ),
        );
        borrowed_txn.commit().await.unwrap();

        let mut dealloc_txn = fs
            .root_store()
            .new_transaction(
                lock_keys![],
                Options {
                    skip_journal_checks: true,
                    reservation: ReservationOptions::Borrowed,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        fs.allocator().deallocate(&mut dealloc_txn, root_id, range).await.unwrap();
        dealloc_txn.commit().await.unwrap();

        let om_node = read_om_inspect(fs.object_manager()).await;
        let required = get_uint(&om_node, "required_reservation");
        let metadata_res = get_uint(&om_node, "metadata_reservation");
        let borrowed = get_uint(&om_node, "borrowed_reservation");
        assert_eq!(borrowed, required - metadata_res);

        assert!(tree_borrowed_for(&om_node, &vol_key).unwrap() > 0);
        assert!(tree_borrowed_for(&om_node, "allocator").unwrap() > alloc_borrowed_before);
        assert!(tree_borrowed_for(&om_node, &root_parent_key).is_none());

        // Lock `vol` and force compaction: `flush_locked` keeps non-zero `tree_borrowed` for
        // `vol`.
        vol.lock().await.expect("lock failed");
        fs.journal().resume_compactions();
        fs.journal().force_compact().await.expect("force_compact failed");

        assert!(get_bool(&read_store_inspect(&vol).await, "locked"));
        let om_locked = read_om_inspect(fs.object_manager()).await;
        assert!(tree_borrowed_for(&om_locked, &vol_key).unwrap() > 0);

        // Unlocking and flushing encrypted mutations clears `vol`'s borrowed debt.
        vol.unlock(crypt).await.expect("unlock failed");
        vol.flush_with_reason(FlushReason::EncryptedMutations)
            .await
            .expect("encrypted mutations flush failed");
        fs.journal().force_compact().await.expect("force_compact failed");

        assert!(!get_bool(&read_store_inspect(&vol).await, "locked"));
        assert!(tree_borrowed_for(&read_om_inspect(fs.object_manager()).await, &vol_key).is_none());

        fs.close().await.expect("close failed");
    }

    async fn settle_borrowed_metadata(fs: &FxFilesystem) {
        fs.journal().force_compact().await.expect("force_compact failed");
        let borrowed = fs.object_manager().borrowed_metadata_space();
        if borrowed > 0 {
            let res = fs.allocator().reserve(None, borrowed).expect("reserve failed");
            fs.object_manager().metadata_reservation().add(res.forget());
        }
    }

    #[fuchsia::test]
    async fn test_extra_journal_space_reserve_and_release() {
        let device = DeviceHolder::new(FakeDevice::new(16384, 512));
        let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
        settle_borrowed_metadata(&fs).await;
        let om = fs.object_manager();
        let reclaim_size = om.journal_reclaim_size();
        let base_req = om.required_reservation();
        let base_res = om.metadata_reservation().amount();
        assert_eq!(base_res, base_req);

        let extra_bytes = 128 * 1024;
        let expected_delta =
            crate::object_store::journal::reserved_space_with_extra(reclaim_size, extra_bytes)
                - crate::object_store::journal::reserved_space(reclaim_size);
        let guard = fs.journal().reserve_extra_journal_space(extra_bytes).expect("reserve failed");
        assert_eq!(om.required_reservation(), base_req + expected_delta);
        assert_eq!(om.metadata_reservation().amount(), base_req + expected_delta);

        // Dropping the guard lowers `required_reservation()` immediately while deferring
        // `give_back` until journal compaction (`reconcile_metadata_reservation`).
        drop(guard);
        assert_eq!(om.required_reservation(), base_req);
        assert_eq!(om.metadata_reservation().amount(), base_req + expected_delta);

        // Re-reserving before compaction reuses the unreclaimed excess without double-reserving,
        // even when 0 free bytes remain in the allocator.
        let hold = fs.allocator().reserve_with(None, |avail| avail);
        let guard2 =
            fs.journal().reserve_extra_journal_space(extra_bytes).expect("reuse reserve failed");
        assert_eq!(om.required_reservation(), base_req + expected_delta);
        assert_eq!(om.metadata_reservation().amount(), base_req + expected_delta);
        drop(guard2);
        drop(hold);

        // Compaction reconciles `metadata_reservation` back down to `required_reservation()`.
        fs.journal().force_compact().await.expect("force_compact failed");
        assert_eq!(om.inner.read().extra_journal_bytes, 0);
        assert_eq!(om.metadata_reservation().amount(), om.required_reservation());
        assert!(om.metadata_reservation().amount() < base_res + expected_delta);

        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_extra_journal_space_before_init_metadata_reservation() {
        let device = DeviceHolder::new(FakeDevice::new(16384, 512));
        let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");

        let om = Arc::new(ObjectManager::new(None, 32_768));
        let journal = Arc::new(crate::object_store::journal::Journal::new(
            om.clone(),
            JournalOptions { reclaim_size: 32_768, ..Default::default() },
            crate::filesystem::Options::default().hooks,
        ));

        // Reserving before `init_metadata_reservation()` is a no-op and returns a guard storing 0
        // registered bytes so dropping it after initialization does not underflow.
        assert_eq!(om.add_extra_journal_space(64 * 1024).expect("add failed"), 0);
        let guard = journal.reserve_extra_journal_space(64 * 1024).expect("reserve failed");
        assert_eq!(om.inner.read().extra_journal_bytes, 0);

        om.set_allocator(fs.allocator());
        om.init_metadata_reservation().expect("init_metadata_reservation failed");
        drop(guard);
        assert_eq!(om.inner.read().extra_journal_bytes, 0);

        // Once initialized, reserving registers the requested byte count and dropping clears it.
        let guard2 = journal.reserve_extra_journal_space(64 * 1024).expect("reserve2 failed");
        assert_eq!(om.inner.read().extra_journal_bytes, 64 * 1024);
        drop(guard2);
        assert_eq!(om.inner.read().extra_journal_bytes, 0);

        drop(journal);
        drop(om);
        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_extra_journal_space_fails_with_no_space_without_leaking() {
        let device = DeviceHolder::new(FakeDevice::new(16384, 512));
        let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
        settle_borrowed_metadata(&fs).await;
        let om = fs.object_manager();
        let base_req = om.required_reservation();
        let base_res = om.metadata_reservation().amount();

        let hold = fs.allocator().reserve_with(None, |avail| avail);
        let err = fs
            .journal()
            .reserve_extra_journal_space(128 * 1024)
            .expect_err("reserve_extra_journal_space should fail with NoSpace");
        assert!(FxfsError::NoSpace.matches(&err));
        assert_eq!(om.required_reservation(), base_req);
        assert_eq!(om.metadata_reservation().amount(), base_res);

        drop(hold);
        let g1 = fs.journal().reserve_extra_journal_space(64 * 1024).expect("g1 failed");
        let req_one = om.required_reservation();
        let g2 = fs.journal().reserve_extra_journal_space(64 * 1024).expect("g2 failed");
        let req_two = om.required_reservation();
        assert!(req_two > req_one);
        assert_eq!(om.metadata_reservation().amount(), req_two);
        drop(g1);
        assert_eq!(om.required_reservation(), req_one);
        assert_eq!(om.metadata_reservation().amount(), req_two);
        drop(g2);
        assert_eq!(om.required_reservation(), base_req);
        assert_eq!(om.metadata_reservation().amount(), req_two);
        fs.journal().force_compact().await.expect("force_compact failed");
        assert_eq!(om.inner.read().extra_journal_bytes, 0);
        assert_eq!(om.metadata_reservation().amount(), om.required_reservation());
        assert!(om.metadata_reservation().amount() < req_one);

        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_extra_journal_space_drop_under_borrowed_metadata_replay() {
        let initial_reclaim_size = 32_768;
        let device = DeviceHolder::new(FakeDevice::new(16384, 512));
        let snapshot = {
            let fs = FxFilesystemBuilder::new()
                .journal_options(JournalOptions {
                    reclaim_size: initial_reclaim_size,
                    ..Default::default()
                })
                .format(device)
                .await
                .expect("format failed");
            let om = fs.object_manager();
            let root_vol = root_volume(fs.clone()).await.expect("root_volume failed");
            let vol = root_vol.new_volume("vol", NewChildStoreOptions::default()).await.unwrap();
            let dir_id = vol.root_directory_object_id();

            // 1. Exercise `borrowed > released_delta`: dropping a small guard while borrowed debt
            //    exceeds the released delta lowers `required_reservation()` by `small_delta`,
            //    leaves `borrowed_metadata_space() == borrowed_before - small_delta > 0`, and
            //    `reconcile_metadata_reservation()` gives back 0 bytes.
            settle_borrowed_metadata(&fs).await;
            fs.journal().pause_compactions().await;
            let small_extra = 4 * 1024;
            let small_delta =
                crate::object_store::journal::reserved_space_with_extra(
                    initial_reclaim_size,
                    small_extra,
                ) - crate::object_store::journal::reserved_space(initial_reclaim_size);
            let small_guard = fs.journal().reserve_extra_journal_space(small_extra).unwrap();
            let mut pad_idx = 0u64;
            while om.borrowed_metadata_space() <= small_delta {
                let mut txn = vol
                    .new_transaction(
                        lock_keys![LockKey::object(vol.store_object_id(), dir_id)],
                        Options {
                            skip_journal_checks: true,
                            reservation: ReservationOptions::Borrowed,
                            ..Default::default()
                        },
                    )
                    .await
                    .unwrap();
                txn.add(
                    vol.store_object_id(),
                    Mutation::replace_or_insert_object(
                        ObjectKey::extended_attribute(
                            dir_id,
                            format!("borrowed_pad_{pad_idx}").into_bytes(),
                        ),
                        ObjectValue::inline_extended_attribute(vec![0xaa; 1024]),
                    ),
                );
                txn.commit().await.unwrap();
                pad_idx += 1;
            }
            let req_before_small = om.required_reservation();
            let res_before_small = om.metadata_reservation().amount();
            let borrowed_before_small = om.borrowed_metadata_space();
            assert!(borrowed_before_small > small_delta);
            drop(small_guard);
            assert_eq!(om.required_reservation(), req_before_small - small_delta);
            assert_eq!(om.metadata_reservation().amount(), res_before_small);
            assert_eq!(om.borrowed_metadata_space(), borrowed_before_small - small_delta);
            let _ = om.reconcile_metadata_reservation(om.last_end_offset());
            assert_eq!(om.metadata_reservation().amount(), res_before_small);
            fs.journal().resume_compactions();

            // 2. Reserve larger extra journal headroom (`large_delta > borrowed`) and persist
            //    `M_on_disk = R_base + large_delta` via compaction and a `Borrowed` commit.
            let large_extra = 128 * 1024;
            let large_delta =
                crate::object_store::journal::reserved_space_with_extra(
                    initial_reclaim_size,
                    large_extra,
                ) - crate::object_store::journal::reserved_space(initial_reclaim_size);
            let guard = fs.journal().reserve_extra_journal_space(large_extra).unwrap();
            settle_borrowed_metadata(&fs).await;
            let mut txn = vol
                .new_transaction(
                    lock_keys![LockKey::object(vol.store_object_id(), dir_id)],
                    Options { reservation: ReservationOptions::Borrowed, ..Default::default() },
                )
                .await
                .unwrap();
            txn.add(
                vol.store_object_id(),
                Mutation::replace_or_insert_object(
                    ObjectKey::extended_attribute(dir_id, b"borrowed_attr".to_vec()),
                    ObjectValue::inline_extended_attribute(vec![0xab; 128]),
                ),
            );
            txn.commit().await.unwrap();

            let req_before_drop = om.required_reservation();
            let res_before_drop = om.metadata_reservation().amount();
            let borrowed_before_drop = om.borrowed_metadata_space();
            assert!(borrowed_before_drop > 0 && borrowed_before_drop < large_delta);
            let gen_before_drop = fs.journal().super_block_header().generation;
            drop(guard);
            // `metadata_reservation` must NOT shrink before compaction, preserving the replay
            // invariant that persisted `M_total <= unallocated_disk`, while `required_reservation`
            // drops below `res_before_drop` (clearing `borrowed_metadata_space()` to 0).
            assert_eq!(om.required_reservation(), req_before_drop - large_delta);
            assert_eq!(om.metadata_reservation().amount(), res_before_drop);
            assert_eq!(om.borrowed_metadata_space(), 0);

            // 3. Allocate all remaining free disk space via funded writes after `drop(guard)`
            //    without compacting. If `drop(guard)` had returned `delta` to the allocator
            //    without updating the super-block, these funded writes would consume it and break
            //    reopening with a larger `reclaim_size` below.
            let mut create_txn = vol
                .new_transaction(
                    lock_keys![LockKey::object(vol.store_object_id(), dir_id)],
                    Options::default(),
                )
                .await
                .unwrap();
            let filler =
                ObjectStore::create_object(&vol, &mut create_txn, HandleOptions::default(), None)
                    .await
                    .unwrap();
            let root_dir = Directory::open(&vol, dir_id).await.unwrap();
            root_dir
                .add_child_file(&mut create_txn, "filler", &filler)
                .await
                .expect("add_child_file failed");
            create_txn.commit().await.unwrap();

            let block_size = fs.block_size().get() as usize;
            let mut chunk_size = 256 * block_size;
            loop {
                let mut buf = filler.allocate_buffer(chunk_size).await;
                buf.fill(0x55);
                match filler.write_or_append(None, buf.as_ref()).await {
                    Ok(_) => {}
                    Err(e) if FxfsError::NoSpace.matches(&e) => {
                        if chunk_size > block_size {
                            chunk_size /= 2;
                        } else {
                            break;
                        }
                    }
                    Err(e) => panic!("unexpected write error: {e:?}"),
                }
            }

            assert_eq!(
                fs.journal().super_block_header().generation,
                gen_before_drop,
                "expected no compaction between drop(guard) and close"
            );
            fs.sync(SyncOptions { flush_device: true, ..Default::default() }).await.unwrap();
            let snap = fs.device().snapshot().expect("snapshot failed");
            fs.close().await.expect("close failed");
            snap
        };

        // 4. Reopen with an increased `reclaim_size`: `init_metadata_reservation` reserves
        //    `min(M_replayed, R_new)` and must succeed without `NoSpace`.
        snapshot.reopen(false);
        let fs = FxFilesystemBuilder::new()
            .journal_options(JournalOptions {
                reclaim_size: initial_reclaim_size + 32_768,
                ..Default::default()
            })
            .open(snapshot)
            .await
            .expect("reopen with larger reclaim_size must succeed");
        fsck_with_options(fs.clone(), &FsckOptions { fail_on_warning: true, ..Default::default() })
            .await
            .expect("fsck failed");
        fs.close().await.expect("close failed");
    }
}
