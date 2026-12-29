// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! The journal is implemented as an ever extending file which contains variable length records
//! that describe mutations to be applied to various objects.  The journal file consists of
//! blocks, with a checksum at the end of each block, but otherwise it can be considered a
//! continuous stream.
//!
//! The checksum is seeded with the checksum from the previous block.  To free space in the
//! journal, records are replaced with sparse extents when it is known they are no longer
//! needed to mount.
//!
//! At mount time, the journal is replayed: the mutations are applied into memory.
//! Eventually, a checksum failure will indicate no more records exist to be replayed,
//! at which point the mount can continue and the journal will be extended from that point with
//! further mutations as required.

mod bootstrap_handle;
mod checksum_list;
mod reader;
pub mod super_block;
mod writer;

use crate::checksum::{Checksum, Checksums};
use crate::errors::FxfsError;
use crate::filesystem::{
    ApplyContext, ApplyMode, FlushReason, ForceMajor, FxFilesystem, MAX_IN_FLIGHT_TRANSACTIONS,
    SyncOptions,
};
use crate::hooks::HooksHandle;
use crate::log::*;
use crate::lsm_tree::types::LayerIterator;
use crate::object_handle::{ObjectHandle as _, ReadObjectHandle};
use crate::object_store::allocator::Allocator;
use crate::object_store::data_object_handle::OverwriteOptions;
use crate::object_store::extent_record::{ExtentMode, ExtentValue};
use crate::object_store::graveyard::Graveyard;
use crate::object_store::journal::bootstrap_handle::BootstrapObjectHandle;
use crate::object_store::journal::checksum_list::ChecksumList;
use crate::object_store::journal::reader::{JournalReader, ReadResult};
use crate::object_store::journal::super_block::{
    MIN_SUPER_BLOCK_SIZE, SUPER_BLOCK_CHUNK_SIZE, SuperBlockHeader, SuperBlockInstance,
    SuperBlockManager,
};
use crate::object_store::journal::writer::JournalWriter;
use crate::object_store::object_manager::ObjectManager;
use crate::object_store::object_record::{AttributeKey, ObjectKey, ObjectKeyData, ObjectValue};
use crate::object_store::transaction::{
    AllocatorMutation, LockKey, Mutation, MutationV56, MutationV57, MutationV59, MutationV61,
    MutationV62, MutationV63, MutationV65, MutationV66, MutationV68, MutationV69, MutationV70,
    MutationV71, ObjectMutationIterator, ObjectStoreMutation, Options, ReservationOptions,
    TRANSACTION_MAX_JOURNAL_USAGE, Transaction, lock_keys,
};
use crate::object_store::{
    AssocObj, AttributeId, DataObjectHandle, Extent, HandleOptions, INVALID_OBJECT_ID, Item,
    LocalHandleOwner, NewChildStoreOptions, ObjectStore, ReservedId,
};
use crate::range::RangeExt;
use crate::round::round_div;
use crate::serialized_types::{LATEST_VERSION, Migrate, Version, Versioned, migrate_to_version};
use anyhow::{Context, Error, anyhow, bail, ensure};
use core::iter::Iterator;
use event_listener::Event;
use fprint::TypeFingerprint;
use fuchsia_async as fasync;
use fuchsia_inspect::NumericProperty;
use fuchsia_sync::Mutex;
use futures::FutureExt as _;
use futures::future::poll_fn;
use rustc_hash::FxHashMap as HashMap;
use serde::{Deserialize, Serialize};
use smallvec::SmallVec;
use static_assertions::const_assert;
use std::clone::Clone;
use std::collections::HashSet;
use std::num::NonZero;
use std::ops::{Bound, Range};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::task::{Poll, Waker};
use std::time::Duration;
use storage_device::Device;
use storage_units::BlockSize;

// The journal file is written to in blocks of this size.
pub const BLOCK_SIZE: BlockSize = BlockSize::SIZE_4KIB;

// Coalesces flush-emulated `PRE_BARRIER` writes and deferred sync padding into fewer journal
// overwrites. Set to 3 ms to stay below the storage driver's link idle timeout (4 ms by default in
// the UFS drivers), because a pad write that lands right at that timeout wakes the link just after
// it went idle. Keeping the cooldown short also bounds how long a completed non-flushing `sync()`
// stays buffered only in memory before reaching the journal.
const FLUSH_COOLDOWN: Duration = Duration::from_millis(3);

// Caps buffered complete journal blocks during `FLUSH_COOLDOWN`. A higher cap merges larger
// metadata bursts behind one `PRE_BARRIER`, while a lower cap limits uncommitted memory and
// avoids stalling a large burst once write size already amortizes the barrier cost.
const MAX_COALESCED_BYTES: usize = 64 * 1024;

// The journal file is extended by this amount when necessary.
const CHUNK_SIZE: u64 = 131_072;
const_assert!(CHUNK_SIZE > TRANSACTION_MAX_JOURNAL_USAGE);

// Minimum allowed `reclaim_size`. Compaction itself leaves one `root_store` flush, up to a
// block of `pad_to_block` padding, and a superblock `finalize` truncation past the new
// superblock's `journal_checkpoint` (> `BLOCK_SIZE`), so `reclaim_size` must be at least
// `2 * BLOCK_SIZE` to avoid immediately re-triggering compaction while idle.
pub const MIN_RECLAIM_SIZE: u64 = 2 * BLOCK_SIZE.get();

// See the comment for `reclaim_size` in `JournalOptions`.
pub const DEFAULT_RECLAIM_SIZE: u64 = 262_144;

// Fixed system journal overhead across two compaction windows for operations that write to the
// journal without calling `check_journal_space()` (`pad_to_block`, `Journal::pre_commit`
// chunk/zero/reset records, `Allocator::flush`, `root_store` flush, superblock `finalize`, and
// the sub-block prefix before the zeroed journal offset). Layer-size-proportional checksum
// records written by `DirectWriter` during large tree compactions are covered by
// `ObjectManager`'s per-tree system headroom.
const COMPACTION_JOURNAL_OVERHEAD: u64 = 65_536;

// Temporary space that should be reserved for the journal:
//  - `4 * reclaim_size`: `check_journal_space()` allows transactions to advance up to
//    `2 * reclaim_size` ahead of the super-block's journal checkpoint. One compaction can thus
//    leave up to `2 * reclaim_size` in the previous window (which cannot be zeroed until a
//    subsequent compaction and device flush), while a second window grows another
//    `2 * reclaim_size` before reclamation catches up.
//  - `2 * MAX_IN_FLIGHT_TRANSACTIONS * TRANSACTION_MAX_JOURNAL_USAGE`: up to
//    `MAX_IN_FLIGHT_TRANSACTIONS` concurrent transactions may pass `check_journal_space()` just
//    below `2 * reclaim_size` and overshoot that threshold across each of the two windows.
//  - `CHUNK_SIZE`: the journal is preallocated in `CHUNK_SIZE` increments whenever less than
//    `CHUNK_SIZE` of preallocated space remains; since the initial `CHUNK_SIZE` chunk is
//    preallocated outside `metadata_reservation` at format/image-build time, net borrowed
//    lookahead is `1 * CHUNK_SIZE`.
//  - `COMPACTION_JOURNAL_OVERHEAD`: internal `skip_journal_checks` and block-padding journal
//    writes across the two compaction windows.
//  - `2 * per_super_block_growth + SUPER_BLOCK_CHUNK_SIZE`: both superblocks' initial
//    `MIN_SUPER_BLOCK_SIZE + SUPER_BLOCK_CHUNK_SIZE` allocation is made outside
//    `metadata_reservation` at format/image-build time. Since `root_parent_store` is not tracked
//    in `ObjectManager::layer_sizes`, each `SuperBlockInstance` needs headroom for its serialized
//    `root_parent_store` extent records beyond `MIN_SUPER_BLOCK_SIZE` (retained until the next
//    compaction truncates to `data_len + SUPER_BLOCK_CHUNK_SIZE`), plus one
//    `SUPER_BLOCK_CHUNK_SIZE` for the active superblock's preallocation lookahead before
//    `SuperBlockWriter::finalize` truncates back. Under worst-case 4 KiB journal fragmentation,
//    each 4 KiB journal block adds one `SuperBlockRecord::ObjectItem` (~36 bytes, bounded by
//    < 64 bytes = 1/64 of total journal size, i.e., `journal_bytes + CHUNK_SIZE`), plus up to
//    `BLOCK_SIZE` for other `root_parent_store` items and end padding, rounded up to a block.
pub const fn reserved_space(reclaim_size: u64) -> u64 {
    reserved_space_with_extra(reclaim_size, 0)
}

/// Like [`reserved_space`], including `extra_journal_bytes` of additional per-compaction-window
/// journal headroom (doubled internally across both active compaction windows alongside
/// `2 * reclaim_size`, plus its proportional super-block extent growth).
pub const fn reserved_space_with_extra(reclaim_size: u64, extra_journal_bytes: u64) -> u64 {
    let journal_bytes = reclaim_size
        .saturating_mul(4)
        .saturating_add(extra_journal_bytes.saturating_mul(2))
        .saturating_add(2 * MAX_IN_FLIGHT_TRANSACTIONS * TRANSACTION_MAX_JOURNAL_USAGE)
        .saturating_add(CHUNK_SIZE)
        .saturating_add(COMPACTION_JOURNAL_OVERHEAD);
    let total_journal_bytes = journal_bytes.saturating_add(CHUNK_SIZE);
    let per_super_block_growth = BLOCK_SIZE.get().saturating_add(
        total_journal_bytes
            .div_ceil(64)
            .div_ceil(BLOCK_SIZE.get())
            .saturating_mul(BLOCK_SIZE.get()),
    );
    journal_bytes
        .saturating_add(per_super_block_growth.saturating_mul(2))
        .saturating_add(SUPER_BLOCK_CHUNK_SIZE)
}

// Whenever the journal is replayed (i.e. the system is unmounted and remounted), we reset the
// journal stream, at which point any half-complete transactions are discarded.  We indicate a
// journal reset by XORing the previous block's checksum with this mask, and using that value as a
// seed for the next journal block.
const RESET_XOR: u64 = 0xffffffffffffffff;

// To keep track of offsets within a journal file, we need both the file offset and the check-sum of
// the preceding block, since the check-sum of the preceding block is an input to the check-sum of
// every block.
pub type JournalCheckpoint = JournalCheckpointV32;

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize, TypeFingerprint)]
pub struct JournalCheckpointV32 {
    pub file_offset: u64,

    // Starting check-sum for block that contains file_offset i.e. the checksum for the previous
    // block.
    pub checksum: Checksum,

    // If versioned, the version of elements stored in the journal. e.g. JournalRecord version.
    // This can change across reset events so we store it along with the offset and checksum to
    // know which version to deserialize.
    pub version: Version,
}

pub type JournalRecord = JournalRecordV71;

#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, Serialize, Deserialize, TypeFingerprint, Versioned)]
#[cfg_attr(fuzz, derive(arbitrary::Arbitrary))]
pub enum JournalRecordV71 {
    EndBlock,
    Mutation {
        object_id: u64,
        mutation: MutationV71,
    },

    /// Commits records in the transaction.
    Commit,

    /// Discard all mutations with offsets greater than or equal to the given offset.
    Discard(u64),

    /// Indicates the device was flushed at the given journal offset.
    /// Note that this really means that at this point in the journal offset, we can be certain that
    /// there's no remaining buffered data in the block device; the buffers and the disk contents
    /// are consistent.
    /// We insert one of these records *after* a flush along with the *next* transaction to go
    /// through.  If that never comes (either due to graceful or hard shutdown), the journal reset
    /// on the next mount will serve the same purpose and count as a flush, although it is necessary
    /// to defensively flush the device before writing anything after replay (if possible, i.e. not
    /// read-only) in case the block device connection was reused.
    DidFlushDevice(u64),

    /// Checksums for a data range written by this transaction, for a particular store identified by
    /// the u64 object id. A transaction is only valid if these checksums are right. The range is
    /// the device offset the checksums are for.
    ///
    /// A boolean indicates whether this range is being written to for the first time. For overwrite
    /// extents, we only check the checksums for a block if it has been written to for the first
    /// time since the last flush, because otherwise we can't roll it back anyway so it doesn't
    /// matter. For copy-on-write extents, the bool is always true.
    DataChecksums(u64, Range<u64>, crate::checksum::ChecksumsV38, bool),

    /// Commits records in a transaction that borrows metadata space, recording the total bytes
    /// currently held in `ObjectManager::metadata_reservation` (`M_total`).
    CommitBorrowed(u64),
}

#[allow(clippy::large_enum_variant)]
#[derive(Migrate, Serialize, Deserialize, TypeFingerprint, Versioned)]
#[migrate_to_version(JournalRecordV71)]
#[cfg_attr(fuzz, derive(arbitrary::Arbitrary))]
pub enum JournalRecordV70 {
    EndBlock,
    Mutation { object_id: u64, mutation: MutationV70 },
    Commit,
    Discard(u64),
    DidFlushDevice(u64),
    DataChecksums(u64, Range<u64>, crate::checksum::ChecksumsV38, bool),
    CommitBorrowed(u64),
}

#[allow(clippy::large_enum_variant)]
#[derive(Migrate, Serialize, Deserialize, TypeFingerprint, Versioned)]
#[migrate_to_version(JournalRecordV70)]
#[cfg_attr(fuzz, derive(arbitrary::Arbitrary))]
pub enum JournalRecordV69 {
    EndBlock,
    Mutation { object_id: u64, mutation: MutationV69 },
    Commit,
    Discard(u64),
    DidFlushDevice(u64),
    DataChecksums(u64, Range<u64>, crate::checksum::ChecksumsV38, bool),
    CommitBorrowed(u64),
}

#[allow(clippy::large_enum_variant)]
#[derive(Migrate, Serialize, Deserialize, TypeFingerprint, Versioned)]
#[migrate_to_version(JournalRecordV69)]
#[cfg_attr(fuzz, derive(arbitrary::Arbitrary))]
pub enum JournalRecordV68 {
    EndBlock,
    Mutation { object_id: u64, mutation: MutationV68 },
    Commit,
    Discard(u64),
    DidFlushDevice(u64),
    DataChecksums(u64, Range<u64>, crate::checksum::ChecksumsV38, bool),
    CommitBorrowed(u64),
}

#[allow(clippy::large_enum_variant)]
#[derive(Migrate, Clone, Debug, Serialize, Deserialize, TypeFingerprint, Versioned)]
#[migrate_to_version(JournalRecordV68)]
#[cfg_attr(fuzz, derive(arbitrary::Arbitrary))]
pub enum JournalRecordV66 {
    EndBlock,
    Mutation { object_id: u64, mutation: MutationV66 },
    Commit,
    Discard(u64),
    DidFlushDevice(u64),
    DataChecksums(u64, Range<u64>, crate::checksum::ChecksumsV38, bool),
    CommitBorrowed(u64),
}

#[allow(clippy::large_enum_variant)]
#[derive(Migrate, Clone, Debug, Serialize, Deserialize, TypeFingerprint, Versioned)]
#[migrate_to_version(JournalRecordV66)]
pub enum JournalRecordV65 {
    EndBlock,
    Mutation { object_id: u64, mutation: MutationV65 },
    Commit,
    Discard(u64),
    DidFlushDevice(u64),
    DataChecksums(u64, Range<u64>, crate::checksum::ChecksumsV38, bool),
    CommitBorrowed(u64),
}

#[allow(clippy::large_enum_variant)]
#[derive(Migrate, Clone, Debug, Serialize, Deserialize, TypeFingerprint, Versioned)]
#[migrate_to_version(JournalRecordV65)]
pub enum JournalRecordV63 {
    EndBlock,
    Mutation { object_id: u64, mutation: MutationV63 },
    Commit,
    Discard(u64),
    DidFlushDevice(u64),
    DataChecksums(u64, Range<u64>, crate::checksum::ChecksumsV38, bool),
    CommitBorrowed(u64),
}

#[allow(clippy::large_enum_variant)]
#[derive(Migrate, Clone, Debug, Serialize, Deserialize, TypeFingerprint, Versioned)]
#[migrate_to_version(JournalRecordV63)]
pub enum JournalRecordV62 {
    EndBlock,
    Mutation { object_id: u64, mutation: MutationV62 },
    Commit,
    Discard(u64),
    DidFlushDevice(u64),
    DataChecksums(u64, Range<u64>, crate::checksum::ChecksumsV38, bool),
    CommitBorrowed(u64),
}

#[allow(clippy::large_enum_variant)]
#[derive(Migrate, Clone, Debug, Serialize, Deserialize, TypeFingerprint, Versioned)]
#[migrate_to_version(JournalRecordV62)]
pub enum JournalRecordV61 {
    EndBlock,
    Mutation { object_id: u64, mutation: MutationV61 },
    Commit,
    Discard(u64),
    DidFlushDevice(u64),
    DataChecksums(u64, Range<u64>, crate::checksum::ChecksumsV38, bool),
    CommitBorrowed(u64),
}

#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, Serialize, Deserialize, TypeFingerprint, Versioned)]
pub enum JournalRecordV60 {
    EndBlock,
    Mutation { object_id: u64, mutation: MutationV59 },
    Commit,
    Discard(u64),
    DidFlushDevice(u64),
    DataChecksums(u64, Range<u64>, crate::checksum::ChecksumsV38, bool),
}

impl From<JournalRecordV60> for JournalRecordV61 {
    fn from(record: JournalRecordV60) -> Self {
        match record {
            JournalRecordV60::EndBlock => Self::EndBlock,
            JournalRecordV60::Mutation { object_id, mutation } => {
                Self::Mutation { object_id, mutation: mutation.into() }
            }
            JournalRecordV60::Commit => Self::Commit,
            JournalRecordV60::Discard(offset) => Self::Discard(offset),
            JournalRecordV60::DidFlushDevice(offset) => Self::DidFlushDevice(offset),
            JournalRecordV60::DataChecksums(owner, range, checksums, first_write) => {
                Self::DataChecksums(owner, range, checksums, first_write)
            }
        }
    }
}

#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, Serialize, Deserialize, TypeFingerprint, Versioned)]
pub enum JournalRecordV59 {
    EndBlock,
    Mutation { object_id: u64, mutation: MutationV59 },
    Commit,
    Discard(u64),
    DidFlushDevice(u64),
    DataChecksums(Range<u64>, crate::checksum::ChecksumsV38, bool),
}

impl From<JournalRecordV59> for JournalRecordV60 {
    fn from(record: JournalRecordV59) -> Self {
        match record {
            JournalRecordV59::EndBlock => Self::EndBlock,
            JournalRecordV59::Mutation { object_id, mutation } => {
                Self::Mutation { object_id, mutation }
            }
            JournalRecordV59::Commit => Self::Commit,
            JournalRecordV59::Discard(offset) => Self::Discard(offset),
            JournalRecordV59::DidFlushDevice(offset) => Self::DidFlushDevice(offset),
            JournalRecordV59::DataChecksums(range, checksums, first_write) => {
                // `JournalRecordV59::DataChecksums` did not record the owning store ID, so we map
                // it to `INVALID_OBJECT_ID`. During replay, `read_transactions` only permits
                // `INVALID_OBJECT_ID` when `checkpoint.version.major < 60` (rejecting it in V60+
                // records), and `ChecksumList::push` allows an existing `INVALID_OBJECT_ID` entry
                // to be overlapped by a subsequent write (adopting the new `owner_object_id`).
                Self::DataChecksums(INVALID_OBJECT_ID, range, checksums, first_write)
            }
        }
    }
}

#[allow(clippy::large_enum_variant)]
#[derive(Migrate, Clone, Debug, Serialize, Deserialize, TypeFingerprint, Versioned)]
#[migrate_to_version(JournalRecordV59)]
pub enum JournalRecordV57 {
    EndBlock,
    Mutation { object_id: u64, mutation: MutationV57 },
    Commit,
    Discard(u64),
    DidFlushDevice(u64),
    DataChecksums(Range<u64>, crate::checksum::ChecksumsV38, bool),
}

#[allow(clippy::large_enum_variant)]
#[derive(Migrate, Clone, Debug, Serialize, Deserialize, TypeFingerprint, Versioned)]
#[migrate_to_version(JournalRecordV57)]
pub enum JournalRecordV56 {
    EndBlock,
    Mutation { object_id: u64, mutation: MutationV56 },
    Commit,
    Discard(u64),
    DidFlushDevice(u64),
    DataChecksums(Range<u64>, crate::checksum::ChecksumsV38, bool),
}

pub(super) fn journal_handle_options() -> HandleOptions {
    HandleOptions { skip_journal_checks: true, ..Default::default() }
}

/// RAII guard releasing extra journal headroom registered with [`Journal`] on drop.
/// Returning excess reservation bytes to the allocator is deferred until journal compaction.
#[must_use]
pub struct ExtraJournalSpaceGuard {
    journal: Arc<Journal>,
    bytes: u64,
}

impl std::fmt::Debug for ExtraJournalSpaceGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExtraJournalSpaceGuard").field("bytes", &self.bytes).finish()
    }
}

impl Drop for ExtraJournalSpaceGuard {
    fn drop(&mut self) {
        if self.bytes > 0 {
            let _write_guard = self.journal.writer_mutex.lock();
            self.journal.objects.release_extra_journal_space(self.bytes);
        }
    }
}

/// The journal records a stream of mutations that are to be applied to other objects.  At mount
/// time, these records can be replayed into memory.  It provides a way to quickly persist changes
/// without having to make a large number of writes; they can be deferred to a later time (e.g.
/// when a sufficient number have been queued).  It also provides support for transactions, the
/// ability to have mutations that are to be applied atomically together.
pub struct Journal {
    objects: Arc<ObjectManager>,
    hooks: Arc<HooksHandle>,
    handle: OnceLock<DataObjectHandle<ObjectStore>>,
    super_block_manager: SuperBlockManager,
    inner: Mutex<Inner>,
    writer_mutex: Mutex<()>,
    sync_mutex: futures::lock::Mutex<()>,
    trace: AtomicBool,

    // This event is used when we are waiting for a compaction to free up journal space.
    reclaim_event: Event,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CompactionState {
    Idle,
    Running,
    Forced,
}

impl CompactionState {
    fn is_running(self) -> bool {
        !matches!(self, Self::Idle)
    }
}

struct Inner {
    super_block_header: SuperBlockHeader,

    // The offset that we can zero the journal up to now that it is no longer needed.
    zero_offset: Option<u64>,

    // The journal offset that we most recently flushed to the device.
    device_flushed_offset: u64,

    // If true, indicates a DidFlushDevice record is pending.
    needs_did_flush_device: bool,

    // The writer for the journal.
    writer: JournalWriter,

    // Set when a reset is encountered during a read.
    // Used in write_and_apply_mutations() to ensure we write a version first thing after a reset.
    output_reset_version: bool,

    // Waker for the flush task.
    flush_waker: Option<Waker>,

    // Indicates the journal has been terminated.
    terminate: bool,

    // Latched error indicating reason for journal termination if not graceful.
    terminate_reason: Option<Error>,

    // Disable compactions.
    disable_compactions: bool,

    // When true, compactions are paused.
    compactions_paused: bool,

    // Current compaction state.
    compaction_state: CompactionState,

    // Waker for the sync task for when it's waiting for the flush task to finish.
    sync_waker: Option<Waker>,

    // The last offset we flushed to the journal file.
    flushed_offset: u64,

    // The last offset that should be considered valid in the journal file.  Most of the time, this
    // will be the same as `flushed_offset` but at mount time, this could be less and will only be
    // up to the end of the last valid transaction; it won't include transactions that follow that
    // have been discarded.
    valid_to: u64,

    // If, after replaying, we have to discard a number of mutations (because they don't validate),
    // this offset specifies where we need to discard back to.  This is so that when we next replay,
    // we ignore those mutations and continue with new good mutations.
    discard_offset: Option<u64>,

    image_builder_mode: Option<SuperBlockInstance>,

    // If true and `needs_barrier`, issue a pre-barrier on the first device write of each journal
    // write (which happens in multiples of `BLOCK_SIZE`). This ensures that all the corresponding
    // data writes make it to disk before the journal gets written to.
    barriers_enabled: bool,

    // If true, indicates that data write requests have been made to the device since the last
    // journal write.
    needs_barrier: bool,

    // Block-aligned end offset of a partial journal block waiting for deferred sync padding.
    // Tracking the target offset rather than a bool ensures commits that fill the block naturally
    // clear the pending pad instead of padding the next partial block.
    pad_block_end: Option<u64>,
}

impl Inner {
    // Returns whether a deferred sync pad is still pending for the current partial block,
    // clearing `pad_block_end` if subsequent writes have already crossed it.
    fn has_pending_pad(&mut self) -> bool {
        let Some(end) = self.pad_block_end else {
            return false;
        };
        if self.writer.journal_file_checkpoint().file_offset >= end {
            self.pad_block_end = None;
            return false;
        }
        true
    }

    // Pads any incomplete journal block to the next block boundary and clears `pad_block_end`.
    // Returns the pre-padding checkpoint and whether padding was written.
    fn pad_to_block(&mut self) -> (JournalCheckpoint, bool) {
        let checkpoint = self.writer.journal_file_checkpoint();
        let padded = if !BLOCK_SIZE.is_aligned(checkpoint.file_offset) {
            JournalRecord::EndBlock
                .serialize_into(&mut self.writer)
                .expect("serialize EndBlock into Vec cannot fail");
            self.writer.pad_to_block().expect("pad_to_block into Vec cannot fail");
            true
        } else {
            false
        };
        self.pad_block_end = None;
        (checkpoint, padded)
    }

    fn terminate(&mut self, reason: Option<Error>) {
        self.terminate = true;

        if let Some(err) = reason {
            error!(error:? = err; "Terminating journal");
            // Log previous error if one was already set, otherwise latch the error.
            if let Some(prev_err) = self.terminate_reason.as_ref() {
                error!(error:? = prev_err; "Journal previously terminated");
            } else {
                self.terminate_reason = Some(err);
            }
        }

        if let Some(waker) = self.flush_waker.take() {
            waker.wake();
        }
        if let Some(waker) = self.sync_waker.take() {
            waker.wake();
        }
    }
}

pub struct JournalOptions {
    /// In the steady state, the journal should fluctuate between being approximately this number
    /// and twice this number.  New super-blocks will be written every time about this amount is
    /// written to the journal.
    pub reclaim_size: u64,

    // If true, issue a pre-barrier on the first device write of each journal write (which happens
    // in multiples of `BLOCK_SIZE`). This ensures that all the corresponding data writes make it
    // to disk before the journal gets written to.
    pub barriers_enabled: bool,
}

impl Default for JournalOptions {
    fn default() -> Self {
        JournalOptions { reclaim_size: DEFAULT_RECLAIM_SIZE, barriers_enabled: false }
    }
}

struct JournaledTransactions {
    transactions: Vec<JournaledTransaction>,
    device_flushed_offset: u64,
}

/// Indicates whether a replayed transaction borrowed metadata space.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum BorrowedMetadata {
    /// Funded transaction (`JournalRecord::Commit`) that adds `4 * txn_size` to `M_total`.
    #[default]
    None,

    /// V61+ transaction (`JournalRecord::CommitBorrowed(u64)`) that borrowed metadata space,
    /// carrying `M_total` (`metadata_reservation.amount()`).
    Borrowed(u64),

    /// Pre-V61 transaction that contained a `Mutation::UpdateBorrowed(u64)` record.
    LegacyBorrowed(u64),
}

#[derive(Debug, Default)]
pub struct JournaledTransaction {
    pub checkpoint: JournalCheckpoint,
    pub root_parent_mutations: Vec<Mutation>,
    pub root_mutations: Vec<Mutation>,
    /// List of (store_object_id, mutation).
    pub non_root_mutations: Vec<(u64, Mutation)>,
    pub end_offset: u64,
    pub checksums: Vec<JournaledChecksums>,

    /// Records offset + 1 of the matching begin_flush transaction. The +1 is because we want to
    /// ignore the begin flush transaction; we don't need or want to replay it.
    pub end_flush: Option<(/* store_id: */ u64, /* begin offset: */ u64)>,

    /// The volume which was deleted in this transaction, if any.
    pub volume_deleted: Option</* store_id: */ u64>,

    /// Whether this transaction borrowed metadata space.
    pub borrowed_metadata: BorrowedMetadata,

    /// Journal usage (in bytes) for `root_store` mutations in this transaction.
    pub root_journal_usage: u64,

    /// Per-object journal usage (in bytes) for non-root mutations in this transaction.
    pub object_journal_usage: SmallVec<[(u64, u64); 2]>,
}

impl JournaledTransaction {
    fn new(checkpoint: JournalCheckpoint) -> Self {
        Self { checkpoint, ..Default::default() }
    }
}

const VOLUME_DELETED: u64 = u64::MAX;

#[derive(Debug)]
pub struct JournaledChecksums {
    pub owner_object_id: u64,
    pub device_range: Range<u64>,
    pub checksums: Checksums,
    pub first_write: bool,
}

/// Handles for journal-like objects have some additional functionality to manage their extents,
/// since during replay we need to add extents as we find them.
pub trait JournalHandle: ReadObjectHandle {
    /// The end offset of the last extent in the JournalHandle.  Used only for validating extents
    /// (which will be skipped if None is returned).
    /// Note this is equivalent in value to ReadObjectHandle::get_size, when present.
    fn end_offset(&self) -> Option<u64>;
    /// Adds an extent to the current end of the journal stream.
    /// `added_offset` is the offset into the journal of the transaction which added this extent,
    /// used for discard_extents.
    fn push_extent(&mut self, added_offset: u64, device_range: Range<u64>) -> Result<(), Error>;
    /// Discards all extents which were added in a transaction at offset >= |discard_offset|.
    fn discard_extents(&mut self, discard_offset: u64);
}

// Provide a stub implementation for DataObjectHandle so we can use it in
// Journal::read_transactions.  Manual extent management is a NOP (which is OK since presumably the
// DataObjectHandle already knows where its extents live).
impl<S: LocalHandleOwner> JournalHandle for DataObjectHandle<S> {
    fn end_offset(&self) -> Option<u64> {
        None
    }
    fn push_extent(&mut self, _added_offset: u64, _device_range: Range<u64>) -> Result<(), Error> {
        // NOP
        Ok(())
    }
    fn discard_extents(&mut self, _discard_offset: u64) {
        // NOP
    }
}

fn push_journal_extent(
    handle: &mut dyn JournalHandle,
    added_offset: u64,
    extent: &Extent,
    device_offset: u64,
    block_size: BlockSize,
) -> Result<(), Error> {
    let extent_len = extent.length().context("Invalid extent")?;
    ensure!(
        !extent.is_empty() && BLOCK_SIZE.is_aligned(extent) && block_size.is_aligned(extent),
        anyhow!(FxfsError::Inconsistent).context(format!("Invalid journal extent {extent:?}"))
    );
    if let Some(end_offset) = handle.end_offset() {
        if extent.start != end_offset {
            bail!(anyhow!(FxfsError::Inconsistent).context(format!(
                "Unexpected journal extent {extent:?} -> {device_offset}, expected start: \
                 {end_offset}"
            )));
        }
    }
    let device_end = device_offset.checked_add(extent_len).ok_or_else(|| {
        anyhow!(FxfsError::Inconsistent).context(format!(
            "Journal extent device offset overflow: {extent:?} -> {device_offset}"
        ))
    })?;
    handle.push_extent(added_offset, device_offset..device_end)
}

#[fxfs_trace::trace]
impl Journal {
    pub fn new(
        objects: Arc<ObjectManager>,
        options: JournalOptions,
        hooks: Arc<HooksHandle>,
    ) -> Journal {
        assert!(
            options.reclaim_size >= MIN_RECLAIM_SIZE,
            "Journal reclaim_size ({}) must be at least {}",
            options.reclaim_size,
            MIN_RECLAIM_SIZE,
        );
        let starting_checksum = rand::random_range(1..u64::MAX);
        Journal {
            objects: objects,
            hooks,
            handle: OnceLock::new(),
            super_block_manager: SuperBlockManager::new(),
            inner: Mutex::new(Inner {
                super_block_header: SuperBlockHeader::default(),
                zero_offset: None,
                device_flushed_offset: 0,
                needs_did_flush_device: false,
                writer: JournalWriter::new(BLOCK_SIZE, starting_checksum),
                output_reset_version: false,
                flush_waker: None,
                terminate: false,
                terminate_reason: None,
                disable_compactions: false,
                compactions_paused: false,
                compaction_state: CompactionState::Idle,
                sync_waker: None,
                flushed_offset: 0,
                valid_to: 0,
                discard_offset: None,
                image_builder_mode: None,
                barriers_enabled: options.barriers_enabled,
                needs_barrier: false,
                pad_block_end: None,
            }),
            writer_mutex: Mutex::new(()),
            sync_mutex: futures::lock::Mutex::new(()),
            trace: AtomicBool::new(false),
            reclaim_event: Event::new(),
        }
    }

    pub fn set_trace(&self, trace: bool) {
        let old_value = self.trace.swap(trace, Ordering::Relaxed);
        if trace != old_value {
            info!(trace; "J: trace");
        }
    }

    pub fn set_image_builder_mode(&self, mode: Option<SuperBlockInstance>) {
        self.inner.lock().image_builder_mode = mode;
        if let Some(instance) = mode {
            *self.super_block_manager.next_instance.lock() = instance;
        }
    }

    pub fn image_builder_mode(&self) -> Option<SuperBlockInstance> {
        self.inner.lock().image_builder_mode
    }

    #[cfg(feature = "migration")]
    pub fn set_filesystem_uuid(&self, uuid: &[u8; 16]) -> Result<(), Error> {
        ensure!(
            self.inner.lock().image_builder_mode.is_some(),
            "Can only set filesystem uuid in image builder mode."
        );
        self.inner.lock().super_block_header.guid.0 = uuid::Uuid::from_bytes(*uuid);
        Ok(())
    }

    pub(crate) async fn read_superblocks(
        &self,
        device: Arc<dyn Device>,
        block_size: BlockSize,
    ) -> Result<(SuperBlockHeader, ObjectStore), Error> {
        self.super_block_manager.load(device, block_size).await
    }

    /// Used during replay to validate a mutation.  This should return false if the mutation is not
    /// valid and should not be applied.  This could be for benign reasons: e.g. the device flushed
    /// data out-of-order, or because of a malicious actor.
    fn validate_mutation(
        &self,
        mutation: &Mutation,
        block_size: BlockSize,
        device_size: u64,
    ) -> bool {
        match mutation {
            Mutation::ObjectStore(ObjectStoreMutation {
                item:
                    Item {
                        key:
                            ObjectKey {
                                data: ObjectKeyData::Attribute(_, AttributeKey::Extent(extent)),
                                ..
                            },
                        value: ObjectValue::Extent(ExtentValue::Some { device_offset, mode, .. }),
                        ..
                    },
                ..
            }) => {
                if extent.is_empty() || !block_size.is_aligned(extent) {
                    return false;
                }
                let len = extent.length().unwrap();
                if let ExtentMode::Cow(checksums) = mode {
                    if checksums.len() > 0 {
                        if len % checksums.len() as u64 != 0 {
                            return false;
                        }
                        if !block_size.is_aligned(len / checksums.len() as u64) {
                            return false;
                        }
                    }
                }
                if !block_size.is_aligned(device_offset)
                    || *device_offset >= device_size
                    || device_size - *device_offset < len
                {
                    return false;
                }
            }
            Mutation::ObjectStore(_) => {}
            Mutation::EncryptedObjectStore(_) => {}
            Mutation::Allocator(AllocatorMutation::Allocate { device_range, owner_object_id }) => {
                return !device_range.is_empty()
                    && *owner_object_id != INVALID_OBJECT_ID
                    && device_range.end <= device_size;
            }
            Mutation::Allocator(AllocatorMutation::Deallocate {
                device_range,
                owner_object_id,
            }) => {
                // `ChecksumList::mark_deallocated` (via `update_checksum_list`) requires
                // `device_range` to be aligned to `block_size` (otherwise its `debug_assert!`
                // panics and per-block checksum indexing would truncate partial blocks).
                return !device_range.is_empty()
                    && block_size.is_aligned(&device_range.0)
                    && *owner_object_id != INVALID_OBJECT_ID
                    && device_range.end <= device_size;
            }
            Mutation::Allocator(AllocatorMutation::MarkForDeletion(owner_object_id)) => {
                return *owner_object_id != INVALID_OBJECT_ID;
            }
            Mutation::Allocator(AllocatorMutation::SetLimit { owner_object_id, .. }) => {
                return *owner_object_id != INVALID_OBJECT_ID;
            }
            Mutation::BeginFlush => {}
            Mutation::EndFlush(_) => {}
            Mutation::DeleteVolume => {}
            Mutation::UpdateBorrowed(_) => {}
            Mutation::UpdateMutationsKey(_) => {}
            Mutation::CreateInternalDir(owner_object_id) => {
                return *owner_object_id != INVALID_OBJECT_ID;
            }
        }
        true
    }

    /// Updates `checksum_list` for a single validated journal mutation.
    ///
    /// # Panics
    ///
    /// Panics if `mutation` has not passed `validate_mutation` (specifically, in debug builds if a
    /// `Deallocate` range is not aligned to `block_size`, or if `MarkForDeletion` carries
    /// `INVALID_OBJECT_ID`).
    fn update_checksum_list(
        &self,
        journal_offset: u64,
        mutation: &Mutation,
        checksum_list: &mut ChecksumList,
    ) -> Result<(), Error> {
        match mutation {
            Mutation::ObjectStore(_) => {}
            Mutation::Allocator(AllocatorMutation::Deallocate { device_range, .. }) => {
                // Cannot panic on unaligned ranges: callers validate with `validate_mutation`.
                checksum_list.mark_deallocated(journal_offset, device_range.clone().into());
            }
            Mutation::Allocator(AllocatorMutation::MarkForDeletion(owner_object_id)) => {
                checksum_list.mark_for_deletion(journal_offset, *owner_object_id);
            }
            _ => {}
        }
        Ok(())
    }

    /// Reads the latest super-block, and then replays journaled records.  On success, the root
    /// parent store, root store, and allocator are registered with `ObjectManager`.
    #[trace]
    pub async fn replay(
        &self,
        filesystem: Arc<FxFilesystem>,
        on_new_allocator: Option<Box<dyn Fn(Arc<Allocator>) + Send + Sync>>,
    ) -> Result<(), Error> {
        let block_size = filesystem.block_size();

        let (super_block, root_parent) =
            self.super_block_manager.load(filesystem.device(), block_size).await?;

        let root_parent = Arc::new(ObjectStore::attach_filesystem(root_parent, filesystem.clone()));

        self.objects.set_root_parent_store(root_parent.clone());
        let allocator =
            Arc::new(Allocator::new(filesystem.clone(), super_block.allocator_object_id));
        if let Some(on_new_allocator) = on_new_allocator {
            on_new_allocator(allocator.clone());
        }
        self.objects.set_allocator(allocator.clone());
        self.objects.init_replay_metadata_reservation(
            super_block.journal_checkpoint.version,
            &super_block.reserved_metadata_space,
        );
        self.objects.set_last_end_offset(super_block.super_block_journal_file_offset);
        {
            let mut inner = self.inner.lock();
            inner.super_block_header = super_block.clone();
        }

        let device = filesystem.device();

        let mut handle;
        {
            let checkpoint_offset = super_block.journal_checkpoint.file_offset;
            let aligned_offset = BLOCK_SIZE.align_down(checkpoint_offset);
            let root_parent_layer = root_parent.tree().mutable_layer();
            let mut iter = root_parent_layer.seek(Bound::Included(&ObjectKey::attribute(
                super_block.journal_object_id,
                AttributeId::DATA,
                AttributeKey::Extent(Extent::search_key_from_offset(aligned_offset)),
            )));
            let start_offset = match iter.get().and_then(Into::into) {
                Some((object_id, AttributeId::DATA, extent, ExtentValue::Some { .. }))
                    if object_id == super_block.journal_object_id
                        && extent.start <= aligned_offset
                        && BLOCK_SIZE.is_aligned(extent.start)
                        && block_size.is_aligned(extent.start) =>
                {
                    extent.start
                }
                _ => {
                    bail!(anyhow!(FxfsError::Inconsistent).context(format!(
                        "Missing or invalid journal extent for checkpoint offset \
                         {checkpoint_offset}"
                    )));
                }
            };
            handle = BootstrapObjectHandle::new_with_start_offset(
                super_block.journal_object_id,
                device.clone(),
                start_offset,
            );
            while let Some(item) = iter.get() {
                if !match item.into() {
                    Some((
                        object_id,
                        AttributeId::DATA,
                        extent,
                        ExtentValue::Some { device_offset, .. },
                    )) if object_id == super_block.journal_object_id => {
                        push_journal_extent(
                            &mut handle,
                            0, // We never discard extents from the root parent store.
                            extent,
                            *device_offset,
                            block_size,
                        )?;
                        true
                    }
                    _ => false,
                } {
                    break;
                }
                iter.advance().await.context("Failed to advance root parent store iterator")?;
            }
        }

        // `start_offset <= BLOCK_SIZE.align_down(super_block.journal_checkpoint.file_offset)` and
        // is block-aligned, so `JournalReader` only reads at offsets `>= handle.start_offset`.
        let mut reader = JournalReader::new(handle, &super_block.journal_checkpoint);
        let JournaledTransactions { mut transactions, device_flushed_offset } = self
            .read_transactions(&mut reader, None, INVALID_OBJECT_ID)
            .await
            .context("Reading transactions for replay")?;

        // Validate all the mutations.
        let device_size = device.size();
        let mut checksum_list = ChecksumList::new(device_flushed_offset, block_size, device_size);
        let mut valid_to = reader.journal_file_checkpoint().file_offset;
        'bad_replay: for JournaledTransaction {
            checkpoint,
            root_parent_mutations,
            root_mutations,
            non_root_mutations,
            checksums,
            ..
        } in &transactions
        {
            for JournaledChecksums { owner_object_id, device_range, checksums, first_write } in
                checksums
            {
                checksum_list
                    .push(
                        checkpoint.file_offset,
                        *owner_object_id,
                        device_range.clone(),
                        checksums.maybe_as_ref().context("Malformed checksums")?,
                        *first_write,
                    )
                    .context("Pushing journal checksum records to checksum list")?;
            }
            for mutation in root_parent_mutations
                .iter()
                .chain(root_mutations)
                .chain(non_root_mutations.iter().map(|(_, m)| m))
            {
                if !self.validate_mutation(mutation, block_size, device_size) {
                    info!(mutation:?; "Stopping replay at bad mutation");
                    valid_to = checkpoint.file_offset;
                    break 'bad_replay;
                }
                // `validate_mutation` above guarantees `update_checksum_list`'s preconditions
                // (including `block_size` alignment for `Deallocate`).
                self.update_checksum_list(checkpoint.file_offset, &mutation, &mut checksum_list)?;
            }
        }

        // Validate the checksums. Note if barriers are enabled, there will be no checksums in
        // practice to verify.
        // This won't panic: `checksum_list` was created above with `filesystem.block_size()`
        // (which is a multiple of `device.block_size()` and fits in `device`'s transfer buffer
        // allocator) and `device.size()`.
        let valid_to = checksum_list
            .verify(device.as_ref(), valid_to)
            .await
            .context("Failed to validate checksums")?;

        // Apply the mutations...

        let mut last_checkpoint = reader.journal_file_checkpoint();
        let mut journal_offsets = super_block.journal_file_offsets.clone();

        // Start with the root-parent mutations, and also determine the journal offsets for all
        // other objects.
        for (
            index,
            JournaledTransaction {
                checkpoint,
                root_parent_mutations,
                end_flush,
                volume_deleted,
                ..
            },
        ) in transactions.iter_mut().enumerate()
        {
            if checkpoint.file_offset >= valid_to {
                last_checkpoint = checkpoint.clone();

                // Truncate the transactions so we don't need to worry about them on the next pass.
                transactions.truncate(index);
                break;
            }

            let context = ApplyContext { mode: ApplyMode::Replay, checkpoint: checkpoint.clone() };
            for mutation in root_parent_mutations.drain(..) {
                self.objects
                    .apply_mutation(
                        super_block.root_parent_store_object_id,
                        mutation,
                        &context,
                        AssocObj::None,
                    )
                    .context("Failed to replay root parent store mutations")?;
            }

            if let Some((object_id, journal_offset)) = end_flush {
                journal_offsets.insert(*object_id, *journal_offset);
            }

            if let Some(object_id) = volume_deleted {
                journal_offsets.insert(*object_id, VOLUME_DELETED);
            }
        }

        // Now we can open the root store.
        let root_store = ObjectStore::open(&root_parent, super_block.root_store_object_id, None)
            .await
            .context("Unable to open root store")?;

        ensure!(
            !root_store.is_encrypted(),
            anyhow!(FxfsError::Inconsistent).context("Root store is encrypted")
        );
        self.objects.set_root_store(root_store);

        let root_store_offset =
            journal_offsets.get(&super_block.root_store_object_id).copied().unwrap_or(0);

        // Now replay the root store mutations.
        for JournaledTransaction {
            checkpoint,
            root_mutations,
            root_journal_usage,
            borrowed_metadata,
            ..
        } in &mut transactions
        {
            if checkpoint.file_offset < root_store_offset {
                continue;
            }

            let context = ApplyContext { mode: ApplyMode::Replay, checkpoint: checkpoint.clone() };
            for mutation in root_mutations.drain(..) {
                self.objects
                    .apply_mutation(
                        super_block.root_store_object_id,
                        mutation,
                        &context,
                        AssocObj::None,
                    )
                    .context("Failed to replay root store mutations")?;
            }
            if *root_journal_usage > 0 {
                self.objects.record_replayed_journal_usage(
                    super_block.root_store_object_id,
                    *root_journal_usage,
                    *borrowed_metadata,
                );
            }
        }

        // Now we can open the allocator.
        allocator.open().await.context("Failed to open allocator")?;

        // Now replay all other mutations.
        for JournaledTransaction {
            checkpoint,
            non_root_mutations,
            end_offset,
            borrowed_metadata,
            object_journal_usage,
            ..
        } in transactions
        {
            self.objects
                .replay_mutations(
                    non_root_mutations,
                    &object_journal_usage,
                    &journal_offsets,
                    &ApplyContext { mode: ApplyMode::Replay, checkpoint },
                    end_offset,
                    borrowed_metadata,
                )
                .await
                .context("Failed to replay mutations")?;
        }

        allocator.on_replay_complete().await.context("Failed to complete replay for allocator")?;

        let discarded_to =
            if last_checkpoint.file_offset != reader.journal_file_checkpoint().file_offset {
                Some(reader.journal_file_checkpoint().file_offset)
            } else {
                None
            };

        // Configure the journal writer so that we can continue.
        {
            if last_checkpoint.file_offset < super_block.super_block_journal_file_offset {
                return Err(anyhow!(FxfsError::Inconsistent).context(format!(
                    "journal replay cut short; journal finishes at {}, but super-block was \
                     written at {}",
                    last_checkpoint.file_offset, super_block.super_block_journal_file_offset
                )));
            }
            let handle = ObjectStore::open_object(
                &root_parent,
                super_block.journal_object_id,
                journal_handle_options(),
            )
            .await
            .with_context(|| {
                format!(
                    "Failed to open journal file (object id: {})",
                    super_block.journal_object_id
                )
            })?;
            let _ = self.handle.set(handle);
            let mut inner = self.inner.lock();
            reader.skip_to_end_of_block();
            let mut writer_checkpoint = reader.journal_file_checkpoint();

            // Make sure we don't accidentally use the reader from now onwards.
            std::mem::drop(reader);

            // Reset the stream to indicate that we've remounted the journal.
            writer_checkpoint.checksum ^= RESET_XOR;
            writer_checkpoint.version = LATEST_VERSION;
            inner.flushed_offset = writer_checkpoint.file_offset;

            // When we open the filesystem as writable, we flush the device.
            inner.device_flushed_offset = inner.flushed_offset;

            inner.writer.seek(writer_checkpoint);
            inner.output_reset_version = true;
            inner.valid_to = last_checkpoint.file_offset;
            if last_checkpoint.file_offset < inner.flushed_offset {
                inner.discard_offset = Some(last_checkpoint.file_offset);
            }
        }

        self.objects
            .on_replay_complete()
            .await
            .context("Failed to complete replay for object manager")?;

        let required = self.objects.required_reservation();
        let borrowed = self.objects.borrowed_metadata_space();
        info!(
            checkpoint = last_checkpoint.file_offset,
            discarded_to,
            metadata_reservation:% =
                format_args!("{}({} - {})", required - borrowed, required, borrowed),
            tree_borrowed:? = self.objects.trees_borrowed();
            "replay complete"
        );
        Ok(())
    }

    async fn read_transactions(
        &self,
        reader: &mut JournalReader,
        end_offset: Option<u64>,
        object_id_filter: u64,
    ) -> Result<JournaledTransactions, Error> {
        let mut transactions = Vec::new();
        let (
            mut device_flushed_offset,
            root_parent_store_object_id,
            root_store_object_id,
            allocator_object_id,
        ) = {
            let super_block = &self.inner.lock().super_block_header;
            (
                super_block.super_block_journal_file_offset,
                super_block.root_parent_store_object_id,
                super_block.root_store_object_id,
                super_block.allocator_object_id,
            )
        };
        let mut current_transaction = None;
        let mut begin_flush_offsets = HashMap::default();
        let mut stores_deleted = HashSet::new();
        loop {
            // Cache the checkpoint before we deserialize a record.
            let checkpoint = reader.journal_file_checkpoint();
            if let Some(end_offset) = end_offset {
                if checkpoint.file_offset >= end_offset {
                    break;
                }
            }
            let result = reader
                .deserialize::<JournalRecord>()
                .await
                .context("Failed to deserialize journal record")?;
            match result {
                ReadResult::Reset(_) => {
                    if current_transaction.is_some() {
                        current_transaction = None;
                        transactions.pop();
                    }
                    let offset = reader.journal_file_checkpoint().file_offset;
                    if offset > device_flushed_offset {
                        device_flushed_offset = offset;
                    }
                }
                ReadResult::Some(record) => match record {
                    JournalRecord::EndBlock => {
                        reader.skip_to_end_of_block();
                    }
                    JournalRecord::Mutation { object_id, mutation } => {
                        let record_start_offset = checkpoint.file_offset;
                        let current_transaction = match current_transaction.as_mut() {
                            None => {
                                transactions.push(JournaledTransaction::new(checkpoint));
                                current_transaction = transactions.last_mut();
                                current_transaction.as_mut().unwrap()
                            }
                            Some(transaction) => transaction,
                        };

                        if stores_deleted.contains(&object_id) {
                            bail!(
                                anyhow!(FxfsError::Inconsistent)
                                    .context("Encountered mutations for deleted store")
                            );
                        }

                        match &mutation {
                            Mutation::BeginFlush => {
                                begin_flush_offsets
                                    .insert(object_id, current_transaction.checkpoint.file_offset);
                            }
                            Mutation::EndFlush(_) => {
                                if let Some(offset) = begin_flush_offsets.remove(&object_id) {
                                    if let Some(deleted_volume) =
                                        &current_transaction.volume_deleted
                                    {
                                        if *deleted_volume == object_id {
                                            bail!(anyhow!(FxfsError::Inconsistent).context(
                                                "Multiple EndFlush/DeleteVolume mutations in a \
                                                single transaction for the same object"
                                            ));
                                        }
                                    }
                                    // `BeginFlush` seals the object's in-memory mutable layer so
                                    // all mutations prior to `BeginFlush` are written to the new
                                    // layer file referenced by `EndFlush`. Transactions committed
                                    // after `BeginFlush` (starting at `>= offset + 1`) are written
                                    // to the new mutable layer and must still be replayed; the
                                    // `BeginFlush` transaction itself at `offset` has no remaining
                                    // mutations to replay once `EndFlush` commits.
                                    if current_transaction
                                        .end_flush
                                        .replace((object_id, offset + 1))
                                        .is_some()
                                    {
                                        bail!(anyhow!(FxfsError::Inconsistent).context(
                                            "Multiple EndFlush mutations in a \
                                             single transaction"
                                        ));
                                    }
                                }
                            }
                            Mutation::DeleteVolume => {
                                ensure!(
                                    object_id != INVALID_OBJECT_ID
                                        && object_id != root_parent_store_object_id
                                        && object_id != root_store_object_id
                                        && object_id != allocator_object_id,
                                    anyhow!(FxfsError::Inconsistent).context(format!(
                                        "Invalid object_id {object_id} for DeleteVolume"
                                    ))
                                );
                                if let Some((flushed_object, _)) = &current_transaction.end_flush {
                                    if *flushed_object == object_id {
                                        bail!(anyhow!(FxfsError::Inconsistent).context(
                                            "Multiple EndFlush/DeleteVolume mutations in a \
                                                single transaction for the same object"
                                        ));
                                    }
                                }
                                if current_transaction.volume_deleted.replace(object_id).is_some() {
                                    bail!(anyhow!(FxfsError::Inconsistent).context(
                                        "Multiple DeleteVolume mutations in a single \
                                         transaction"
                                    ));
                                }
                                stores_deleted.insert(object_id);
                            }
                            Mutation::UpdateBorrowed(borrowed) => {
                                ensure!(
                                    object_id == 0,
                                    anyhow!(FxfsError::Inconsistent)
                                        .context("Invalid object_id for UpdateBorrowed")
                                );
                                current_transaction.borrowed_metadata =
                                    BorrowedMetadata::LegacyBorrowed(*borrowed);
                                continue;
                            }
                            _ => {}
                        }

                        let record_len =
                            reader.journal_file_checkpoint().file_offset - record_start_offset;

                        // If this mutation doesn't need to be applied, don't bother adding it
                        // to the transaction.
                        if (object_id_filter == INVALID_OBJECT_ID || object_id_filter == object_id)
                            && self.should_apply(object_id, &current_transaction.checkpoint)
                        {
                            if object_id == root_parent_store_object_id {
                                current_transaction.root_parent_mutations.push(mutation);
                            } else if object_id == root_store_object_id {
                                if mutation.counts_towards_object_journal_usage() {
                                    current_transaction.root_journal_usage += record_len;
                                }
                                current_transaction.root_mutations.push(mutation);
                            } else {
                                if mutation.counts_towards_object_journal_usage() {
                                    if let Some((last_id, usage)) =
                                        current_transaction.object_journal_usage.last_mut()
                                        && *last_id == object_id
                                    {
                                        *usage += record_len;
                                    } else if let Some((_, usage)) = current_transaction
                                        .object_journal_usage
                                        .iter_mut()
                                        .find(|(id, _)| *id == object_id)
                                    {
                                        *usage += record_len;
                                    } else {
                                        current_transaction
                                            .object_journal_usage
                                            .push((object_id, record_len));
                                    }
                                }
                                current_transaction.non_root_mutations.push((object_id, mutation));
                            }
                        }
                    }
                    JournalRecord::DataChecksums(
                        owner_object_id,
                        device_range,
                        checksums,
                        first_write,
                    ) => {
                        ensure!(
                            checkpoint.version.major < 60 || owner_object_id != INVALID_OBJECT_ID,
                            anyhow!(FxfsError::Inconsistent)
                                .context("Invalid owner_object_id in DataChecksums")
                        );
                        if stores_deleted.contains(&owner_object_id) {
                            bail!(
                                anyhow!(FxfsError::Inconsistent)
                                    .context("Encountered DataChecksums for deleted store")
                            );
                        }
                        let current_transaction = match current_transaction.as_mut() {
                            None => {
                                transactions.push(JournaledTransaction::new(checkpoint));
                                current_transaction = transactions.last_mut();
                                current_transaction.as_mut().unwrap()
                            }
                            Some(transaction) => transaction,
                        };
                        current_transaction.checksums.push(JournaledChecksums {
                            owner_object_id,
                            device_range,
                            checksums,
                            first_write,
                        });
                    }
                    JournalRecord::Commit | JournalRecord::CommitBorrowed(_) => {
                        // `pre_commit` can emit an empty `Borrowed` transaction
                        // (`CommitBorrowed` with no mutations) when `needs_borrow_for_journal`
                        // is true after a journal reset or discard. Recording it during full
                        // journal replay advances `last_end_offset` so that a subsequent funded
                        // transaction is not charged for the discarded/padded journal range.
                        if current_transaction.is_none()
                            && object_id_filter == INVALID_OBJECT_ID
                            && matches!(record, JournalRecord::CommitBorrowed(_))
                        {
                            transactions.push(JournaledTransaction::new(checkpoint));
                            current_transaction = transactions.last_mut();
                        }
                        if let Some(&mut JournaledTransaction {
                            ref checkpoint,
                            ref root_parent_mutations,
                            ref mut end_offset,
                            ref mut borrowed_metadata,
                            ..
                        }) = current_transaction.take()
                        {
                            for mutation in root_parent_mutations {
                                // Snoop the mutations for any that might apply to the journal
                                // file so that we can pass them to the reader so that it can
                                // read the journal file.
                                if let Mutation::ObjectStore(ObjectStoreMutation {
                                    item:
                                        Item {
                                            key:
                                                ObjectKey {
                                                    object_id,
                                                    data:
                                                        ObjectKeyData::Attribute(
                                                            AttributeId::DATA,
                                                            AttributeKey::Extent(extent),
                                                        ),
                                                    ..
                                                },
                                            value:
                                                ObjectValue::Extent(ExtentValue::Some {
                                                    device_offset,
                                                    ..
                                                }),
                                            ..
                                        },
                                    ..
                                }) = mutation
                                {
                                    // Add the journal extents we find on the way to our
                                    // reader.
                                    let handle = reader.handle();
                                    if *object_id != handle.object_id() {
                                        continue;
                                    }
                                    push_journal_extent(
                                        handle,
                                        checkpoint.file_offset,
                                        extent,
                                        *device_offset,
                                        self.objects.root_parent_store().block_size(),
                                    )?;
                                }
                            }
                            *end_offset = reader.journal_file_checkpoint().file_offset;
                            if let JournalRecord::CommitBorrowed(borrowed) = record {
                                *borrowed_metadata = BorrowedMetadata::Borrowed(borrowed);
                            }
                        }
                    }
                    JournalRecord::Discard(offset) => {
                        if offset == 0 {
                            bail!(
                                anyhow!(FxfsError::Inconsistent)
                                    .context("Invalid offset for Discard")
                            );
                        }
                        if let Some(transaction) = current_transaction.as_ref() {
                            if transaction.checkpoint.file_offset < offset {
                                // Odd, but OK.
                                continue;
                            }
                        }
                        current_transaction = None;
                        while let Some(transaction) = transactions.last() {
                            if transaction.checkpoint.file_offset < offset {
                                break;
                            }
                            transactions.pop();
                        }
                        reader.handle().discard_extents(offset);
                    }
                    JournalRecord::DidFlushDevice(offset) => {
                        if offset > device_flushed_offset {
                            device_flushed_offset = offset;
                        }
                    }
                },

                // This is expected when we reach the end of the journal stream.
                ReadResult::ChecksumMismatch => break,
            }
        }

        // Discard any uncommitted transaction.
        if current_transaction.is_some() {
            transactions.pop();
        }

        Ok(JournaledTransactions { transactions, device_flushed_offset })
    }

    /// Creates an empty filesystem with the minimum viable objects (including a root parent and
    /// root store but no further child stores).
    pub async fn init_empty(&self, filesystem: Arc<FxFilesystem>) -> Result<(), Error> {
        // The following constants are only used at format time. When mounting, the recorded values
        // in the superblock should be used.  The root parent store does not have a parent, but
        // needs an object ID to be registered with ObjectManager, so it cannot collide (i.e. have
        // the same object ID) with any objects in the root store that use the journal to track
        // mutations.
        const INIT_ROOT_PARENT_STORE_OBJECT_ID: u64 = 3;
        const INIT_ROOT_STORE_OBJECT_ID: u64 = 4;
        const INIT_ALLOCATOR_OBJECT_ID: u64 = 5;

        info!(device_size = filesystem.device().size(); "Formatting");

        let checkpoint = JournalCheckpoint {
            version: LATEST_VERSION,
            ..self.inner.lock().writer.journal_file_checkpoint()
        };

        let mut current_generation = 1;
        if filesystem.options().image_builder_mode.is_some() {
            // Note that in non-image_builder_mode we write both superblocks when we format
            // (in FxFilesystemBuilder::open). In image_builder_mode we only write once at the end
            // as part of finalize(), which is why we must make sure the generation we write is
            // newer than any existing generation.

            // Note: This should is the *filesystem* block size, not the device block size which
            // is currently always 4096 (https://fxbug.dev/42063349)
            let block_size = filesystem.block_size();
            match self.read_superblocks(filesystem.device(), block_size).await {
                Ok((super_block, _)) => {
                    log::info!(
                        "Found existing superblock with generation {}. Bumping by 1.",
                        super_block.generation
                    );
                    current_generation = super_block.generation.wrapping_add(1);
                }
                Err(e)
                    if FxfsError::Inconsistent.matches(&e)
                        || FxfsError::InvalidVersion.matches(&e) =>
                {
                    // It's not unusual to fail to read superblocks when formatting a new or
                    // previously unformatted/corrupt filesystem.
                }
                Err(e) => return Err(e),
            }
        }

        let root_parent = ObjectStore::new_empty(
            None,
            INIT_ROOT_PARENT_STORE_OBJECT_ID,
            filesystem.clone(),
            None,
        );
        self.objects.set_root_parent_store(root_parent.clone());

        let allocator = Arc::new(Allocator::new(filesystem.clone(), INIT_ALLOCATOR_OBJECT_ID));
        self.objects.set_allocator(allocator.clone());
        self.objects.init_metadata_reservation()?;

        let journal_handle;
        let super_block_a_handle;
        let super_block_b_handle;
        let root_store;
        let mut transaction = root_parent
            .new_transaction(
                lock_keys![],
                Options { skip_journal_checks: true, ..Default::default() },
            )
            .await?;
        root_store = root_parent
            .new_child_store(
                &mut transaction,
                NewChildStoreOptions { object_id: INIT_ROOT_STORE_OBJECT_ID, ..Default::default() },
                None,
            )
            .await
            .context("new_child_store")?;
        self.objects.set_root_store(root_store.clone());

        allocator.create(&mut transaction).await?;

        // Create the super-block objects...
        super_block_a_handle = ObjectStore::create_object_with_id(
            &root_store,
            &mut transaction,
            ReservedId::new(&root_store, NonZero::new(SuperBlockInstance::A.object_id()).unwrap()),
            HandleOptions::default(),
            None,
        )
        .context("create super block")?;
        root_store.update_last_object_id(SuperBlockInstance::A.object_id());
        super_block_a_handle
            .extend(&mut transaction, SuperBlockInstance::A.first_extent())
            .await
            .context("extend super block")?;
        super_block_b_handle = ObjectStore::create_object_with_id(
            &root_store,
            &mut transaction,
            ReservedId::new(&root_store, NonZero::new(SuperBlockInstance::B.object_id()).unwrap()),
            HandleOptions::default(),
            None,
        )
        .context("create super block")?;
        root_store.update_last_object_id(SuperBlockInstance::B.object_id());
        super_block_b_handle
            .extend(&mut transaction, SuperBlockInstance::B.first_extent())
            .await
            .context("extend super block")?;

        // the journal object...
        journal_handle = ObjectStore::create_object(
            &root_parent,
            &mut transaction,
            journal_handle_options(),
            None,
        )
        .await
        .context("create journal")?;
        if self.inner.lock().image_builder_mode.is_none() {
            for super_block in [&super_block_a_handle, &super_block_b_handle] {
                let mut file_range =
                    MIN_SUPER_BLOCK_SIZE..MIN_SUPER_BLOCK_SIZE + SUPER_BLOCK_CHUNK_SIZE;
                super_block
                    .preallocate_range(&mut transaction, &mut file_range)
                    .await
                    .context("preallocate super block")?;
                if file_range.start < file_range.end {
                    bail!("preallocate_range returned too little space");
                }
            }
            let mut file_range = 0..self.chunk_size();
            journal_handle
                .preallocate_range(&mut transaction, &mut file_range)
                .await
                .context("preallocate journal")?;
            if file_range.start < file_range.end {
                bail!("preallocate_range returned too little space");
            }
        }

        // Write the root store object info.
        root_store.create(&mut transaction, None, None).await?;

        // The root parent graveyard.
        root_parent.set_graveyard_directory_object_id(
            Graveyard::create(&mut transaction, &root_parent).await?,
        );

        transaction.commit().await?;

        self.inner.lock().super_block_header = SuperBlockHeader::new(
            current_generation,
            root_parent.store_object_id(),
            root_parent.graveyard_directory_object_id(),
            root_store.store_object_id(),
            allocator.object_id(),
            journal_handle.object_id(),
            checkpoint,
            /* earliest_version: */ LATEST_VERSION,
        );

        // Initialize the journal writer.
        let _ = self.handle.set(journal_handle);
        Ok(())
    }

    /// Finalizes a filesystem built in `image_builder_mode` by preallocating the journal, flushing
    /// all in-memory object store mutations to layer files, funding the metadata reservation for
    /// those layers, and writing the super-block.
    pub async fn finalize_image_builder(&self) -> Result<(), Error> {
        let root_store = self.objects.root_store();
        let super_block_a = ObjectStore::open_object(
            &root_store,
            SuperBlockInstance::A.object_id(),
            HandleOptions { skip_journal_checks: true, ..Default::default() },
        )
        .await
        .context("open super block A")?;
        let super_block_b = ObjectStore::open_object(
            &root_store,
            SuperBlockInstance::B.object_id(),
            HandleOptions { skip_journal_checks: true, ..Default::default() },
        )
        .await
        .context("open super block B")?;
        let handle = self.handle.get().unwrap();
        let mut transaction = handle
            .store()
            .new_transaction(
                lock_keys![
                    LockKey::object(root_store.store_object_id(), super_block_a.object_id()),
                    LockKey::object(root_store.store_object_id(), super_block_b.object_id()),
                    LockKey::object(handle.store().store_object_id(), handle.object_id()),
                ],
                Options { skip_journal_checks: true, ..Default::default() },
            )
            .await?;
        for super_block in [&super_block_a, &super_block_b] {
            let mut file_range =
                MIN_SUPER_BLOCK_SIZE..MIN_SUPER_BLOCK_SIZE + SUPER_BLOCK_CHUNK_SIZE;
            super_block
                .preallocate_range(&mut transaction, &mut file_range)
                .await
                .context("preallocate super block")?;
            if file_range.start < file_range.end {
                bail!("preallocate_range returned too little space");
            }
        }
        let mut file_range = 0..self.chunk_size();
        handle
            .preallocate_range(&mut transaction, &mut file_range)
            .await
            .context("preallocate journal")?;
        if file_range.start < file_range.end {
            bail!("preallocate_range returned too little space");
        }
        transaction.commit().await?;

        {
            let mut inner = self.inner.lock();
            inner.image_builder_mode = None;
            inner.compaction_state = CompactionState::Forced;
        }
        scopeguard::defer! {
            let mut inner = self.inner.lock();
            inner.compaction_state = CompactionState::Idle;
            if let Some(waker) = inner.flush_waker.take() {
                waker.wake();
            }
            self.reclaim_event.notify(usize::MAX);
        }

        let earliest_version = self
            .objects
            .flush(FlushReason::Journal(ForceMajor::False))
            .await
            .context("Failed to flush objects")?;
        self.inner.lock().super_block_header.earliest_version = earliest_version;

        // In image builder mode, transactions borrow metadata space and allocate directly from the
        // allocator rather than from `metadata_reservation`. Now that all stores have been flushed
        // and their layer sizes are known, top up `metadata_reservation` to
        // `required_reservation()` so that the finalized image starts with a fully funded metadata
        // reservation.
        let reservation = self.objects.metadata_reservation();
        let needed = self.objects.required_reservation().saturating_sub(reservation.amount());
        if needed > 0 {
            reservation.add(
                self.objects
                    .allocator()
                    .reserve(None, needed)
                    .ok_or(FxfsError::NoSpace)
                    .context("Failed to reserve metadata space in image builder mode")?
                    .forget(),
            );
        }

        self.write_super_block().await.context("Failed to write superblock")
    }

    pub async fn init_superblocks(&self) -> Result<(), Error> {
        // Overwrite both superblocks.
        for _ in 0..2 {
            self.write_super_block().await?;
        }
        Ok(())
    }

    /// Takes a snapshot of all journaled transactions which affect |object_id| since its last
    /// flush.
    /// The caller is responsible for locking; it must ensure that the journal is not trimmed during
    /// this call.  For example, a Flush lock could be held on the object in question (assuming that
    /// object has data to flush and is registered with ObjectManager).
    pub async fn read_transactions_for_object(
        &self,
        object_id: u64,
    ) -> Result<Vec<JournaledTransaction>, Error> {
        let handle = self.handle.get().expect("No journal handle");
        // Reopen the handle since JournalReader needs an owned handle.
        let handle =
            ObjectStore::open_object(handle.owner(), handle.object_id(), journal_handle_options())
                .await?;

        let checkpoint = match self.objects.journal_checkpoint(object_id) {
            Some(checkpoint) => checkpoint,
            None => return Ok(vec![]),
        };
        let mut reader = JournalReader::new(handle, &checkpoint);
        // Record the current end offset and only read to there, so we don't accidentally read any
        // partially flushed blocks.
        let end_offset = self.inner.lock().valid_to;
        Ok(self.read_transactions(&mut reader, Some(end_offset), object_id).await?.transactions)
    }

    /// Commits a transaction.  This is not thread safe; the caller must take appropriate locks.
    pub async fn commit(&self, transaction: &mut Transaction<'_>) -> Result<u64, Error> {
        if transaction.is_empty() {
            return Ok(self.inner.lock().writer.journal_file_checkpoint().file_offset);
        }

        self.pre_commit().await?;
        Ok(self.write_and_apply_mutations(transaction))
    }

    // Before we commit, we might need to extend or zero the journal, or borrow space for journal
    // overhead.
    async fn pre_commit(&self) -> Result<(), Error> {
        let handle;

        let (size, zero_offset) = {
            let inner = self.inner.lock();

            handle = match self.handle.get() {
                None => return Ok(()),
                Some(x) => x,
            };

            let file_offset = inner.writer.journal_file_checkpoint().file_offset;

            // Note that `write_and_apply_mutations` might write a few small records (version,
            // `Discard` and `DidFlushDevice`) before the transaction, which aren't accounted for
            // here, but these are negligible compared to `chunk_size`.
            let size = handle.get_size();
            let size = if file_offset + self.chunk_size() > size { Some(size) } else { None };

            if size.is_none()
                && inner.zero_offset.is_none()
                && !self.objects.needs_borrow_for_journal(file_offset)
            {
                return Ok(());
            }

            (size, inner.zero_offset)
        };

        let mut transaction = handle
            .new_transaction_with_options(Options {
                skip_journal_checks: true,
                reservation: ReservationOptions::Borrowed,
                ..Default::default()
            })
            .await?;
        if let Some(size) = size {
            handle
                .preallocate_range(&mut transaction, &mut (size..size + self.chunk_size()))
                .await?;
        }
        if let Some(zero_offset) = zero_offset {
            handle.zero(&mut transaction, 0..zero_offset).await?;
        }

        // We can't use regular transaction commit, because that can cause re-entrancy issues, so
        // instead we just apply the transaction directly here.
        self.write_and_apply_mutations(&mut transaction);

        let mut inner = self.inner.lock();

        // Make sure the transaction to extend the journal made it to the journal within the old
        // size, since otherwise, it won't be possible to replay.
        if let Some(size) = size {
            assert!(inner.writer.journal_file_checkpoint().file_offset < size);
        }

        if inner.zero_offset == zero_offset {
            inner.zero_offset = None;
        }

        Ok(())
    }

    // Determines whether a mutation at the given checkpoint should be applied.  During replay, not
    // all records should be applied because the object store or allocator might already contain the
    // mutation.  After replay, that obviously isn't the case and we want to apply all mutations.
    fn should_apply(&self, object_id: u64, journal_file_checkpoint: &JournalCheckpoint) -> bool {
        let super_block_header = &self.inner.lock().super_block_header;
        let offset = super_block_header
            .journal_file_offsets
            .get(&object_id)
            .cloned()
            .unwrap_or(super_block_header.super_block_journal_file_offset);
        journal_file_checkpoint.file_offset >= offset
    }

    /// Flushes previous writes to the device and then writes out a new super-block.
    ///
    /// Callers must serialize calls to this function (compactions do so via `CompactionState`).
    ///
    /// `writer_mutex` must be held whilst padding the journal and snapshotting `checkpoint`,
    /// `reserved_metadata_space`, `journal_file_offsets`, and the compacted root-parent store
    /// layers so that all super-block header fields and root-parent mutations reflect the exact
    /// same point in the journal stream (`checkpoint.file_offset`), serialized with
    /// `write_and_apply_mutations`. `sync_mutex` is held across that snapshot and `flush_device`
    /// so that all journal records and layer-file data up to `checkpoint.file_offset` are durable
    /// on disk before the new super-block is written.
    async fn write_super_block(&self) -> Result<(), Error> {
        let root_parent_store = self.objects.root_parent_store();

        // We need to flush previous writes to the device since the new super-block we are writing
        // relies on written data being observable, and we also need to lock the root parent store
        // so that no new entries are written to it whilst we are writing the super-block, and for
        // that we use the write lock.
        let old_layers;
        let old_super_block_offset;
        let mut new_super_block_header;
        let checkpoint;
        let reserved_metadata_space;
        let journal_file_offsets;
        let min_checkpoint;

        {
            let _sync_guard = debug_assert_not_too_long!(self.sync_mutex.lock());
            {
                let _write_guard = self.writer_mutex.lock();
                checkpoint = self.pad_to_block();
                reserved_metadata_space =
                    self.objects.reconcile_metadata_reservation(checkpoint.file_offset);
                (journal_file_offsets, min_checkpoint) = self.objects.journal_file_offsets();
                old_layers = super_block::compact_root_parent(&*root_parent_store)?;
            }
            self.flush_device(checkpoint.file_offset)
                .await
                .context("flush failed when writing superblock")?;
        }

        new_super_block_header = self.inner.lock().super_block_header.clone();

        old_super_block_offset = new_super_block_header.journal_checkpoint.file_offset;

        new_super_block_header.generation = new_super_block_header.generation.wrapping_add(1);
        new_super_block_header.super_block_journal_file_offset = checkpoint.file_offset;
        new_super_block_header.journal_checkpoint = min_checkpoint.unwrap_or(checkpoint);
        new_super_block_header.journal_checkpoint.version = LATEST_VERSION;
        new_super_block_header.journal_file_offsets = journal_file_offsets;
        new_super_block_header.reserved_metadata_space = reserved_metadata_space;

        let filesystem = self.objects.root_parent_store().filesystem();
        self.super_block_manager
            .save(new_super_block_header.clone(), filesystem.clone(), old_layers)
            .await?;
        {
            let mut inner = self.inner.lock();
            inner.super_block_header = new_super_block_header;
            let zero_offset = filesystem.block_size().align_down(old_super_block_offset);
            if zero_offset > 0 {
                inner.zero_offset = Some(zero_offset);
            }
        }

        Ok(())
    }

    /// Flushes any buffered journal data to the device.  Note that this does not flush the device
    /// unless the flush_device option is set, in which case data should have been persisted to
    /// lower layers.  If a precondition is supplied, it is evaluated and the sync will be skipped
    /// if it returns false.  This allows callers to check a condition whilst a lock is held.  If a
    /// sync is performed, this function returns the checkpoint that was flushed.
    pub async fn sync(&self, options: SyncOptions<'_>) -> Result<Option<JournalCheckpoint>, Error> {
        let _guard = debug_assert_not_too_long!(self.sync_mutex.lock());

        let checkpoint = {
            if let Some(precondition) = options.precondition {
                if !precondition() {
                    return Ok(None);
                }
            }

            // This guard is required so that we don't insert an EndBlock record in the middle of a
            // transaction.
            let _guard = self.writer_mutex.lock();

            if !options.flush_device && options.defer_padding {
                let mut inner = self.inner.lock();
                let checkpoint = inner.writer.journal_file_checkpoint();
                let waker = if !BLOCK_SIZE.is_aligned(checkpoint.file_offset) {
                    let block_end = BLOCK_SIZE.align_up(checkpoint.file_offset).unwrap();
                    if inner.pad_block_end != Some(block_end) {
                        inner.pad_block_end = Some(block_end);
                        inner.flush_waker.take()
                    } else {
                        None
                    }
                } else {
                    inner.pad_block_end = None;
                    None
                };
                drop(inner);
                if let Some(waker) = waker {
                    waker.wake();
                }
                return Ok(Some(checkpoint));
            }

            self.pad_to_block()
        };

        if options.flush_device {
            self.flush_device(checkpoint.file_offset).await.context("sync: flush failed")?;
        }

        Ok(Some(checkpoint))
    }

    // Returns the checkpoint as it was prior to padding.  This is done because the super block
    // needs to record where the last transaction ends and it's the next transaction that pays the
    // price of the padding.
    fn pad_to_block(&self) -> JournalCheckpoint {
        let mut inner = self.inner.lock();
        let (checkpoint, padded) = inner.pad_to_block();
        let waker = if padded { inner.flush_waker.take() } else { None };
        drop(inner);
        if let Some(waker) = waker {
            waker.wake();
        }
        checkpoint
    }

    async fn flush_device(&self, checkpoint_offset: u64) -> Result<(), Error> {
        assert!(
            self.inner.lock().image_builder_mode.is_none(),
            "flush_device called in image builder mode"
        );
        debug_assert_not_too_long!(poll_fn(|ctx| {
            let mut inner = self.inner.lock();
            if inner.flushed_offset >= checkpoint_offset {
                Poll::Ready(Ok(()))
            } else if inner.terminate {
                let context = inner
                    .terminate_reason
                    .as_ref()
                    .map(|e| format!("Journal closed with error: {:?}", e))
                    .unwrap_or_else(|| "Journal closed".to_string());
                Poll::Ready(Err(anyhow!(FxfsError::JournalFlushError).context(context)))
            } else {
                inner.sync_waker = Some(ctx.waker().clone());
                // `pad_to_block` skips waking `flush_task` when the journal is already block-
                // aligned, so wake it here to bypass any active barrier-coalescing timer.
                let waker = inner.flush_waker.take();
                drop(inner);
                if let Some(waker) = waker {
                    waker.wake();
                }
                Poll::Pending
            }
        }))?;

        let needs_flush = self.inner.lock().device_flushed_offset < checkpoint_offset;
        if needs_flush {
            let trace = self.trace.load(Ordering::Relaxed);
            if trace {
                info!("J: start flush device");
            }
            self.handle.get().unwrap().flush_device().await?;
            if trace {
                info!("J: end flush device");
            }

            // We need to write a DidFlushDevice record at some point, but if we are in the
            // process of shutting down the filesystem, we want to leave the journal clean to
            // avoid there being log messages complaining about unwritten journal data, so we
            // queue it up so that the next transaction will trigger this record to be written.
            // If we are shutting down, that will never happen but since the DidFlushDevice
            // message is purely advisory (it reduces the number of checksums we have to verify
            // during replay), it doesn't matter if it isn't written.
            {
                let mut inner = self.inner.lock();
                inner.device_flushed_offset = checkpoint_offset;
                inner.needs_did_flush_device = true;
            }

            // Tell the allocator that we flushed the device so that it can now start using
            // space that was deallocated.
            self.objects.allocator().did_flush_device(checkpoint_offset).await;
            if trace {
                info!("J: did flush device");
            }
        }

        Ok(())
    }

    /// Returns a copy of the super-block header.
    pub fn super_block_header(&self) -> SuperBlockHeader {
        self.inner.lock().super_block_header.clone()
    }

    /// Arranges for the journal extents before the current super-block's checkpoint to be zeroed
    /// (and so freed) by the next `pre_commit`.
    ///
    /// `Inner::zero_offset` is only tracked in memory, so this should be called when mounting
    /// writable; otherwise these extents stay allocated until the next compaction.  It must not
    /// be called until the current super-block is durable, i.e. the device has been flushed since
    /// it was written.
    ///
    /// # Panics
    ///
    /// Panics if called before `init_empty` or `replay` registers the root parent store.
    pub fn zero_journal_before_checkpoint(&self) {
        // This won't panic once `init_empty` or `replay` has succeeded because
        // `set_root_parent_store` has been called and `ObjectManager` never removes system stores.
        let block_size = self.objects.root_parent_store().block_size();
        let mut inner = self.inner.lock();
        let zero_offset =
            block_size.align_down(inner.super_block_header.journal_checkpoint.file_offset);
        if zero_offset > 0 {
            inner.zero_offset = Some(zero_offset);
        }
    }

    /// Returns the remaining journal bytes before `check_journal_space()` blocks new transactions.
    /// Returns `u64::MAX` in image-builder mode.
    pub fn available_journal_space(&self) -> u64 {
        let inner = self.inner.lock();
        if inner.image_builder_mode.is_some() {
            return u64::MAX;
        }
        self.objects.journal_reclaim_size().saturating_mul(2).saturating_sub(
            self.objects
                .last_end_offset()
                .saturating_sub(inner.super_block_header.journal_checkpoint.file_offset),
        )
    }

    /// Reserves `bytes` of per-compaction-window extra journal headroom (doubled internally across
    /// both active compaction windows) in `ObjectManager` for operations that bypass
    /// `check_journal_space()`, returning a guard that releases the headroom on drop.
    ///
    /// Fails with `FxfsError::NoSpace` if the allocator cannot fund the full headroom delta.
    pub fn reserve_extra_journal_space(
        self: &Arc<Self>,
        bytes: u64,
    ) -> Result<ExtraJournalSpaceGuard, Error> {
        let registered = if bytes > 0 {
            let _write_guard = self.writer_mutex.lock();
            self.objects.add_extra_journal_space(bytes)?
        } else {
            0
        };
        Ok(ExtraJournalSpaceGuard { journal: self.clone(), bytes: registered })
    }

    /// Waits for there to be sufficient space in the journal.
    pub async fn check_journal_space(&self) -> Result<(), Error> {
        loop {
            let listener = {
                let inner = self.inner.lock();
                if inner.terminate {
                    // If the flush error is set, this will never make progress, since we can't
                    // extend the journal any more.
                    let context = inner
                        .terminate_reason
                        .as_ref()
                        .map(|e| format!("Journal closed with error: {:?}", e))
                        .unwrap_or_else(|| "Journal closed".to_string());
                    return Err(anyhow!(FxfsError::JournalFlushError).context(context));
                }
                if self.objects.last_end_offset()
                    - inner.super_block_header.journal_checkpoint.file_offset
                    < self.objects.journal_reclaim_size().saturating_mul(2)
                {
                    return Ok(());
                }
                if inner.image_builder_mode.is_some() {
                    return Ok(());
                }
                if inner.disable_compactions {
                    return Err(
                        anyhow!(FxfsError::JournalFlushError).context("Compactions disabled")
                    );
                }
                self.reclaim_event.listen()
            };
            self.hooks.on_waiting_for_journal_space();
            debug_assert_not_too_long!(listener);
        }
    }

    fn chunk_size(&self) -> u64 {
        CHUNK_SIZE
    }

    fn write_and_apply_mutations(&self, transaction: &mut Transaction<'_>) -> u64 {
        let checkpoint_before;
        let checkpoint_after;
        let mut object_usages = SmallVec::<[(u64, u64); 4]>::new();
        {
            let _guard = self.writer_mutex.lock();
            checkpoint_before = {
                let mut inner = self.inner.lock();
                // Write pending records here, under `writer_mutex`, so that `sync` and
                // `write_super_block` cannot pad the journal between them and this transaction.
                // If this is the first write after a RESET, we need to output version first.
                if std::mem::take(&mut inner.output_reset_version) {
                    LATEST_VERSION.serialize_into(&mut inner.writer).unwrap();
                }
                if let Some(discard_offset) = inner.discard_offset.take() {
                    inner.writer.write_record(&JournalRecord::Discard(discard_offset)).unwrap();
                }
                if std::mem::take(&mut inner.needs_did_flush_device) {
                    let offset = inner.device_flushed_offset;
                    inner.writer.write_record(&JournalRecord::DidFlushDevice(offset)).unwrap();
                }
                if transaction.includes_write() {
                    inner.needs_barrier = true;
                }
                let checkpoint = inner.writer.journal_file_checkpoint();
                let mut iter = transaction.mutations().iter().peekable();
                while let Some(store_iter) = ObjectMutationIterator::new(&mut iter) {
                    let object_id = store_iter.object_id();
                    let mut usage = 0;
                    self.objects.write_mutations(
                        object_id,
                        store_iter,
                        Writer { object_id, writer: &mut inner.writer, usage: &mut usage },
                    );
                    if usage > 0 {
                        object_usages.push((object_id, usage));
                    }
                }
                checkpoint
            };
            self.objects.apply_transaction(transaction, &checkpoint_before).expect(
                "apply_transaction should not fail in live mode; \
                 filesystem will be in an inconsistent state",
            );
            checkpoint_after = {
                let mut inner = self.inner.lock();
                for (owner_object_id, device_range, checksums, first_write) in
                    transaction.take_checksums().into_iter()
                {
                    inner
                        .writer
                        .write_record(&JournalRecord::DataChecksums(
                            owner_object_id,
                            device_range,
                            Checksums::fletcher(checksums),
                            first_write,
                        ))
                        .unwrap();
                }
                let commit_record = if transaction.metadata_reservation.is_borrowed() {
                    JournalRecord::CommitBorrowed(self.objects.metadata_reservation().amount())
                } else {
                    JournalRecord::Commit
                };
                inner.writer.write_record(&commit_record).unwrap();

                inner.writer.journal_file_checkpoint()
            };

            self.hooks.on_before_did_commit();

            // Keep `writer_mutex` held through `did_commit_transaction` so `Journal::sync` cannot
            // pad `inner.writer` and let `write_super_block` (`reconcile_metadata_reservation`)
            // advance `last_end_offset` past `checkpoint_after.file_offset` or reclaim metadata
            // reservation space before this transaction transfers its hold.
            self.objects.did_commit_transaction(
                transaction,
                checkpoint_after.file_offset,
                &object_usages,
            );
        }

        if let Some(waker) = self.inner.lock().flush_waker.take() {
            waker.wake();
        }

        checkpoint_before.file_offset
    }

    /// This task will flush journal data to the device when there is data that needs flushing, and
    /// trigger compactions when short of journal space.  It will return after the terminate method
    /// has been called, or an error is encountered with either flushing or compaction.
    pub async fn flush_task(self: Arc<Self>) {
        let mut flush_fut = None;
        let mut compact_fut = None;
        let mut flush_error = false;
        let mut cooldown_timer = std::pin::pin!(None::<fasync::Timer>);
        poll_fn(|ctx| {
            let mut cooldown_expired = false;
            loop {
                if let Some(timer) = cooldown_timer.as_mut().as_pin_mut()
                    && timer.poll(ctx).is_ready()
                {
                    cooldown_timer.set(None);
                    cooldown_expired = true;
                }

                let mut want_timer = false;
                let mut pad_and_flush = false;
                {
                    let mut inner = self.inner.lock();
                    // `journal_bytes` refers to bytes in the journal that haven't yet been flushed
                    // to the layer files. It increases with each transaction and decreases when
                    // compactions complete. The flush task is woken whenever a transaction is
                    // committed and we should see this metric updated regularly.
                    let journal_bytes = self.objects.last_end_offset()
                        - inner.super_block_header.journal_checkpoint.file_offset;
                    fxfs_trace::counter!("journal-bytes", 0, "total" => journal_bytes);
                    if flush_fut.is_none()
                        && !flush_error
                        && !inner.terminate
                        && let Some(handle) = self.handle.get()
                    {
                        let flushable = inner.writer.flushable_bytes();
                        let has_pending_pad = inner.has_pending_pad();
                        // Coalesce complete blocks behind `FLUSH_COOLDOWN` only when `PRE_BARRIER`
                        // is emulated with a device flush; native barriers avoid that overhead.
                        let coalesce_barriers = inner.barriers_enabled
                            && !handle.store().device().supports_barriers()
                            && inner.needs_barrier;
                        let urgent = inner.sync_waker.is_some()
                            || inner.compaction_state.is_running()
                            || journal_bytes > self.objects.journal_reclaim_size();

                        if cooldown_expired && has_pending_pad {
                            pad_and_flush = true;
                        } else if flushable > 0
                            && (urgent
                                || !coalesce_barriers
                                || flushable >= MAX_COALESCED_BYTES
                                || cooldown_expired)
                        {
                            flush_fut = Some(Box::pin(self.flush(flushable)));
                        } else if flushable > 0 || has_pending_pad {
                            want_timer = true;
                        }
                    }

                    if !pad_and_flush {
                        if inner.terminate && flush_fut.is_none() && compact_fut.is_none() {
                            return Poll::Ready(());
                        }
                        // After compacting, we cannot reclaim the space until the _next_ time we
                        // flush the device since the super-block is not guaranteed to persist
                        // until then.
                        if compact_fut.is_none()
                            && !inner.compaction_state.is_running()
                            && !inner.terminate
                            && !inner.disable_compactions
                            && !inner.compactions_paused
                            && inner.image_builder_mode.is_none()
                            && journal_bytes > self.objects.journal_reclaim_size()
                        {
                            compact_fut = Some(Box::pin(self.compact()));
                            inner.compaction_state = CompactionState::Running;
                        }
                        inner.flush_waker = Some(ctx.waker().clone());
                    }
                }
                cooldown_expired = false;

                if pad_and_flush {
                    // Lock order is strictly `writer_mutex -> inner`.
                    let _writer_guard = self.writer_mutex.lock();
                    let mut inner = self.inner.lock();
                    if !inner.terminate && !flush_error && self.handle.get().is_some() {
                        if inner.has_pending_pad() {
                            inner.pad_to_block();
                        }
                        let flushable = inner.writer.flushable_bytes();
                        if flushable > 0 {
                            flush_fut = Some(Box::pin(self.flush(flushable)));
                        }
                    }
                    continue;
                }

                let mut pending = true;
                if want_timer {
                    if cooldown_timer.is_none() {
                        // Start the cooldown only when no journal flush is in flight so two
                        // non-urgent barrier flushes are separated by at least `FLUSH_COOLDOWN`.
                        cooldown_timer.set(Some(fasync::Timer::new(FLUSH_COOLDOWN)));
                        // Poll once now to register `ctx.waker()` with the executor's timer queue.
                        if let Some(timer) = cooldown_timer.as_mut().as_pin_mut()
                            && timer.poll(ctx).is_ready()
                        {
                            cooldown_timer.set(None);
                            cooldown_expired = true;
                            pending = false;
                        }
                    }
                } else {
                    cooldown_timer.set(None);
                }

                if let Some(fut) = flush_fut.as_mut() {
                    if let Poll::Ready(result) = fut.poll_unpin(ctx) {
                        if let Err(e) = result {
                            self.inner.lock().terminate(Some(e.context("Flush error")));
                            self.reclaim_event.notify(usize::MAX);
                            flush_error = true;
                        }
                        flush_fut = None;
                        pending = false;
                    }
                }
                if let Some(fut) = compact_fut.as_mut() {
                    if let Poll::Ready(result) = fut.poll_unpin(ctx) {
                        let mut inner = self.inner.lock();
                        if let Err(e) = result {
                            inner.terminate(Some(e.context("Compaction error")));
                        }
                        compact_fut = None;
                        inner.compaction_state = CompactionState::Idle;
                        self.reclaim_event.notify(usize::MAX);
                        pending = false;
                        fxfs_trace::counter!(
                            "journal-bytes",
                            0,
                            "total" => self.objects.last_end_offset()
                                - inner.super_block_header.journal_checkpoint.file_offset
                        );
                    }
                }
                if pending {
                    return Poll::Pending;
                }
            }
        })
        .await;
    }

    /// Returns a yielder that can be used for compactions.
    pub fn get_compaction_yielder(&self) -> CompactionYielder<'_> {
        CompactionYielder::new(self)
    }

    async fn flush(&self, amount: usize) -> Result<(), Error> {
        let handle = self.handle.get().unwrap();
        let mut buf = handle.allocate_buffer(amount).await;
        let (offset, len, barrier_on_first_write) = {
            let mut inner = self.inner.lock();
            let offset = inner.writer.take_flushable(buf.as_mut());
            let barrier_on_first_write = inner.needs_barrier && inner.barriers_enabled;
            // Reset `needs_barrier` before instead of after the overwrite in case a txn commit
            // that contains data happens during the overwrite.
            inner.needs_barrier = false;
            (offset, buf.len() as u64, barrier_on_first_write)
        };
        self.handle
            .get()
            .unwrap()
            .overwrite(
                offset,
                buf.as_mut(),
                OverwriteOptions { barrier_on_first_write, ..Default::default() },
            )
            .await?;

        let waker = {
            let mut inner = self.inner.lock();
            inner.flushed_offset = offset + len;
            inner.valid_to = inner.flushed_offset;
            inner.sync_waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
        Ok(())
    }

    #[trace]
    async fn compact(&self) -> Result<(), Error> {
        assert!(
            self.inner.lock().image_builder_mode.is_none(),
            "compact called in image builder mode"
        );
        let bytes_before = self.objects.compaction_bytes_written();
        let _measure = crate::metrics::DurationMeasureScope::new(
            &crate::metrics::lsm_tree_metrics().journal_compaction_time,
        );
        crate::metrics::lsm_tree_metrics().journal_compactions_total.add(1);
        let trace = self.trace.load(Ordering::Relaxed);
        debug!("Compaction starting");
        if trace {
            info!("J: start compaction");
        }
        let earliest_version = self
            .objects
            .flush(FlushReason::Journal(ForceMajor::False))
            .await
            .context("Failed to flush objects")?;
        self.inner.lock().super_block_header.earliest_version = earliest_version;
        self.write_super_block().await.context("Failed to write superblock")?;
        if trace {
            info!("J: end compaction");
        }
        debug!("Compaction finished");
        let bytes_after = self.objects.compaction_bytes_written();
        crate::metrics::lsm_tree_metrics()
            .journal_compaction_bytes_written
            .add(bytes_after.saturating_sub(bytes_before));
        Ok(())
    }

    /// This should generally NOT be called externally. It is public to allow use by FIDL service
    /// fxfs.Debug.
    pub async fn force_compact(&self) -> Result<(), Error> {
        loop {
            debug_assert_not_too_long!({
                let mut inner = self.inner.lock();
                if !inner.compaction_state.is_running() {
                    inner.compaction_state = CompactionState::Forced;
                    break;
                }
                self.reclaim_event.listen()
            });
        }
        scopeguard::defer! {
            let mut inner = self.inner.lock();
            inner.compaction_state = CompactionState::Idle;
            if let Some(waker) = inner.flush_waker.take() {
                waker.wake();
            }
            self.reclaim_event.notify(usize::MAX);
        }
        self.compact().await
    }

    pub async fn stop_compactions(&self) {
        loop {
            debug_assert_not_too_long!({
                let mut inner = self.inner.lock();
                inner.disable_compactions = true;
                if !inner.compaction_state.is_running() {
                    return;
                }
                self.reclaim_event.listen()
            });
        }
    }

    pub async fn pause_compactions(&self) {
        loop {
            debug_assert_not_too_long!({
                let mut inner = self.inner.lock();
                inner.compactions_paused = true;
                if !inner.compaction_state.is_running() {
                    return;
                }
                self.reclaim_event.listen()
            });
        }
    }

    pub fn resume_compactions(&self) {
        let mut inner = self.inner.lock();
        inner.compactions_paused = false;
        if let Some(waker) = inner.flush_waker.take() {
            waker.wake();
        }
    }

    /// Creates a lazy inspect node named `str` under `parent` which will yield statistics for the
    /// journal when queried.
    pub fn track_statistics(self: &Arc<Self>, parent: &fuchsia_inspect::Node, name: &str) {
        let this = Arc::downgrade(self);
        parent.record_lazy_child(name, move || {
            let this_clone = this.clone();
            async move {
                let inspector = fuchsia_inspect::Inspector::default();
                if let Some(this) = this_clone.upgrade() {
                    let (journal_min, journal_max, journal_reclaim_size) = {
                        // TODO(https://fxbug.dev/293978046): Push-back or rate-limit to prevent
                        // DoS.
                        let inner = this.inner.lock();
                        (
                            BLOCK_SIZE.align_down(
                                inner.super_block_header.journal_checkpoint.file_offset,
                            ),
                            inner.flushed_offset,
                            this.objects.journal_reclaim_size(),
                        )
                    };
                    let root = inspector.root();
                    root.record_uint("journal_min_offset", journal_min);
                    root.record_uint("journal_max_offset", journal_max);
                    root.record_uint("journal_size", journal_max - journal_min);
                    root.record_uint("journal_reclaim_size", journal_reclaim_size);

                    // TODO(https://fxbug.dev/300178931): Post-compute rather than manually
                    // computing metrics.
                    if let Some(x) = round_div(
                        100 * (journal_max - journal_min),
                        this.objects.allocator().get_disk_bytes(),
                    ) {
                        root.record_uint("journal_size_to_disk_size_percent", x);
                    }
                }
                Ok(inspector)
            }
            .boxed()
        });
    }

    /// Terminate all journal activity.
    pub fn terminate(&self) {
        self.inner.lock().terminate(/*reason*/ None);
        self.reclaim_event.notify(usize::MAX);
    }

    /// Returns true if the journal has been terminated.
    pub fn is_terminated(&self) -> bool {
        self.inner.lock().terminate
    }
}

/// Wrapper to allow records to be written to the journal.
pub struct Writer<'a> {
    object_id: u64,
    writer: &'a mut JournalWriter,
    usage: &'a mut u64,
}

impl Writer<'_> {
    pub fn write(&mut self, mutation: Mutation) {
        let count_usage = mutation.counts_towards_object_journal_usage();
        let offset_before = self.writer.journal_file_checkpoint().file_offset;
        self.writer
            .write_record(&JournalRecord::Mutation { object_id: self.object_id, mutation })
            .unwrap();
        if count_usage {
            *self.usage += self.writer.journal_file_checkpoint().file_offset - offset_before;
        }
    }
}

#[cfg(target_os = "fuchsia")]
mod yielder {
    use super::{CompactionState, Journal};
    use crate::lsm_tree::Yielder;
    use fuchsia_async as fasync;

    /// CompactionYielder uses fuchsia-async to yield if other tasks are being polled, which should
    /// be a proxy for how busy the system is.  We can afford to delay compactions for a small
    /// amount of time but not so long that we end up blocking new transactions.
    pub struct CompactionYielder<'a> {
        journal: &'a Journal,
        low_priority_task: Option<fasync::LowPriorityTask>,
    }

    impl<'a> CompactionYielder<'a> {
        pub fn new(journal: &'a Journal) -> Self {
            Self { journal, low_priority_task: None }
        }
    }

    impl Yielder for CompactionYielder<'_> {
        async fn yield_now(&mut self) {
            // We will wait for the executor to be idle for 4ms, but no longer than 16ms.  We need
            // to cap the maximum amount of time we wait in case we've reached a point where
            // compaction is now urgent or else we could block new transactions.
            const IDLE_PERIOD: zx::MonotonicDuration = zx::MonotonicDuration::from_millis(4);
            const MAX_YIELD_DURATION: zx::MonotonicDuration =
                zx::MonotonicDuration::from_millis(16);

            {
                let inner = self.journal.inner.lock();
                if inner.compaction_state == CompactionState::Forced {
                    return;
                }
                let outstanding = self.journal.objects.last_end_offset()
                    - inner.super_block_header.journal_checkpoint.file_offset;
                let reclaim_size = self.journal.objects.journal_reclaim_size();
                if outstanding.checked_sub(reclaim_size).is_some_and(|x| x >= reclaim_size / 2) {
                    // If we have got to the point where we have used up 1.5x of reclaim size in the
                    // journal, do not delay any further.  If we continue to yield we will get to
                    // the point where we block new transactions.
                    self.low_priority_task = None;
                    return;
                }
            }

            self.low_priority_task
                .get_or_insert_with(|| fasync::LowPriorityTask::new())
                .wait_until_idle_for(
                    IDLE_PERIOD,
                    fasync::MonotonicInstant::after(MAX_YIELD_DURATION),
                )
                .await;
        }
    }
}

#[cfg(not(target_os = "fuchsia"))]
mod yielder {
    use super::Journal;
    use crate::lsm_tree::Yielder;

    #[expect(dead_code)]
    pub struct CompactionYielder<'a>(&'a Journal);

    impl<'a> CompactionYielder<'a> {
        pub fn new(journal: &'a Journal) -> Self {
            Self(journal)
        }
    }

    impl Yielder for CompactionYielder<'_> {
        async fn yield_now(&mut self) {}
    }
}

pub use yielder::*;

#[cfg(test)]
mod tests {
    use super::super_block::{SUPER_BLOCK_MAGIC, SuperBlockHeader, SuperBlockRecord};
    use super::{
        BLOCK_SIZE, JournalCheckpoint, JournalOptions, JournalRecord, JournalRecordV59,
        JournalWriter, SuperBlockInstance,
    };
    use crate::checksum::Checksums;
    use crate::errors::FxfsError;
    use crate::filesystem::{
        FlushReason, ForceMajor, FxFilesystem, FxFilesystemBuilder, OpenFxFilesystem, SyncOptions,
    };
    use crate::fsck::fsck;
    use crate::object_handle::{
        INVALID_OBJECT_ID, ObjectHandle, ReadObjectHandle, WriteObjectHandle,
    };
    use crate::object_store::directory::{Directory, replace_child};
    use crate::object_store::extent_record::ExtentValue;
    use crate::object_store::object_record::{ObjectItem, ObjectKey, ObjectValue};
    use crate::object_store::transaction::{AssocObj, Mutation, Options, ReservationOptions};
    use crate::object_store::volume::root_volume;
    use crate::object_store::{
        ApplyContext, ApplyMode, AttributeId, DataObjectHandle, HandleOptions, LockKey,
        NewChildStoreOptions, ObjectStore, StoreOptions, lock_keys,
    };
    use crate::serialized_types::{LATEST_VERSION, Version, Versioned, VersionedLatest};
    use anyhow::anyhow;
    #[cfg(target_os = "fuchsia")]
    use fuchsia_async::TestExecutor;
    use fuchsia_async::{self as fasync, MonotonicDuration};
    use fuchsia_sync::Mutex;
    use futures::channel::oneshot;
    use fxfs_insecure_crypto::new_insecure_crypt;
    use rustc_hash::FxHashMap as HashMap;
    use std::io::Write as _;
    use std::ops::Range;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use storage_device::buffer::{BufferFuture, BufferRef, MutableBufferRef};
    use storage_device::fake_device::{FakeDevice, Op};
    use storage_device::{Device, DeviceHolder, ReadOptions, WriteFlags, WriteOptions};

    /// Counts `PRE_BARRIER` writes and optionally pauses the next barrier write in flight.
    struct BarrierGateDevice {
        inner: FakeDevice,
        barriers: Arc<AtomicU32>,
        next_barrier_gate: Arc<Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>>,
    }

    #[async_trait::async_trait]
    impl Device for BarrierGateDevice {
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
            if write_opts.flags.contains(WriteFlags::PRE_BARRIER) {
                self.barriers.fetch_add(1, Ordering::SeqCst);
                let gate = self.next_barrier_gate.lock().take();
                if let Some((started_tx, release_rx)) = gate {
                    let _ = started_tx.send(());
                    let _ = release_rx.await;
                }
            }
            self.inner.write_with_opts(offset, buffer, write_opts).await
        }

        async fn trim(&self, range: Range<u64>) -> Result<(), anyhow::Error> {
            self.inner.trim(range).await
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
            self.inner.supports_trim()
        }

        fn supports_barriers(&self) -> bool {
            self.inner.supports_barriers()
        }

        fn snapshot(&self) -> Result<DeviceHolder, anyhow::Error> {
            self.inner.snapshot()
        }
    }

    const TEST_DEVICE_BLOCK_SIZE: u32 = 512;

    #[fuchsia::test]
    async fn test_replay() {
        const TEST_DATA: &[u8] = b"hello";

        let device = DeviceHolder::new(FakeDevice::new(8192, TEST_DEVICE_BLOCK_SIZE));

        let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");

        let object_id = {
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
                        root_store.root_directory_object_id(),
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
            let mut buf = handle.allocate_buffer(TEST_DATA.len()).await;
            buf.copy_from_slice(TEST_DATA);
            handle.write_or_append(Some(0), buf.as_ref()).await.expect("write failed");
            // As this is the first sync, this will actually trigger a new super-block, but normally
            // this would not be the case.
            fs.sync(SyncOptions::default()).await.expect("sync failed");
            handle.object_id()
        };

        {
            fs.close().await.expect("Close failed");
            let device = fs.take_device().await;
            device.reopen(false);
            let fs = FxFilesystem::open(device).await.expect("open failed");
            let handle =
                ObjectStore::open_object(&fs.root_store(), object_id, HandleOptions::default())
                    .await
                    .expect("open_object failed");
            let mut buf = handle.allocate_buffer(handle.block_size().get() as usize).await;
            assert_eq!(
                handle.read_aligned(0, buf.as_mut()).await.expect("read failed"),
                TEST_DATA.len()
            );
            assert_eq!(buf.subslice(..TEST_DATA.len()).to_vec(), TEST_DATA);
            fsck(fs.clone()).await.expect("fsck failed");
            fs.close().await.expect("Close failed");
        }
    }

    #[fuchsia::test]
    async fn test_reset() {
        const TEST_DATA: &[u8] = b"hello";

        let device = DeviceHolder::new(FakeDevice::new(32768, TEST_DEVICE_BLOCK_SIZE));

        let mut object_ids = Vec::new();

        let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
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
                        root_store.store_object_id(),
                        root_store.root_directory_object_id(),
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
            let mut buf = handle.allocate_buffer(TEST_DATA.len()).await;
            buf.copy_from_slice(TEST_DATA);
            handle.write_or_append(Some(0), buf.as_ref()).await.expect("write failed");
            fs.sync(SyncOptions::default()).await.expect("sync failed");
            object_ids.push(handle.object_id());

            // Create a lot of objects but don't sync at the end. This should leave the filesystem
            // with a half finished transaction that cannot be replayed.
            for i in 0..1000 {
                let mut transaction = fs
                    .root_store()
                    .new_transaction(
                        lock_keys![LockKey::object(
                            root_store.store_object_id(),
                            root_store.root_directory_object_id(),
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
                let mut buf = handle.allocate_buffer(TEST_DATA.len()).await;
                buf.copy_from_slice(TEST_DATA);
                handle.write_or_append(Some(0), buf.as_ref()).await.expect("write failed");
                object_ids.push(handle.object_id());
            }
        }
        fs.close().await.expect("fs close failed");
        let device = fs.take_device().await;
        device.reopen(false);
        let fs = FxFilesystem::open(device).await.expect("open failed");
        fsck(fs.clone()).await.expect("fsck failed");
        {
            let root_store = fs.root_store();
            // Check the first two objects which should exist.
            for &object_id in &object_ids[0..1] {
                let handle =
                    ObjectStore::open_object(&root_store, object_id, HandleOptions::default())
                        .await
                        .expect("open_object failed");
                let mut buf = handle.allocate_buffer(handle.block_size().get() as usize).await;
                assert_eq!(
                    handle.read_aligned(0, buf.as_mut()).await.expect("read failed"),
                    TEST_DATA.len()
                );
                let data = buf.subslice(..TEST_DATA.len()).to_vec();
                assert_eq!(data, TEST_DATA);
            }

            // Write one more object and sync.
            let root_directory =
                Directory::open(&root_store, root_store.root_directory_object_id())
                    .await
                    .expect("open failed");
            let mut transaction = fs
                .root_store()
                .new_transaction(
                    lock_keys![LockKey::object(
                        root_store.store_object_id(),
                        root_store.root_directory_object_id(),
                    )],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            let handle = root_directory
                .create_child_file(&mut transaction, "test2")
                .await
                .expect("create_child_file failed");
            transaction.commit().await.expect("commit failed");
            let mut buf = handle.allocate_buffer(TEST_DATA.len()).await;
            buf.copy_from_slice(TEST_DATA);
            handle.write_or_append(Some(0), buf.as_ref()).await.expect("write failed");
            fs.sync(SyncOptions::default()).await.expect("sync failed");
            object_ids.push(handle.object_id());
        }

        fs.close().await.expect("close failed");
        let device = fs.take_device().await;
        device.reopen(false);
        let fs = FxFilesystem::open(device).await.expect("open failed");
        {
            fsck(fs.clone()).await.expect("fsck failed");

            // Check the first two and the last objects.
            for &object_id in object_ids[0..1].iter().chain(object_ids.last().cloned().iter()) {
                let handle =
                    ObjectStore::open_object(&fs.root_store(), object_id, HandleOptions::default())
                        .await
                        .unwrap_or_else(|e| {
                            panic!("open_object failed (object_id: {}): {:?}", object_id, e)
                        });
                let mut buf = handle.allocate_buffer(handle.block_size().get() as usize).await;
                assert_eq!(
                    handle.read_aligned(0, buf.as_mut()).await.expect("read failed"),
                    TEST_DATA.len()
                );
                let data = buf.subslice(..TEST_DATA.len()).to_vec();
                assert_eq!(data, TEST_DATA);
            }
        }
        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_discard() {
        let device = {
            let device = DeviceHolder::new(FakeDevice::new(8192, 4096));
            let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
            let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");

            let store = root_volume
                .new_volume("test", NewChildStoreOptions::default())
                .await
                .expect("new_volume failed");
            let root_directory = Directory::open(&store, store.root_directory_object_id())
                .await
                .expect("open failed");

            // Create enough data so that another journal extent is used.
            let mut i = 0;
            loop {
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
                    .create_child_file(&mut transaction, &format!("a {i}"))
                    .await
                    .expect("create_child_file failed");
                if transaction.commit().await.expect("commit failed").offset() > super::CHUNK_SIZE {
                    break;
                }
                i += 1;
            }

            // Compact and then disable compactions.
            fs.journal().force_compact().await.expect("compact failed");
            fs.journal().stop_compactions().await;

            // Keep going until we need another journal extent.
            let mut i = 0;
            loop {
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
                    .create_child_file(&mut transaction, &format!("b {i}"))
                    .await
                    .expect("create_child_file failed");
                if transaction.commit().await.expect("commit failed").offset()
                    > 2 * super::CHUNK_SIZE
                {
                    break;
                }
                i += 1;
            }

            // Allow the journal to flush, but we don't want to sync.
            fasync::Timer::new(MonotonicDuration::from_millis(10)).await;
            // Because we're not gracefully closing the filesystem, a Discard record will be
            // emitted.
            fs.device().snapshot().expect("snapshot failed")
        };

        let fs = FxFilesystem::open(device).await.expect("open failed");

        {
            let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");

            let store =
                root_volume.volume("test", StoreOptions::default()).await.expect("volume failed");

            let root_directory = Directory::open(&store, store.root_directory_object_id())
                .await
                .expect("open failed");

            // Write one more transaction.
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
                .create_child_file(&mut transaction, &format!("d"))
                .await
                .expect("create_child_file failed");
            transaction.commit().await.expect("commit failed");
        }

        fs.close().await.expect("close failed");
        let device = fs.take_device().await;
        device.reopen(false);

        let fs = FxFilesystem::open(device).await.expect("open failed");
        fsck(fs.clone()).await.expect("fsck failed");
        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_use_existing_generation() {
        let device = DeviceHolder::new(FakeDevice::new(8192, 4096));

        // First format should be generation 1.
        let fs = FxFilesystemBuilder::new()
            .image_builder_mode(Some(SuperBlockInstance::A))
            .format(device)
            .await
            .expect("format failed");
        fs.enable_allocations();
        let generation0 = fs.super_block_header().generation;
        assert_eq!(generation0, 1);
        fs.close().await.expect("close failed");
        let device = fs.take_device().await;
        device.reopen(false);

        // Format the device normally (again, generation 1).
        let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
        let generation1 = fs.super_block_header().generation;
        {
            let root_volume = crate::object_store::volume::root_volume(fs.clone())
                .await
                .expect("root_volume failed");
            root_volume
                .new_volume("test", crate::object_store::NewChildStoreOptions::default())
                .await
                .expect("new_volume failed");
        }
        fs.close().await.expect("close failed");
        let device = fs.take_device().await;
        device.reopen(false);

        // Format again with image_builder_mode.
        let fs = FxFilesystemBuilder::new()
            .image_builder_mode(Some(SuperBlockInstance::A))
            .format(device)
            .await
            .expect("format failed");
        fs.enable_allocations();
        let generation2 = fs.super_block_header().generation;
        assert!(
            generation2 > generation1,
            "generation2 ({}) should be greater than generation1 ({})",
            generation2,
            generation1
        );
        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_image_builder_mode_generation_bump_512_byte_block() {
        let device = DeviceHolder::new(FakeDevice::new(16384, 512));

        // Format initial filesystem (generation 1)
        let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
        let generation1 = fs.super_block_header().generation;
        fs.close().await.expect("close failed");
        let device = fs.take_device().await;
        device.reopen(false);

        // Format again with image_builder_mode (should bump generation)
        let fs = FxFilesystemBuilder::new()
            .image_builder_mode(Some(SuperBlockInstance::A))
            .format(device)
            .await
            .expect("format failed");

        fs.enable_allocations();
        let generation2 = fs.super_block_header().generation;
        assert!(
            generation2 > generation1,
            "Expected generation bump, got {} vs {}",
            generation2,
            generation1
        );
        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_image_builder_mode_io_error_fails_format() {
        use storage_device::fake_device::Op;

        let mut fake_device = FakeDevice::new(8192, 4096);
        fake_device.set_op_callback(|op| match op {
            Op::Read => anyhow::bail!("Injected read error"),
            _ => Ok(()),
        });
        let device = DeviceHolder::new(fake_device);

        let err = FxFilesystemBuilder::new()
            .image_builder_mode(Some(SuperBlockInstance::A))
            .format(device)
            .await
            .err()
            .expect("image_builder_mode format should fail on superblock read I/O error");
        assert!(
            !FxfsError::Inconsistent.matches(&err) && !FxfsError::InvalidVersion.matches(&err),
            "unexpected error: {err:?}"
        );
        assert!(format!("{err:?}").contains("Injected read error"), "unexpected error: {err:?}");
    }

    #[fuchsia::test]
    #[cfg(target_os = "fuchsia")]
    fn test_low_priority_compaction() {
        let mut executor = TestExecutor::new_with_fake_time();
        let mut fut = std::pin::pin!(async {
            use std::sync::Arc;
            use std::sync::atomic::{AtomicBool, Ordering};

            let device = DeviceHolder::new(FakeDevice::new(16384, TEST_DEVICE_BLOCK_SIZE));
            let fs = FxFilesystemBuilder::new()
                .journal_options(super::JournalOptions {
                    reclaim_size: 32768,
                    ..Default::default()
                })
                .format(device)
                .await
                .expect("format failed");

            let _low = fasync::LowPriorityTask::new();

            // Add some data to the tree.
            {
                let root_store = fs.root_store();
                let root_directory =
                    Directory::open(&root_store, root_store.root_directory_object_id())
                        .await
                        .expect("open failed");
                for i in 0..100 {
                    let mut transaction = fs
                        .root_store()
                        .new_transaction(
                            lock_keys![LockKey::object(
                                root_store.store_object_id(),
                                root_store.root_directory_object_id(),
                            )],
                            Options::default(),
                        )
                        .await
                        .expect("new_transaction failed");
                    root_directory
                        .create_child_file(&mut transaction, &format!("test{}", i))
                        .await
                        .expect("create_child_file failed");
                    transaction.commit().await.expect("commit failed");
                }
            }

            // Spawn a task that polls every 1ms.
            let stop = Arc::new(AtomicBool::new(false));
            let stop_clone = stop.clone();
            let _normal_task = fasync::Task::spawn(async move {
                while !stop_clone.load(Ordering::Relaxed) {
                    fasync::Timer::new(fasync::MonotonicInstant::after(
                        MonotonicDuration::from_millis(1),
                    ))
                    .await;
                }
            });

            // Trigger journal compaction.
            // We can do this by writing more data until outstanding > reclaim_size.
            {
                let root_store = fs.root_store();
                let root_directory =
                    Directory::open(&root_store, root_store.root_directory_object_id())
                        .await
                        .expect("open failed");
                let mut i = 0;
                loop {
                    let mut transaction = fs
                        .root_store()
                        .new_transaction(
                            lock_keys![LockKey::object(
                                root_store.store_object_id(),
                                root_store.root_directory_object_id(),
                            )],
                            Options::default(),
                        )
                        .await
                        .expect("new_transaction failed");
                    root_directory
                        .create_child_file(&mut transaction, &format!("trigger{i}"))
                        .await
                        .expect("create_child_file failed");
                    transaction.commit().await.expect("commit failed");

                    if fs.journal().inner.lock().compaction_state.is_running() {
                        break;
                    }
                    TestExecutor::advance_to(fasync::MonotonicInstant::after(
                        MonotonicDuration::from_millis(1),
                    ))
                    .await;
                    i += 1;
                }
            }

            // Compaction should now be running. Because of our 1ms poller, it should be yielding.
            // It will yield for 16ms at each point.
            for _ in 0..10 {
                TestExecutor::advance_to(fasync::MonotonicInstant::after(
                    MonotonicDuration::from_millis(1),
                ))
                .await;
                assert!(fs.journal().inner.lock().compaction_state.is_running());
            }

            // Stop the normal task.
            stop.store(true, Ordering::Relaxed);
            TestExecutor::advance_to(fasync::MonotonicInstant::after(
                MonotonicDuration::from_millis(1),
            ))
            .await;

            // Compaction should still be running because it hasn't been 4 ms since the normal task
            // finished.
            assert!(fs.journal().inner.lock().compaction_state.is_running());

            // For the next 3ms, compaction should still be running.
            for _ in 0..3 {
                TestExecutor::advance_to(fasync::MonotonicInstant::after(
                    MonotonicDuration::from_millis(1),
                ))
                .await;
                assert!(fs.journal().inner.lock().compaction_state.is_running());
            }

            // 1 more ms and compaction should be unblocked.
            TestExecutor::advance_to(fasync::MonotonicInstant::after(
                MonotonicDuration::from_millis(1),
            ))
            .await;

            // When the executor next stalls, compaction should be done.
            let _ = TestExecutor::poll_until_stalled(std::future::pending::<()>()).await;
            assert!(!fs.journal().inner.lock().compaction_state.is_running());

            fs.close().await.expect("Close failed");
        });
        assert!(executor.run_until_stalled(&mut fut).is_ready());
    }

    #[fuchsia::test]
    #[cfg(target_os = "fuchsia")]
    fn test_low_priority_compaction_deadline() {
        let mut executor = TestExecutor::new_with_fake_time();
        let mut fut = std::pin::pin!(async {
            use std::sync::Arc;
            use std::sync::atomic::{AtomicBool, Ordering};

            let device = DeviceHolder::new(FakeDevice::new(216384, TEST_DEVICE_BLOCK_SIZE));
            let fs = FxFilesystemBuilder::new()
                .journal_options(super::JournalOptions {
                    reclaim_size: 32768,
                    ..Default::default()
                })
                .format(device)
                .await
                .expect("format failed");

            let _low = fasync::LowPriorityTask::new();

            // Add some data to the tree.
            {
                let root_store = fs.root_store();
                let root_directory =
                    Directory::open(&root_store, root_store.root_directory_object_id())
                        .await
                        .expect("open failed");
                for i in 0..10 {
                    let mut transaction = fs
                        .root_store()
                        .new_transaction(
                            lock_keys![LockKey::object(
                                root_store.store_object_id(),
                                root_store.root_directory_object_id(),
                            )],
                            Options::default(),
                        )
                        .await
                        .expect("new_transaction failed");
                    root_directory
                        .create_child_file(&mut transaction, &format!("test{}", i))
                        .await
                        .expect("create_child_file failed");
                    transaction.commit().await.expect("commit failed");
                }
            }

            // Spawn a task that polls every 3ms.
            let stop = Arc::new(AtomicBool::new(false));
            let stop_clone = stop.clone();
            let _normal_task = fasync::Task::spawn(async move {
                while !stop_clone.load(Ordering::Relaxed) {
                    fasync::Timer::new(fasync::MonotonicInstant::after(
                        MonotonicDuration::from_millis(3),
                    ))
                    .await;
                }
            });

            // Trigger journal compaction.
            {
                let root_store = fs.root_store();
                let root_directory =
                    Directory::open(&root_store, root_store.root_directory_object_id())
                        .await
                        .expect("open failed");
                let mut i = 0;
                loop {
                    let mut transaction = fs
                        .root_store()
                        .new_transaction(
                            lock_keys![LockKey::object(
                                root_store.store_object_id(),
                                root_store.root_directory_object_id(),
                            )],
                            Options::default(),
                        )
                        .await
                        .expect("new_transaction failed");
                    root_directory
                        .create_child_file(&mut transaction, &format!("trigger{i}"))
                        .await
                        .expect("create_child_file failed");
                    transaction.commit().await.expect("commit failed");

                    if fs.journal().inner.lock().compaction_state.is_running() {
                        break;
                    }
                    TestExecutor::advance_to(fasync::MonotonicInstant::after(
                        MonotonicDuration::from_millis(1),
                    ))
                    .await;
                    i += 1;
                }
            }

            // Advance time in 20ms increments. Each increment should allow compaction to make progress
            // on one item (since MAX_YIELD_DURATION is 16ms).
            let mut count = 0;
            for _ in 0..1000 {
                TestExecutor::advance_to(fasync::MonotonicInstant::after(
                    MonotonicDuration::from_millis(20),
                ))
                .await;
                if !fs.journal().inner.lock().compaction_state.is_running() {
                    break;
                }
                count += 1;
            }
            assert!(!fs.journal().inner.lock().compaction_state.is_running());

            // Make sure it took a few iterations to complete.  It's difficult to know what the exact
            // number should be.
            assert!(count > 200);

            stop.store(true, Ordering::Relaxed);
            fs.close().await.expect("Close failed");
        });
        assert!(executor.run_until_stalled(&mut fut).is_ready());
    }

    #[fuchsia::test]
    #[cfg(target_os = "fuchsia")]
    fn test_low_priority_compaction_no_yielding_when_full() {
        let mut executor = TestExecutor::new_with_fake_time();
        let mut fut = std::pin::pin!(async {
            use std::sync::Arc;
            use std::sync::atomic::{AtomicBool, Ordering};

            let reclaim_size = 32768;
            let device = DeviceHolder::new(FakeDevice::new(216384, TEST_DEVICE_BLOCK_SIZE));
            let fs = FxFilesystemBuilder::new()
                .journal_options(super::JournalOptions { reclaim_size, ..Default::default() })
                .format(device)
                .await
                .expect("format failed");

            let _low = fasync::LowPriorityTask::new();

            // Add some data to the tree.
            {
                let root_store = fs.root_store();
                let root_directory =
                    Directory::open(&root_store, root_store.root_directory_object_id())
                        .await
                        .expect("open failed");
                for i in 0..10 {
                    let mut transaction = fs
                        .root_store()
                        .new_transaction(
                            lock_keys![LockKey::object(
                                root_store.store_object_id(),
                                root_store.root_directory_object_id(),
                            )],
                            Options::default(),
                        )
                        .await
                        .expect("new_transaction failed");
                    root_directory
                        .create_child_file(&mut transaction, &format!("test{}", i))
                        .await
                        .expect("create_child_file failed");
                    transaction.commit().await.expect("commit failed");
                }
            }

            // Spawn a task that polls every 3ms.
            let stop = Arc::new(AtomicBool::new(false));
            let stop_clone = stop.clone();
            let _normal_task = fasync::Task::spawn(async move {
                while !stop_clone.load(Ordering::Relaxed) {
                    fasync::Timer::new(fasync::MonotonicInstant::after(
                        MonotonicDuration::from_millis(3),
                    ))
                    .await;
                }
            });

            // Trigger journal compaction, but this time we fill it up to 1.5x reclaim_size.
            {
                let root_store = fs.root_store();
                let root_directory =
                    Directory::open(&root_store, root_store.root_directory_object_id())
                        .await
                        .expect("open failed");
                let mut i = 0;
                loop {
                    let mut transaction = fs
                        .root_store()
                        .new_transaction(
                            lock_keys![LockKey::object(
                                root_store.store_object_id(),
                                root_store.root_directory_object_id(),
                            )],
                            Options::default(),
                        )
                        .await
                        .expect("new_transaction failed");
                    root_directory
                        .create_child_file(&mut transaction, &format!("trigger{i}"))
                        .await
                        .expect("create_child_file failed");
                    transaction.commit().await.expect("commit failed");

                    let outstanding = {
                        let inner = fs.journal().inner.lock();
                        fs.journal().objects.last_end_offset()
                            - inner.super_block_header.journal_checkpoint.file_offset
                    };
                    if outstanding >= reclaim_size * 7 / 4 {
                        break;
                    }
                    // We don't advance time here to try and reach 1.5x before compaction can yield.
                    i += 1;
                }
            }

            // Advancing by 4ms should be enough to wake compaction up.
            TestExecutor::advance_to(fasync::MonotonicInstant::after(
                MonotonicDuration::from_millis(4),
            ))
            .await;

            // When the executor next stalls, compaction should be done.
            let _ = TestExecutor::poll_until_stalled(std::future::pending::<()>()).await;
            assert!(!fs.journal().inner.lock().compaction_state.is_running());

            stop.store(true, Ordering::Relaxed);
            fs.close().await.expect("Close failed");
        });
        assert!(executor.run_until_stalled(&mut fut).is_ready());
    }

    #[fuchsia::test]
    async fn test_data_checksums_validation() {
        // 1. A < V60 DataChecksums record (which migrates with `owner_object_id =
        //    INVALID_OBJECT_ID`) is accepted during replay.
        {
            let device = DeviceHolder::new(FakeDevice::new(8192, TEST_DEVICE_BLOCK_SIZE));
            let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
            fs.close().await.expect("close failed");
            let device = fs.take_device().await;
            device.reopen(false);

            let fs = FxFilesystem::open(device).await.expect("open failed");
            let _ = fs
                .root_store()
                .new_transaction(lock_keys![], Options::default())
                .await
                .expect("new_transaction failed");
            let bs = fs.block_size().get();
            {
                let mut inner = fs.journal().inner.lock();
                assert!(std::mem::take(&mut inner.output_reset_version));
                Version { major: 59, minor: 0 }.serialize_into(&mut inner.writer).unwrap();
                inner
                    .writer
                    .write_record(&JournalRecordV59::DataChecksums(
                        bs..bs * 2,
                        Checksums::fletcher(vec![0]),
                        false,
                    ))
                    .unwrap();
                inner.writer.write_record(&JournalRecordV59::Commit).unwrap();
            }
            fs.close().await.expect("close failed");
            let device = fs.take_device().await;
            device.reopen(false);

            let fs = FxFilesystem::open(device).await.expect("open V59 DataChecksums failed");
            fs.close().await.expect("close failed");
        }

        // 2. A >= V60 DataChecksums record with `owner_object_id == INVALID_OBJECT_ID` is rejected.
        {
            let device = DeviceHolder::new(FakeDevice::new(8192, TEST_DEVICE_BLOCK_SIZE));
            let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
            let bs = fs.block_size().get();
            {
                let mut inner = fs.journal().inner.lock();
                inner
                    .writer
                    .write_record(&JournalRecord::DataChecksums(
                        INVALID_OBJECT_ID,
                        bs..bs * 2,
                        Checksums::fletcher(vec![0]),
                        false,
                    ))
                    .unwrap();
                inner.writer.write_record(&JournalRecord::Commit).unwrap();
            }
            fs.close().await.expect("close failed");
            let device = fs.take_device().await;
            device.reopen(false);

            let err = FxFilesystem::open(device)
                .await
                .err()
                .expect("expected INVALID_OBJECT_ID in V60+ DataChecksums to fail");
            assert!(FxfsError::Inconsistent.matches(&err), "unexpected error: {err:?}");
        }

        // 3. A DataChecksums record for a deleted store is rejected.
        {
            let device = DeviceHolder::new(FakeDevice::new(8192, TEST_DEVICE_BLOCK_SIZE));
            let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
            let bs = fs.block_size().get();
            {
                let mut inner = fs.journal().inner.lock();
                inner
                    .writer
                    .write_record(&JournalRecord::Mutation {
                        object_id: 99,
                        mutation: Mutation::DeleteVolume,
                    })
                    .unwrap();
                inner.writer.write_record(&JournalRecord::Commit).unwrap();
                inner
                    .writer
                    .write_record(&JournalRecord::DataChecksums(
                        99,
                        bs..bs * 2,
                        Checksums::fletcher(vec![0]),
                        false,
                    ))
                    .unwrap();
                inner.writer.write_record(&JournalRecord::Commit).unwrap();
            }
            fs.close().await.expect("close failed");
            let device = fs.take_device().await;
            device.reopen(false);

            let err = FxFilesystem::open(device)
                .await
                .err()
                .expect("expected DataChecksums for deleted store to fail");
            assert!(FxfsError::Inconsistent.matches(&err), "unexpected error: {err:?}");
        }

        // 4. DataChecksums records with invalid ranges or wrong checksum counts are rejected.
        for (range, checksums) in [
            (u64::MAX..u64::MAX, vec![0]),
            (0..0x1000_0000_0000, vec![0]),
            (512..1024, vec![0]),
            (4096..12288, vec![0]),
        ] {
            let device = DeviceHolder::new(FakeDevice::new(8192, TEST_DEVICE_BLOCK_SIZE));
            let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
            {
                let mut inner = fs.journal().inner.lock();
                inner
                    .writer
                    .write_record(&JournalRecord::DataChecksums(
                        fs.root_store().store_object_id(),
                        range.clone(),
                        Checksums::fletcher(checksums),
                        true,
                    ))
                    .unwrap();
                inner.writer.write_record(&JournalRecord::Commit).unwrap();
            }
            fs.close().await.expect("close failed");
            let device = fs.take_device().await;
            device.reopen(false);

            let err = FxFilesystem::open(device)
                .await
                .err()
                .unwrap_or_else(|| panic!("expected DataChecksums {range:?} to fail"));
            assert!(FxfsError::Inconsistent.matches(&err), "unexpected error: {err:?}");
        }
    }

    #[fuchsia::test]
    async fn test_delete_volume_reused_extents_before_did_flush_device() {
        let device = DeviceHolder::new(FakeDevice::new(4096, TEST_DEVICE_BLOCK_SIZE));
        let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
        let root_vol = root_volume(fs.clone()).await.expect("root_volume failed");

        // Create "vol1" and "vol2" (with an empty file "bar" in "vol2") up front so no metadata
        // allocations occur between deleting "vol1" and writing to "bar".
        let vol1 =
            root_vol.new_volume("vol1", NewChildStoreOptions::default()).await.expect("new_volume");
        let vol2 =
            root_vol.new_volume("vol2", NewChildStoreOptions::default()).await.expect("new_volume");
        let vol2_root =
            Directory::open(&vol2, vol2.root_directory_object_id()).await.expect("open failed");
        let mut transaction = fs
            .root_store()
            .new_transaction(
                lock_keys![LockKey::object(
                    vol2.store_object_id(),
                    vol2.root_directory_object_id()
                )],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        let bar =
            vol2_root.create_child_file(&mut transaction, "bar").await.expect("create_child_file");
        transaction.commit().await.expect("commit failed");

        // Write 64 KiB to a file in "vol1", emitting `DataChecksums` owned by "vol1".
        {
            let vol1_root =
                Directory::open(&vol1, vol1.root_directory_object_id()).await.expect("open failed");
            let mut transaction = fs
                .root_store()
                .new_transaction(
                    lock_keys![LockKey::object(
                        vol1.store_object_id(),
                        vol1.root_directory_object_id()
                    )],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            let file = vol1_root
                .create_child_file(&mut transaction, "file")
                .await
                .expect("create_child_file");
            transaction.commit().await.expect("commit failed");
            let mut buf = file.allocate_buffer(65536).await;
            buf.fill(0xaa);
            file.write_or_append(Some(0), buf.as_ref()).await.expect("write failed");
        }
        drop(vol1);

        // Delete "vol1", which emits `MarkForDeletion` for "vol1".
        let (_, transaction) = root_vol
            .acquire_transaction_for_remove_volume("vol1", [], false, Options::default())
            .await
            .expect("acquire_transaction_for_remove_volume failed");
        root_vol.delete_volume("vol1", transaction, || {}).await.expect("delete_volume failed");

        // Write 64 KiB to "bar" in "vol2". Allocating in "vol2" sees
        // `volumes_deleted_pending_sync`, syncs the journal and flushes the device (queuing
        // `DidFlushDevice` for the next journal write), and frees "vol1"'s 64 KiB extent. Writing
        // to "bar" reuses and overwrites those exact disk blocks with `0xbb`, while the
        // `DidFlushDevice` record remains buffered in memory in `JournalWriter`.
        let mut buf = bar.allocate_buffer(65536).await;
        buf.fill(0xbb);
        bar.write_or_append(Some(0), buf.as_ref()).await.expect("write failed");

        // Simulate power loss before `DidFlushDevice` is flushed to the journal on disk.
        let snapshot = fs.device().snapshot().expect("snapshot failed");
        let fs2 = FxFilesystem::open(snapshot).await.expect("open snapshot failed");
        fsck(fs2.clone()).await.expect("fsck failed");
        let root_vol2 = root_volume(fs2.clone()).await.expect("root_volume failed");
        root_vol2
            .volume("vol1", StoreOptions::default())
            .await
            .err()
            .expect("vol1 should remain deleted");
        fs2.close().await.expect("close failed");
        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_metadata_reservation_replay_and_reserved_space_change() {
        let device = DeviceHolder::new(FakeDevice::new(8192, 4096));
        let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
        let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");
        let store = root_volume
            .new_volume("test", NewChildStoreOptions::default())
            .await
            .expect("new_volume failed");
        let store_id = store.store_object_id();
        let root_directory =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open failed");

        let other_store = root_volume
            .new_volume("other", NewChildStoreOptions::default())
            .await
            .expect("new_volume failed");
        let other_store_id = other_store.store_object_id();
        let other_root_directory =
            Directory::open(&other_store, other_store.root_directory_object_id())
                .await
                .expect("open failed");

        let object_id = {
            let mut transaction = fs
                .root_store()
                .new_transaction(
                    lock_keys![LockKey::object(store_id, store.root_directory_object_id())],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            let handle = root_directory
                .create_child_file(&mut transaction, "to_delete")
                .await
                .expect("create_child_file failed");
            transaction.commit().await.expect("commit failed");
            let mut buf = handle.allocate_buffer(4096).await;
            buf.fill(0xab);
            handle.write_or_append(Some(0), buf.as_ref()).await.expect("write failed");
            handle.object_id()
        };

        {
            let mut transaction = fs
                .root_store()
                .new_transaction(
                    lock_keys![LockKey::object(
                        other_store_id,
                        other_store.root_directory_object_id()
                    )],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            other_root_directory
                .create_child_file(&mut transaction, "other_file")
                .await
                .expect("create_child_file failed");
            transaction.commit().await.expect("commit failed");
        }

        // Compact so the super-block records the current actual reserved metadata space.
        fs.journal().force_compact().await.expect("force_compact failed");
        fs.journal().stop_compactions().await;

        let (store_borrowed_after_compact, store_req_after_compact) =
            fs.object_manager().tree_borrowed(store_id).unwrap();
        assert_eq!(store_borrowed_after_compact, 0);
        assert!(store_req_after_compact > 0);
        let (other_borrowed_after_compact, other_req_after_compact) =
            fs.object_manager().tree_borrowed(other_store_id).unwrap();
        assert_eq!(other_borrowed_after_compact, 0);
        assert!(other_req_after_compact > 0);

        // Commit a non-borrowing transaction followed by borrowing transactions (unlink +
        // tombstone) in `store` after the super-block, leaving `other_store` untouched.
        {
            let mut transaction = fs
                .root_store()
                .new_transaction(
                    lock_keys![LockKey::object(store_id, store.root_directory_object_id())],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            root_directory
                .create_child_file(&mut transaction, "keep")
                .await
                .expect("create_child_file failed");
            transaction.commit().await.expect("commit failed");

            let mut transaction = fs
                .root_store()
                .new_transaction(
                    lock_keys![
                        LockKey::object(store_id, store.root_directory_object_id()),
                        LockKey::object(store_id, object_id),
                    ],
                    Options { reservation: ReservationOptions::Borrowed, ..Default::default() },
                )
                .await
                .expect("new_transaction failed");
            replace_child(&mut transaction, None, (&root_directory, "to_delete"))
                .await
                .expect("replace_child failed");
            transaction.commit().await.expect("commit failed");

            fs.tombstone_object(store_id, object_id, None).await.expect("tombstone_object failed");
        }

        fs.sync(SyncOptions { flush_device: true, ..Default::default() })
            .await
            .expect("sync failed");

        let expected_reservation = fs.object_manager().metadata_reservation().amount();
        let expected_borrowed = fs.object_manager().borrowed_metadata_space();
        let expected_reserved_map = fs.object_manager().reserved_metadata_space();
        assert!(expected_borrowed > 0);

        let (expected_store_borrowed, expected_store_req) =
            fs.object_manager().tree_borrowed(store_id).unwrap();
        assert!(expected_store_borrowed > 0 && expected_store_borrowed < expected_store_req);
        let (expected_other_borrowed, expected_other_req) =
            fs.object_manager().tree_borrowed(other_store_id).unwrap();
        assert_eq!(expected_other_borrowed, 0);

        let snapshot1 = fs.device().snapshot().expect("snapshot failed");
        let snapshot2 = fs.device().snapshot().expect("snapshot failed");
        let snapshot3 = fs.device().snapshot().expect("snapshot failed");
        fs.close().await.expect("close failed");

        // 1. Remount with unchanged required_reservation: total and per-store borrowed amounts
        // must match live state across the system and all child stores.
        {
            let fs2 = FxFilesystem::open(snapshot1).await.expect("open failed");
            assert_eq!(fs2.object_manager().metadata_reservation().amount(), expected_reservation);
            assert_eq!(fs2.object_manager().borrowed_metadata_space(), expected_borrowed);
            assert_eq!(fs2.object_manager().reserved_metadata_space(), expected_reserved_map);
            assert_eq!(
                fs2.object_manager().tree_borrowed(store_id),
                Some((expected_store_borrowed, expected_store_req))
            );
            assert_eq!(
                fs2.object_manager().tree_borrowed(other_store_id),
                Some((expected_other_borrowed, expected_other_req))
            );
            fsck(fs2.clone()).await.expect("fsck failed");
            fs2.close().await.expect("close failed");
        }

        // 2. Remount with an increased required_reservation (simulating a version upgrade that
        // increases expected reservation): actual metadata_reservation must remain unchanged rather
        // than reserving more from the allocator at mount time, and fsck must succeed.
        {
            let extra_reclaim = 65536;
            let extra = super::reserved_space(super::DEFAULT_RECLAIM_SIZE + extra_reclaim)
                - super::reserved_space(super::DEFAULT_RECLAIM_SIZE);
            let fs2 = FxFilesystemBuilder::new()
                .journal_options(super::JournalOptions {
                    reclaim_size: super::DEFAULT_RECLAIM_SIZE + extra_reclaim,
                    ..Default::default()
                })
                .open(snapshot2)
                .await
                .expect("open failed");
            assert_eq!(fs2.object_manager().metadata_reservation().amount(), expected_reservation);
            assert_eq!(fs2.object_manager().borrowed_metadata_space(), expected_borrowed + extra);
            assert_eq!(fs2.object_manager().reserved_metadata_space(), expected_reserved_map);
            fsck(fs2.clone()).await.expect("fsck failed");
            fs2.close().await.expect("close failed");
        }

        // 3. Remount with a decreased required_reservation (smaller than expected_reservation):
        // metadata_reservation is capped at `required_reservation()`.
        {
            let fs2 = FxFilesystemBuilder::new()
                .journal_options(super::JournalOptions {
                    reclaim_size: super::DEFAULT_RECLAIM_SIZE / 4,
                    ..Default::default()
                })
                .open(snapshot3)
                .await
                .expect("open failed");
            assert_eq!(
                fs2.object_manager().metadata_reservation().amount(),
                fs2.object_manager().required_reservation()
            );
            assert_eq!(fs2.object_manager().borrowed_metadata_space(), 0);
            fsck(fs2.clone()).await.expect("fsck failed");
            fs2.close().await.expect("close failed");
        }
    }

    #[fuchsia::test]
    async fn test_borrowing_between_begin_and_end_flush_and_replay() {
        let device = DeviceHolder::new(FakeDevice::new(8192, 4096));
        let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
        let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");
        let store_a = root_volume
            .new_volume("store_a", NewChildStoreOptions::default())
            .await
            .expect("new_volume failed");
        let store_a_id = store_a.store_object_id();
        let dir_a = Directory::open(&store_a, store_a.root_directory_object_id())
            .await
            .expect("open failed");

        let store_b = root_volume
            .new_volume("store_b", NewChildStoreOptions::default())
            .await
            .expect("new_volume failed");
        let store_b_id = store_b.store_object_id();
        let dir_b = Directory::open(&store_b, store_b.root_directory_object_id())
            .await
            .expect("open failed");

        let mut file_ids = Vec::new();
        for name in ["file1", "file2"] {
            let mut transaction = fs
                .root_store()
                .new_transaction(
                    lock_keys![LockKey::object(store_a_id, store_a.root_directory_object_id())],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            let handle = dir_a
                .create_child_file(&mut transaction, name)
                .await
                .expect("create_child_file failed");
            transaction.commit().await.expect("commit failed");
            let mut buf = handle.allocate_buffer(4096).await;
            buf.fill(0xcd);
            handle.write_or_append(Some(0), buf.as_ref()).await.expect("write failed");
            file_ids.push(handle.object_id());
        }

        fs.journal().force_compact().await.expect("force_compact failed");
        fs.journal().stop_compactions().await;

        // 1. Borrow in `store_a` before `BeginFlush` by deleting and tombstoning `file1`.
        {
            let mut transaction = fs
                .root_store()
                .new_transaction(
                    lock_keys![
                        LockKey::object(store_a_id, store_a.root_directory_object_id()),
                        LockKey::object(store_a_id, file_ids[0]),
                    ],
                    Options { reservation: ReservationOptions::Borrowed, ..Default::default() },
                )
                .await
                .expect("new_transaction failed");
            replace_child(&mut transaction, None, (&dir_a, "file1"))
                .await
                .expect("replace_child failed");
            transaction.commit().await.expect("commit failed");
            fs.tombstone_object(store_a_id, file_ids[0], None)
                .await
                .expect("tombstone_object failed");
        }

        let (pre_borrowed, _) = fs.object_manager().tree_borrowed(store_a_id).unwrap();
        assert!(pre_borrowed > 0);

        // 2. Hold the lock on `store_a`'s StoreInfo object in `root_store` so `store_a.flush()`
        // commits `BeginFlush`, writes the new layer file, and pauses right before `EndFlush`.
        let store_info_lock = fs
            .lock_manager()
            .write_lock(lock_keys![LockKey::object(
                fs.root_store().store_object_id(),
                store_a.store_info_handle_object_id().unwrap(),
            )])
            .await;

        let store_a_clone = store_a.clone();
        let flush_task = fasync::Task::spawn(async move {
            store_a_clone.flush().await.expect("store_a flush failed");
        });

        // Wait until `BeginFlush` has sealed the mutable layer of `store_a`.
        while !store_a.tree().immutable_layer_set().layers.iter().any(|l| l.handle().is_none()) {
            fasync::Timer::new(MonotonicDuration::from_millis(1)).await;
        }

        // 3. While `store_a` is between `BeginFlush` and `EndFlush`, borrow in `store_a` (deleting
        // `file2`) and commit a funded transaction in `store_b`.
        {
            let mut transaction = fs
                .root_store()
                .new_transaction(
                    lock_keys![
                        LockKey::object(store_a_id, store_a.root_directory_object_id()),
                        LockKey::object(store_a_id, file_ids[1]),
                    ],
                    Options { reservation: ReservationOptions::Borrowed, ..Default::default() },
                )
                .await
                .expect("new_transaction failed");
            replace_child(&mut transaction, None, (&dir_a, "file2"))
                .await
                .expect("replace_child failed");
            transaction.commit().await.expect("commit failed");
            fs.tombstone_object(store_a_id, file_ids[1], None)
                .await
                .expect("tombstone_object failed");

            let mut transaction = fs
                .root_store()
                .new_transaction(
                    lock_keys![LockKey::object(store_b_id, store_b.root_directory_object_id())],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            dir_b
                .create_child_file(&mut transaction, "b_file")
                .await
                .expect("create_child_file failed");
            transaction.commit().await.expect("commit failed");
        }

        let (total_borrowed_mid, _) = fs.object_manager().tree_borrowed(store_a_id).unwrap();
        let post_borrowed = total_borrowed_mid - pre_borrowed;
        assert!(post_borrowed > 0);

        // Allow `EndFlush` to complete.
        std::mem::drop(store_info_lock);
        flush_task.await;

        // Pre-`BeginFlush` borrowed space must be cleared by the full compaction, while
        // post-`BeginFlush` borrowed space must remain borrowed.
        let (b_a_after, req_a_after) = fs.object_manager().tree_borrowed(store_a_id).unwrap();
        assert_eq!(b_a_after, post_borrowed);
        let (b_b_after, req_b_after) = fs.object_manager().tree_borrowed(store_b_id).unwrap();
        assert_eq!(b_b_after, 0);

        // 4. Snapshot before a new super-block is written (so `EndFlush` is replayed after the
        // super-block) and verify replay produces the exact same reservations across all buckets.
        fs.sync(SyncOptions { flush_device: true, ..Default::default() })
            .await
            .expect("sync failed");
        let expected_map_before_sb = fs.object_manager().reserved_metadata_space();
        let snapshot_before_sb = fs.device().snapshot().expect("snapshot failed");

        // 5. Write a new super-block (where `journal_file_offsets[store_a_id]` points to the
        // post-`BeginFlush` transaction prior to `EndFlush`), commit one more transaction, and
        // snapshot again to verify replay when `EndFlush` precedes
        // `super_block_journal_file_offset`.
        fs.journal().write_super_block().await.expect("write_super_block failed");
        {
            let mut transaction = fs
                .root_store()
                .new_transaction(
                    lock_keys![LockKey::object(store_a_id, store_a.root_directory_object_id())],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            dir_a
                .create_child_file(&mut transaction, "after_sb")
                .await
                .expect("create_child_file failed");
            transaction.commit().await.expect("commit failed");
        }
        fs.sync(SyncOptions { flush_device: true, ..Default::default() })
            .await
            .expect("sync failed");
        let expected_map_after_sb = fs.object_manager().reserved_metadata_space();
        let expected_store_a_after_sb = fs.object_manager().tree_borrowed(store_a_id);
        let expected_store_b_after_sb = fs.object_manager().tree_borrowed(store_b_id);
        let snapshot_after_sb = fs.device().snapshot().expect("snapshot failed");
        fs.close().await.expect("close failed");

        {
            let fs2 = FxFilesystem::open(snapshot_before_sb).await.expect("open failed");
            assert_eq!(fs2.object_manager().reserved_metadata_space(), expected_map_before_sb);
            assert_eq!(
                fs2.object_manager().tree_borrowed(store_a_id),
                Some((b_a_after, req_a_after))
            );
            assert_eq!(
                fs2.object_manager().tree_borrowed(store_b_id),
                Some((b_b_after, req_b_after))
            );
            fsck(fs2.clone()).await.expect("fsck failed");
            fs2.close().await.expect("close failed");
        }

        {
            let fs3 = FxFilesystem::open(snapshot_after_sb).await.expect("open failed");
            assert_eq!(fs3.object_manager().reserved_metadata_space(), expected_map_after_sb);
            assert_eq!(fs3.object_manager().tree_borrowed(store_a_id), expected_store_a_after_sb);
            assert_eq!(fs3.object_manager().tree_borrowed(store_b_id), expected_store_b_after_sb);
            fsck(fs3.clone()).await.expect("fsck failed");
            fs3.close().await.expect("close failed");
        }
    }

    async fn populate_store_with_base_layer(store: &ObjectStore) {
        let store_id = store.store_object_id();
        let dir_id = store.root_directory_object_id();

        // Populate `store` with > 512 KiB
        // (`crate::object_store::tree::MINOR_COMPACTION_MERGE_THRESHOLD`) of inline extended
        // attributes so minor compactions keep their base layer.
        for batch in 0..28 {
            let mut transaction = store
                .new_transaction(lock_keys![LockKey::object(store_id, dir_id)], Options::default())
                .await
                .expect("new_transaction failed");
            for i in 0..50 {
                let idx = batch * 50 + i;
                transaction.add(
                    store_id,
                    Mutation::replace_or_insert_object(
                        ObjectKey::extended_attribute(
                            dir_id,
                            format!("attr_{idx:04}_{:<200}", idx).into_bytes(),
                        ),
                        ObjectValue::inline_extended_attribute(vec![0x55; 200]),
                    ),
                );
            }
            transaction.commit().await.expect("commit failed");
        }
        store
            .flush_with_reason(FlushReason::Journal(ForceMajor::True))
            .await
            .expect("flush failed");
    }

    #[fuchsia::test]
    async fn test_per_store_selective_major_compaction_isolation() {
        let device = DeviceHolder::new(FakeDevice::new(16384, 4096));
        let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
        let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");

        let store_a = root_volume
            .new_volume("store_a", NewChildStoreOptions::default())
            .await
            .expect("new_volume failed");
        let store_a_id = store_a.store_object_id();
        let root_dir_a = store_a.root_directory_object_id();

        let store_b = root_volume
            .new_volume("store_b", NewChildStoreOptions::default())
            .await
            .expect("new_volume failed");
        let store_b_id = store_b.store_object_id();
        let root_dir_b = store_b.root_directory_object_id();

        populate_store_with_base_layer(&store_a).await;
        populate_store_with_base_layer(&store_b).await;
        fs.journal().force_compact().await.expect("force_compact failed");
        fs.journal().stop_compactions().await;
        assert_eq!(store_a.load_store_info().await.unwrap().layers.len(), 1);
        assert_eq!(store_b.load_store_info().await.unwrap().layers.len(), 1);

        // Add a second layer to `store_b` via a funded transaction and minor flush.
        {
            let mut transaction = store_b
                .new_transaction(
                    lock_keys![LockKey::object(store_b_id, root_dir_b)],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            transaction.add(
                store_b_id,
                Mutation::replace_or_insert_object(
                    ObjectKey::extended_attribute(root_dir_b, b"extra".to_vec()),
                    ObjectValue::inline_extended_attribute(vec![0x77; 200]),
                ),
            );
            transaction.commit().await.expect("commit failed");
            store_b
                .flush_with_reason(FlushReason::Journal(ForceMajor::False))
                .await
                .expect("minor flush failed");
        }
        assert_eq!(store_b.load_store_info().await.unwrap().layers.len(), 2);
        let (b_b_before, req_b_before) = fs.object_manager().tree_borrowed(store_b_id).unwrap();
        assert_eq!(b_b_before, 0);

        // Delete extended attributes in `store_a` using `Borrowed` until `B_A >= R_A / 2`.
        for batch in 0..28 {
            let mut transaction = store_a
                .new_transaction(
                    lock_keys![LockKey::object(store_a_id, root_dir_a)],
                    Options {
                        skip_journal_checks: true,
                        reservation: ReservationOptions::Borrowed,
                        ..Default::default()
                    },
                )
                .await
                .expect("new_transaction failed");
            for i in 0..50 {
                let idx = batch * 50 + i;
                transaction.add(
                    store_a_id,
                    Mutation::replace_or_insert_object(
                        ObjectKey::extended_attribute(
                            root_dir_a,
                            format!("attr_{idx:04}_{:<200}", idx).into_bytes(),
                        ),
                        ObjectValue::None,
                    ),
                );
            }
            transaction.commit().await.expect("commit failed");
            let (b_a, req_a) = fs.object_manager().tree_borrowed(store_a_id).unwrap();
            if b_a >= req_a - req_a / 2 {
                break;
            }
        }
        let (b_a_depleted, req_a_depleted) = fs.object_manager().tree_borrowed(store_a_id).unwrap();
        assert!(b_a_depleted >= req_a_depleted - req_a_depleted / 2);

        // `store_b`'s borrowed space must remain completely isolated from `store_a`'s borrowing.
        assert_eq!(fs.object_manager().tree_borrowed(store_b_id), Some((0, req_b_before)));

        // Flushing with `ForceMajor::False` must force a major compaction on `store_a` (resetting
        // `B_A == 0` and merging its layers into 1) while leaving `store_b` untouched (still 2
        // layers).
        fs.object_manager()
            .flush(FlushReason::Journal(ForceMajor::False))
            .await
            .expect("flush failed");
        assert_eq!(store_a.load_store_info().await.unwrap().layers.len(), 1);
        let (b_a_restored, _) = fs.object_manager().tree_borrowed(store_a_id).unwrap();
        assert_eq!(b_a_restored, 0);
        assert_eq!(store_b.load_store_info().await.unwrap().layers.len(), 2);

        fsck(fs.clone()).await.expect("fsck failed");
        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_shortfall_major_compaction_does_not_cycle() {
        let device = DeviceHolder::new(FakeDevice::new(16384, 4096));
        let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
        let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");

        let store_b = root_volume
            .new_volume("store_b", NewChildStoreOptions::default())
            .await
            .expect("new_volume failed");
        let store_b_id = store_b.store_object_id();
        let root_dir_b = store_b.root_directory_object_id();

        populate_store_with_base_layer(&store_b).await;
        fs.journal().force_compact().await.expect("force_compact failed");
        fs.journal().stop_compactions().await;

        // Add a second layer to `store_b` via a funded transaction and minor flush.
        {
            let mut transaction = store_b
                .new_transaction(
                    lock_keys![LockKey::object(store_b_id, root_dir_b)],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            transaction.add(
                store_b_id,
                Mutation::replace_or_insert_object(
                    ObjectKey::extended_attribute(root_dir_b, b"extra".to_vec()),
                    ObjectValue::inline_extended_attribute(vec![0x77; 200]),
                ),
            );
            transaction.commit().await.expect("commit failed");
            store_b
                .flush_with_reason(FlushReason::Journal(ForceMajor::False))
                .await
                .expect("minor flush failed");
        }
        assert_eq!(store_b.load_store_info().await.unwrap().layers.len(), 2);
        let (_, req_b_before) = fs.object_manager().tree_borrowed(store_b_id).unwrap();

        // Simulate a shortfall in `M_total` alongside `B_B >= R_B / 2` on `store_b` (which has 2
        // layers of live data and no tombstones, so compacting yields no space).
        let current_total = fs.object_manager().metadata_reservation().amount();
        let reduction = current_total / 2;
        fs.object_manager().metadata_reservation().give_back(reduction);
        fs.object_manager().set_tree_borrowed(store_b_id, req_b_before);

        // 1) Flushing with `ForceMajor::False` must major-compact `store_b` down to 1 layer and
        // reset `B_B == 0` even though `M_total` is short and compacting yielded no space.
        fs.journal().force_compact().await.expect("force_compact failed");
        let info_b_after_major = store_b.load_store_info().await.unwrap();
        assert_eq!(info_b_after_major.layers.len(), 1);
        let (b_b_restored, _) = fs.object_manager().tree_borrowed(store_b_id).unwrap();
        assert_eq!(b_b_restored, 0);

        // 2) Commit a single transaction on `store_b` while `M_total` is still short and flush
        // with `ForceMajor::False`. Because `B_B` stayed `0` across
        // `reconcile_metadata_reservation`, this flush must perform a minor compaction (creating a
        // 2nd layer) rather than cycling on major compactions.
        {
            let mut transaction = store_b
                .new_transaction(
                    lock_keys![LockKey::object(store_b_id, root_dir_b)],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            transaction.add(
                store_b_id,
                Mutation::replace_or_insert_object(
                    ObjectKey::extended_attribute(root_dir_b, b"after_shortfall".to_vec()),
                    ObjectValue::inline_extended_attribute(vec![0x88; 200]),
                ),
            );
            transaction.commit().await.expect("commit failed");
        }
        fs.object_manager()
            .flush(FlushReason::Journal(ForceMajor::False))
            .await
            .expect("flush failed");
        assert_eq!(
            store_b.load_store_info().await.unwrap().layers.len(),
            2,
            "Single transaction after shortfall major compaction must not trigger major compaction"
        );

        fs.allocator()
            .reserve(None, reduction)
            .unwrap()
            .move_to(fs.object_manager().metadata_reservation(), reduction);
        fsck(fs.clone()).await.expect("fsck failed");
        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_no_op_major_compaction_guard() {
        let device = DeviceHolder::new(FakeDevice::new(16384, 4096));
        let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
        let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");

        let store_a = root_volume
            .new_volume("store_a", NewChildStoreOptions::default())
            .await
            .expect("new_volume failed");
        let store_a_id = store_a.store_object_id();

        populate_store_with_base_layer(&store_a).await;
        fs.journal().force_compact().await.expect("force_compact failed");
        fs.journal().stop_compactions().await;

        // If `B_A >= R_A / 2` when `store_a` already has only 1 layer and no unflushed journal
        // mutations, `flush(FlushReason::Journal(ForceMajor::False))` must not re-compact
        // `store_a`.
        let layer_oid_a_before = store_a.load_store_info().await.unwrap().layers[0];
        let (_, req_a) = fs.object_manager().tree_borrowed(store_a_id).unwrap();
        fs.object_manager().set_tree_borrowed(store_a_id, req_a);
        fs.object_manager()
            .flush(FlushReason::Journal(ForceMajor::False))
            .await
            .expect("flush failed");
        assert_eq!(store_a.load_store_info().await.unwrap().layers, vec![layer_oid_a_before]);

        fs.object_manager().set_tree_borrowed(store_a_id, 0);
        fsck(fs.clone()).await.expect("fsck failed");
        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_minor_compaction_replay_and_delete_volume_prunes_borrowed() {
        let device = DeviceHolder::new(FakeDevice::new(16384, 4096));
        let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
        let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");

        let store_b = root_volume
            .new_volume("store_b", NewChildStoreOptions::default())
            .await
            .expect("new_volume failed");
        let store_b_id = store_b.store_object_id();
        let root_dir_b = store_b.root_directory_object_id();

        populate_store_with_base_layer(&store_b).await;
        fs.journal().force_compact().await.expect("force_compact failed");
        fs.journal().stop_compactions().await;

        // Commit a small borrowing transaction on `store_b` (which has 1 base layer > 512 KiB),
        // perform a minor flush (`layers.len() > 1`, which creates a new minor layer and preserves
        // `B_B > 0`), and create + delete a volume `store_c`. Verify that `DeleteVolume` does not
        // leave `store_c` in `tree_borrowed` and that replaying the journal across the minor
        // `EndFlush` preserves `store_b`'s borrowed space.
        {
            let mut transaction = store_b
                .new_transaction(
                    lock_keys![LockKey::object(store_b_id, root_dir_b)],
                    Options {
                        skip_journal_checks: true,
                        reservation: ReservationOptions::Borrowed,
                        ..Default::default()
                    },
                )
                .await
                .expect("new_transaction failed");
            transaction.add(
                store_b_id,
                Mutation::replace_or_insert_object(
                    ObjectKey::extended_attribute(root_dir_b, b"attr_0000_0".to_vec()),
                    ObjectValue::None,
                ),
            );
            transaction.commit().await.expect("commit failed");
        }
        let (b_b_minor, _) = fs.object_manager().tree_borrowed(store_b_id).unwrap();
        assert!(b_b_minor > 0);
        store_b
            .flush_with_reason(FlushReason::Journal(ForceMajor::False))
            .await
            .expect("minor flush failed");
        assert!(store_b.load_store_info().await.unwrap().layers.len() > 1);
        assert_eq!(fs.object_manager().tree_borrowed(store_b_id).unwrap().0, b_b_minor);

        let store_c = root_volume
            .new_volume("store_c", NewChildStoreOptions::default())
            .await
            .expect("new_volume failed");
        let store_c_id = store_c.store_object_id();
        std::mem::drop(store_c);
        let (_, delete_txn) = root_volume
            .acquire_transaction_for_remove_volume("store_c", [], false, Options::default())
            .await
            .expect("acquire_transaction_for_remove_volume failed");
        root_volume
            .delete_volume("store_c", delete_txn, || {})
            .await
            .expect("delete_volume failed");
        assert!(fs.object_manager().tree_borrowed(store_c_id).is_none());

        fs.sync(SyncOptions { flush_device: true, ..Default::default() })
            .await
            .expect("sync failed");
        let expected_map = fs.object_manager().reserved_metadata_space();
        assert!(!expected_map.contains_key(&store_c_id));
        let snapshot = fs.device().snapshot().expect("snapshot failed");
        fs.close().await.expect("close failed");

        let fs2 = FxFilesystem::open(snapshot).await.expect("open failed");
        assert_eq!(fs2.object_manager().reserved_metadata_space(), expected_map);
        fsck(fs2.clone()).await.expect("fsck failed");
        fs2.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_legacy_borrowed_proportional_distribution() {
        let device = DeviceHolder::new(FakeDevice::new(8192, 4096));
        let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
        let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");

        let crypt_a = Arc::new(new_insecure_crypt());
        let store_a = root_volume
            .new_volume(
                "store_a",
                NewChildStoreOptions {
                    options: StoreOptions {
                        crypt: Some(crypt_a.clone()),
                        ..StoreOptions::default()
                    },
                    ..NewChildStoreOptions::default()
                },
            )
            .await
            .expect("new_volume failed");
        let store_a_id = store_a.store_object_id();
        let root_dir_a = store_a.root_directory_object_id();

        let store_b = root_volume
            .new_volume("store_b", NewChildStoreOptions::default())
            .await
            .expect("new_volume failed");
        let store_b_id = store_b.store_object_id();
        let root_dir_b = store_b.root_directory_object_id();

        // Give `store_a` more metadata than `store_b`.
        for i in 0..16 {
            let mut transaction = store_a
                .new_transaction(
                    lock_keys![LockKey::object(store_a_id, root_dir_a)],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            transaction.add(
                store_a_id,
                Mutation::replace_or_insert_object(
                    ObjectKey::extended_attribute(root_dir_a, format!("attr_{i}").into_bytes()),
                    ObjectValue::inline_extended_attribute(vec![0xaa; 1024]),
                ),
            );
            transaction.commit().await.expect("commit failed");
        }
        {
            let mut transaction = store_b
                .new_transaction(
                    lock_keys![LockKey::object(store_b_id, root_dir_b)],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            transaction.add(
                store_b_id,
                Mutation::replace_or_insert_object(
                    ObjectKey::extended_attribute(root_dir_b, b"attr_0".to_vec()),
                    ObjectValue::inline_extended_attribute(vec![0xbb; 1024]),
                ),
            );
            transaction.commit().await.expect("commit failed");
        }

        fs.journal().force_compact().await.expect("force_compact failed");
        fs.journal().stop_compactions().await;

        // Write an additional mutation to `store_a`, lock `store_a`, and flush it while locked so
        // `store_a` has both layer files and a non-empty `encrypted_mutations` file.
        {
            let mut transaction = store_a
                .new_transaction(
                    lock_keys![LockKey::object(store_a_id, root_dir_a)],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            transaction.add(
                store_a_id,
                Mutation::replace_or_insert_object(
                    ObjectKey::extended_attribute(root_dir_a, b"locked_attr".to_vec()),
                    ObjectValue::inline_extended_attribute(vec![0xcc; 1024]),
                ),
            );
            transaction.commit().await.expect("commit failed");
        }
        store_a.lock().await.expect("lock failed");
        store_a.flush().await.expect("locked flush failed");
        fs.journal().write_super_block().await.expect("write_super_block failed");
        fs.journal().write_super_block().await.expect("write_super_block failed");

        // After the super-block, commit:
        // 1) A funded (`Commit`) transaction on `store_b`.
        // 2) A V60 borrowing (`CommitBorrowed`) transaction on `store_b`.
        {
            let mut transaction = store_b
                .new_transaction(
                    lock_keys![LockKey::object(store_b_id, root_dir_b)],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            transaction.add(
                store_b_id,
                Mutation::replace_or_insert_object(
                    ObjectKey::extended_attribute(root_dir_b, b"funded_attr".to_vec()),
                    ObjectValue::inline_extended_attribute(vec![0xdd; 64]),
                ),
            );
            transaction.commit().await.expect("commit failed");
        }
        let offset_before_legacy_borrowed = fs.object_manager().last_end_offset();
        {
            let mut transaction = store_b
                .new_transaction(
                    lock_keys![LockKey::object(store_b_id, root_dir_b)],
                    Options {
                        skip_journal_checks: true,
                        reservation: ReservationOptions::Borrowed,
                        ..Default::default()
                    },
                )
                .await
                .expect("new_transaction failed");
            transaction.add(
                store_b_id,
                Mutation::replace_or_insert_object(
                    ObjectKey::extended_attribute(root_dir_b, b"legacy_borrowed_attr".to_vec()),
                    ObjectValue::None,
                ),
            );
            transaction.commit().await.expect("commit failed");
        }
        let offset_after_legacy_borrowed = fs.object_manager().last_end_offset();

        let (_, req_a) = fs.object_manager().tree_borrowed(store_a_id).unwrap();
        let (_, req_b) = fs.object_manager().tree_borrowed(store_b_id).unwrap();
        assert!(req_a > req_b);

        // Compute `legacy_required` (`max_i(1.5 * L_i) + 4 * J_total + 1_048_576`), where locked
        // `store_a` includes `encrypted_mutations_size * 3`.
        let (_, min_checkpoint) = fs.object_manager().journal_file_offsets();
        let min_offset = min_checkpoint.unwrap().file_offset;
        let journal_usage = offset_after_legacy_borrowed - min_offset;
        let info_a = store_a.load_store_info().await.unwrap();
        let mut store_a_layer_size = 0;
        for &oid in &info_a.layers {
            store_a_layer_size += fs.root_store().get_file_size(oid).await.unwrap();
        }
        assert_ne!(info_a.encrypted_mutations_object_id, INVALID_OBJECT_ID);
        store_a_layer_size +=
            fs.root_store().get_file_size(info_a.encrypted_mutations_object_id).await.unwrap() * 3;
        let max_layer_size = [
            fs.allocator()
                .tree()
                .immutable_layer_set()
                .layers
                .iter()
                .map(|l| l.handle().map(ReadObjectHandle::get_size).unwrap_or(0))
                .sum::<u64>(),
            fs.root_store()
                .tree()
                .immutable_layer_set()
                .layers
                .iter()
                .map(|l| l.handle().map(ReadObjectHandle::get_size).unwrap_or(0))
                .sum::<u64>(),
            store_a_layer_size,
            store_b
                .tree()
                .immutable_layer_set()
                .layers
                .iter()
                .map(|l| l.handle().map(ReadObjectHandle::get_size).unwrap_or(0))
                .sum::<u64>(),
        ]
        .into_iter()
        .max()
        .unwrap();
        assert_eq!(max_layer_size, store_a_layer_size);
        let legacy_required = max_layer_size * 3 / 2 + journal_usage * 4 + 1_048_576;
        let new_required = fs.object_manager().required_reservation();
        assert!(new_required > legacy_required);

        let initial_legacy_borrowed = 1_048_576 / 4;
        let expected_final_legacy_borrowed = initial_legacy_borrowed
            + (offset_after_legacy_borrowed - offset_before_legacy_borrowed) * 4;

        fs.sync(SyncOptions { flush_device: true, ..Default::default() })
            .await
            .expect("sync failed");
        let snapshot_corrupt_ro = fs.device().snapshot().expect("snapshot failed");
        let snapshot_legacy_ro = fs.device().snapshot().expect("snapshot failed");
        let snapshot_legacy = fs.device().snapshot().expect("snapshot failed");
        fs.close().await.expect("close failed");

        let seed_legacy = |borrowed: u64| {
            move |store: &ObjectStore| {
                if store.store_object_id() == store_a_id {
                    store
                        .filesystem()
                        .ensure_local()
                        .object_manager()
                        .init_replay_metadata_reservation(
                            Version { major: 59, minor: 0 },
                            &HashMap::from_iter([(0, borrowed)]),
                        );
                }
            }
        };

        // Read-only mounts reconcile `< V61` reservation state in `on_replay_complete` (and reject
        // corrupt `legacy_borrowed > legacy_required`) without reserving from the allocator.
        let err = FxFilesystemBuilder::new()
            .read_only(true)
            .on_new_store(seed_legacy(legacy_required + 1))
            .open(snapshot_corrupt_ro)
            .await
            .map(|_| ())
            .expect_err("corrupt legacy borrowed succeeded on read-only open");
        assert!(FxfsError::Inconsistent.matches(&err), "{err:?}");

        let expected_reservation = legacy_required - expected_final_legacy_borrowed;
        let fs_ro = FxFilesystemBuilder::new()
            .read_only(true)
            .on_new_store(seed_legacy(expected_final_legacy_borrowed))
            .open(snapshot_legacy_ro)
            .await
            .expect("read-only open failed");
        assert_eq!(
            fs_ro.object_manager().borrowed_metadata_space(),
            new_required - expected_reservation
        );
        let (ro_b_a, ro_r_a) = fs_ro.object_manager().tree_borrowed(store_a_id).unwrap();
        let (ro_b_b, ro_r_b) = fs_ro.object_manager().tree_borrowed(store_b_id).unwrap();
        assert!(ro_b_a > 0 && ro_b_a < ro_r_a);
        assert!(ro_b_b > 0 && ro_b_b < ro_r_b);
        fs_ro.close().await.expect("close failed");

        // Seed `ReplayMetadataReservation::Borrowed` when `store_a` is opened in
        // `on_replay_complete` so reservation reconciliation at the end of `on_replay_complete`
        // runs in `< V61` migration mode with `store_b`'s unflushed borrowing in
        // `journal_checkpoints`.
        let fs2 = FxFilesystemBuilder::new()
            .on_new_store(seed_legacy(expected_final_legacy_borrowed))
            .open(snapshot_legacy)
            .await
            .expect("open failed");

        assert_eq!(fs2.object_manager().metadata_reservation().amount(), expected_reservation);
        assert_eq!(
            fs2.object_manager().borrowed_metadata_space(),
            new_required - expected_reservation
        );
        let (b_a, r_a) = fs2.object_manager().tree_borrowed(store_a_id).unwrap();
        let (b_b, r_b) = fs2.object_manager().tree_borrowed(store_b_id).unwrap();
        assert!(b_a > 0 && b_a < r_a);
        assert!(b_b > 0 && b_b < r_b);
        fsck(fs2.clone()).await.expect("fsck failed");
        fs2.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_edge_cases_shrink_minor_layer_both_checkpoints_and_system_compaction() {
        let device = DeviceHolder::new(FakeDevice::new(16384, 4096));
        let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
        let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");

        let store_a = root_volume
            .new_volume("store_a", NewChildStoreOptions::default())
            .await
            .expect("new_volume failed");
        let store_a_id = store_a.store_object_id();
        let root_dir_a = store_a.root_directory_object_id();

        // Populate `store_a` with > 512 KiB so minor compactions keep its base layer.
        for batch in 0..28 {
            let mut transaction = store_a
                .new_transaction(
                    lock_keys![LockKey::object(store_a_id, root_dir_a)],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            for i in 0..50 {
                let idx = batch * 50 + i;
                transaction.add(
                    store_a_id,
                    Mutation::replace_or_insert_object(
                        ObjectKey::extended_attribute(
                            root_dir_a,
                            format!("base_{idx:04}_{:<200}", idx).into_bytes(),
                        ),
                        ObjectValue::inline_extended_attribute(vec![0x55; 200]),
                    ),
                );
            }
            transaction.commit().await.expect("commit failed");
        }
        store_a
            .flush_with_reason(FlushReason::Journal(ForceMajor::True))
            .await
            .expect("major flush failed");
        populate_store_with_base_layer(&fs.root_store()).await;
        fs.journal().force_compact().await.expect("force_compact failed");
        fs.journal().stop_compactions().await;
        assert_eq!(store_a.load_store_info().await.unwrap().layers.len(), 1);

        // 1) Exercise `Checkpoints::Both(x, y)` merging into `Checkpoints::Old(x + y)` on repeated
        // `BeginFlush`: commit borrowing transaction `x`, then `Mutation::BeginFlush`, then
        // borrowing transaction `y`, and then minor-flush `store_a`.
        {
            let mut transaction = store_a
                .new_transaction(
                    lock_keys![LockKey::object(store_a_id, root_dir_a)],
                    Options {
                        skip_journal_checks: true,
                        reservation: ReservationOptions::Borrowed,
                        ..Default::default()
                    },
                )
                .await
                .expect("new_transaction failed");
            for i in 0..20 {
                transaction.add(
                    store_a_id,
                    Mutation::replace_or_insert_object(
                        ObjectKey::extended_attribute(
                            root_dir_a,
                            format!("minor_attr_{i:02}").into_bytes(),
                        ),
                        ObjectValue::inline_extended_attribute(vec![0xaa; 1024]),
                    ),
                );
            }
            transaction.commit().await.expect("commit failed");

            let mut begin_txn = fs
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
                .expect("new_transaction failed");
            begin_txn.add(store_a_id, Mutation::BeginFlush);
            begin_txn.commit().await.expect("commit failed");

            let mut transaction = store_a
                .new_transaction(
                    lock_keys![LockKey::object(store_a_id, root_dir_a)],
                    Options {
                        skip_journal_checks: true,
                        reservation: ReservationOptions::Borrowed,
                        ..Default::default()
                    },
                )
                .await
                .expect("new_transaction failed");
            for i in 20..40 {
                transaction.add(
                    store_a_id,
                    Mutation::replace_or_insert_object(
                        ObjectKey::extended_attribute(
                            root_dir_a,
                            format!("minor_attr_{i:02}").into_bytes(),
                        ),
                        ObjectValue::inline_extended_attribute(vec![0xaa; 1024]),
                    ),
                );
            }
            transaction.commit().await.expect("commit failed");
        }
        store_a
            .flush_with_reason(FlushReason::Journal(ForceMajor::False))
            .await
            .expect("minor flush failed");
        assert_eq!(store_a.load_store_info().await.unwrap().layers.len(), 2);
        let (layer_borrowed_after_grow, _) = fs.object_manager().tree_borrowed(store_a_id).unwrap();
        assert!(layer_borrowed_after_grow > 0);

        // 2) Exercise pre-super-block partitioning of `B_A` into `tree_borrowed` (flushed layer)
        // and `journal_checkpoints` (unflushed journal): commit an unflushed borrowing transaction,
        // write a super-block without flushing `store_a`, remount, and verify `tree_borrowed`
        // matches before and after a minor flush.
        {
            let mut transaction = store_a
                .new_transaction(
                    lock_keys![LockKey::object(store_a_id, root_dir_a)],
                    Options {
                        skip_journal_checks: true,
                        reservation: ReservationOptions::Borrowed,
                        ..Default::default()
                    },
                )
                .await
                .expect("new_transaction failed");
            transaction.add(
                store_a_id,
                Mutation::replace_or_insert_object(
                    ObjectKey::extended_attribute(root_dir_a, b"unflushed_before_sb".to_vec()),
                    ObjectValue::None,
                ),
            );
            transaction.commit().await.expect("commit failed");
        }
        let (total_b_with_unflushed, _) = fs.object_manager().tree_borrowed(store_a_id).unwrap();
        assert!(total_b_with_unflushed > layer_borrowed_after_grow);
        fs.journal().write_super_block().await.expect("write_super_block failed");
        {
            let snapshot = fs.device().snapshot().expect("snapshot failed");
            let fs_replay = FxFilesystem::open(snapshot).await.expect("open failed");
            assert_eq!(
                fs_replay.object_manager().tree_borrowed(store_a_id).unwrap().0,
                total_b_with_unflushed
            );
            fs_replay.close().await.expect("close failed");
        }

        // 3) Exercise minor compaction shrinking a store's layer size (`new_size < old_size` in
        // `tree_borrowed_for_flush`): replace the 40 large (1024-byte) attributes in Layer 1 with
        // `ObjectValue::None` in a funded transaction and minor-flush `store_a`.
        {
            let mut transaction = store_a
                .new_transaction(
                    lock_keys![LockKey::object(store_a_id, root_dir_a)],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            for i in 0..40 {
                transaction.add(
                    store_a_id,
                    Mutation::replace_or_insert_object(
                        ObjectKey::extended_attribute(
                            root_dir_a,
                            format!("minor_attr_{i:02}").into_bytes(),
                        ),
                        ObjectValue::None,
                    ),
                );
            }
            transaction.commit().await.expect("commit failed");
        }
        let res_before_shrink = fs.object_manager().reservation(store_a_id).unwrap();
        store_a
            .flush_with_reason(FlushReason::Journal(ForceMajor::False))
            .await
            .expect("minor flush failed");
        assert_eq!(store_a.load_store_info().await.unwrap().layers.len(), 2);
        let res_after_shrink = fs.object_manager().reservation(store_a_id).unwrap();
        assert!(res_after_shrink < res_before_shrink);
        let (layer_borrowed_after_shrink, _) =
            fs.object_manager().tree_borrowed(store_a_id).unwrap();
        assert_eq!(
            layer_borrowed_after_shrink,
            layer_borrowed_after_grow.saturating_sub(res_before_shrink - res_after_shrink)
        );

        // 4) Exercise `root_store` minor-layer borrowing, `replay_root_mutations` across a
        // snapshot remount, and forced major compaction when `B_root > headroom_root / 2`,
        // verifying that a global reservation shortfall (`M_total < R_total`) or `root_store`
        // borrowing does not force major compactions on `store_a` (and `M_total < R_total` alone
        // does not force major compaction on `root_store`).
        fs.object_manager().set_tree_borrowed(store_a_id, 0);
        let root_store = fs.root_store();
        let root_id = root_store.store_object_id();
        let root_dir_id = root_store.root_directory_object_id();
        let commit_borrowed_root_xattr = |name: &'static [u8], value: ObjectValue| {
            let root_store = root_store.clone();
            async move {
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
                transaction.add(
                    root_id,
                    Mutation::replace_or_insert_object(
                        ObjectKey::extended_attribute(root_dir_id, name.to_vec()),
                        value,
                    ),
                );
                transaction.commit().await.expect("commit failed");
            }
        };
        root_store
            .flush_with_reason(FlushReason::Journal(ForceMajor::True))
            .await
            .expect("root major flush failed");
        fs.journal().write_super_block().await.expect("write_super_block failed");
        assert_eq!(root_store.load_store_info().await.unwrap().layers.len(), 1);
        commit_borrowed_root_xattr(
            b"root_minor_1",
            ObjectValue::inline_extended_attribute(vec![0xaa; 1024]),
        )
        .await;
        root_store
            .flush_with_reason(FlushReason::Journal(ForceMajor::False))
            .await
            .expect("root minor flush failed");
        assert_eq!(root_store.load_store_info().await.unwrap().layers.len(), 2);
        let (b_root_minor, req_root) = fs.object_manager().tree_borrowed(root_id).unwrap();
        assert!(b_root_minor > 0 && b_root_minor <= req_root / 2);
        commit_borrowed_root_xattr(b"root_minor_2", ObjectValue::None).await;
        let (b_root_with_unflushed, _) = fs.object_manager().tree_borrowed(root_id).unwrap();
        assert!(b_root_with_unflushed > b_root_minor);
        fs.sync(SyncOptions { flush_device: true, ..Default::default() })
            .await
            .expect("sync failed");
        {
            let expected_reserved = fs.object_manager().reserved_metadata_space();
            let snapshot = fs.device().snapshot().expect("snapshot failed");
            let fs_replay = FxFilesystem::open(snapshot).await.expect("open failed");
            assert_eq!(fs_replay.object_manager().reserved_metadata_space(), expected_reserved);
            assert_eq!(
                fs_replay.object_manager().tree_borrowed(root_id).unwrap().0,
                b_root_with_unflushed
            );
            fs_replay.close().await.expect("close failed");
        }
        root_store
            .flush_with_reason(FlushReason::Journal(ForceMajor::False))
            .await
            .expect("root minor flush failed");
        assert_eq!(root_store.load_store_info().await.unwrap().layers.len(), 2);

        // Even with a global shortfall (`M_total < R_total`), a journal flush must leave both
        // `root_store` and `store_a` at 2 layers while `B_root <= headroom_root / 2`.
        let shortfall = fs.object_manager().metadata_reservation().amount() / 2;
        fs.object_manager().metadata_reservation().give_back(shortfall);
        fs.object_manager()
            .flush(FlushReason::Journal(ForceMajor::False))
            .await
            .expect("flush failed");
        assert_eq!(root_store.load_store_info().await.unwrap().layers.len(), 2);
        assert_eq!(store_a.load_store_info().await.unwrap().layers.len(), 2);
        let restored = fs.allocator().reserve(None, shortfall).unwrap();
        restored.move_to(fs.object_manager().metadata_reservation(), shortfall);

        // Conversely, even when `M_total >= R_total`, once `B_root > headroom_root / 2` a journal
        // flush must force `root_store` to major-compact down to 1 layer (resetting `B_root == 0`)
        // without forcing `store_a`.
        let (_, req_root) = fs.object_manager().tree_borrowed(root_id).unwrap();
        fs.object_manager().set_tree_borrowed(root_id, req_root);
        fs.object_manager()
            .flush(FlushReason::Journal(ForceMajor::False))
            .await
            .expect("flush failed");
        assert_eq!(root_store.load_store_info().await.unwrap().layers.len(), 1);
        assert_eq!(fs.object_manager().tree_borrowed(root_id).unwrap().0, 0);
        assert_eq!(
            store_a.load_store_info().await.unwrap().layers.len(),
            2,
            "root_store borrowing must not force major compaction on store_a"
        );
        fsck(fs.clone()).await.expect("fsck failed");
        fs.close().await.expect("close failed");
    }

    // Regression test verifying that compacted journal extents are reclaimed after a remount
    // even when no post-compaction transaction ran `Journal::pre_commit` before unmounting.
    // Without restoring `Inner::zero_offset` on mount, repeated compaction-remount cycles leak
    // compacted extents and eventually exhaust `metadata_reservation`.
    #[fuchsia::test]
    async fn test_zero_offset_preserved_across_remount() {
        let device = DeviceHolder::new(FakeDevice::new(8192, 4096));
        let mut fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
        {
            let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");
            let store = root_volume
                .new_volume("test", NewChildStoreOptions::default())
                .await
                .expect("new_volume failed");
            let store_id = store.store_object_id();
            let dir_id = store.root_directory_object_id();
            let mut transaction = store
                .new_transaction(lock_keys![LockKey::object(store_id, dir_id)], Options::default())
                .await
                .expect("new_transaction failed");
            for i in 0..16 {
                transaction.add(
                    store_id,
                    Mutation::replace_or_insert_object(
                        ObjectKey::extended_attribute(dir_id, format!("attr_{i}").into_bytes()),
                        ObjectValue::inline_extended_attribute(vec![0u8; 1024]),
                    ),
                );
            }
            transaction.commit().await.expect("commit failed");
        }
        fs.journal().force_compact().await.expect("force_compact failed");
        fs.close().await.expect("close failed");

        for cycle in 0..8u8 {
            let device = fs.take_device().await;
            device.reopen(false);
            fs = FxFilesystem::open(device).await.expect("open failed");

            let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");
            let store =
                root_volume.volume("test", StoreOptions::default()).await.expect("volume failed");
            let store_id = store.store_object_id();
            let dir_id = store.root_directory_object_id();

            // Reserve all remaining free disk space so journal chunk allocations must come
            // strictly from `metadata_reservation` (`M_total`).
            let user_reservation = fs.allocator().reserve_with(None, |limit| limit);

            for _ in 0..15 {
                let mut transaction = store
                    .new_transaction(
                        lock_keys![LockKey::object(store_id, dir_id)],
                        Options { reservation: ReservationOptions::Borrowed, ..Default::default() },
                    )
                    .await
                    .expect("new_transaction failed");
                for i in 0..16 {
                    transaction.add(
                        store_id,
                        Mutation::replace_or_insert_object(
                            ObjectKey::extended_attribute(dir_id, format!("attr_{i}").into_bytes()),
                            ObjectValue::inline_extended_attribute(vec![
                                cycle.wrapping_add(1);
                                1024
                            ]),
                        ),
                    );
                }
                transaction.commit().await.expect("borrowed commit failed");
            }

            fs.journal().force_compact().await.expect("force_compact failed");
            std::mem::drop(user_reservation);
            fsck(fs.clone()).await.expect("fsck failed");
            // Close immediately without committing another transaction, leaving `zero_offset`
            // unconsumed until the next mount.
            fs.close().await.expect("close failed");
        }

        let device = fs.take_device().await;
        device.reopen(false);
        fs = FxFilesystem::open(device).await.expect("open failed");
        {
            let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");
            let store =
                root_volume.volume("test", StoreOptions::default()).await.expect("volume failed");
            let store_id = store.store_object_id();
            let dir_id = store.root_directory_object_id();
            let mut transaction = store
                .new_transaction(
                    lock_keys![LockKey::object(store_id, dir_id)],
                    Options { reservation: ReservationOptions::Borrowed, ..Default::default() },
                )
                .await
                .expect("new_transaction failed");
            transaction.add(
                store_id,
                Mutation::replace_or_insert_object(
                    ObjectKey::extended_attribute(dir_id, b"attr_0".to_vec()),
                    ObjectValue::inline_extended_attribute(vec![0xff; 1024]),
                ),
            );
            transaction.commit().await.expect("post-reopen commit failed");
        }
        let journal_handle = ObjectStore::open_object(
            &fs.object_manager().root_parent_store(),
            fs.super_block_header().journal_object_id,
            super::journal_handle_options(),
        )
        .await
        .expect("open journal failed");
        let allocated_size =
            journal_handle.get_properties().await.expect("get_properties failed").allocated_size;
        assert!(
            allocated_size <= 4 * super::CHUNK_SIZE,
            "expected compacted journal extents to be zeroed after remount, got allocated_size={}",
            allocated_size,
        );
        fsck(fs.clone()).await.expect("fsck failed");
        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_locked_store_isolation_and_minor_flush_reservation() {
        let device = DeviceHolder::new(FakeDevice::new(16384, 4096));
        let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
        let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");

        let crypt_a = Arc::new(new_insecure_crypt());
        let store_a = root_volume
            .new_volume(
                "store_a",
                NewChildStoreOptions {
                    options: StoreOptions {
                        crypt: Some(crypt_a.clone()),
                        ..StoreOptions::default()
                    },
                    ..NewChildStoreOptions::default()
                },
            )
            .await
            .expect("new_volume failed");
        let store_a_id = store_a.store_object_id();
        let root_dir_a = store_a.root_directory_object_id();

        let crypt_b = Arc::new(new_insecure_crypt());
        let store_b = root_volume
            .new_volume(
                "store_b",
                NewChildStoreOptions {
                    options: StoreOptions {
                        crypt: Some(crypt_b.clone()),
                        ..StoreOptions::default()
                    },
                    ..NewChildStoreOptions::default()
                },
            )
            .await
            .expect("new_volume failed");
        let store_b_id = store_b.store_object_id();
        let root_dir_b = store_b.root_directory_object_id();

        // Populate both encrypted stores so each has a base layer > 512 KiB.
        for (store, store_id, dir_id) in
            [(&store_a, store_a_id, root_dir_a), (&store_b, store_b_id, root_dir_b)]
        {
            for batch in 0..28 {
                let mut transaction = store
                    .new_transaction(
                        lock_keys![LockKey::object(store_id, dir_id)],
                        Options::default(),
                    )
                    .await
                    .expect("new_transaction failed");
                for i in 0..50 {
                    let idx = batch * 50 + i;
                    transaction.add(
                        store_id,
                        Mutation::replace_or_insert_object(
                            ObjectKey::extended_attribute(
                                dir_id,
                                format!("attr_{idx:04}_{:<200}", idx).into_bytes(),
                            ),
                            ObjectValue::inline_extended_attribute(vec![0x55; 200]),
                        ),
                    );
                }
                transaction.commit().await.expect("commit failed");
            }
        }

        store_a
            .flush_with_reason(FlushReason::Journal(ForceMajor::True))
            .await
            .expect("flush failed");
        store_b
            .flush_with_reason(FlushReason::Journal(ForceMajor::True))
            .await
            .expect("flush failed");
        fs.journal().force_compact().await.expect("force_compact failed");
        fs.journal().stop_compactions().await;

        // Add a 2nd layer to `store_b` via a funded transaction and minor flush.
        {
            let mut transaction = store_b
                .new_transaction(
                    lock_keys![LockKey::object(store_b_id, root_dir_b)],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            transaction.add(
                store_b_id,
                Mutation::replace_or_insert_object(
                    ObjectKey::extended_attribute(root_dir_b, b"extra_1".to_vec()),
                    ObjectValue::inline_extended_attribute(vec![0x77; 200]),
                ),
            );
            transaction.commit().await.expect("commit failed");
            store_b
                .flush_with_reason(FlushReason::Journal(ForceMajor::False))
                .await
                .expect("minor flush failed");
        }
        fs.journal().force_compact().await.expect("force_compact failed");
        assert_eq!(store_a.load_store_info().await.unwrap().layers.len(), 1);
        assert_eq!(store_b.load_store_info().await.unwrap().layers.len(), 2);
        assert_eq!(fs.object_manager().borrowed_metadata_space(), 0);

        // 1) Minor flush reservation retention test:
        // Commit borrowing deletions on `store_a`, perform a minor flush (`ForceMajor::False`),
        // and compact the journal (`reconcile_metadata_reservation`). When `store_a` subsequently
        // performs a major compaction (`ForceMajor::True`) and compacts the journal, `M_total` must
        // be fully restored (`borrowed_metadata_space() == 0`).
        {
            let mut transaction = store_a
                .new_transaction(
                    lock_keys![LockKey::object(store_a_id, root_dir_a)],
                    Options {
                        skip_journal_checks: true,
                        reservation: ReservationOptions::Borrowed,
                        ..Default::default()
                    },
                )
                .await
                .expect("new_transaction failed");
            for i in 0..50 {
                transaction.add(
                    store_a_id,
                    Mutation::replace_or_insert_object(
                        ObjectKey::extended_attribute(
                            root_dir_a,
                            format!("temp_{i:04}_{:<200}", i).into_bytes(),
                        ),
                        ObjectValue::None,
                    ),
                );
            }
            transaction.commit().await.expect("commit failed");
            store_a
                .flush_with_reason(FlushReason::Journal(ForceMajor::False))
                .await
                .expect("minor flush failed");
            assert_eq!(store_a.load_store_info().await.unwrap().layers.len(), 2);
        }
        fs.journal().force_compact().await.expect("force_compact failed");
        store_a
            .flush_with_reason(FlushReason::Journal(ForceMajor::True))
            .await
            .expect("major flush failed");
        fs.journal().force_compact().await.expect("force_compact failed");
        assert_eq!(store_a.load_store_info().await.unwrap().layers.len(), 1);
        assert_eq!(fs.object_manager().tree_borrowed(store_a_id).unwrap().0, 0);
        assert_eq!(
            fs.object_manager().borrowed_metadata_space(),
            0,
            "reconcile_metadata_reservation must not give away M_total during a minor flush"
        );

        // 2) Locked store isolation test:
        // Commit borrowing deletions on `store_a`, flush the first batch as a minor compaction
        // while unlocked, and lock `store_a` while the second batch is still in the journal so that
        // `force_compact` flushes it via `flush_locked()`.
        {
            let mut transaction = store_a
                .new_transaction(
                    lock_keys![LockKey::object(store_a_id, root_dir_a)],
                    Options {
                        skip_journal_checks: true,
                        reservation: ReservationOptions::Borrowed,
                        ..Default::default()
                    },
                )
                .await
                .expect("new_transaction failed");
            for i in 0..50 {
                transaction.add(
                    store_a_id,
                    Mutation::replace_or_insert_object(
                        ObjectKey::extended_attribute(
                            root_dir_a,
                            format!("temp_{i:04}_{:<200}", i).into_bytes(),
                        ),
                        ObjectValue::None,
                    ),
                );
            }
            transaction.commit().await.expect("commit failed");
            store_a
                .flush_with_reason(FlushReason::Journal(ForceMajor::False))
                .await
                .expect("minor flush failed");
            assert_eq!(store_a.load_store_info().await.unwrap().layers.len(), 2);

            let mut transaction = store_a
                .new_transaction(
                    lock_keys![LockKey::object(store_a_id, root_dir_a)],
                    Options {
                        skip_journal_checks: true,
                        reservation: ReservationOptions::Borrowed,
                        ..Default::default()
                    },
                )
                .await
                .expect("new_transaction failed");
            for i in 50..100 {
                transaction.add(
                    store_a_id,
                    Mutation::replace_or_insert_object(
                        ObjectKey::extended_attribute(
                            root_dir_a,
                            format!("temp_{i:04}_{:<200}", i).into_bytes(),
                        ),
                        ObjectValue::None,
                    ),
                );
            }
            transaction.commit().await.expect("commit failed");
        }

        store_a.lock().await.expect("lock failed");
        fs.journal().force_compact().await.expect("force_compact failed");

        let (b_a_locked, req_a_locked) = fs.object_manager().tree_borrowed(store_a_id).unwrap();
        assert!(b_a_locked > 0);
        // Simulate `store_a` having borrowed up to its full `req_A` budget before being locked.
        fs.object_manager().set_tree_borrowed(store_a_id, req_a_locked);

        // While `store_a` is locked with maximal borrowed space, `store_b` (which has 2 layers)
        // must remain completely isolated and not be forced into a major compaction.
        fs.object_manager()
            .flush(FlushReason::Journal(ForceMajor::False))
            .await
            .expect("flush failed");
        assert_eq!(
            store_b.load_store_info().await.unwrap().layers.len(),
            2,
            "Locked store_a must not force major compactions on unlocked store_b"
        );
        assert_eq!(fs.object_manager().tree_borrowed(store_b_id).unwrap().0, 0);

        // Unlock `store_a`: because `B_A >= req_A / 2`, a journal flush must now force a major
        // compaction on `store_a`, purging its transient attributes and resetting `B_A` to 0
        // without touching `store_b`'s 2 layers.
        store_a.unlock(crypt_a).await.expect("unlock failed");
        fs.object_manager()
            .flush(FlushReason::Journal(ForceMajor::False))
            .await
            .expect("flush failed");
        assert_eq!(store_a.load_store_info().await.unwrap().layers.len(), 1);
        assert_eq!(fs.object_manager().tree_borrowed(store_a_id).unwrap().0, 0);
        assert_eq!(store_b.load_store_info().await.unwrap().layers.len(), 2);

        // Compact the journal and verify that all metadata reservation space borrowed by `store_a`
        // during its minor/locked flushes was retained and restored
        // (`borrowed_metadata_space == 0`).
        fs.journal().force_compact().await.expect("force_compact failed");
        assert_eq!(fs.object_manager().borrowed_metadata_space(), 0);

        fsck(fs.clone()).await.expect("fsck failed");
        fs.close().await.expect("close failed");
    }

    #[fuchsia::test(threads = 4)]
    async fn test_commit_races_with_sync_and_write_super_block() {
        use super::JournalOptions;
        use crate::hooks::Hooks;
        use crate::object_store::SetExtendedAttributeMode;
        use fuchsia_sync::Mutex;
        use std::sync::atomic::{AtomicBool, Ordering};

        // Keep all 4 executor worker threads awake throughout both phases so blocking a worker on a
        // synchronous test hook or `writer_mutex` never stalls the executor.
        let _executor_tasks = crate::testing::force_executor_threads_to_run(4).await;

        let reclaim_size = 32_768;
        let device = DeviceHolder::new(FakeDevice::new(65536, 4096));
        let (mut hooks, fs_hooks) = Hooks::new();
        let fs = FxFilesystemBuilder::new()
            .hooks(fs_hooks)
            .journal_options(JournalOptions { reclaim_size, ..Default::default() })
            .format(device)
            .await
            .expect("format failed");

        let (file_0, file_1) = {
            let root_vol = root_volume(fs.clone()).await.expect("root_volume failed");
            let store = root_vol
                .new_volume("test", NewChildStoreOptions::default())
                .await
                .expect("new_volume failed");
            let root_dir = Directory::open(&store, store.root_directory_object_id())
                .await
                .expect("Directory::open failed");
            let mut transaction = store
                .new_transaction(
                    lock_keys![LockKey::object(store.store_object_id(), root_dir.object_id())],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            let f0 = Arc::new(
                root_dir
                    .create_child_file(&mut transaction, "f0")
                    .await
                    .expect("create_child_file failed"),
            );
            let f1 = Arc::new(
                root_dir
                    .create_child_file(&mut transaction, "f1")
                    .await
                    .expect("create_child_file failed"),
            );
            transaction.commit().await.expect("commit failed");
            (f0, f1)
        };

        // Compact initial format/volume/file setup so `journal_bytes` starts near zero (`<<
        // reclaim_size`), pause automatic compactions, and run one warm-up commit to clear
        // post-compaction `zero_offset` state before arming the Phase 1 hook.
        fs.journal().force_compact().await.expect("force_compact failed");
        fs.journal().pause_compactions().await;
        file_1
            .set_extended_attribute(b"init".to_vec(), vec![0u8; 8], SetExtendedAttributeMode::Set)
            .await
            .expect("set_extended_attribute failed");

        // Phase 1: deterministically pause a committing transaction right before
        // `did_commit_transaction` and run `Journal::sync` + `Journal::write_super_block` without
        // wall-clock sleeps. Without `writer_mutex` covering `did_commit_transaction`, `sync` pads
        // `inner.writer` to the next block boundary and `write_super_block` advances
        // `ObjectManager::last_end_offset` to that padded offset before `did_commit_transaction`
        // subtracts `last_end_offset` from `checkpoint_after.file_offset`.
        let (reached_tx, reached_rx) = futures::channel::oneshot::channel::<()>();
        let reached_tx = Mutex::new(Some(reached_tx));
        let (resume_tx, resume_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let resume_tx = Arc::new(Mutex::new(Some(resume_tx)));
        let resume_rx = Mutex::new(resume_rx);
        hooks.set_before_did_commit(move || {
            let first = reached_tx.lock().take();
            if let Some(tx) = first {
                let _ = tx.send(());
                resume_rx.lock().recv().expect("failed to wait for resume");
            }
        });

        let fs_interleave = fs.clone();
        let interleaver_task = fasync::Task::spawn(async move {
            reached_rx.await.expect("commit never reached before_did_commit");
            let resume_from_sync = resume_tx.clone();
            fs_interleave
                .journal()
                .sync(SyncOptions {
                    flush_device: false,
                    precondition: Some(Box::new(|| {
                        if fs_interleave.journal().writer_mutex.try_lock().is_none() {
                            // `writer_mutex` is held by the paused commit (fixed behavior): unblock
                            // the commit right before `sync` blocks on `writer_mutex`.
                            if let Some(tx) = resume_from_sync.lock().take() {
                                tx.send(()).expect("failed to resume commit");
                            }
                        }
                        true
                    })),
                    ..Default::default()
                })
                .await
                .expect("sync failed");
            fs_interleave.journal().write_super_block().await.expect("write_super_block failed");
            if let Some(tx) = resume_tx.lock().take() {
                tx.send(()).expect("failed to resume commit");
            }
        });

        file_0
            .set_extended_attribute(b"attr".to_vec(), vec![0u8; 64], SetExtendedAttributeMode::Set)
            .await
            .expect("set_extended_attribute failed");
        interleaver_task.await;
        drop(hooks);
        assert_eq!(fs.object_manager().last_end_offset() % super::BLOCK_SIZE, 0);

        // Phase 2: resume automatic `reclaim_size` compactions and exercise unhooked multi-threaded
        // contention across exposed `set_extended_attribute`, `fs.sync`, and background compaction.
        // Writing > `2 * reclaim_size` bytes across the two tasks guarantees `check_journal_space`
        // requires at least one automatic background compaction to complete before they finish.
        fs.journal().resume_compactions();
        let generation_before = fs.journal().super_block_header().generation;
        let done = Arc::new(AtomicBool::new(false));

        let fs_sync = fs.clone();
        let done_sync = done.clone();
        let sync_loop = fasync::Task::spawn(async move {
            while !done_sync.load(Ordering::Acquire) {
                fs_sync
                    .sync(SyncOptions { flush_device: true, ..Default::default() })
                    .await
                    .expect("sync failed");
                fasync::yield_now().await;
            }
        });

        let mut writer_tasks = Vec::new();
        for file in [file_0, file_1] {
            writer_tasks.push(fasync::Task::spawn(async move {
                let attr_name = vec![b'x'; 200];
                for i in 0u8..80 {
                    file.set_extended_attribute(
                        attr_name.clone(),
                        vec![i; 256],
                        SetExtendedAttributeMode::Set,
                    )
                    .await
                    .expect("set_extended_attribute failed");
                    fasync::yield_now().await;
                }
            }));
        }
        for task in writer_tasks {
            task.await;
        }
        done.store(true, Ordering::Release);
        sync_loop.await;

        assert!(
            fs.journal().super_block_header().generation > generation_before,
            "reclaim_size should trigger background compaction during Phase 2"
        );

        fs.journal().force_compact().await.expect("force_compact failed");
        let expected_reservation = fs.object_manager().metadata_reservation().amount();
        let expected_borrowed = fs.object_manager().borrowed_metadata_space();
        fsck(fs.clone()).await.expect("fsck failed");
        fs.close().await.expect("close failed");

        // Verify persisted super-block reservation state matches live state across replay.
        let device = fs.take_device().await;
        device.reopen(false);
        let fs = FxFilesystemBuilder::new()
            .journal_options(JournalOptions { reclaim_size, ..Default::default() })
            .open(device)
            .await
            .expect("open failed");
        assert_eq!(fs.object_manager().metadata_reservation().amount(), expected_reservation);
        assert_eq!(fs.object_manager().borrowed_metadata_space(), expected_borrowed);
        fsck(fs.clone()).await.expect("fsck failed");
        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_journal_reserved_space_validation() {
        assert_eq!(super::reserved_space(super::DEFAULT_RECLAIM_SIZE), 1_564_672);
        assert_eq!(super::reserved_space(u64::MAX), u64::MAX);

        for bad_reclaim_size in [0, super::MIN_RECLAIM_SIZE - 1] {
            let device = DeviceHolder::new(FakeDevice::new(8192, 512));
            let err = FxFilesystemBuilder::new()
                .journal_options(super::JournalOptions {
                    reclaim_size: bad_reclaim_size,
                    ..Default::default()
                })
                .format(device)
                .await
                .err()
                .expect("format with small reclaim_size should fail");
            assert!(FxfsError::InvalidArgs.matches(&err), "unexpected error: {err:?}");
        }

        // Physical device block sizes exceeding `journal::BLOCK_SIZE` (4 KiB) must be rejected.
        let oversize_block_device =
            DeviceHolder::new(FakeDevice::new(1024, (super::BLOCK_SIZE.get() * 2) as u32));
        let err = FxFilesystemBuilder::new()
            .format(oversize_block_device)
            .await
            .err()
            .expect("format with >4KiB device block size should fail");
        assert!(FxfsError::NotSupported.matches(&err), "unexpected error: {err:?}");

        // `MIN_RECLAIM_SIZE` succeeds, both superblocks have their lookahead chunk preallocated
        // outside `metadata_reservation`, and initial `create_child_dir("volumes")` borrows at
        // most one `CHUNK_SIZE` lookahead plus one journal block of sub-block padding.
        let device = DeviceHolder::new(FakeDevice::new(8192, 4096));
        let fs = FxFilesystemBuilder::new()
            .journal_options(super::JournalOptions {
                reclaim_size: super::MIN_RECLAIM_SIZE,
                ..Default::default()
            })
            .format(device)
            .await
            .expect("format at MIN_RECLAIM_SIZE failed");
        assert!(
            fs.object_manager().borrowed_metadata_space()
                <= super::CHUNK_SIZE
                    + crate::object_store::object_manager::reserved_space_from_journal_usage(
                        super::BLOCK_SIZE.get(),
                    ),
            "unexpectedly large borrowed_metadata_space: {}",
            fs.object_manager().borrowed_metadata_space(),
        );
        for instance in [SuperBlockInstance::A, SuperBlockInstance::B] {
            let sb = ObjectStore::open_object(
                &fs.root_store(),
                instance.object_id(),
                HandleOptions::default(),
            )
            .await
            .expect("open superblock failed");
            assert_eq!(sb.get_size(), super::MIN_SUPER_BLOCK_SIZE + super::SUPER_BLOCK_CHUNK_SIZE);
        }
        // Exercise multiple journal transactions and a remount at `MIN_RECLAIM_SIZE`.
        for _ in 0..30 {
            let mut transaction = fs
                .root_store()
                .new_transaction(lock_keys![], Options::default())
                .await
                .expect("new_transaction failed");
            ObjectStore::create_object(
                &fs.root_store(),
                &mut transaction,
                HandleOptions::default(),
                None,
            )
            .await
            .expect("create_object failed");
            transaction.commit().await.expect("commit failed");
        }
        fsck(fs.clone()).await.expect("fsck failed");
        fs.close().await.expect("close failed");
        let device = fs.take_device().await;
        device.reopen(false);
        let fs = FxFilesystemBuilder::new()
            .journal_options(super::JournalOptions {
                reclaim_size: super::MIN_RECLAIM_SIZE,
                ..Default::default()
            })
            .open(device)
            .await
            .expect("open at MIN_RECLAIM_SIZE failed");
        fsck(fs.clone()).await.expect("fsck failed");
        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_fragmented_journal_super_block_reservation() {
        let block_size = super::BLOCK_SIZE.get();
        let device = DeviceHolder::new(FakeDevice::new(4096, block_size as u32));
        let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
        let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");
        let store = root_volume
            .new_volume("test", NewChildStoreOptions::default())
            .await
            .expect("new_volume failed");
        let store_id = store.store_object_id();
        let root_dir =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open failed");

        // Pre-create 4 child files and populate the extended attributes using regular reservations
        // so later `Borrowed` overwrites are space-neutral and reference valid objects for `fsck`.
        let mut inflight_ids = Vec::new();
        {
            let mut txn = store
                .new_transaction(
                    lock_keys![LockKey::object(store_id, root_dir.object_id())],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            for slot in 0..super::MAX_IN_FLIGHT_TRANSACTIONS {
                let file = root_dir
                    .create_child_file(&mut txn, &format!("inflight_{slot}"))
                    .await
                    .expect("create inflight file failed");
                inflight_ids.push(file.object_id());
            }
            for i in 0..16 {
                txn.add(
                    store_id,
                    Mutation::replace_or_insert_object(
                        ObjectKey::extended_attribute(
                            root_dir.object_id(),
                            format!("frag_attr_{i:02}").into_bytes(),
                        ),
                        ObjectValue::inline_extended_attribute(vec![0u8; 1024]),
                    ),
                );
            }
            txn.commit().await.expect("commit failed");
        }
        for &obj_id in &inflight_ids {
            let mut txn = store
                .new_transaction(lock_keys![LockKey::object(store_id, obj_id)], Options::default())
                .await
                .expect("new_transaction failed");
            for i in 0..16 {
                txn.add(
                    store_id,
                    Mutation::replace_or_insert_object(
                        ObjectKey::extended_attribute(
                            obj_id,
                            format!("frag_inflight_{i:02}").into_bytes(),
                        ),
                        ObjectValue::inline_extended_attribute(vec![0u8; 1024]),
                    ),
                );
            }
            txn.commit().await.expect("commit failed");
        }

        // Allocate `frag_file` and punch 1024 alternating 4 KiB holes so fragmented 4 KiB blocks
        // exist across `[frag_file]` before consuming contiguous tail space with `plug_file`.
        let frag_file = {
            let mut txn = store
                .new_transaction(
                    lock_keys![LockKey::object(store_id, root_dir.object_id())],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            let file =
                root_dir.create_child_file(&mut txn, "frag_file").await.expect("create failed");
            txn.commit().await.expect("commit failed");
            file
        };
        let frag_blocks = 2048u64;
        let prealloc_chunk = 256 * block_size;
        for chunk_start in (0..frag_blocks * block_size).step_by(prealloc_chunk as usize) {
            let mut txn = store
                .new_transaction(
                    lock_keys![LockKey::object(store_id, frag_file.object_id())],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            let mut range = chunk_start..chunk_start + prealloc_chunk;
            frag_file.preallocate_range(&mut txn, &mut range).await.expect("preallocate failed");
            txn.commit().await.expect("commit failed");
        }
        let hole_count = 1024u64;
        for batch_start in (0..hole_count).step_by(64) {
            let mut txn = store
                .new_transaction(
                    lock_keys![LockKey::object(store_id, frag_file.object_id())],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            for i in batch_start..std::cmp::min(batch_start + 64, hole_count) {
                let offset = i * 2 * block_size;
                frag_file.zero(&mut txn, offset..offset + block_size).await.expect("zero failed");
            }
            txn.commit().await.expect("commit failed");
        }
        drop(frag_file);
        fs.sync(SyncOptions { flush_device: true, ..Default::default() })
            .await
            .expect("sync failed");

        // Allocate `plug_file` in 64 KiB chunks so `BestFit` consumes all contiguous free regions
        // larger than 4 KiB first, leaving single-block 4 KiB holes for metadata allocations.
        let free_user_bytes = fs.allocator().reserve_with(None, |limit| limit).amount();
        let plug_bytes =
            block_size * (free_user_bytes.saturating_sub(64 * block_size) / block_size);
        let plug_file = {
            let mut txn = store
                .new_transaction(
                    lock_keys![LockKey::object(store_id, root_dir.object_id())],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            let file =
                root_dir.create_child_file(&mut txn, "plug_file").await.expect("create failed");
            txn.commit().await.expect("commit failed");
            file
        };
        let plug_chunk = 16 * block_size;
        let mut allocated = 0u64;
        while allocated < plug_bytes {
            let next_end = std::cmp::min(allocated + plug_chunk, plug_bytes);
            let mut txn = store
                .new_transaction(
                    lock_keys![LockKey::object(store_id, plug_file.object_id())],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            let mut range = allocated..next_end;
            plug_file.preallocate_range(&mut txn, &mut range).await.expect("preallocate failed");
            txn.commit().await.expect("commit failed");
            allocated = next_end;
        }
        drop(plug_file);

        fs.journal().force_compact().await.expect("force_compact failed");
        fs.sync(SyncOptions { flush_device: true, ..Default::default() })
            .await
            .expect("sync failed");
        fs.journal().force_compact().await.expect("force_compact failed");
        assert!(
            fs.object_manager().borrowed_metadata_space()
                <= super::reserved_space(super::DEFAULT_RECLAIM_SIZE)
        );

        fs.journal().pause_compactions().await;
        let reservation = fs.allocator().reserve_with(None, |limit| limit);

        // Run three compaction windows with fragmented 4 KiB journal allocations and 4 concurrent
        // in-flight `Borrowed` transactions per window so both superblocks grow beyond one block.
        for window in 0..3u64 {
            for step in 0..30u64 {
                let mut txn = store
                    .new_transaction(
                        lock_keys![LockKey::object(store_id, root_dir.object_id())],
                        Options { reservation: ReservationOptions::Borrowed, ..Default::default() },
                    )
                    .await
                    .expect("new_transaction failed");
                for i in 0..16 {
                    txn.add(
                        store_id,
                        Mutation::replace_or_insert_object(
                            ObjectKey::extended_attribute(
                                root_dir.object_id(),
                                format!("frag_attr_{i:02}").into_bytes(),
                            ),
                            ObjectValue::inline_extended_attribute(vec![
                                (window * 31 + step) as u8;
                                1024
                            ]),
                        ),
                    );
                }
                txn.commit().await.expect("commit failed");
            }

            let mut in_flight = Vec::new();
            for &obj_id in &inflight_ids {
                let mut txn = store
                    .new_transaction(
                        lock_keys![LockKey::object(store_id, obj_id)],
                        Options { reservation: ReservationOptions::Borrowed, ..Default::default() },
                    )
                    .await
                    .expect("new_transaction failed");
                for i in 0..16 {
                    txn.add(
                        store_id,
                        Mutation::replace_or_insert_object(
                            ObjectKey::extended_attribute(
                                obj_id,
                                format!("frag_inflight_{i:02}").into_bytes(),
                            ),
                            ObjectValue::inline_extended_attribute(vec![
                                (window * 31 + 30) as u8;
                                1024
                            ]),
                        ),
                    );
                }
                in_flight.push(txn);
            }
            for txn in in_flight {
                txn.commit().await.expect("in-flight commit failed");
            }

            fs.journal().force_compact().await.expect("force_compact failed");
        }

        for instance in [SuperBlockInstance::A, SuperBlockInstance::B] {
            let sb = ObjectStore::open_object(
                &fs.root_store(),
                instance.object_id(),
                HandleOptions::default(),
            )
            .await
            .expect("open superblock failed");
            assert!(
                sb.get_size() > super::MIN_SUPER_BLOCK_SIZE + super::SUPER_BLOCK_CHUNK_SIZE,
                "expected superblock {:?} to exceed 1 data block under fragmentation, got size {}",
                instance,
                sb.get_size()
            );
        }

        drop(reservation);
        fs.journal().resume_compactions();
        fsck(fs.clone()).await.expect("fsck failed");
        fs.close().await.expect("close failed");
    }

    struct CooldownHarness {
        fs: OpenFxFilesystem,
        handle: DataObjectHandle<ObjectStore>,
        barriers: Arc<AtomicU32>,
        next_barrier_gate: Arc<Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>>,
    }

    impl CooldownHarness {
        async fn open(
            reclaim_size: Option<u64>,
            fail_next_write: Option<Arc<AtomicBool>>,
            supports_barriers: bool,
        ) -> Self {
            let barriers = Arc::new(AtomicU32::new(0));
            let next_barrier_gate = Arc::new(Mutex::new(None));
            let mut inner = FakeDevice::new(16384, 4096);
            inner.set_supports_barriers(supports_barriers);
            if let Some(fail_flag) = fail_next_write {
                inner.set_op_callback(move |op| {
                    if matches!(op, Op::Write) && fail_flag.swap(false, Ordering::SeqCst) {
                        Err(anyhow!("injected write failure"))
                    } else {
                        Ok(())
                    }
                });
            }
            let device = BarrierGateDevice {
                inner,
                barriers: barriers.clone(),
                next_barrier_gate: next_barrier_gate.clone(),
            };
            let mut builder = FxFilesystemBuilder::new();
            if let Some(size) = reclaim_size {
                builder = builder
                    .journal_options(JournalOptions { reclaim_size: size, ..Default::default() });
            }
            let fs = builder
                .barriers_enabled(true)
                .format(DeviceHolder::new(device))
                .await
                .expect("format failed");
            let root_store = fs.root_store();
            let root_dir = Directory::open(&root_store, root_store.root_directory_object_id())
                .await
                .expect("open root_dir failed");
            let mut txn = root_store
                .new_transaction(
                    lock_keys![LockKey::object(root_store.store_object_id(), root_dir.object_id())],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            let handle =
                root_dir.create_child_file(&mut txn, "f").await.expect("create_child_file failed");
            txn.commit().await.expect("commit failed");
            let h = Self { fs, handle, barriers, next_barrier_gate };
            h.settle().await;
            h
        }

        async fn write_data(&self, block_idx: u64, fill: u8) {
            let mut buf = self.handle.allocate_buffer(4096).await;
            buf.fill(fill);
            let mut txn = self.handle.new_transaction().await.expect("new_transaction failed");
            self.handle
                .txn_write(&mut txn, block_idx * 4096, buf.as_ref())
                .await
                .expect("txn_write failed");
            txn.commit().await.expect("commit failed");
        }

        /// Commits > 1 journal block of xattrs, optionally paired with a 4 KiB file data write
        /// (`PRE_BARRIER`).
        async fn write_block(&self, tag: &str, data: Option<(u64, u8)>) {
            let store_id = self.fs.root_store().store_object_id();
            let oid = self.handle.object_id();
            let mut txn = self.handle.new_transaction().await.expect("new_transaction failed");
            let fill = if let Some((block_idx, byte)) = data {
                let mut buf = self.handle.allocate_buffer(4096).await;
                buf.fill(byte);
                self.handle
                    .txn_write(&mut txn, block_idx * 4096, buf.as_ref())
                    .await
                    .expect("txn_write failed");
                byte
            } else {
                0x41
            };
            for j in 0..4 {
                txn.add(
                    store_id,
                    Mutation::replace_or_insert_object(
                        ObjectKey::extended_attribute(oid, format!("{tag}_{j}").into()),
                        ObjectValue::inline_extended_attribute(vec![fill; 1024]),
                    ),
                );
            }
            txn.commit().await.expect("commit failed");
        }

        fn arm_gate(&self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
            let (started_tx, started_rx) = oneshot::channel();
            let (release_tx, release_rx) = oneshot::channel();
            *self.next_barrier_gate.lock() = Some((started_tx, release_rx));
            (started_rx, release_tx)
        }

        fn barriers(&self) -> u32 {
            self.barriers.load(Ordering::SeqCst)
        }

        fn writer_offset(&self) -> u64 {
            self.fs.journal().inner.lock().writer.journal_file_checkpoint().file_offset
        }

        async fn settle(&self) {
            self.fs
                .sync(SyncOptions { flush_device: true, ..Default::default() })
                .await
                .expect("settle sync failed");
            self.barriers.store(0, Ordering::SeqCst);
        }
    }

    #[fuchsia::test]
    async fn test_defer_padding_target_offset_and_pad_to_block() {
        let h = CooldownHarness::open(None, None, false).await;
        {
            let mut inner = h.fs.journal().inner.lock();
            let (cp, padded) = inner.pad_to_block();
            assert!(!padded && super::BLOCK_SIZE.is_aligned(cp.file_offset));
            assert_eq!(inner.pad_block_end, None);
        }

        let (started_rx, release_tx) = h.arm_gate();
        h.write_data(0, 0x11).await;
        h.fs.sync(SyncOptions::default()).await.expect("trigger sync failed");
        started_rx.await.expect("barrier flush did not start");

        let block_start = h.writer_offset();
        let expected_end = block_start + super::BLOCK_SIZE.get();
        for i in 0..8u64 {
            h.write_data(i + 1, u8::try_from(0x20 + i).unwrap()).await;
            h.fs.sync(SyncOptions { defer_padding: true, ..Default::default() }).await.unwrap();
        }
        {
            let mut inner = h.fs.journal().inner.lock();
            let offset = inner.writer.journal_file_checkpoint().file_offset;
            assert!(offset > block_start && offset < expected_end);
            assert_eq!(inner.pad_block_end, Some(expected_end));
            assert!(inner.has_pending_pad());
        }

        h.write_block("fill", None).await;
        {
            let mut inner = h.fs.journal().inner.lock();
            let offset = inner.writer.journal_file_checkpoint().file_offset;
            assert!(offset > expected_end && !super::BLOCK_SIZE.is_aligned(offset));
            assert!(!inner.has_pending_pad() && inner.pad_block_end.is_none());
            let (cp, padded) = inner.pad_to_block();
            assert!(padded && cp.file_offset == offset);
        }

        let _ = release_tx.send(());
        h.fs.sync(SyncOptions { flush_device: true, ..Default::default() }).await.unwrap();
        assert_eq!(h.barriers(), 2);
        h.fs.close().await.expect("close failed");
    }

    #[cfg(target_os = "fuchsia")]
    mod cooldown_tests {
        use super::super::{BLOCK_SIZE, CompactionState, FLUSH_COOLDOWN, MAX_COALESCED_BYTES};
        use super::CooldownHarness;
        use crate::errors::FxfsError;
        use crate::filesystem::{FxFilesystemBuilder, SyncOptions};
        use crate::fsck::{FsckOptions, fsck_with_options};
        use crate::object_handle::ObjectHandle;
        use crate::object_store::{HandleOptions, ObjectStore};
        use fuchsia_async::{self as fasync, MonotonicDuration, TestExecutor};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        impl CooldownHarness {
            async fn open_fake_time(
                reclaim_size: Option<u64>,
                fail_next_write: Option<Arc<AtomicBool>>,
            ) -> (Self, Option<fasync::MonotonicInstant>) {
                TestExecutor::advance_to(fasync::MonotonicInstant::ZERO).await;
                let h = Self::open(reclaim_size, fail_next_write, false).await;
                Self::poll_stalled().await;
                let idle = TestExecutor::next_timer();
                assert!(
                    idle.is_none_or(|t| t > fasync::MonotonicInstant::after(FLUSH_COOLDOWN.into())),
                    "idle flush_task must not arm a cooldown timer: {idle:?}"
                );
                (h, idle)
            }

            fn flushed_offset(&self) -> u64 {
                self.fs.journal().inner.lock().flushed_offset
            }

            async fn poll_stalled() {
                let _ = TestExecutor::poll_until_stalled(std::future::pending::<()>()).await;
            }

            async fn advance(dur: MonotonicDuration) {
                TestExecutor::advance_to(fasync::MonotonicInstant::after(dur)).await;
                Self::poll_stalled().await;
            }
        }

        #[fuchsia::test(allow_stalls = false)]
        async fn test_barrier_coalescing_window() {
            let (h, idle) = CooldownHarness::open_fake_time(None, None).await;
            for step in 0..3u64 {
                h.write_block(&format!("b_{step}"), Some((step, u8::try_from(step + 1).unwrap())))
                    .await;
                CooldownHarness::poll_stalled().await;
                if step == 0 {
                    assert_eq!(
                        TestExecutor::next_timer(),
                        Some(fasync::MonotonicInstant::after(FLUSH_COOLDOWN.into()))
                    );
                }
                if step < 2 {
                    CooldownHarness::advance(MonotonicDuration::from_millis(1)).await;
                }
            }
            CooldownHarness::advance(
                MonotonicDuration::from(FLUSH_COOLDOWN)
                    - MonotonicDuration::from_millis(2)
                    - MonotonicDuration::from_micros(500),
            )
            .await;
            assert_eq!(h.barriers(), 0);
            CooldownHarness::advance(MonotonicDuration::from_micros(500)).await;
            assert_eq!(h.barriers(), 1);
            assert_eq!(TestExecutor::next_timer(), idle);
            h.fs.close().await.expect("close failed");
        }

        #[fuchsia::test(allow_stalls = false)]
        async fn test_post_flush_cooldown_waits_after_flush() {
            let (h, idle) = CooldownHarness::open_fake_time(None, None).await;
            let (started_rx, release_tx) = h.arm_gate();
            h.write_block("post_a", Some((0, 0x51))).await;
            CooldownHarness::advance(FLUSH_COOLDOWN.into()).await;
            started_rx.await.expect("flush 1 did not start");
            assert_eq!(h.barriers(), 1);

            CooldownHarness::advance(MonotonicDuration::from_millis(1)).await;
            h.write_block("post_b", Some((1, 0x52))).await;
            CooldownHarness::advance(MonotonicDuration::from_millis(2)).await;
            let _ = release_tx.send(());
            CooldownHarness::poll_stalled().await;
            assert_eq!(h.barriers(), 1);

            CooldownHarness::advance(
                MonotonicDuration::from(FLUSH_COOLDOWN) - MonotonicDuration::from_micros(500),
            )
            .await;
            assert_eq!(h.barriers(), 1);
            CooldownHarness::advance(MonotonicDuration::from_micros(500)).await;
            assert_eq!(h.barriers(), 2);
            assert_eq!(TestExecutor::next_timer(), idle);
            h.fs.close().await.expect("close failed");
        }

        #[fuchsia::test(allow_stalls = false)]
        async fn test_defer_padding_packs_and_recovers_snapshot() {
            let (h, idle) = CooldownHarness::open_fake_time(None, None).await;
            let journal_start = h.flushed_offset();
            const SYNC_COUNT: u64 = 8;
            const STEP_US: i64 = 300;
            let mut last_target = journal_start;
            for i in 0..SYNC_COUNT {
                h.write_data(i + 4, u8::try_from(0x20 + i).unwrap()).await;
                last_target = h.writer_offset();
                h.fs.sync(SyncOptions { defer_padding: true, ..Default::default() }).await.unwrap();
                CooldownHarness::advance(MonotonicDuration::from_micros(STEP_US)).await;
            }
            assert!(h.flushed_offset() < last_target && h.barriers() == 0);

            CooldownHarness::advance(
                MonotonicDuration::from(FLUSH_COOLDOWN)
                    - MonotonicDuration::from_micros(STEP_US * i64::try_from(SYNC_COUNT).unwrap()),
            )
            .await;
            assert!(h.flushed_offset() >= last_target);
            assert_eq!(h.flushed_offset() - journal_start, BLOCK_SIZE.get());
            assert_eq!(h.barriers(), 1);
            assert_eq!(TestExecutor::next_timer(), idle);

            let snapshot = h.fs.device().snapshot().expect("snapshot failed");
            let recovered =
                FxFilesystemBuilder::new().barriers_enabled(true).open(snapshot).await.unwrap();
            let fsck_opts = FsckOptions { fail_on_warning: true, ..Default::default() };
            fsck_with_options(recovered.clone(), &fsck_opts).await.expect("snapshot fsck failed");
            let obj = ObjectStore::open_object(
                &recovered.root_store(),
                h.handle.object_id(),
                HandleOptions::default(),
            )
            .await
            .unwrap();
            let mut buf = obj.allocate_buffer(4096).await;
            for i in 0..SYNC_COUNT {
                obj.read_aligned((i + 4) * 4096, buf.as_mut()).await.unwrap();
                assert_eq!(buf.to_vec(), vec![u8::try_from(0x20 + i).unwrap(); 4096]);
            }
            recovered.close().await.unwrap();
            h.fs.close().await.unwrap();
        }

        #[fuchsia::test(allow_stalls = false)]
        async fn test_natural_fill_clears_pending_pad() {
            let (h, idle) = CooldownHarness::open_fake_time(None, None).await;
            let b1_end = h.flushed_offset() + BLOCK_SIZE.get();
            h.write_data(0, 0x61).await;
            h.fs.sync(SyncOptions { defer_padding: true, ..Default::default() }).await.unwrap();
            CooldownHarness::advance(MonotonicDuration::from_millis(1)).await;
            h.write_block("natfill", None).await;
            let tail_offset = h.writer_offset();
            assert!(tail_offset > b1_end && !BLOCK_SIZE.is_aligned(tail_offset));

            CooldownHarness::advance(
                MonotonicDuration::from(FLUSH_COOLDOWN) - MonotonicDuration::from_millis(1),
            )
            .await;
            assert_eq!(h.barriers(), 1);
            assert_eq!(h.flushed_offset(), b1_end);
            assert_eq!(h.writer_offset(), tail_offset);
            assert_eq!(TestExecutor::next_timer(), idle);
            h.fs.close().await.unwrap();
        }

        #[fuchsia::test(allow_stalls = false)]
        async fn test_complete_blocks_and_pending_pad_flush_together() {
            let (h, idle) = CooldownHarness::open_fake_time(None, None).await;
            h.write_block("combo", Some((0, 0x71))).await;
            let tail = h.writer_offset();
            h.fs.sync(SyncOptions { defer_padding: true, ..Default::default() }).await.unwrap();
            CooldownHarness::poll_stalled().await;
            assert_eq!(h.barriers(), 0);
            CooldownHarness::advance(FLUSH_COOLDOWN.into()).await;
            assert!(h.flushed_offset() >= tail);
            assert_eq!(h.barriers(), 1);
            assert_eq!(TestExecutor::next_timer(), idle);
            h.fs.close().await.unwrap();
        }

        #[fuchsia::test(allow_stalls = false)]
        async fn test_flush_device_bypasses_cooldown() {
            let (h, idle) = CooldownHarness::open_fake_time(None, None).await;
            h.write_data(0, 0x33).await;
            h.fs.sync(SyncOptions::default()).await.unwrap();
            CooldownHarness::poll_stalled().await;
            let padded_offset = h.writer_offset();
            assert!(h.flushed_offset() < padded_offset);
            h.fs.sync(SyncOptions { flush_device: true, ..Default::default() }).await.unwrap();
            assert!(h.flushed_offset() >= padded_offset);
            assert_eq!(TestExecutor::next_timer(), idle);
            h.fs.close().await.unwrap();
        }

        #[fuchsia::test(allow_stalls = false)]
        async fn test_no_barrier_blocks_bypass_cooldown() {
            let (h, _) = CooldownHarness::open_fake_time(None, None).await;
            let before = h.flushed_offset();
            h.write_block("nobarrier", None).await;
            CooldownHarness::poll_stalled().await;
            assert!(h.flushed_offset() >= before + BLOCK_SIZE.get() && h.barriers() == 0);

            let tail = h.writer_offset();
            h.fs.sync(SyncOptions { defer_padding: true, ..Default::default() }).await.unwrap();
            CooldownHarness::poll_stalled().await;
            assert!(h.flushed_offset() < tail);
            CooldownHarness::advance(FLUSH_COOLDOWN.into()).await;
            assert!(h.flushed_offset() >= tail && h.barriers() == 0);
            h.fs.close().await.unwrap();
        }

        #[fuchsia::test(allow_stalls = false)]
        async fn test_byte_cap_bypasses_cooldown() {
            let (h, _) = CooldownHarness::open_fake_time(None, None).await;
            for step in 0usize.. {
                let fill = u8::try_from((step % 250) + 1).unwrap();
                h.write_block(&format!("cap_{step}"), Some((0, fill))).await;
                let flushable = h.fs.journal().inner.lock().writer.flushable_bytes();
                CooldownHarness::poll_stalled().await;
                if flushable >= MAX_COALESCED_BYTES {
                    let journal_bytes = h.fs.object_manager().last_end_offset()
                        - h.fs
                            .journal()
                            .inner
                            .lock()
                            .super_block_header
                            .journal_checkpoint
                            .file_offset;
                    assert!(journal_bytes <= h.fs.object_manager().journal_reclaim_size());
                    assert_eq!(h.barriers(), 1);
                    break;
                }
                assert_eq!(h.barriers(), 0);
            }
            h.fs.close().await.unwrap();
        }

        #[fuchsia::test(allow_stalls = false)]
        async fn test_running_compaction_bypasses_cooldown() {
            let (h, _) = CooldownHarness::open_fake_time(None, None).await;
            h.fs.journal().inner.lock().compaction_state = CompactionState::Running;
            h.write_block("compact", Some((0, 0x66))).await;
            CooldownHarness::poll_stalled().await;
            h.fs.journal().inner.lock().compaction_state = CompactionState::Idle;
            assert_eq!(h.barriers(), 1);
            h.fs.close().await.unwrap();
        }

        #[fuchsia::test(allow_stalls = false)]
        async fn test_reclaim_pressure_bypasses_cooldown() {
            let (h, _) = CooldownHarness::open_fake_time(Some(16384), None).await;
            h.fs.journal().pause_compactions().await;
            for i in 0..5 {
                h.write_block(&format!("r_{i}"), None).await;
            }
            h.settle().await;
            h.write_block("press", Some((0, 0x77))).await;
            CooldownHarness::poll_stalled().await;
            assert_eq!(h.barriers(), 1);
            h.fs.journal().resume_compactions();
            h.fs.close().await.unwrap();
        }

        #[fuchsia::test(allow_stalls = false)]
        async fn test_compaction_error_with_pending_pad_propagates_on_close() {
            let fail_next_write = Arc::new(AtomicBool::new(false));
            let (h, _) =
                CooldownHarness::open_fake_time(Some(16384), Some(fail_next_write.clone())).await;
            h.fs.journal().pause_compactions().await;
            for i in 0..5 {
                h.write_block(&format!("k_{i}"), None).await;
            }
            h.settle().await;
            h.write_data(0, 0x7a).await;
            h.fs.sync(SyncOptions { defer_padding: true, ..Default::default() }).await.unwrap();
            assert_eq!(h.fs.journal().inner.lock().writer.flushable_bytes(), 0);

            let listener = h.fs.journal().reclaim_event.listen();
            fail_next_write.store(true, Ordering::SeqCst);
            h.fs.journal().resume_compactions();
            listener.await;

            CooldownHarness::advance(
                MonotonicDuration::from(FLUSH_COOLDOWN) + MonotonicDuration::from_millis(1),
            )
            .await;
            let err = h.fs.close().await.expect_err("close must propagate compaction error");
            assert!(FxfsError::JournalFlushError.matches(&err), "unexpected error: {err:?}");
            assert!(
                format!("{err:?}").contains("Compaction error"),
                "expected compaction error: {err:?}"
            );
        }

        #[fuchsia::test(allow_stalls = false)]
        async fn test_native_barriers_skip_barrier_cooldown() {
            TestExecutor::advance_to(fasync::MonotonicInstant::ZERO).await;
            let h = CooldownHarness::open(None, None, true).await;
            let before = h.flushed_offset();
            h.write_block("native", Some((0, 0x42))).await;
            CooldownHarness::poll_stalled().await;
            assert!(h.flushed_offset() >= before + BLOCK_SIZE.get());
            assert_eq!(h.barriers(), 1);

            // Deferred sync padding remains active even when the device has native barriers.
            h.write_data(1, 0x43).await;
            let tail = h.writer_offset();
            h.fs.sync(SyncOptions { defer_padding: true, ..Default::default() }).await.unwrap();
            CooldownHarness::poll_stalled().await;
            assert!(h.flushed_offset() < tail && h.barriers() == 1);
            CooldownHarness::advance(FLUSH_COOLDOWN.into()).await;
            assert!(h.flushed_offset() >= tail && h.barriers() == 2);
            h.fs.close().await.unwrap();
        }
    }

    #[fuchsia::test]
    async fn test_fuzz_journal_oversized_inputs() {
        // Inputs larger than the preallocated journal extent (256 KiB) must not cause the fuzzer
        // harness's `fs.close()` flush to fail.
        super::fuzz_helpers::run_fuzz_journal_bytes(&vec![0u8; 512 * 1024]).await;
        super::fuzz_helpers::run_fuzz_journal(&vec![JournalRecord::Commit; 300_000]).await;

        // Oversized records near the end of the journal extent (both just over a block after
        // checksum injection and exceeding `bincode`'s limit) must be rolled back without pushing
        // `fs.close()` past the preallocated extent.
        let just_over_block =
            JournalRecord::DataChecksums(0, 0..4096, Checksums::fletcher(vec![0; 510]), false);
        let over_bincode_limit =
            JournalRecord::DataChecksums(0, 0..4096, Checksums::fletcher(vec![0; 1024]), false);
        let mut check_writer = super::JournalWriter::new(super::BLOCK_SIZE, 0);
        assert!(check_writer.write_record(&just_over_block).is_err());
        assert!(check_writer.write_record(&over_bincode_limit).is_err());
        assert_eq!(check_writer.journal_file_checkpoint().file_offset, 0);

        let mut records = Vec::new();
        for _ in 0..260 {
            records.extend(std::iter::repeat_n(JournalRecord::Commit, 1020));
            records.push(just_over_block.clone());
            records.push(over_bincode_limit.clone());
        }
        super::fuzz_helpers::run_fuzz_journal(&records).await;
    }

    #[fuchsia::test]
    async fn test_delete_volume_rejects_system_objects() {
        let device = DeviceHolder::new(FakeDevice::new(8192, TEST_DEVICE_BLOCK_SIZE));
        let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
        let objects = fs.object_manager();
        let invalid_ids = [
            INVALID_OBJECT_ID,
            objects.root_parent_store_object_id(),
            objects.root_store_object_id(),
            objects.allocator().object_id(),
        ];
        // Also verify `ObjectManager::apply_mutation` directly enforces the invariant.
        let context =
            ApplyContext { mode: ApplyMode::Replay, checkpoint: JournalCheckpoint::default() };
        for object_id in invalid_ids {
            let err = objects
                .apply_mutation(object_id, Mutation::DeleteVolume, &context, AssocObj::None)
                .expect_err("expected ObjectManager::apply_mutation to reject DeleteVolume");
            assert!(FxfsError::Inconsistent.matches(&err), "unexpected error: {err:?}");
        }
        let _ = objects.root_parent_store();
        let _ = objects.root_store();
        fs.close().await.expect("close failed");

        // Verify journal replay rejects `DeleteVolume` for each invalid/system object ID.
        for object_id in invalid_ids {
            let device = DeviceHolder::new(FakeDevice::new(8192, TEST_DEVICE_BLOCK_SIZE));
            let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
            {
                let mut inner = fs.journal().inner.lock();
                inner
                    .writer
                    .write_record(&JournalRecord::Mutation {
                        object_id,
                        mutation: Mutation::DeleteVolume,
                    })
                    .unwrap();
                inner.writer.write_record(&JournalRecord::Commit).unwrap();
            }
            fs.close().await.expect("close failed");
            let device = fs.take_device().await;
            device.reopen(false);

            let err = FxFilesystem::open(device)
                .await
                .err()
                .expect("expected DeleteVolume on system object to fail replay");
            assert!(
                FxfsError::Inconsistent.matches(&err),
                "unexpected error for object_id {object_id}: {err:?}"
            );
        }
    }

    #[fuchsia::test]
    async fn test_fuzz_superblock_modes() {
        use super::fuzz_helpers::superblock;
        // Empty input, raw superblock mutation, magic-preserved + Fletcher64-patched mutation,
        // and base-image metadata block overlay mutation must all run cleanly without panicking.
        superblock::run(&[]).await;
        superblock::run(&[0x00, 1, 2, 3, 4]).await;
        let mut patched = vec![superblock::FLAG_PRESERVE_MAGIC | superblock::FLAG_FIX_CHECKSUM];
        patched.extend_from_slice(&[0x55u8; 256]);
        superblock::run(&patched).await;
        let mut overlay = vec![superblock::FLAG_OVERLAY_MODE | superblock::FLAG_FIX_CHECKSUM];
        overlay.extend_from_slice(&[0, 16, 0, 8, 0xaa, 0xbb, 0xcc, 0xdd, 1, 2, 3, 4]);
        superblock::run(&overlay).await;
    }

    #[fuchsia::test]
    async fn test_replay_rejects_invalid_journal_extents_and_checkpoints() {
        async fn open_with_crafted_superblock(
            header: SuperBlockHeader,
            items: Vec<ObjectItem>,
        ) -> anyhow::Error {
            let device = DeviceHolder::new(FakeDevice::new(8192, TEST_DEVICE_BLOCK_SIZE));
            for instance in [SuperBlockInstance::A, SuperBlockInstance::B] {
                let mut writer = JournalWriter::new(BLOCK_SIZE, 0);
                writer.write_all(SUPER_BLOCK_MAGIC).unwrap();
                header.serialize_with_version(&mut writer).unwrap();
                for item in &items {
                    SuperBlockRecord::ObjectItem(item.clone()).serialize_into(&mut writer).unwrap();
                }
                SuperBlockRecord::End.serialize_into(&mut writer).unwrap();
                writer.pad_to_block().unwrap();
                let mut buf = device.allocate_buffer(writer.flushable_bytes()).await;
                writer.take_flushable(buf.as_mut());
                device.write(instance.first_extent().start, buf.as_ref()).await.unwrap();
            }
            FxFilesystem::open(device).await.err().expect("expected replay to fail")
        }

        const ROOT_PARENT_ID: u64 = 3;
        const GRAVEYARD_ID: u64 = 4;
        const ROOT_STORE_ID: u64 = 5;
        const ALLOCATOR_ID: u64 = 6;
        const JOURNAL_ID: u64 = 7;

        let make_header = |checkpoint_offset: u64, super_block_offset: u64| {
            let mut header = SuperBlockHeader::new(
                1,
                ROOT_PARENT_ID,
                GRAVEYARD_ID,
                ROOT_STORE_ID,
                ALLOCATOR_ID,
                JOURNAL_ID,
                JournalCheckpoint {
                    file_offset: checkpoint_offset,
                    version: LATEST_VERSION,
                    ..Default::default()
                },
                LATEST_VERSION,
            );
            header.super_block_journal_file_offset = super_block_offset;
            header
        };

        // 1. Checkpoint precedes the first journal extent (regression test for b/599541506).
        let err = open_with_crafted_superblock(
            make_header(0, 0),
            vec![ObjectItem::new(
                ObjectKey::extent(JOURNAL_ID, AttributeId::DATA, 131_072..262_144),
                ObjectValue::Extent(ExtentValue::new_raw(131_072, 0)),
            )],
        )
        .await;
        assert!(FxfsError::Inconsistent.matches(&err), "unexpected error: {err:?}");

        // 2. Journal has no extent at checkpoint, and seek lands on a higher object's extent.
        let err = open_with_crafted_superblock(
            make_header(0, 0),
            vec![ObjectItem::new(
                ObjectKey::extent(JOURNAL_ID + 1, AttributeId::DATA, 131_072..262_144),
                ObjectValue::Extent(ExtentValue::new_raw(131_072, 0)),
            )],
        )
        .await;
        assert!(FxfsError::Inconsistent.matches(&err), "unexpected error: {err:?}");

        // 3. Journal extent covering checkpoint is deleted (`ExtentValue::None`).
        let err = open_with_crafted_superblock(
            make_header(0, 0),
            vec![ObjectItem::new(
                ObjectKey::extent(JOURNAL_ID, AttributeId::DATA, 0..4096),
                ObjectValue::Extent(ExtentValue::None),
            )],
        )
        .await;
        assert!(FxfsError::Inconsistent.matches(&err), "unexpected error: {err:?}");

        // 4. Journal extent is aligned to 512B (MIN_BLOCK_SIZE) but not BLOCK_SIZE (4096B).
        let err = open_with_crafted_superblock(
            make_header(4096, 4096),
            vec![ObjectItem::new(
                ObjectKey::extent(JOURNAL_ID, AttributeId::DATA, 512..4608),
                ObjectValue::Extent(ExtentValue::new_raw(0, 0)),
            )],
        )
        .await;
        assert!(FxfsError::Inconsistent.matches(&err), "unexpected error: {err:?}");

        // 5. Journal extent `device_offset + length` overflows u64.
        let err = open_with_crafted_superblock(
            make_header(0, 0),
            vec![ObjectItem::new(
                ObjectKey::extent(JOURNAL_ID, AttributeId::DATA, 0..4096),
                ObjectValue::Extent(ExtentValue::new_raw(u64::MAX, 0)),
            )],
        )
        .await;
        assert!(FxfsError::Inconsistent.matches(&err), "unexpected error: {err:?}");

        // 6. Mid-block checkpoint with an unreadable first block must fail cleanly instead of
        // panicking when skipping to end of block. Use a non-zero seed checksum because
        // `fletcher64(&[0; 4088], 0) == 0` would validate against the zero-initialized FakeDevice.
        let mut mid_block_header = make_header(100, 100);
        mid_block_header.journal_checkpoint.checksum = 1;
        let err = open_with_crafted_superblock(
            mid_block_header,
            vec![ObjectItem::new(
                ObjectKey::extent(JOURNAL_ID, AttributeId::DATA, 0..4096),
                ObjectValue::Extent(ExtentValue::new_raw(131_072, 0)),
            )],
        )
        .await;
        assert!(FxfsError::Inconsistent.matches(&err), "unexpected error: {err:?}");
        assert!(
            format!("{err:?}").contains("Checksum mismatch on partial journal checkpoint block"),
            "unexpected error: {err:?}"
        );

        // 7. `super_block_journal_file_offset < journal_checkpoint.file_offset` must fail cleanly.
        let err = open_with_crafted_superblock(
            make_header(4096, 0),
            vec![ObjectItem::new(
                ObjectKey::extent(JOURNAL_ID, AttributeId::DATA, 0..8192),
                ObjectValue::Extent(ExtentValue::new_raw(131_072, 0)),
            )],
        )
        .await;
        assert!(FxfsError::Inconsistent.matches(&err), "unexpected error: {err:?}");

        // 8. Replayed journal mutation extending the journal with an overflowing device_offset
        // must fail cleanly with FxfsError::Inconsistent.
        let device = DeviceHolder::new(FakeDevice::new(8192, TEST_DEVICE_BLOCK_SIZE));
        let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
        let root_parent_id = fs.object_manager().root_parent_store_object_id();
        let journal_handle = fs.journal().handle.get().unwrap();
        let journal_id = journal_handle.object_id();
        let journal_end = journal_handle.get_size();
        {
            let mut inner = fs.journal().inner.lock();
            inner
                .writer
                .write_record(&JournalRecord::Mutation {
                    object_id: root_parent_id,
                    mutation: Mutation::merge_object(
                        ObjectKey::extent(
                            journal_id,
                            AttributeId::DATA,
                            journal_end..journal_end + BLOCK_SIZE.get(),
                        ),
                        ObjectValue::Extent(ExtentValue::new_raw(u64::MAX, 0)),
                    ),
                })
                .unwrap();
            inner.writer.write_record(&JournalRecord::Commit).unwrap();
        }
        fs.close().await.expect("close failed");
        let device = fs.take_device().await;
        device.reopen(false);
        let err = FxFilesystem::open(device)
            .await
            .err()
            .expect("expected overflowing journal extent mutation to fail replay");
        assert!(FxfsError::Inconsistent.matches(&err), "unexpected error: {err:?}");
    }
}

#[cfg(any(
    test,
    fuzz_target = "fuzz_journal_bytes",
    fuzz_target = "fuzz_journal",
    fuzz_target = "fuzz_superblock"
))]
mod fuzz_helpers {
    #[cfg(any(test, fuzz_target = "fuzz_journal_bytes", fuzz_target = "fuzz_superblock"))]
    use super::Checksum;
    use super::FxFilesystem;
    #[cfg(any(test, fuzz_target = "fuzz_journal_bytes", fuzz_target = "fuzz_journal"))]
    use super::{
        BLOCK_SIZE, JournalCheckpoint, JournalRecord, JournalWriter, ReadObjectHandle, Versioned,
    };
    #[cfg(any(test, fuzz_target = "fuzz_journal_bytes", fuzz_target = "fuzz_journal"))]
    use crate::object_store::data_object_handle::FileExtent;
    use anyhow::{Error, anyhow, ensure};
    use async_trait::async_trait;
    use fuchsia_sync::Mutex;
    use rustc_hash::FxHashMap as HashMap;
    #[cfg(any(test, fuzz_target = "fuzz_journal_bytes"))]
    use std::io::Write;
    use std::ops::Range;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{LazyLock, OnceLock};
    use storage_device::buffer::{BufferFuture, BufferRef, MutableBufferRef};
    use storage_device::buffer_allocator::{BufferAllocator, BufferSource};
    use storage_device::fake_device::FakeDevice;
    use storage_device::{Device, DeviceHolder, ReadOptions, WriteOptions};
    use storage_units::BlockSize;

    const DEVICE_BLOCK_SIZE: u32 = 512;
    const DEVICE_BLOCK_COUNT: u64 = 32768;
    const PAGE_SIZE: usize = 4096;
    const TRANSFER_HEAP_SIZE: usize = 64 * 1024 * 1024;

    static BUFFER_ALLOCATOR: LazyLock<BufferAllocator> = LazyLock::new(|| {
        BufferAllocator::new(
            BlockSize::new(DEVICE_BLOCK_SIZE as u64).unwrap(),
            BufferSource::new(TRANSFER_HEAP_SIZE),
        )
    });

    struct BaseJournalImage {
        blocks: HashMap<u64, Box<[u8; PAGE_SIZE]>>,
        #[cfg(any(test, fuzz_target = "fuzz_superblock"))]
        sorted_pages: Vec<u64>,
        #[cfg(any(test, fuzz_target = "fuzz_journal_bytes", fuzz_target = "fuzz_journal"))]
        journal_extents: Vec<FileExtent>,
        #[cfg(any(test, fuzz_target = "fuzz_journal_bytes", fuzz_target = "fuzz_journal"))]
        journal_max_offset: u64,
        #[cfg(any(test, fuzz_target = "fuzz_journal_bytes", fuzz_target = "fuzz_journal"))]
        checkpoint: JournalCheckpoint,
    }

    #[cfg(any(test, fuzz_target = "fuzz_journal_bytes", fuzz_target = "fuzz_journal"))]
    impl BaseJournalImage {
        fn map_journal_offset(&self, file_offset: u64) -> Option<u64> {
            for extent in &self.journal_extents {
                let device_range = extent.device_range();
                let logical_offset = extent.logical_offset();
                let len = device_range.end - device_range.start;
                if file_offset >= logical_offset && file_offset < logical_offset + len {
                    return Some(device_range.start + (file_offset - logical_offset));
                }
            }
            None
        }
    }

    #[cfg(any(test, fuzz_target = "fuzz_journal_bytes", fuzz_target = "fuzz_journal"))]
    static BASE_IMAGE: OnceLock<BaseJournalImage> = OnceLock::new();

    async fn build_base_image(compact: bool) -> BaseJournalImage {
        let device = DeviceHolder::new(FakeDevice::new(DEVICE_BLOCK_COUNT, DEVICE_BLOCK_SIZE));
        let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
        if compact {
            fs.journal().force_compact().await.expect("force_compact failed");
        }
        #[cfg(any(test, fuzz_target = "fuzz_journal_bytes", fuzz_target = "fuzz_journal"))]
        let (journal_max_offset, journal_extents) = {
            let journal_handle = fs.journal().handle.get().unwrap();
            (
                journal_handle.get_size(),
                journal_handle.device_extents().await.expect("device_extents failed"),
            )
        };
        fs.close().await.expect("close failed");
        #[cfg(any(test, fuzz_target = "fuzz_journal_bytes", fuzz_target = "fuzz_journal"))]
        let checkpoint = {
            let checkpoint = fs.journal().inner.lock().writer.journal_file_checkpoint();
            assert!(BLOCK_SIZE.is_aligned(checkpoint.file_offset));
            checkpoint
        };

        let device = fs.take_device().await;
        device.reopen(false);
        let mut blocks = HashMap::default();
        let mut buf = device.allocate_buffer(PAGE_SIZE).await;
        let mut raw = [0u8; PAGE_SIZE];
        let total_pages = (DEVICE_BLOCK_COUNT * DEVICE_BLOCK_SIZE as u64) / PAGE_SIZE as u64;
        for page in 0..total_pages {
            device.read(page * PAGE_SIZE as u64, buf.as_mut()).await.expect("base read failed");
            buf.copy_to_slice(&mut raw);
            if raw.iter().any(|&b| b != 0) {
                blocks.insert(page, Box::new(raw));
            }
        }
        #[cfg(any(test, fuzz_target = "fuzz_superblock"))]
        let sorted_pages = {
            let mut pages: Vec<u64> = blocks.keys().copied().collect();
            pages.sort_unstable();
            pages
        };

        BaseJournalImage {
            blocks,
            #[cfg(any(test, fuzz_target = "fuzz_superblock"))]
            sorted_pages,
            #[cfg(any(test, fuzz_target = "fuzz_journal_bytes", fuzz_target = "fuzz_journal"))]
            journal_extents,
            #[cfg(any(test, fuzz_target = "fuzz_journal_bytes", fuzz_target = "fuzz_journal"))]
            journal_max_offset,
            #[cfg(any(test, fuzz_target = "fuzz_journal_bytes", fuzz_target = "fuzz_journal"))]
            checkpoint,
        }
    }

    #[cfg(any(test, fuzz_target = "fuzz_journal_bytes", fuzz_target = "fuzz_journal"))]
    async fn base_image() -> &'static BaseJournalImage {
        if let Some(base) = BASE_IMAGE.get() {
            return base;
        }
        let built = build_base_image(false).await;
        BASE_IMAGE.get_or_init(|| built)
    }

    struct FuzzDevice {
        base: &'static BaseJournalImage,
        dirty: Mutex<HashMap<u64, Box<[u8; PAGE_SIZE]>>>,
        closed: AtomicBool,
        read_only: AtomicBool,
    }

    impl FuzzDevice {
        fn new(base: &'static BaseJournalImage, dirty: HashMap<u64, Box<[u8; PAGE_SIZE]>>) -> Self {
            Self {
                base,
                dirty: Mutex::new(dirty),
                closed: AtomicBool::new(false),
                read_only: AtomicBool::new(false),
            }
        }
    }

    #[async_trait]
    impl Device for FuzzDevice {
        fn allocate_buffer(&self, size: usize) -> BufferFuture<'_> {
            assert!(!self.closed.load(Ordering::Relaxed));
            BUFFER_ALLOCATOR.allocate_buffer(size)
        }

        fn block_size(&self) -> u32 {
            DEVICE_BLOCK_SIZE
        }

        fn block_count(&self) -> u64 {
            DEVICE_BLOCK_COUNT
        }

        async fn read_with_opts(
            &self,
            offset: u64,
            mut buffer: MutableBufferRef<'_>,
            _read_opts: ReadOptions,
        ) -> Result<(), Error> {
            ensure!(!self.closed.load(Ordering::Relaxed), "Device is closed");
            assert_eq!(offset % DEVICE_BLOCK_SIZE as u64, 0, "Unaligned read offset {offset}");
            let total_len = buffer.len();
            assert_eq!(
                total_len % DEVICE_BLOCK_SIZE as usize,
                0,
                "Unaligned read length {total_len}"
            );
            let end =
                offset.checked_add(total_len as u64).ok_or_else(|| anyhow!("offset overflow"))?;
            let dev_size = self.size();
            ensure!(end <= dev_size, "Read out of bounds ({end} > {dev_size})");

            static ZERO_PAGE: [u8; PAGE_SIZE] = [0u8; PAGE_SIZE];
            let dirty = self.dirty.lock();
            let mut written = 0;
            while written < total_len {
                let cur = offset + written as u64;
                let page = cur / PAGE_SIZE as u64;
                let page_off = (cur % PAGE_SIZE as u64) as usize;
                let len = (total_len - written).min(PAGE_SIZE - page_off);
                let src = dirty
                    .get(&page)
                    .or_else(|| self.base.blocks.get(&page))
                    .map_or(&ZERO_PAGE[..], |b| &b[..]);
                buffer
                    .reborrow()
                    .subslice_mut(written..written + len)
                    .copy_from_slice(&src[page_off..page_off + len]);
                written += len;
            }
            Ok(())
        }

        async fn write_with_opts(
            &self,
            offset: u64,
            buffer: BufferRef<'_>,
            _write_opts: WriteOptions,
        ) -> Result<(), Error> {
            ensure!(!self.closed.load(Ordering::Relaxed), "Device is closed");
            ensure!(!self.read_only.load(Ordering::Relaxed), "Device is read-only");
            assert_eq!(offset % DEVICE_BLOCK_SIZE as u64, 0, "Unaligned write offset {offset}");
            let total_len = buffer.len();
            assert_eq!(
                total_len % DEVICE_BLOCK_SIZE as usize,
                0,
                "Unaligned write length {total_len}"
            );
            let end =
                offset.checked_add(total_len as u64).ok_or_else(|| anyhow!("offset overflow"))?;
            let dev_size = self.size();
            ensure!(end <= dev_size, "Write out of bounds ({end} > {dev_size})");

            let mut dirty = self.dirty.lock();
            let mut written = 0;
            while written < total_len {
                let cur = offset + written as u64;
                let page = cur / PAGE_SIZE as u64;
                let page_off = (cur % PAGE_SIZE as u64) as usize;
                let len = (total_len - written).min(PAGE_SIZE - page_off);
                let entry = dirty.entry(page).or_insert_with(|| {
                    self.base
                        .blocks
                        .get(&page)
                        .cloned()
                        .unwrap_or_else(|| Box::new([0u8; PAGE_SIZE]))
                });
                buffer
                    .subslice(written..written + len)
                    .copy_to_slice(&mut entry[page_off..page_off + len]);
                written += len;
            }
            Ok(())
        }

        async fn trim(&self, _range: Range<u64>) -> Result<(), Error> {
            ensure!(!self.closed.load(Ordering::Relaxed), "Device is closed");
            Ok(())
        }

        async fn close(&self) -> Result<(), Error> {
            self.closed.store(true, Ordering::Relaxed);
            Ok(())
        }

        async fn flush(&self) -> Result<(), Error> {
            ensure!(!self.closed.load(Ordering::Relaxed), "Device is closed");
            Ok(())
        }

        fn reopen(&self, read_only: bool) {
            self.closed.store(false, Ordering::Relaxed);
            self.read_only.store(read_only, Ordering::Relaxed);
        }

        fn is_read_only(&self) -> bool {
            self.read_only.load(Ordering::Relaxed)
        }

        fn supports_trim(&self) -> bool {
            false
        }
    }

    #[cfg(any(test, fuzz_target = "fuzz_journal_bytes", fuzz_target = "fuzz_journal"))]
    async fn run_fuzz_journal_with(write_journal: impl FnOnce(&mut JournalWriter, u64)) {
        let base = base_image().await;
        let mut writer = JournalWriter::new(BLOCK_SIZE, 0);
        writer.seek(base.checkpoint.clone());
        write_journal(&mut writer, base.journal_max_offset);
        if !BLOCK_SIZE.is_aligned(writer.journal_file_checkpoint().file_offset) {
            // Whenever `file_offset` is not block-aligned, at least one payload byte remains
            // before the 8-byte block checksum trailer, so `EndBlock` (1 byte) + `pad_to_block()`
            // stay inside the current block and within `journal_max_offset`.
            JournalRecord::EndBlock.serialize_into(&mut writer).expect("serialize EndBlock failed");
            writer.pad_to_block().expect("pad_to_block failed");
        }

        let mut dirty = HashMap::default();
        let flushable = writer.flushable_bytes();
        if flushable > 0 {
            let mut buf = BUFFER_ALLOCATOR.allocate_buffer(flushable).await;
            let start_offset = writer.take_flushable(buf.as_mut());
            for i in 0..(flushable / PAGE_SIZE) {
                let file_offset = start_offset + (i * PAGE_SIZE) as u64;
                let device_offset = base
                    .map_journal_offset(file_offset)
                    .expect("journal offset within preallocated extent");
                assert_eq!(device_offset % PAGE_SIZE as u64, 0);
                let mut page = Box::new([0u8; PAGE_SIZE]);
                buf.subslice(i * PAGE_SIZE..(i + 1) * PAGE_SIZE).copy_to_slice(page.as_mut());
                dirty.insert(device_offset / PAGE_SIZE as u64, page);
            }
        }

        let device = DeviceHolder::new(FuzzDevice::new(base, dirty));
        if let Ok(fs) = FxFilesystem::open(device).await {
            // `close()` can fail if there were objects to be tombstoned. If the said object is
            // corrupted, there will be an error when we compact the journal.
            let _ = fs.close().await;
        }
    }

    #[cfg(any(test, fuzz_target = "fuzz_journal_bytes"))]
    pub(super) async fn run_fuzz_journal_bytes(input: &[u8]) {
        run_fuzz_journal_with(|writer, max_offset| {
            // Writing directly to `writer` bypasses `Journal::pre_commit()`, which normally
            // extends the journal when approaching the end of its preallocated extent.  Cap the
            // payload so `writer` (including per-block checksums and `pad_to_block()` on close)
            // stays within the preallocated extent.
            let block_size = BLOCK_SIZE.get();
            let payload_per_block = block_size - std::mem::size_of::<Checksum>() as u64;
            let offset = writer.journal_file_checkpoint().file_offset;
            let remaining_in_block = if offset >= max_offset || offset % block_size == 0 {
                0
            } else {
                payload_per_block.saturating_sub(offset % block_size)
            };
            let full_blocks = BLOCK_SIZE
                .align_up(offset)
                .map_or(0, |aligned| max_offset.saturating_sub(aligned) / block_size);
            let max_bytes = (remaining_in_block + full_blocks * payload_per_block) as usize;
            let len = input.len().min(max_bytes);
            writer.write_all(&input[..len]).expect("write failed");
        })
        .await;
    }

    #[cfg(any(test, fuzz_target = "fuzz_journal"))]
    pub(super) async fn run_fuzz_journal(input: &[JournalRecord]) {
        run_fuzz_journal_with(|writer, max_offset| {
            for record in input {
                // Writing directly to `writer` bypasses `Journal::pre_commit()`.  `write_record()`
                // rejects and rolls back any record larger than `BLOCK_SIZE` (including per-block
                // checksums), and `pad_to_block()` on close pads up to the next block boundary, so
                // stopping when fewer than `BLOCK_SIZE` bytes remain keeps `writer` within
                // `max_offset`.
                if writer.journal_file_checkpoint().file_offset + BLOCK_SIZE.get() > max_offset {
                    break;
                }
                let _ = writer.write_record(record);
            }
        })
        .await;
    }

    #[cfg(any(test, fuzz_target = "fuzz_superblock"))]
    pub mod superblock {
        use super::{
            BaseJournalImage, Checksum, DeviceHolder, FuzzDevice, FxFilesystem, HashMap, OnceLock,
            PAGE_SIZE, build_base_image,
        };
        use crate::checksum::fletcher64;
        use crate::fsck::fsck;
        use crate::object_store::journal::super_block::{SUPER_BLOCK_MAGIC, SuperBlockInstance};

        pub const FLAG_OVERLAY_MODE: u8 = 0x01;
        pub const FLAG_PRESERVE_MAGIC: u8 = 0x10;
        pub const FLAG_FIX_CHECKSUM: u8 = 0x20;

        static COMPACTED_BASE_IMAGE: OnceLock<BaseJournalImage> = OnceLock::new();

        async fn compacted_base_image() -> &'static BaseJournalImage {
            if let Some(base) = COMPACTED_BASE_IMAGE.get() {
                return base;
            }
            let built = build_base_image(true).await;
            COMPACTED_BASE_IMAGE.get_or_init(|| built)
        }

        pub async fn run(input: &[u8]) {
            const FLAG_TARGET_SHIFT: u8 = 1;
            const FLAG_TARGET_MASK: u8 = 0x03;
            const FLAG_ZERO_BASE: u8 = 0x08;
            const MAX_OVERLAYS: usize = 8;
            const OVERLAY_HEADER_LEN: usize = 4;

            let Some((&flags, payload)) = input.split_first() else {
                return;
            };
            let base = compacted_base_image().await;
            let mut dirty: HashMap<u64, Box<[u8; PAGE_SIZE]>> = HashMap::default();
            let sb_a_page = SuperBlockInstance::A.first_extent().start / PAGE_SIZE as u64;
            let sb_b_page = SuperBlockInstance::B.first_extent().start / PAGE_SIZE as u64;
            let checksum_size = std::mem::size_of::<Checksum>();
            let fix_checksum = |page: &mut [u8; PAGE_SIZE]| {
                let sum = fletcher64(&page[..PAGE_SIZE - checksum_size], 0);
                page[PAGE_SIZE - checksum_size..].copy_from_slice(&sum.to_le_bytes());
            };

            if (flags & FLAG_OVERLAY_MODE) == 0 {
                // Mode 0: mutate superblock A and/or B directly, optionally preserving the magic
                // prefix and recomputing the block's Fletcher64 checksum trailer.
                let target_pages: &[u64] = match (flags >> FLAG_TARGET_SHIFT) & FLAG_TARGET_MASK {
                    0 => &[sb_a_page],
                    1 => &[sb_b_page],
                    _ => &[sb_a_page, sb_b_page],
                };
                let magic_len = SUPER_BLOCK_MAGIC.len();
                let start_off = if (flags & FLAG_PRESERVE_MAGIC) != 0 { magic_len } else { 0 };
                for &page_idx in target_pages {
                    let mut page = if (flags & FLAG_ZERO_BASE) != 0 {
                        Box::new([0u8; PAGE_SIZE])
                    } else {
                        base.blocks
                            .get(&page_idx)
                            .cloned()
                            .unwrap_or_else(|| Box::new([0u8; PAGE_SIZE]))
                    };
                    if start_off == magic_len {
                        page[..magic_len].copy_from_slice(SUPER_BLOCK_MAGIC);
                    }
                    let max_len = (PAGE_SIZE - checksum_size) - start_off;
                    let copy_len = payload.len().min(max_len);
                    page[start_off..start_off + copy_len].copy_from_slice(&payload[..copy_len]);
                    if (flags & FLAG_FIX_CHECKSUM) != 0 {
                        fix_checksum(&mut page);
                    }
                    dirty.insert(page_idx, page);
                }
            } else if !base.sorted_pages.is_empty() {
                // Mode 1: apply up to MAX_OVERLAYS small overlays to existing non-zero
                // metadata pages (superblocks, root/allocator layers, and journal blocks).
                let mut rest = payload;
                for _ in 0..MAX_OVERLAYS {
                    if rest.len() < OVERLAY_HEADER_LEN {
                        break;
                    }
                    let page_sel = rest[0] as usize % base.sorted_pages.len();
                    let page_idx = base.sorted_pages[page_sel];
                    let off = u16::from_le_bytes([rest[1], rest[2]]) as usize % PAGE_SIZE;
                    let patch_len = (rest[3] as usize)
                        .min(PAGE_SIZE - off)
                        .min(rest.len() - OVERLAY_HEADER_LEN);
                    let patch_bytes = &rest[OVERLAY_HEADER_LEN..OVERLAY_HEADER_LEN + patch_len];
                    rest = &rest[OVERLAY_HEADER_LEN + patch_len..];

                    let entry = dirty.entry(page_idx).or_insert_with(|| {
                        base.blocks
                            .get(&page_idx)
                            .cloned()
                            .unwrap_or_else(|| Box::new([0u8; PAGE_SIZE]))
                    });
                    entry[off..off + patch_len].copy_from_slice(patch_bytes);
                    if (flags & FLAG_FIX_CHECKSUM) != 0
                        && (page_idx == sb_a_page || page_idx == sb_b_page)
                    {
                        fix_checksum(entry);
                    }
                }
            }

            let device = DeviceHolder::new(FuzzDevice::new(base, dirty));
            if let Ok(fs) = FxFilesystem::open(device).await {
                let _ = fsck(fs.clone()).await;
                let _ = fs.close().await;
            }
        }
    }
}

#[cfg(any(
    fuzz_target = "fuzz_journal_bytes",
    fuzz_target = "fuzz_journal",
    fuzz_target = "fuzz_superblock"
))]
mod fuzz {
    use fuzz::fuzz;

    fn run_on_local_executor(fut: impl std::future::Future<Output = ()>) {
        fuchsia_async::LocalExecutor::default().run_singlethreaded(fut);
    }

    #[fuzz]
    fn fuzz_journal_bytes(input: &[u8]) {
        run_on_local_executor(super::fuzz_helpers::run_fuzz_journal_bytes(input));
    }

    #[fuzz]
    fn fuzz_journal(input: Vec<super::JournalRecord>) {
        run_on_local_executor(super::fuzz_helpers::run_fuzz_journal(&input));
    }

    #[fuzz]
    fn fuzz_superblock(input: &[u8]) {
        run_on_local_executor(super::fuzz_helpers::superblock::run(input));
    }
}
