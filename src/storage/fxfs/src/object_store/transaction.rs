// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::checksum::Checksum;
#[cfg(debug_assertions)]
use crate::debug_assert_not_too_long::{self, ASSERT_NOT_TOO_LONG_TIMEOUT};
use crate::errors::FxfsError;
use crate::filesystem::{Filesystem, MAX_FILE_SIZE};
use crate::log::*;
use crate::lsm_tree::types::Item;
use crate::object_handle::INVALID_OBJECT_ID;
use crate::object_store::allocator::{AllocatorItem, Hold, Reservation};
use crate::object_store::directory::MAX_INLINE_SYMLINK_SIZE;
use crate::object_store::object_manager::{ObjectManager, reserved_space_from_journal_usage};
use crate::object_store::object_record::{
    BytesAndNodes, EncryptionKey, ExtendedAttributeValue, FxfsKey, FxfsKeyV49, ObjectDescriptor,
    ObjectItem, ObjectItemV56, ObjectItemV59, ObjectItemV62, ObjectItemV63, ObjectItemV65,
    ObjectItemV66, ObjectItemV68, ObjectItemV69, ObjectItemV70, ObjectItemV71, ObjectKey,
    ObjectKeyData, ObjectKind, ObjectValue, ProjectProperty,
};
use crate::object_store::store_object_handle::{MAX_INLINE_XATTR_SIZE, MAX_XATTR_NAME_SIZE};
use crate::object_store::{
    AttributeId, AttributeKey, FSCRYPT_KEY_ID, ProjectId, VOLUME_DATA_KEY_ID,
};
use crate::serialized_types::{Migrate, Versioned, migrate_nodefault, migrate_to_version};
use anyhow::Error;
use async_trait::async_trait;
use either::{Either, Left, Right};
use event_listener::Event;
use fprint::TypeFingerprint;
use fscrypt::MAX_FILENAME_LEN;
use fuchsia_sync::{Condvar, Mutex, MutexGuard};
use futures::future::poll_fn;
use futures::pin_mut;
use rustc_hash::FxHashMap as HashMap;
use scopeguard::ScopeGuard;
use serde::{Deserialize, Serialize};
use std::cell::UnsafeCell;
use std::cmp::Ordering;
use std::collections::hash_map::Entry;
use std::collections::{BTreeSet, btree_set};
use std::iter::Peekable;
use std::marker::PhantomPinned;
use std::ops::{Deref, DerefMut, Range};
#[cfg(debug_assertions)]
use std::panic::Location;
use std::ptr::{self, NonNull};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::task::{Poll, Waker};
#[cfg(any(debug_assertions, test))]
use std::time::{Duration, Instant};
use std::{fmt, mem, slice};

/// How metadata and allocator reservations should be handled for a transaction.
///
/// A transaction consumes space in two different ways:
///
/// 1. The transaction will consume space in the journal and eventually in an LSM tree (the
///    "metadata" cost of the transaction).
/// 2. The transaction might also include additional allocations or deallocations.  These may come
///    directly from the global allocator, or they might come from a Reservation object, depending
///    on the context.  (See specific enum cases for details.)
///
/// The basic decision tree for which variant to use is as follows:
///
/// - Is there an existing reservation which the transaction should draw from?
///   - YES: Use [`ReservationOptions::Hold`]
///   -  NO: Is the transaction allocating or deallocating extents for internal filesystem metadata
///          (e.g. LSM tree compaction, journal/superblock growth, or graveyard tombstoning in the
///          root/root-parent stores) or expected to be space-neutral or space-saving?
///          - YES: Use [`ReservationOptions::Borrowed`]
///          -  NO: Use [`ReservationOptions::New`]
#[derive(Clone, Copy, Default)]
pub enum ReservationOptions<'a> {
    /// A new reservation is created to accommodate the metadata of a maximally-sized transaction,
    /// and the transaction's metadata is paid for from this reservation.  Allocations and
    /// deallocations within the transaction will go directly to the global allocator (and therefore
    /// might fail if there's insufficient space).
    ///
    /// This should be the default case for most transactions which permit failure when there's no
    /// space left in the global allocator.
    #[default]
    New,

    /// Metadata space is borrowed directly from the global reservation held by the ObjectManager.
    ///
    /// For system stores (`root_parent_store` and `root_store`), extent allocations and
    /// deallocations in the transaction also draw from and return space to the global metadata
    /// reservation (e.g. journal and super-block growth/shrink, LSM tree compaction, and graveyard
    /// tombstoning of layer files).
    ///
    /// For child stores, extent allocations are not permitted, and extent deallocations are
    /// returned to the global allocator pool.  This must only be used for child-store transactions
    /// that will either not affect net space usage after compaction (e.g. setting attributes on an
    /// object) or will reduce space (e.g. unlinking a file or deleting a range of extents).
    ///
    /// When this is used appropriately, it is guaranteed that transactions will not fail due to
    /// lack of space (barring any bugs resulting in a deficit in the global reservation).
    Borrowed,

    /// Use the specified reservation for the transaction's metadata (placing a hold on it) as well
    /// as any allocations or deallocations in the transaction.
    Hold(&'a Reservation),
}

/// This allows for special handling of certain transactions such as deletes and the
/// extension of Journal extents. For most other use cases it is appropriate to use
/// `default()` here.
#[derive(Clone, Copy, Default)]
pub struct Options<'a> {
    /// If true, don't check for low journal space.  This should be true for any transactions that
    /// might alleviate journal space (i.e. compaction).
    pub skip_journal_checks: bool,

    /// If true, skip per-object and project-limit `txn_locks` assertions in
    /// `Transaction::verify_locks`. Callers must pass `LockKeys::None` (asserted in
    /// `Transaction::new`), and safety depends on either commutativity with or a server-side
    /// barrier against concurrent `LockManager` holders (such as a `RemoteVolume` transaction FIFO
    /// where the client holds metadata locks and the server drains conflicting operations).
    /// Structural invariants (requiring `Operation::Merge` for quota usage deltas) and
    /// `DeleteVolume` flush-lock checks remain checked via `debug_assert!` + `error!`.
    pub skip_lock_checks: bool,

    /// How metadata and allocator reservations should be handled for the transaction.
    pub reservation: ReservationOptions<'a>,

    /// If set, indicates that this transaction is nested within `parent_transaction` and shares
    /// its in-flight transaction slot.  The use case for this is a nested transaction, where a
    /// separate transaction must be committed while constructing another transaction (for example,
    /// when rolling the object ID cipher).
    ///
    /// NOTE: The locks acquired by the nested transaction do not cooperate in any way with the
    /// locks already held by parent_transaction, so care must still be taken to avoid deadlocks.
    pub parent_transaction: Option<&'a Transaction<'a>>,
}

// This is the amount of space that we reserve for metadata when we are creating a new transaction.
// A transaction should not take more than this.  This is expressed in terms of space occupied in
// the journal; transactions must not take up more space in the journal than the number below.  The
// amount chosen here must be large enough for the maximum possible transaction that can be created,
// so transactions always need to be bounded which might involve splitting an operation up into
// smaller transactions.
pub const TRANSACTION_MAX_JOURNAL_USAGE: u64 = 24_576;
pub const TRANSACTION_METADATA_MAX_AMOUNT: u64 =
    reserved_space_from_journal_usage(TRANSACTION_MAX_JOURNAL_USAGE);

#[must_use]
pub struct TransactionLocks<'a>(pub WriteGuard<'a>);

/// Limits the number of in-flight transactions to `limit`.
pub struct TransactionConcurrencyLimiter {
    limit: u64,
    // The number of in-flight transactions which we will limit to `limit`.
    in_flight_transactions: AtomicU64,
    // An event that is used to wake up tasks that are blocked due to the in-flight transaction
    // limit.
    transaction_limit_event: Event,
}

impl TransactionConcurrencyLimiter {
    pub fn new(limit: u64) -> Self {
        Self {
            limit,
            in_flight_transactions: AtomicU64::new(0),
            transaction_limit_event: Event::new(),
        }
    }

    pub async fn add(&self, skip_journal_checks: bool) {
        if skip_journal_checks {
            self.in_flight_transactions.fetch_add(1, AtomicOrdering::Relaxed);
        } else {
            let inc = || {
                let mut in_flights = self.in_flight_transactions.load(AtomicOrdering::Relaxed);
                while in_flights < self.limit {
                    match self.in_flight_transactions.compare_exchange_weak(
                        in_flights,
                        in_flights + 1,
                        AtomicOrdering::Relaxed,
                        AtomicOrdering::Relaxed,
                    ) {
                        Ok(_) => return true,
                        Err(x) => in_flights = x,
                    }
                }
                false
            };
            while !inc() {
                let listener = self.transaction_limit_event.listen();
                if inc() {
                    break;
                }
                debug_assert_not_too_long!(listener);
            }
        }
    }

    pub fn sub(&self) {
        let old = self.in_flight_transactions.fetch_sub(1, AtomicOrdering::Relaxed);
        assert!(old != 0);
        if old <= self.limit {
            self.transaction_limit_event.notify(usize::MAX);
        }
    }
}

/// An object into which transactions are committed.  Usually, this is the journal.
///
/// This exists as an abstraction for remotely mounted volumes, which need to submit transactions to
/// the remote filesystem rather than directly writing into the journal.
#[async_trait]
pub trait TransactionSink: Send + Sync + 'static {
    /// Creates a new transaction, acquiring `txn_locks`.  See [`Options`] for details.
    async fn new_transaction<'a>(
        self: Arc<Self>,
        txn_locks: LockKeys,
        options: Options<'a>,
    ) -> Result<Transaction<'a>, Error>;
    /// Checks that there is sufficient space in the journal to write a transaction, blocking if
    /// necessary until space is available.
    async fn check_space(&self) -> Result<(), Error>;
    /// Reserves space for a transaction's metadata.  Returns `None` if there is insufficient space.
    fn reserve(&self, owner_object_id: Option<u64>, amount: u64) -> Option<Reservation>;
    /// Returns true if the sink is in image builder mode.
    fn image_builder_mode(&self) -> bool {
        false
    }
    /// Commits a transaction.  Returns a monotonically increasing offset (usually, the journal
    /// offset of the transaction) on success.
    async fn commit(&self, transaction: &mut Transaction<'_>) -> Result<u64, Error>;
    /// Like [`Self::commit`], but invokes a callback upon completion, before dropping locks.
    async fn commit_with_callback<'a>(
        &self,
        transaction: &mut Transaction<'_>,
        callback: Box<dyn FnOnce(u64) + Send + 'a>,
    ) -> Result<u64, Error>;
    /// Downgrades locks from the WriteLock state to Locked state.  This will panic if the locks are
    /// not in the WriteLock state.
    fn downgrade_locks(&self, lock_keys: &LockKeys);
    /// A function to be called by [`Transaction::drop`], allowing for additional work to be
    /// performed on drop.
    fn drop_transaction(&self, transaction: &mut Transaction<'_>);
    /// Returns the lock manager instance.
    fn lock_manager(&self) -> &LockManager;
    /// Returns the transaction concurrency limiter.
    fn transaction_limiter(&self) -> &TransactionConcurrencyLimiter;
    /// Returns the global metadata reservation if supported by this sink.
    fn metadata_reservation(&self) -> Option<&Reservation> {
        None
    }
    /// Returns true if `store_id` is a system store (`root_store` or `root_parent_store`).
    fn is_system_store(&self, _store_id: u64) -> bool {
        false
    }
}

/// The journal consists of these records which will be replayed at mount time.  Within a
/// transaction, these are stored as a set which allows some mutations to be deduplicated and found
/// (and we require custom comparison functions below).  For example, we need to be able to find
/// object size changes.
pub type Mutation = MutationV71;

#[derive(
    Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize, TypeFingerprint, Versioned,
)]
#[cfg_attr(fuzz, derive(arbitrary::Arbitrary))]
pub enum MutationV71 {
    ObjectStore(ObjectStoreMutationV71),
    EncryptedObjectStore(#[serde(with = "crate::zerocopy_serialization")] Box<[u8]>),
    Allocator(AllocatorMutationV32),

    /// Indicates the beginning of a flush. This would typically involve sealing a tree.
    BeginFlush,

    /// Indicates the end of a flush. This would typically involve replacing the immutable layers
    /// with compacted ones. The `u64` records the tree's new flushed layer borrowing
    /// (`tree_borrowed`, or `0` for full compactions).
    EndFlush(u64),

    /// Volume has been deleted. Requires we remove it from the set of managed ObjectStore.
    DeleteVolume,
    UpdateMutationsKey(UpdateMutationsKeyV49),
    CreateInternalDir(u64),

    /// Legacy `< V61` mutation only produced in memory when migrating `MutationV59` during journal
    /// replay (`#[serde(skip)]` prevents serializing or deserializing this variant in V61+
    /// streams). This can be removed once all `< V61` versions are removed; it must remain the
    /// *last* variant so that the serialized variant tags of the preceding variants do not change
    /// when it is removed.
    #[serde(skip)]
    #[cfg_attr(fuzz, arbitrary(skip))]
    UpdateBorrowed(u64),
}

#[derive(Migrate, Serialize, Deserialize, TypeFingerprint, Versioned)]
#[migrate_to_version(MutationV71)]
#[cfg_attr(fuzz, derive(arbitrary::Arbitrary))]
pub enum MutationV70 {
    ObjectStore(ObjectStoreMutationV70),
    EncryptedObjectStore(#[serde(with = "crate::zerocopy_serialization")] Box<[u8]>),
    Allocator(AllocatorMutationV32),
    BeginFlush,
    EndFlush(u64),
    DeleteVolume,
    UpdateMutationsKey(UpdateMutationsKeyV49),
    CreateInternalDir(u64),
    #[serde(skip)]
    #[cfg_attr(fuzz, arbitrary(skip))]
    UpdateBorrowed(u64),
}

#[derive(Migrate, Clone, Debug, PartialEq, Serialize, Deserialize, TypeFingerprint, Versioned)]
#[migrate_to_version(MutationV70)]
#[cfg_attr(fuzz, derive(arbitrary::Arbitrary))]
pub enum MutationV69 {
    ObjectStore(ObjectStoreMutationV69),
    EncryptedObjectStore(#[serde(with = "crate::zerocopy_serialization")] Box<[u8]>),
    Allocator(AllocatorMutationV32),
    BeginFlush,
    EndFlush(u64),
    DeleteVolume,
    UpdateMutationsKey(UpdateMutationsKeyV49),
    CreateInternalDir(u64),
    #[serde(skip)]
    #[cfg_attr(fuzz, arbitrary(skip))]
    UpdateBorrowed(u64),
}

#[derive(Migrate, Clone, Debug, PartialEq, Serialize, Deserialize, TypeFingerprint, Versioned)]
#[migrate_to_version(MutationV69)]
#[cfg_attr(fuzz, derive(arbitrary::Arbitrary))]
pub enum MutationV68 {
    ObjectStore(ObjectStoreMutationV68),
    EncryptedObjectStore(#[serde(with = "crate::zerocopy_serialization")] Box<[u8]>),
    Allocator(AllocatorMutationV32),
    BeginFlush,
    EndFlush(u64),
    DeleteVolume,
    UpdateMutationsKey(UpdateMutationsKeyV49),
    CreateInternalDir(u64),
    #[serde(skip)]
    #[cfg_attr(fuzz, arbitrary(skip))]
    UpdateBorrowed(u64),
}

#[derive(Migrate, Clone, Debug, PartialEq, Serialize, Deserialize, TypeFingerprint, Versioned)]
#[migrate_to_version(MutationV68)]
#[cfg_attr(fuzz, derive(arbitrary::Arbitrary))]
pub enum MutationV66 {
    ObjectStore(ObjectStoreMutationV66),
    EncryptedObjectStore(#[serde(with = "crate::zerocopy_serialization")] Box<[u8]>),
    Allocator(AllocatorMutationV32),
    BeginFlush,
    EndFlush(u64),
    DeleteVolume,
    UpdateMutationsKey(UpdateMutationsKey),
    CreateInternalDir(u64),
    #[serde(skip)]
    #[cfg_attr(fuzz, arbitrary(skip))]
    UpdateBorrowed(u64),
}

#[derive(Migrate, Clone, Debug, PartialEq, Serialize, Deserialize, TypeFingerprint, Versioned)]
#[migrate_to_version(MutationV66)]
pub enum MutationV65 {
    ObjectStore(ObjectStoreMutationV65),
    EncryptedObjectStore(#[serde(with = "crate::zerocopy_serialization")] Box<[u8]>),
    Allocator(AllocatorMutationV32),
    BeginFlush,
    EndFlush(u64),
    DeleteVolume,
    UpdateMutationsKey(UpdateMutationsKeyV49),
    CreateInternalDir(u64),
    #[serde(skip)]
    UpdateBorrowed(u64),
}

#[derive(Migrate, Clone, Debug, PartialEq, Serialize, Deserialize, TypeFingerprint, Versioned)]
#[migrate_to_version(MutationV65)]
pub enum MutationV63 {
    ObjectStore(ObjectStoreMutationV63),
    EncryptedObjectStore(#[serde(with = "crate::zerocopy_serialization")] Box<[u8]>),
    Allocator(AllocatorMutationV32),
    BeginFlush,
    EndFlush(u64),
    DeleteVolume,
    UpdateMutationsKey(UpdateMutationsKey),
    CreateInternalDir(u64),
    #[serde(skip)]
    UpdateBorrowed(u64),
}

#[derive(Migrate, Clone, Debug, PartialEq, Serialize, Deserialize, TypeFingerprint, Versioned)]
#[migrate_to_version(MutationV63)]
pub enum MutationV62 {
    ObjectStore(ObjectStoreMutationV62),
    EncryptedObjectStore(#[serde(with = "crate::zerocopy_serialization")] Box<[u8]>),
    Allocator(AllocatorMutationV32),
    BeginFlush,
    EndFlush(u64),
    DeleteVolume,
    UpdateMutationsKey(UpdateMutationsKey),
    CreateInternalDir(u64),
    #[serde(skip)]
    UpdateBorrowed(u64),
}

#[derive(Migrate, Clone, Debug, PartialEq, Serialize, Deserialize, TypeFingerprint, Versioned)]
#[migrate_to_version(MutationV62)]
pub enum MutationV61 {
    ObjectStore(ObjectStoreMutationV59),
    EncryptedObjectStore(#[serde(with = "crate::zerocopy_serialization")] Box<[u8]>),
    Allocator(AllocatorMutationV32),
    BeginFlush,
    EndFlush(u64),
    DeleteVolume,
    UpdateMutationsKey(UpdateMutationsKey),
    CreateInternalDir(u64),
    #[serde(skip)]
    UpdateBorrowed(u64),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, TypeFingerprint, Versioned)]
pub enum MutationV59 {
    ObjectStore(ObjectStoreMutationV59),
    EncryptedObjectStore(#[serde(with = "crate::zerocopy_serialization")] Box<[u8]>),
    Allocator(AllocatorMutationV32),
    BeginFlush,
    EndFlush,
    DeleteVolume,
    UpdateBorrowed(u64),
    UpdateMutationsKey(UpdateMutationsKey),
    CreateInternalDir(u64),
}

impl From<MutationV59> for MutationV61 {
    fn from(mutation: MutationV59) -> Self {
        match mutation {
            MutationV59::ObjectStore(m) => Self::ObjectStore(m),
            MutationV59::EncryptedObjectStore(m) => Self::EncryptedObjectStore(m),
            MutationV59::Allocator(m) => Self::Allocator(m),
            MutationV59::BeginFlush => Self::BeginFlush,
            MutationV59::EndFlush => Self::EndFlush(0),
            MutationV59::DeleteVolume => Self::DeleteVolume,
            MutationV59::UpdateBorrowed(b) => Self::UpdateBorrowed(b),
            MutationV59::UpdateMutationsKey(k) => Self::UpdateMutationsKey(k),
            MutationV59::CreateInternalDir(id) => Self::CreateInternalDir(id),
        }
    }
}

#[derive(Migrate, Clone, Debug, PartialEq, Serialize, Deserialize, TypeFingerprint, Versioned)]
#[migrate_to_version(MutationV59)]
pub enum MutationV57 {
    ObjectStore(ObjectStoreMutationV56),
    EncryptedObjectStore(#[serde(with = "crate::zerocopy_serialization")] Box<[u8]>),
    Allocator(AllocatorMutationV32),
    BeginFlush,
    EndFlush,
    DeleteVolume,
    UpdateBorrowed(u64),
    UpdateMutationsKey(UpdateMutationsKey),
    CreateInternalDir(u64),
}

#[derive(Migrate, Clone, Debug, PartialEq, Serialize, Deserialize, TypeFingerprint, Versioned)]
#[migrate_to_version(MutationV57)]
pub enum MutationV56 {
    ObjectStore(ObjectStoreMutationV56),
    EncryptedObjectStore(#[serde(with = "crate::zerocopy_serialization")] Box<[u8]>),
    Allocator(AllocatorMutationV32),
    BeginFlush,
    EndFlush,
    DeleteVolume,
    UpdateBorrowed(u64),
    UpdateMutationsKey(UpdateMutationsKey),
    CreateInternalDir(u64),
}

impl Mutation {
    pub fn insert_object(key: ObjectKey, value: ObjectValue) -> Self {
        Mutation::ObjectStore(ObjectStoreMutation {
            item: Item::new(key, value),
            op: Operation::Insert,
        })
    }

    pub fn replace_or_insert_object(key: ObjectKey, value: ObjectValue) -> Self {
        Mutation::ObjectStore(ObjectStoreMutation {
            item: Item::new(key, value),
            op: Operation::ReplaceOrInsert,
        })
    }

    pub fn merge_object(key: ObjectKey, value: ObjectValue) -> Self {
        Mutation::ObjectStore(ObjectStoreMutation {
            item: Item::new(key, value),
            op: Operation::Merge,
        })
    }

    pub fn update_mutations_key(key: FxfsKey) -> Self {
        Mutation::UpdateMutationsKey(key.into())
    }

    /// Returns true if this mutation's serialized journal bytes should be accounted against the
    /// target object's per-store journal usage (`J_S`) rather than system journal usage (`J_sys`).
    ///
    /// Lifecycle control records (`BeginFlush`, `EndFlush`, and `DeleteVolume`) are not written
    /// into an object store's layer files, and `BeginFlush`/`EndFlush` are committed in
    /// `Borrowed` transactions where `apply_mutation` transitions
    /// `journal_checkpoints` and `tree_borrowed` before post-transaction usage accounting runs.
    /// Accounting their bytes in `J_sys` ensures they do not re-dirty `journal_checkpoints` or add
    /// post-flush borrowed debt to `tree_borrowed`.
    pub fn counts_towards_object_journal_usage(&self) -> bool {
        !matches!(self, Mutation::BeginFlush | Mutation::EndFlush(_) | Mutation::DeleteVolume)
    }

    /// Returns `true` if this mutation may appear in a remote-volume FIFO transaction.
    pub fn accept_from_remote_volume(&self) -> bool {
        match self {
            Mutation::ObjectStore(mutation) => mutation.accept_from_remote_volume(),
            Mutation::EncryptedObjectStore(_)
            | Mutation::Allocator(_)
            | Mutation::BeginFlush
            | Mutation::EndFlush(_)
            | Mutation::DeleteVolume
            | Mutation::UpdateMutationsKey(_)
            | Mutation::CreateInternalDir(_)
            | Mutation::UpdateBorrowed(_) => false,
        }
    }
}

// We have custom comparison functions for mutations that just use the key, rather than the key and
// value that would be used by default so that we can deduplicate and find mutations (see
// get_object_mutation below).
pub type ObjectStoreMutation = ObjectStoreMutationV71;

#[derive(Clone, Debug, Serialize, Deserialize, TypeFingerprint)]
#[cfg_attr(fuzz, derive(arbitrary::Arbitrary))]
pub struct ObjectStoreMutationV71 {
    pub item: ObjectItemV71,
    pub op: OperationV32,
}

#[derive(Migrate, Serialize, Deserialize, TypeFingerprint)]
#[migrate_to_version(ObjectStoreMutationV71)]
#[migrate_nodefault]
#[cfg_attr(fuzz, derive(arbitrary::Arbitrary))]
pub struct ObjectStoreMutationV70 {
    item: ObjectItemV70,
    op: OperationV32,
}

#[derive(Migrate, Clone, Debug, PartialEq, Serialize, Deserialize, TypeFingerprint)]
#[migrate_to_version(ObjectStoreMutationV70)]
#[migrate_nodefault]
#[cfg_attr(fuzz, derive(arbitrary::Arbitrary))]
pub struct ObjectStoreMutationV69 {
    item: ObjectItemV69,
    op: OperationV32,
}

#[derive(Migrate, Clone, Debug, PartialEq, Serialize, Deserialize, TypeFingerprint)]
#[migrate_to_version(ObjectStoreMutationV69)]
#[migrate_nodefault]
#[cfg_attr(fuzz, derive(arbitrary::Arbitrary))]
pub struct ObjectStoreMutationV68 {
    item: ObjectItemV68,
    op: OperationV32,
}

#[derive(Migrate, Clone, Debug, PartialEq, Serialize, Deserialize, TypeFingerprint, Versioned)]
#[migrate_to_version(ObjectStoreMutationV68)]
#[migrate_nodefault]
#[cfg_attr(fuzz, derive(arbitrary::Arbitrary))]
pub struct ObjectStoreMutationV66 {
    pub item: ObjectItemV66,
    pub op: Operation,
}

#[derive(Migrate, Clone, Debug, PartialEq, Serialize, Deserialize, TypeFingerprint)]
#[migrate_to_version(ObjectStoreMutationV66)]
#[migrate_nodefault]
pub struct ObjectStoreMutationV65 {
    item: ObjectItemV65,
    op: OperationV32,
}

#[derive(Migrate, Clone, Debug, PartialEq, Serialize, Deserialize, TypeFingerprint, Versioned)]
#[migrate_to_version(ObjectStoreMutationV65)]
#[migrate_nodefault]
pub struct ObjectStoreMutationV63 {
    pub item: ObjectItemV63,
    pub op: Operation,
}

#[derive(Migrate, Clone, Debug, PartialEq, Serialize, Deserialize, TypeFingerprint, Versioned)]
#[migrate_to_version(ObjectStoreMutationV63)]
#[migrate_nodefault]
pub struct ObjectStoreMutationV62 {
    pub item: ObjectItemV62,
    pub op: Operation,
}

#[derive(Migrate, Clone, Debug, PartialEq, Serialize, Deserialize, TypeFingerprint, Versioned)]
#[migrate_to_version(ObjectStoreMutationV62)]
#[migrate_nodefault]
pub struct ObjectStoreMutationV59 {
    pub item: ObjectItemV59,
    pub op: Operation,
}

#[derive(Migrate, Clone, Debug, PartialEq, Serialize, Deserialize, TypeFingerprint, Versioned)]
#[migrate_to_version(ObjectStoreMutationV59)]
#[migrate_nodefault]
pub struct ObjectStoreMutationV56 {
    pub item: ObjectItemV56,
    pub op: Operation,
}

/// The different LSM tree operations that can be performed as part of a mutation.
pub type Operation = OperationV32;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TypeFingerprint)]
#[cfg_attr(fuzz, derive(arbitrary::Arbitrary))]
pub enum OperationV32 {
    Insert,
    ReplaceOrInsert,
    Merge,
}

impl ObjectStoreMutation {
    /// Returns `true` if this mutation's operation, key, and value form a valid structural
    /// combination allowed from an out-of-process remote volume over the transaction FIFO.
    ///
    /// This allowlist is not intended to be the sole mechanism used to protect Fxfs from
    /// malformed or untrusted remote-volume mutations; it is part of a broader defense-in-depth
    /// strategy (alongside semantic validation, hardening internal Fxfs paths against invalid
    /// inputs, and fuzzing).
    fn accept_from_remote_volume(&self) -> bool {
        if self.item.key.object_id == INVALID_OBJECT_ID {
            return false;
        }
        let value = &self.item.value;
        let is_non_insert = matches!(self.op, Operation::ReplaceOrInsert | Operation::Merge);
        let value_allowed = match value {
            ObjectValue::None | ObjectValue::Some | ObjectValue::BytesAndNodes(_) => true,
            ObjectValue::ExtendedAttribute(ExtendedAttributeValue::Inline(inline)) => {
                inline.len() <= MAX_INLINE_XATTR_SIZE
            }
            ObjectValue::Child(child) => match child.object_descriptor {
                ObjectDescriptor::File
                | ObjectDescriptor::Directory
                | ObjectDescriptor::Symlink => child.object_id != INVALID_OBJECT_ID,
                ObjectDescriptor::Volume => false,
            },
            ObjectValue::Keys(keys) => {
                !keys.is_empty()
                    && keys.len() <= 2
                    && (keys.len() == 1 || keys[0].0 != keys[1].0)
                    && keys.iter().all(|(key_id, key)| match (*key_id, key) {
                        (VOLUME_DATA_KEY_ID, EncryptionKey::Fxfs(_)) => true,
                        (
                            FSCRYPT_KEY_ID,
                            EncryptionKey::Fxfs(_)
                            | EncryptionKey::FscryptInoLblk32File { .. }
                            | EncryptionKey::FscryptInoLblk32Dir { .. }
                            | EncryptionKey::FscryptInoLblk64File { .. }
                            | EncryptionKey::FscryptInoLblk64Dir { .. }
                            | EncryptionKey::FscryptInoLblk64Hctr2Dir { .. }
                            | EncryptionKey::FscryptInoLblk64Hctr2File { .. },
                        ) => true,
                        _ => false,
                    })
            }
            ObjectValue::Attribute { size, has_overwrite_extents } => {
                !*has_overwrite_extents && *size <= MAX_FILE_SIZE
            }
            ObjectValue::Object { kind, legacy_allocated_size: 0, .. } => match kind {
                ObjectKind::File { .. }
                | ObjectKind::Directory { .. }
                | ObjectKind::NonInlineSymlink { .. } => true,
                ObjectKind::Symlink { link, .. } | ObjectKind::EncryptedSymlink { link, .. } => {
                    link.len() <= MAX_INLINE_SYMLINK_SIZE
                }
                ObjectKind::Graveyard => false,
            },
            ObjectValue::ExtendedAttribute(ExtendedAttributeValue::AttributeId(id)) => {
                id.is_xattr()
            }
            ObjectValue::Object { .. }
            | ObjectValue::AllocatedSize(_)
            | ObjectValue::Extent(_)
            | ObjectValue::Trim
            | ObjectValue::VerifiedAttribute { .. }
            | ObjectValue::BlobMetadataAttribute { .. } => false,
        };
        if !value_allowed {
            return false;
        }
        match &self.item.key.data {
            ObjectKeyData::Object => match (&self.op, value) {
                (
                    Operation::Insert | Operation::ReplaceOrInsert,
                    ObjectValue::Object { legacy_allocated_size: 0, .. },
                )
                | (Operation::Merge, ObjectValue::None) => true,
                _ => false,
            },
            ObjectKeyData::Keys => {
                matches!(self.op, Operation::ReplaceOrInsert)
                    && matches!(value, ObjectValue::Keys(_))
            }
            ObjectKeyData::Attribute(attribute_id, AttributeKey::Attribute) => {
                *attribute_id == AttributeId::DATA
                    && is_non_insert
                    && (matches!(value, ObjectValue::Attribute { .. })
                        || matches!((&self.op, value), (Operation::Merge, ObjectValue::None)))
            }
            ObjectKeyData::Child { name } | ObjectKeyData::CasefoldChild { name, .. } => {
                is_non_insert
                    && name.len() <= MAX_FILENAME_LEN
                    && matches!(value, ObjectValue::Child(_) | ObjectValue::None)
            }
            ObjectKeyData::LegacyCasefoldChild(name) => {
                is_non_insert
                    && name.as_str().len() <= MAX_FILENAME_LEN
                    && matches!(value, ObjectValue::Child(_) | ObjectValue::None)
            }
            ObjectKeyData::EncryptedChild(child) => {
                is_non_insert
                    && child.0.len() <= MAX_FILENAME_LEN
                    && matches!(value, ObjectValue::Child(_) | ObjectValue::None)
            }
            ObjectKeyData::EncryptedCasefoldChild(child) => {
                is_non_insert
                    && child.name.len() <= MAX_FILENAME_LEN
                    && matches!(value, ObjectValue::Child(_) | ObjectValue::None)
            }
            ObjectKeyData::GraveyardEntry { object_id } => {
                is_non_insert
                    && *object_id != INVALID_OBJECT_ID
                    && matches!(value, ObjectValue::Some | ObjectValue::None)
            }
            ObjectKeyData::GraveyardAttributeEntry { object_id, attribute_id } => {
                is_non_insert
                    && *object_id != INVALID_OBJECT_ID
                    && attribute_id.is_xattr()
                    && matches!(value, ObjectValue::Some | ObjectValue::None)
            }
            ObjectKeyData::ExtendedAttribute { name } => {
                is_non_insert
                    && name.len() <= MAX_XATTR_NAME_SIZE
                    && matches!(value, ObjectValue::ExtendedAttribute(_) | ObjectValue::None)
            }
            ObjectKeyData::PosixOwner { .. }
            | ObjectKeyData::Project { property: ProjectProperty::Usage, .. } => {
                matches!(self.op, Operation::Merge)
                    && matches!(value, ObjectValue::BytesAndNodes(delta) if !delta.is_zero())
            }
            ObjectKeyData::Project { property: ProjectProperty::Limit, .. } => {
                is_non_insert
                    && matches!(
                        value,
                        ObjectValue::BytesAndNodes(BytesAndNodes { bytes: 0.., nodes: 0.. })
                            | ObjectValue::None
                    )
            }
            ObjectKeyData::AllocatedSize | ObjectKeyData::GraveyardTrimEntry { .. } => false,
            ObjectKeyData::Attribute(_, AttributeKey::Extent(_)) => false,
        }
    }
}

impl Ord for ObjectStoreMutation {
    fn cmp(&self, other: &Self) -> Ordering {
        self.item.key.cmp(&other.item.key)
    }
}

impl PartialOrd for ObjectStoreMutation {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for ObjectStoreMutation {
    fn eq(&self, other: &Self) -> bool {
        self.item.key.eq(&other.item.key)
    }
}

impl Eq for ObjectStoreMutation {}

impl Ord for AllocatorItem {
    fn cmp(&self, other: &Self) -> Ordering {
        self.key.cmp(&other.key)
    }
}

impl PartialOrd for AllocatorItem {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Same as std::ops::Range but with Ord and PartialOrd support, sorted first by start of the range,
/// then by the end.
pub type DeviceRange = DeviceRangeV32;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, TypeFingerprint)]
#[cfg_attr(fuzz, derive(arbitrary::Arbitrary))]
pub struct DeviceRangeV32(pub Range<u64>);

impl Deref for DeviceRange {
    type Target = Range<u64>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for DeviceRange {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl From<Range<u64>> for DeviceRange {
    fn from(range: Range<u64>) -> Self {
        Self(range)
    }
}

impl Into<Range<u64>> for DeviceRange {
    fn into(self) -> Range<u64> {
        self.0
    }
}

impl Ord for DeviceRange {
    fn cmp(&self, other: &Self) -> Ordering {
        self.start.cmp(&other.start).then(self.end.cmp(&other.end))
    }
}

impl PartialOrd for DeviceRange {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

pub type AllocatorMutation = AllocatorMutationV32;

// LINT.IfChange
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize, TypeFingerprint)]
#[cfg_attr(fuzz, derive(arbitrary::Arbitrary))]
pub enum AllocatorMutationV32 {
    Allocate {
        device_range: DeviceRangeV32,
        owner_object_id: u64,
    },
    Deallocate {
        device_range: DeviceRangeV32,
        owner_object_id: u64,
    },
    SetLimit {
        owner_object_id: u64,
        bytes: u64,
    },
    /// Marks all extents with a given owner_object_id for deletion.
    /// Used to free space allocated to encrypted ObjectStore where we may not have the key.
    /// Note that the actual deletion time is undefined so this should never be used where an
    /// ObjectStore is still in use due to a high risk of corruption. Similarly, owner_object_id
    /// should never be reused for the same reasons.
    MarkForDeletion(u64),
}
// LINT.ThenChange(//src/storage/fxfs/src/object_store/extent_record.rs)

pub type UpdateMutationsKey = UpdateMutationsKeyV49;

#[derive(Clone, Debug, Serialize, Deserialize, TypeFingerprint)]
pub struct UpdateMutationsKeyV49(pub FxfsKeyV49);

impl From<UpdateMutationsKey> for FxfsKey {
    fn from(outer: UpdateMutationsKey) -> Self {
        outer.0
    }
}

impl From<FxfsKey> for UpdateMutationsKey {
    fn from(inner: FxfsKey) -> Self {
        Self(inner)
    }
}

#[cfg(fuzz)]
impl<'a> arbitrary::Arbitrary<'a> for UpdateMutationsKey {
    fn arbitrary(u: &mut arbitrary::Unstructured<'a>) -> arbitrary::Result<Self> {
        Ok(UpdateMutationsKey::from(FxfsKey::arbitrary(u).unwrap()))
    }
}

impl Ord for UpdateMutationsKey {
    fn cmp(&self, other: &Self) -> Ordering {
        (self as *const UpdateMutationsKey).cmp(&(other as *const _))
    }
}

impl PartialOrd for UpdateMutationsKey {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Eq for UpdateMutationsKey {}

impl PartialEq for UpdateMutationsKey {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self, other)
    }
}

/// When creating a transaction, locks typically need to be held to prevent two or more writers
/// trying to make conflicting mutations at the same time.  LockKeys are used for this.
/// NOTE: Ordering is important here!  The lock manager sorts the list of locks in a transaction
/// to acquire them in a consistent order, but there is a special case for the Flush lock.
/// The Flush lock is taken when we flush an LSM tree (e.g. an object store), and is held for
/// several transactions.  As such, it must come first in the lock acquisition ordering, so that
/// other transactions using the Flush lock have the same ordering as in flushing.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Copy)]
pub enum LockKey {
    /// Used to lock flushing an object.
    Flush {
        object_id: u64,
    },

    /// Used to lock changes to a particular object attribute (e.g. writes).
    ObjectAttribute {
        store_object_id: u64,
        object_id: u64,
        attribute_id: AttributeId,
    },

    /// Used to lock changes to a particular object (e.g. adding a child to a directory).
    Object {
        store_object_id: u64,
        object_id: u64,
    },

    ProjectId {
        store_object_id: u64,
        project_id: ProjectId,
    },

    /// Used to lock any truncate operations for a file.
    Truncate {
        store_object_id: u64,
        object_id: u64,
    },

    /// A lock used when getting or creating the internal directory.
    InternalDirectory {
        store_object_id: u64,
    },

    /// Used to serialize pre caching of keys.  The lock ordering is different for this: it is
    /// acquired in `Filesystem::commit_transaction` and happens *after* other keys have been
    /// promoted to write locks, but before the commit lock.
    PreCacheKeys {
        store_object_id: u64,
    },
}

impl LockKey {
    pub const fn object_attribute(
        store_object_id: u64,
        object_id: u64,
        attribute_id: AttributeId,
    ) -> Self {
        LockKey::ObjectAttribute { store_object_id, object_id, attribute_id }
    }

    pub const fn object(store_object_id: u64, object_id: u64) -> Self {
        LockKey::Object { store_object_id, object_id }
    }

    pub const fn flush(object_id: u64) -> Self {
        LockKey::Flush { object_id }
    }

    pub const fn truncate(store_object_id: u64, object_id: u64) -> Self {
        LockKey::Truncate { store_object_id, object_id }
    }

    pub const fn pre_cache_keys(store_object_id: u64) -> Self {
        LockKey::PreCacheKeys { store_object_id }
    }
}

/// A container for holding `LockKey` objects. Can store a single `LockKey` inline.
#[derive(Clone, Debug)]
pub enum LockKeys {
    None,
    Inline(LockKey),
    Vec(Vec<LockKey>),
}

impl LockKeys {
    pub fn with_capacity(capacity: usize) -> Self {
        if capacity > 1 { LockKeys::Vec(Vec::with_capacity(capacity)) } else { LockKeys::None }
    }

    pub fn push(&mut self, key: LockKey) {
        match self {
            Self::None => *self = LockKeys::Inline(key),
            Self::Inline(inline) => {
                *self = LockKeys::Vec(vec![*inline, key]);
            }
            Self::Vec(vec) => vec.push(key),
        }
    }

    pub fn truncate(&mut self, len: usize) {
        match self {
            Self::None => {}
            Self::Inline(_) => {
                if len == 0 {
                    *self = Self::None;
                }
            }
            Self::Vec(vec) => vec.truncate(len),
        }
    }

    fn len(&self) -> usize {
        match self {
            Self::None => 0,
            Self::Inline(_) => 1,
            Self::Vec(vec) => vec.len(),
        }
    }

    fn contains(&self, key: &LockKey) -> bool {
        match self {
            Self::None => false,
            Self::Inline(single) => single == key,
            Self::Vec(vec) => vec.contains(key),
        }
    }

    fn sort_unstable(&mut self) {
        match self {
            Self::Vec(vec) => vec.sort_unstable(),
            _ => {}
        }
    }

    fn dedup(&mut self) {
        match self {
            Self::Vec(vec) => vec.dedup(),
            _ => {}
        }
    }

    fn as_slice(&self) -> &[LockKey] {
        match self {
            Self::None => &[],
            Self::Inline(key) => slice::from_ref(key),
            Self::Vec(vec) => vec.as_slice(),
        }
    }

    fn iter(&self) -> LockKeysIter<'_> {
        match self {
            LockKeys::None => LockKeysIter::None,
            LockKeys::Inline(key) => LockKeysIter::Inline(key),
            LockKeys::Vec(keys) => LockKeysIter::Vec(keys.iter()),
        }
    }
}

enum LockKeysIter<'a> {
    None,
    Inline(&'a LockKey),
    Vec(std::slice::Iter<'a, LockKey>),
}

impl<'a> Iterator for LockKeysIter<'a> {
    type Item = &'a LockKey;
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::None => None,
            Self::Inline(inline) => {
                let next = *inline;
                *self = Self::None;
                Some(next)
            }
            Self::Vec(vec) => vec.next(),
        }
    }
}

impl Default for LockKeys {
    fn default() -> Self {
        LockKeys::None
    }
}

#[macro_export]
macro_rules! lock_keys {
    () => {
        $crate::object_store::transaction::LockKeys::None
    };
    ($lock_key:expr $(,)?) => {
        $crate::object_store::transaction::LockKeys::Inline($lock_key)
    };
    ($($lock_keys:expr),+ $(,)?) => {
        $crate::object_store::transaction::LockKeys::Vec(vec![$($lock_keys),+])
    };
}
pub use lock_keys;

/// Mutations in a transaction can be associated with an object so that when mutations are applied,
/// updates can be applied to in-memory structures. For example, we cache object sizes, so when a
/// size change is applied, we can update the cached object size.
pub trait AssociatedObject: Send + Sync {
    fn will_apply_mutation(&self, _mutation: &Mutation, _object_id: u64, _manager: &ObjectManager) {
    }
}

pub enum AssocObj<'a> {
    None,
    Borrowed(&'a dyn AssociatedObject),
    Owned(Box<dyn AssociatedObject>),
}

impl AssocObj<'_> {
    pub fn map<R, F: FnOnce(&dyn AssociatedObject) -> R>(&self, f: F) -> Option<R> {
        match self {
            AssocObj::None => None,
            AssocObj::Borrowed(b) => Some(f(*b)),
            AssocObj::Owned(o) => Some(f(o.as_ref())),
        }
    }
}

pub struct TxnMutation<'a> {
    // This, at time of writing, is either the object ID of an object store, or the object ID of the
    // allocator.  In the case of an object mutation, there's another object ID in the mutation
    // record that would be for the object actually being changed.
    pub object_id: u64,

    // The actual mutation.  This gets serialized to the journal.
    pub mutation: Mutation,

    // An optional associated object for the mutation.  During replay, there will always be no
    // associated object.
    pub associated_object: AssocObj<'a>,
}

// We store TxnMutation in a set, and for that, we only use object_id and mutation and not the
// associated object or checksum.
//
// WARNING: It is critical that `object_id` (which corresponds to the store ID for store mutations)
// remains the primary key for sorting. The commit pipeline (`commit_transaction`) relies on
// the mutations being sorted by `object_id` to acquire store locks in a consistent order,
// preventing deadlocks.
impl Ord for TxnMutation<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.object_id.cmp(&other.object_id).then_with(|| self.mutation.cmp(&other.mutation))
    }
}

impl PartialOrd for TxnMutation<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for TxnMutation<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.object_id.eq(&other.object_id) && self.mutation.eq(&other.mutation)
    }
}

impl Eq for TxnMutation<'_> {}

impl std::fmt::Debug for TxnMutation<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TxnMutation")
            .field("object_id", &self.object_id)
            .field("mutation", &self.mutation)
            .finish()
    }
}

/// An iterator over mutations belonging to a single object store within a transaction.
/// It wraps a mutable reference to a peekable iterator over transaction mutations and yields
/// mutations until the object ID changes from the object ID peeked at creation time.
pub struct ObjectMutationIterator<'a, 'b> {
    iter: &'a mut Peekable<btree_set::Iter<'b, TxnMutation<'b>>>,
    object_id: u64,
}

impl<'a, 'b> ObjectMutationIterator<'a, 'b> {
    pub fn new(iter: &'a mut Peekable<btree_set::Iter<'b, TxnMutation<'b>>>) -> Option<Self> {
        let object_id = iter.peek()?.object_id;
        Some(Self { iter, object_id })
    }

    pub fn object_id(&self) -> u64 {
        self.object_id
    }
}

impl<'b> Iterator for ObjectMutationIterator<'_, 'b> {
    type Item = &'b Mutation;

    fn next(&mut self) -> Option<Self::Item> {
        if self.iter.peek().is_some_and(|m| m.object_id == self.object_id) {
            Some(&self.iter.next().unwrap().mutation)
        } else {
            None
        }
    }
}

impl Drop for ObjectMutationIterator<'_, '_> {
    // Need to have a drop to iterate to the end so that we always finish the current object before
    // releasing the borrow.
    fn drop(&mut self) {
        for _ in self.by_ref() {}
    }
}

#[derive(Debug)]
pub enum MetadataReservation<'a> {
    /// Metadata space for this transaction is being borrowed from ObjectManager's metadata
    /// reservation (and for system stores, extent allocations/deallocations also use it).
    Borrowed,

    /// A metadata reservation was made when the transaction was created.
    Reservation(Reservation),

    /// The metadata space is being _held_ within an existing reservation.
    Hold(Hold<'a>),
}

impl MetadataReservation<'_> {
    /// Returns true if this transaction borrows metadata space from `ObjectManager`'s metadata
    /// reservation (`MetadataReservation::Borrowed`).
    pub fn is_borrowed(&self) -> bool {
        matches!(self, Self::Borrowed)
    }
}

/// A transaction that has been committed via [`Transaction::commit`].
///
/// While held (e.g. `let committed = txn.commit().await?;`), this keeps the following resources
/// until it is dropped or continued via [`Self::continue_transaction`]:
/// - the transaction locks, still in the write-locked state, so readers are blocked;
/// - the in-flight transaction slot;
/// - the remaining metadata reservation.
///
/// The common case, `txn.commit().await?;`, drops `CommittedTransaction` immediately.  Avoid
/// holding a bound `CommittedTransaction` across an `.await` unnecessarily.
///
/// If dropped without calling [`Self::continue_transaction`], the locks, limiter slot, and
/// reservation are released and any registered `on_abort` callbacks are discarded without running.
///
/// Calling [`Self::continue_transaction`] downgrades the write locks back to transaction locks,
/// moves any registered `on_abort` callbacks onto the new [`Transaction`], and tops up its metadata
/// reservation so another batch of mutations can be added and committed under the same locks.
pub struct CommittedTransaction<'a> {
    transaction: Transaction<'a>,
    offset: u64,
    on_abort: Option<Box<dyn FnOnce() + Send + Sync + 'a>>,
}

impl std::fmt::Debug for CommittedTransaction<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CommittedTransaction")
            .field("transaction", &self.transaction)
            .field("offset", &self.offset)
            .finish()
    }
}

impl<'a> CommittedTransaction<'a> {
    /// Returns the journal offset at which this transaction was committed.
    pub fn offset(&self) -> u64 {
        self.offset
    }

    /// Registers a cleanup callback to be invoked if a subsequent [`Transaction`] created via
    /// [`Self::continue_transaction`] is dropped before its final commit.
    ///
    /// Multiple callbacks may be registered across a transaction chain; they run in LIFO
    /// (newest-first) order.
    pub fn on_abort(&mut self, f: impl FnOnce() + Send + Sync + 'a) {
        self.on_abort = Some(match self.on_abort.take() {
            None => Box::new(f),
            Some(prev) => Box::new(move || {
                f();
                prev();
            }),
        });
    }

    /// Downgrades write locks to transaction locks, transfers any registered `on_abort` callbacks
    /// to the new [`Transaction`], and acquires a fresh metadata reservation to continue mutating
    /// under the same locks.
    ///
    /// If acquiring the metadata reservation fails (for example with `FxfsError::NoSpace`) or is
    /// cancelled while waiting for journal space, the [`Transaction`] is dropped, releasing the
    /// locks and invoking any registered `on_abort` callbacks.
    pub async fn continue_transaction(mut self) -> Result<Transaction<'a>, Error> {
        assert!(self.transaction.mutations.is_empty());
        assert!(self.transaction.new_objects.is_empty());
        assert!(self.transaction.checksums.is_empty());
        self.transaction.includes_write = false;
        self.transaction.committed = false;
        self.transaction.on_abort = self.on_abort.take();
        self.transaction.sink.downgrade_locks(&self.transaction.txn_locks);
        self.transaction.add_transaction_reservation().await?;
        Ok(self.transaction)
    }
}

/// A transaction groups mutation records to be committed as a group.
pub struct Transaction<'a> {
    sink: Arc<dyn TransactionSink>,

    // The mutations that make up this transaction.
    mutations: BTreeSet<TxnMutation<'a>>,

    // The locks that this transaction currently holds.
    txn_locks: LockKeys,

    /// The reservation for the metadata for this transaction.
    pub metadata_reservation: MetadataReservation<'a>,

    // Keep track of objects explicitly created by this transaction. No locks are required for them.
    // Addressed by (owner_object_id, object_id).
    new_objects: BTreeSet<(u64, u64)>,

    /// Any data checksums which should be evaluated when replaying this transaction.
    checksums: Vec<(u64, Range<u64>, Vec<Checksum>, bool)>,

    /// Set if this transaction contains data (i.e. includes any extent mutations).
    includes_write: bool,

    /// If true, don't check for low journal space.
    pub skip_journal_checks: bool,

    /// If true, skip `txn_locks` assertions in `verify_locks`.
    skip_lock_checks: bool,

    /// If set, indicates that this transaction is nested within `parent_transaction` and shares
    /// its in-flight transaction slot.
    pub(crate) parent_transaction: Option<&'a Transaction<'a>>,

    /// Optional cleanup callback invoked if this transaction (created via
    /// [`CommittedTransaction::continue_transaction`]) is dropped before committing.
    on_abort: Option<Box<dyn FnOnce() + Send + Sync + 'a>>,

    /// Set once the transaction has reached the commit point in the sink so that dropping the
    /// future during a subsequent post-commit `.await` (e.g. test hooks) does not run `on_abort`.
    committed: bool,
}

impl<'a> Transaction<'a> {
    /// Creates a new transaction.  `txn_locks` are read locks that can be upgraded to write locks
    /// at commit time.
    pub async fn new(
        sink: Arc<dyn TransactionSink>,
        options: Options<'a>,
        txn_locks: LockKeys,
    ) -> Result<Transaction<'a>, Error> {
        assert!(
            !options.skip_lock_checks || matches!(txn_locks, LockKeys::None),
            "skip_lock_checks requires LockKeys::None"
        );
        if options.parent_transaction.is_none() {
            sink.transaction_limiter().add(options.skip_journal_checks).await;
        }
        // We support three options for metadata space reservation:
        //
        //   1. We can borrow from the filesystem's metadata reservation.  This should only be
        //      be used on the understanding that eventually, potentially after a full compaction,
        //      there should be no net increase in space used.  For example, unlinking an object
        //      should eventually decrease the amount of space used and setting most attributes
        //      should not result in any change.
        //
        //   2. A reservation is provided in which case we'll place a hold on some of it for
        //      metadata.
        //
        //   3. No reservation is supplied, so we try and reserve space with the allocator now,
        //      and will return NoSpace if that fails.
        let metadata_reservation = if sink.image_builder_mode() {
            MetadataReservation::Borrowed
        } else {
            match options.reservation {
                ReservationOptions::New => {
                    MetadataReservation::Reservation(sink.reserve(None, 0).unwrap())
                }
                ReservationOptions::Borrowed => MetadataReservation::Borrowed,
                ReservationOptions::Hold(reservation) => {
                    MetadataReservation::Hold(reservation.reserve(0).unwrap())
                }
            }
        };
        let mut transaction = Transaction {
            sink: sink.clone(),
            mutations: BTreeSet::new(),
            txn_locks: LockKeys::default(),
            metadata_reservation,
            new_objects: BTreeSet::new(),
            checksums: Vec::new(),
            includes_write: false,
            skip_journal_checks: options.skip_journal_checks,
            skip_lock_checks: options.skip_lock_checks,
            parent_transaction: options.parent_transaction,
            on_abort: None,
            committed: false,
        };
        transaction.add_transaction_reservation().await?;

        transaction.txn_locks = {
            let lock_manager = sink.lock_manager();
            let mut write_guard = lock_manager.txn_lock(txn_locks).await;
            std::mem::take(&mut write_guard.0.lock_keys)
        };
        Ok(transaction)
    }

    /// Tops up the transaction's metadata_reservation to ensure the reservation is large enough to
    /// accommodate a maximally sized transaction.  This must be called before the transaction is
    /// used.
    ///
    /// If `skip_journal_checks` is unset, this function also ensures that there is sufficient
    /// space in the journal to write the transaction, and will block if the journal needs to grow.
    async fn add_transaction_reservation(&mut self) -> Result<(), Error> {
        if self.sink.image_builder_mode() {
            // Image builder mode avoids the journal so reservation tracking for metadata overheads
            // doesn't make sense and so we essentially have 'all or nothing' semantics instead.
            return Ok(());
        }
        if !self.skip_journal_checks {
            self.sink.check_space().await?;
        }

        match &mut self.metadata_reservation {
            MetadataReservation::Borrowed => {}
            MetadataReservation::Hold(hold) => {
                let amount = TRANSACTION_METADATA_MAX_AMOUNT.saturating_sub(hold.amount());
                hold.add(hold.owner().reserve(amount).ok_or(FxfsError::NoSpace)?.forget());
            }
            MetadataReservation::Reservation(txn_reservation) => {
                txn_reservation.add(
                    self.sink
                        .reserve(
                            txn_reservation.owner_object_id(),
                            TRANSACTION_METADATA_MAX_AMOUNT
                                .saturating_sub(txn_reservation.amount()),
                        )
                        .ok_or(FxfsError::NoSpace)?
                        .forget(),
                );
            }
        }
        Ok(())
    }

    /// Returns the allocator reservation to be used for allocations and deallocations for
    /// `owner_object_id` in this transaction, if any.
    pub fn allocator_reservation(&self, owner_object_id: u64) -> Option<&Reservation> {
        match &self.metadata_reservation {
            MetadataReservation::Borrowed => (!self.sink.image_builder_mode()
                && self.sink.is_system_store(owner_object_id))
            .then(|| self.sink.metadata_reservation())
            .flatten(),
            MetadataReservation::Hold(hold) => Some(hold.owner()),
            MetadataReservation::Reservation(_) => None,
        }
    }

    pub fn mutations(&self) -> &BTreeSet<TxnMutation<'a>> {
        &self.mutations
    }

    pub fn take_mutations(&mut self) -> BTreeSet<TxnMutation<'a>> {
        self.new_objects.clear();
        mem::take(&mut self.mutations)
    }

    /// Adds a mutation to this transaction.  If the mutation already exists, it is replaced and the
    /// old mutation is returned.
    pub fn add(&mut self, object_id: u64, mutation: Mutation) -> Option<Mutation> {
        self.add_with_object(object_id, mutation, AssocObj::None)
    }

    /// Adds `delta` to a `BytesAndNodes` merge mutation for `key`, folding into any delta already
    /// staged in this transaction.  Mutations in a transaction are deduplicated by `ObjectKey`
    /// alone, so adding a second delta for the same key would otherwise replace the first.
    pub fn merge_bytes_and_nodes(
        &mut self,
        store_object_id: u64,
        key: ObjectKey,
        delta: BytesAndNodes,
    ) {
        let delta = match self.get_object_mutation(store_object_id, key.clone()) {
            Some(ObjectStoreMutation {
                item: Item { value: ObjectValue::BytesAndNodes(existing), .. },
                ..
            }) => delta + *existing,
            _ => delta,
        };
        if delta.is_zero() {
            self.remove(store_object_id, Mutation::merge_object(key, ObjectValue::None));
        } else {
            self.add_with_object_internal(
                store_object_id,
                Mutation::merge_object(key, delta.into()),
                AssocObj::None,
            );
        }
    }

    /// Removes a mutation that matches `mutation`.
    pub fn remove(&mut self, object_id: u64, mutation: Mutation) {
        let txn_mutation = TxnMutation { object_id, mutation, associated_object: AssocObj::None };
        if self.mutations.remove(&txn_mutation) {
            if let Mutation::ObjectStore(ObjectStoreMutation {
                item:
                    ObjectItem {
                        key: ObjectKey { object_id: new_object_id, data: ObjectKeyData::Object },
                        ..
                    },
                op: Operation::Insert,
            }) = txn_mutation.mutation
            {
                self.new_objects.remove(&(object_id, new_object_id));
            }
        }
    }

    /// Adds a mutation with an associated object. If the mutation already exists, it is replaced
    /// and the old mutation is returned.
    pub fn add_with_object(
        &mut self,
        object_id: u64,
        mutation: Mutation,
        associated_object: AssocObj<'a>,
    ) -> Option<Mutation> {
        debug_assert!(
            !matches!(
                mutation,
                Mutation::ObjectStore(ObjectStoreMutation {
                    item: ObjectItem {
                        key: ObjectKey {
                            data: ObjectKeyData::Project { property: ProjectProperty::Usage, .. }
                                | ObjectKeyData::PosixOwner { .. },
                            ..
                        },
                        ..
                    },
                    ..
                })
            ),
            "Use merge_bytes_and_nodes"
        );
        self.add_with_object_internal(object_id, mutation, associated_object)
    }

    /// Adds a mutation with an associated object. If the mutation already exists, it is replaced
    /// and the old mutation is returned.
    fn add_with_object_internal(
        &mut self,
        object_id: u64,
        mutation: Mutation,
        associated_object: AssocObj<'a>,
    ) -> Option<Mutation> {
        assert!(object_id != INVALID_OBJECT_ID);
        match &mutation {
            Mutation::ObjectStore(ObjectStoreMutation {
                item:
                    Item {
                        key:
                            ObjectKey {
                                data: ObjectKeyData::Attribute(_, AttributeKey::Extent(_)), ..
                            },
                        ..
                    },
                ..
            }) => {
                self.includes_write = true;
            }
            Mutation::Allocator(AllocatorMutation::Allocate { owner_object_id, .. }) => {
                assert!(
                    !self.metadata_reservation.is_borrowed()
                        || self.sink.image_builder_mode()
                        || self.sink.is_system_store(*owner_object_id),
                    "Allocations for non-system stores are not allowed in Borrowed transactions"
                );
            }
            _ => {}
        }
        let txn_mutation = TxnMutation { object_id, mutation, associated_object };
        self.verify_locks(&txn_mutation);
        self.mutations.replace(txn_mutation).map(|m| m.mutation)
    }

    pub fn add_checksum(
        &mut self,
        owner_object_id: u64,
        range: Range<u64>,
        checksums: Vec<Checksum>,
        first_write: bool,
    ) {
        self.checksums.push((owner_object_id, range, checksums, first_write));
    }

    pub fn includes_write(&self) -> bool {
        self.includes_write
    }

    pub fn checksums(&self) -> &[(u64, Range<u64>, Vec<Checksum>, bool)] {
        &self.checksums
    }

    pub fn take_checksums(&mut self) -> Vec<(u64, Range<u64>, Vec<Checksum>, bool)> {
        std::mem::replace(&mut self.checksums, Vec::new())
    }

    fn verify_locks(&mut self, mutation: &TxnMutation<'_>) {
        // It was considered to change the locks from Vec to BTreeSet since we'll now be searching
        // through it, but given the small set that these locks usually comprise, it probably isn't
        // worth it.
        match mutation {
            TxnMutation {
                mutation:
                    Mutation::ObjectStore(ObjectStoreMutation { item: ObjectItem { key, .. }, op }),
                object_id: store_object_id,
                ..
            } => {
                if matches!(
                    key.data,
                    ObjectKeyData::Project { property: ProjectProperty::Usage, .. }
                        | ObjectKeyData::PosixOwner { .. }
                ) {
                    // Merges are all handled like atomic +/- and serialized by the tree locks.
                    if !matches!(op, Operation::Merge) {
                        debug_assert!(
                            false,
                            "Usage is all handled by merging deltas, no inserts or replacements \
                            should be used"
                        );
                        error!(
                            "Usage is all handled by merging deltas, no inserts or replacements \
                            should be used"
                        );
                    }
                    return;
                }
                if self.skip_lock_checks {
                    return;
                }
                match &key.data {
                    ObjectKeyData::Attribute(..) => {
                        // TODO(https://fxbug.dev/42073914): Check lock requirements.
                    }
                    ObjectKeyData::Child { .. }
                    | ObjectKeyData::EncryptedChild(_)
                    | ObjectKeyData::EncryptedCasefoldChild(_)
                    | ObjectKeyData::CasefoldChild { .. }
                    | ObjectKeyData::LegacyCasefoldChild(_) => {
                        let id = key.object_id;
                        if !self.txn_locks.contains(&LockKey::object(*store_object_id, id))
                            && !self.new_objects.contains(&(*store_object_id, id))
                        {
                            debug_assert!(
                                false,
                                "Not holding required lock for object {id} \
                                in store {store_object_id}"
                            );
                            error!(
                                "Not holding required lock for object {id} in store \
                                {store_object_id}"
                            )
                        }
                    }
                    ObjectKeyData::GraveyardEntry { .. } => {
                        // TODO(https://fxbug.dev/42073911): Check lock requirements.
                    }
                    ObjectKeyData::GraveyardAttributeEntry { .. } => {
                        // TODO(https://fxbug.dev/122974): Check lock requirements.
                    }
                    ObjectKeyData::GraveyardTrimEntry { .. } => {
                        // Protected by truncate_guard.
                    }
                    ObjectKeyData::Keys | ObjectKeyData::AllocatedSize => {
                        let id = key.object_id;
                        if !self.txn_locks.contains(&LockKey::object(*store_object_id, id))
                            && !self.new_objects.contains(&(*store_object_id, id))
                        {
                            debug_assert!(
                                false,
                                "Not holding required lock for object {id} in store \
                                {store_object_id}"
                            );
                            error!(
                                "Not holding required lock for object {id} in store \
                                {store_object_id}"
                            )
                        }
                    }
                    ObjectKeyData::Object => match op {
                        // Insert implies the caller expects no object with which to race
                        Operation::Insert => {
                            self.new_objects.insert((*store_object_id, key.object_id));
                        }
                        Operation::Merge | Operation::ReplaceOrInsert => {
                            let id = key.object_id;
                            if !self.txn_locks.contains(&LockKey::object(*store_object_id, id))
                                && !self.new_objects.contains(&(*store_object_id, id))
                            {
                                debug_assert!(
                                    false,
                                    "Not holding required lock for object {id} in store \
                                    {store_object_id}"
                                );
                                error!(
                                    "Not holding required lock for object {id} in store \
                                    {store_object_id}"
                                )
                            }
                        }
                    },
                    ObjectKeyData::Project { project_id, property: ProjectProperty::Limit } => {
                        if !self.txn_locks.contains(&LockKey::ProjectId {
                            store_object_id: *store_object_id,
                            project_id: *project_id,
                        }) {
                            debug_assert!(
                                false,
                                "Not holding required lock for project limit id {project_id} \
                                in store {store_object_id}"
                            );
                            error!(
                                "Not holding required lock for project limit id {project_id} in \
                                store {store_object_id}"
                            )
                        }
                    }
                    ObjectKeyData::Project { property: ProjectProperty::Usage, .. }
                    | ObjectKeyData::PosixOwner { .. } => {
                        unreachable!("handled above");
                    }
                    ObjectKeyData::ExtendedAttribute { .. } => {
                        let id = key.object_id;
                        if !self.txn_locks.contains(&LockKey::object(*store_object_id, id))
                            && !self.new_objects.contains(&(*store_object_id, id))
                        {
                            debug_assert!(
                                false,
                                "Not holding required lock for object {id} \
                                in store {store_object_id} while mutating extended attribute"
                            );
                            error!(
                                "Not holding required lock for object {id} in store \
                                {store_object_id} while mutating extended attribute"
                            )
                        }
                    }
                }
            }
            TxnMutation { mutation: Mutation::DeleteVolume, object_id, .. } => {
                if !self.txn_locks.contains(&LockKey::flush(*object_id)) {
                    debug_assert!(false, "Not holding required lock for DeleteVolume");
                    error!("Not holding required lock for DeleteVolume");
                }
            }
            _ => {}
        }
    }

    /// Returns true if this transaction has no mutations or data checksums.
    pub fn is_empty(&self) -> bool {
        self.mutations.is_empty() && self.checksums.is_empty()
    }

    /// Searches for an existing object mutation within the transaction that has the given key and
    /// returns it if found.
    pub fn get_object_mutation(
        &self,
        store_object_id: u64,
        key: ObjectKey,
    ) -> Option<&ObjectStoreMutation> {
        if let Some(TxnMutation { mutation: Mutation::ObjectStore(mutation), .. }) =
            self.mutations.get(&TxnMutation {
                object_id: store_object_id,
                mutation: Mutation::insert_object(key, ObjectValue::None),
                associated_object: AssocObj::None,
            })
        {
            Some(mutation)
        } else {
            None
        }
    }

    /// Updates the value of an existing object mutation within the transaction in place while
    /// preserving its operation and associated object. Returns `true` if a matching mutation was
    /// found and updated.
    pub fn update_object_mutation_value(
        &mut self,
        store_object_id: u64,
        key: ObjectKey,
        f: impl FnOnce(&mut ObjectValue),
    ) -> bool {
        let probe = TxnMutation {
            object_id: store_object_id,
            mutation: Mutation::insert_object(key, ObjectValue::None),
            associated_object: AssocObj::None,
        };
        let Some(mut txn_mutation) = self.mutations.take(&probe) else {
            return false;
        };
        if let Mutation::ObjectStore(mutation) = &mut txn_mutation.mutation {
            f(&mut mutation.item.value);
        }
        self.mutations.insert(txn_mutation);
        true
    }

    /// Marks this transaction as having reached the commit point so `Drop` will not invoke
    /// `on_abort` if the commit future is cancelled before returning.
    pub(crate) fn mark_committed(&mut self) {
        self.committed = true;
    }

    /// Commits a transaction.  Returns a [`CommittedTransaction`] that holds the transaction's
    /// locks until dropped, or that can be used to start a chained transaction under the same
    /// locks via [`CommittedTransaction::continue_transaction`].
    pub async fn commit(mut self) -> Result<CommittedTransaction<'a>, Error> {
        debug!(txn:? = &self; "Commit");
        let sink = self.sink.clone();
        let offset = sink.commit(&mut self).await?;
        let on_abort = self.on_abort.take();
        Ok(CommittedTransaction { transaction: self, offset, on_abort })
    }

    /// Commits and then runs the callback synchronously whilst both the transaction locks and the
    /// journal writer lock (`FxFilesystem::commit_mutex`) are held (and before any post-commit
    /// hooks run).  The callback accepts a single parameter which is the journal offset of the
    /// transaction.
    pub async fn commit_with_callback<R: Send>(
        mut self,
        f: impl FnOnce(u64) -> R + Send,
    ) -> Result<R, Error> {
        debug!(txn:? = &self; "Commit");
        let mut res = None;
        let sink = self.sink.clone();
        sink.commit_with_callback(
            &mut self,
            Box::new(|offset| {
                res = Some(f(offset));
            }),
        )
        .await?;
        // Prevent `Transaction::drop` from running `on_abort` when `self` is dropped below.
        self.on_abort = None;
        Ok(res.expect("callback should have been called"))
    }

    /// Prepares to commit by upgrading transaction locks to write locks and waiting for active
    /// readers to finish.
    pub async fn commit_prepare(&self) {
        self.sink.lock_manager().commit_prepare(self).await;
    }
}

impl Drop for Transaction<'_> {
    fn drop(&mut self) {
        // Call the filesystem implementation of drop_transaction which should, as a minimum, call
        // LockManager's drop_transaction to ensure the locks are released.
        debug!(txn:? = &self; "Drop");
        let sink = self.sink.clone();
        if self.parent_transaction.is_none() {
            sink.transaction_limiter().sub();
        }
        sink.drop_transaction(self);
        if !self.committed {
            if let Some(on_abort) = self.on_abort.take() {
                on_abort();
            }
        }
    }
}

impl std::fmt::Debug for Transaction<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Transaction")
            .field("mutations", &self.mutations)
            .field("txn_locks", &self.txn_locks)
            .field("reservation", &self.metadata_reservation)
            .finish()
    }
}

pub enum BorrowedOrOwned<'a, T> {
    Borrowed(&'a T),
    Owned(T),
}

impl<T> Deref for BorrowedOrOwned<'_, T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        match self {
            BorrowedOrOwned::Borrowed(b) => b,
            BorrowedOrOwned::Owned(o) => &o,
        }
    }
}

impl<'a, T> From<&'a T> for BorrowedOrOwned<'a, T> {
    fn from(value: &'a T) -> Self {
        BorrowedOrOwned::Borrowed(value)
    }
}

impl<T> From<T> for BorrowedOrOwned<'_, T> {
    fn from(value: T) -> Self {
        BorrowedOrOwned::Owned(value)
    }
}

/// LockManager holds the locks that transactions might have taken.  A TransactionManager
/// implementation would typically have one of these.
///
/// Three different kinds of locks are supported.  There are read locks and write locks, which are
/// as one would expect.  The third kind of lock is a _transaction_ lock (which is also known as an
/// upgradeable read lock).  When first acquired, these block other writes (including other
/// transaction locks) but do not block reads.  When it is time to commit a transaction, these locks
/// are upgraded to full write locks (without ever dropping the lock) and then dropped after
/// committing (unless [`CommittedTransaction::continue_transaction`] is used).  This way, reads are
/// only blocked for the shortest possible time.  It follows that write locks should be used
/// sparingly.  Locks are granted in order with one exception: when a lock is in the initial
/// _transaction_ lock state (LockState::Locked), all read locks are allowed even if there are other
/// tasks waiting for the
/// lock.  The reason for this is because we allow read locks to be taken by tasks that have taken a
/// _transaction_ lock (i.e. recursion is allowed).  In other cases, such as when a writer is
/// waiting and there are only readers, readers will queue up behind the writer.
///
/// To summarize:
///
/// +-------------------------+-----------------+----------------+------------------+
/// |                         | While read_lock | While txn_lock | While write_lock |
/// |                         | is held         | is held        | is held          |
/// +-------------------------+-----------------+----------------+------------------+
/// | Can acquire read_lock?  | true            | true           | false            |
/// +-------------------------+-----------------+----------------+------------------+
/// | Can acquire txn_lock?   | true            | false          | false            |
/// +-------------------------+-----------------+----------------+------------------+
/// | Can acquire write_lock? | false           | false          | false            |
/// +-------------------------+-----------------+----------------+------------------+
///
/// The `*_sync` methods provide synchronous equivalents that block the calling thread without
/// requiring an active async executor.  Callers must not invoke them when a conflicting lock is
/// held by another task on the same single-threaded executor (blocking the thread would prevent
/// that task from running and releasing the lock).
#[derive(Default)]
pub struct LockManager {
    locks: Mutex<Locks>,
}

#[derive(Default)]
struct Locks {
    keys: HashMap<LockKey, LockEntry>,
}

impl Locks {
    fn drop_lock(&mut self, key: LockKey, state: LockState) {
        if let Entry::Occupied(mut occupied) = self.keys.entry(key) {
            let entry = occupied.get_mut();
            let wake = match state {
                LockState::ReadLock => {
                    entry.read_count -= 1;
                    entry.read_count == 0
                }
                // drop_write_locks currently depends on us treating Locked and WriteLock the same.
                LockState::Locked | LockState::WriteLock => {
                    entry.state = LockState::ReadLock;
                    true
                }
            };
            if wake {
                // SAFETY: The lock in `LockManager::locks` is held.
                unsafe {
                    entry.wake();
                }
                if entry.can_remove() {
                    occupied.remove_entry();
                }
            }
        } else {
            unreachable!();
        }
    }

    fn drop_read_locks(&mut self, lock_keys: LockKeys) {
        for lock in lock_keys.iter() {
            self.drop_lock(*lock, LockState::ReadLock);
        }
    }

    fn drop_write_locks(&mut self, lock_keys: LockKeys) {
        for lock in lock_keys.iter() {
            // This is a bit hacky, but this works for locks in either the Locked or WriteLock
            // states.
            self.drop_lock(*lock, LockState::WriteLock);
        }
    }

    // Downgrades locks from WriteLock to Locked.
    fn downgrade_locks(&mut self, lock_keys: &LockKeys) {
        for lock in lock_keys.iter() {
            // SAFETY: The lock in `LockManager::locks` is held.
            unsafe {
                self.keys.get_mut(lock).unwrap().downgrade_lock();
            }
        }
    }

    // Attempts to acquire `key` in `target_state` immediately.  Returns `None` if acquired, or
    // `Some(entry)` if the caller must enqueue a `LockWaiter` on the entry.
    fn try_lock(&mut self, key: LockKey, target_state: LockState) -> Option<&mut LockEntry> {
        match self.keys.entry(key) {
            Entry::Vacant(vacant) => {
                vacant.insert(LockEntry {
                    read_count: if target_state == LockState::ReadLock { 1 } else { 0 },
                    state: target_state,
                    head: ptr::null(),
                    tail: ptr::null(),
                });
                None
            }
            Entry::Occupied(occupied) => {
                let entry = occupied.into_mut();

                // SAFETY: We hold `LockManager::locks`.
                if unsafe { entry.is_allowed(target_state, entry.head.is_null()) } {
                    if target_state == LockState::ReadLock {
                        entry.read_count += 1;
                    } else {
                        entry.state = target_state;
                    }
                    None
                } else {
                    Some(entry)
                }
            }
        }
    }

    // Attempts to upgrade `key` from `Locked` to `WriteLock` immediately (or returns `None` if
    // already `WriteLock`).  Returns `Some(entry)` if active readers remain and the caller must
    // enqueue an upgrade `LockWaiter` at the head of the entry.
    fn try_upgrade(&mut self, key: LockKey) -> Option<&mut LockEntry> {
        let entry = self.keys.get_mut(&key).unwrap();

        // Callers may invoke `Transaction::commit_prepare` explicitly before committing (e.g. to
        // upgrade locks and verify invariants after disk I/O has finished).  Skipping keys already
        // in `LockState::WriteLock` makes `commit_prepare` idempotent when called again during
        // `commit_transaction`.
        if entry.state == LockState::WriteLock {
            return None;
        }
        assert_eq!(entry.state, LockState::Locked);

        if entry.read_count == 0 {
            entry.state = LockState::WriteLock;
            None
        } else {
            Some(entry)
        }
    }

    // Cleans up a `LockWaiter` that was cancelled or aborted before returning the lock to its
    // caller.
    //
    // # Safety
    //
    // `waiter` must have been enqueued on its entry and not yet cleaned up.
    unsafe fn cleanup_waiter(&mut self, waiter: &LockWaiter) {
        // SAFETY: We hold `LockManager::locks`.
        unsafe {
            if (*waiter.state.get()).is_acquired() {
                // We acquired the lock, but didn't actually run, so we must drop the lock.
                if waiter.is_upgrade {
                    self.keys.get_mut(&waiter.key).unwrap().downgrade_lock();
                } else {
                    self.drop_lock(waiter.key, waiter.target_state);
                }
            } else {
                // We haven't acquired the lock yet, so remove ourself from the waiter list.
                self.keys.get_mut(&waiter.key).unwrap().remove_waiter(waiter);
            }
        }
    }
}

#[derive(Debug)]
struct LockEntry {
    // In the states that allow readers (ReadLock, Locked), this count can be non-zero
    // to indicate the number of active readers.
    read_count: u64,

    // The state of the lock (see below).
    state: LockState,

    // A doubly-linked list of waiters that should be woken when they have been granted the lock.
    // New waiters are usually chained on to tail, with the exception being the case where a lock
    // in state Locked is to be upgraded to WriteLock, but can't because there are readers.  It
    // might be possible to use intrusive-collections in the future.
    head: *const LockWaiter,
    tail: *const LockWaiter,
}

unsafe impl Send for LockEntry {}

// Represents a node in the waiter list.  It is only safe to access the members wrapped by
// UnsafeCell when LockManager's `locks` member is locked.
struct LockWaiter {
    // The next and previous pointers in the doubly-linked list.
    next: UnsafeCell<*const LockWaiter>,
    prev: UnsafeCell<*const LockWaiter>,

    // Holds the lock key for this waiter.  This is required so that we can find the associated
    // `LockEntry`.
    key: LockKey,

    // The state of this waiter and how to wake it once the lock is acquired.
    state: UnsafeCell<WaiterState>,

    // The target state for this waiter.
    target_state: LockState,

    // True if this is an upgrade.
    is_upgrade: bool,

    // We need to be pinned because these form part of the linked list.
    _pin: PhantomPinned,
}

enum WaiterState {
    // This is the initial state before an async waiter has been first polled.
    Pending,

    // Once polled, this contains the async task's `Waker`.
    Async(Waker),

    // A synchronous waiter blocked on a stack-local `Condvar`.  The pointer remains valid until
    // the waiter observes `WaiterState::Acquired` (or unlinks itself via `cleanup_waiter`) while
    // holding `LockManager::locks`.
    Sync(NonNull<Condvar>),

    // The lock has been granted to this waiter (and the task/thread has been woken).
    Acquired,
}

impl WaiterState {
    fn is_acquired(&self) -> bool {
        matches!(self, WaiterState::Acquired)
    }
}

unsafe impl Send for LockWaiter {}
unsafe impl Sync for LockWaiter {}

impl LockWaiter {
    fn new_lock(key: LockKey, target_state: LockState, state: WaiterState) -> Self {
        Self {
            next: UnsafeCell::new(ptr::null()),
            prev: UnsafeCell::new(ptr::null()),
            key,
            state: UnsafeCell::new(state),
            target_state,
            is_upgrade: false,
            _pin: PhantomPinned,
        }
    }

    fn new_upgrade(key: LockKey, state: WaiterState) -> Self {
        Self {
            next: UnsafeCell::new(ptr::null()),
            prev: UnsafeCell::new(ptr::null()),
            key,
            state: UnsafeCell::new(state),
            target_state: LockState::WriteLock,
            is_upgrade: true,
            _pin: PhantomPinned,
        }
    }

    // Waits asynchronously until the lock is acquired.
    //
    // # Safety
    //
    // `self` must be enqueued on `manager` and not yet cleaned up.
    async unsafe fn wait(&self, manager: &LockManager) {
        // We must guard against the future being dropped.
        let waiter_guard = scopeguard::guard((), |_| {
            let mut locks = manager.locks.lock();

            // SAFETY: We've acquired `manager.locks`, and the caller guarantees `self` is
            // enqueued on `manager`.
            unsafe { locks.cleanup_waiter(self) };
        });

        poll_fn(|cx| {
            let _locks = manager.locks.lock();

            // SAFETY: We've acquired `manager.locks`.
            unsafe {
                if (*self.state.get()).is_acquired() {
                    Poll::Ready(())
                } else {
                    *self.state.get() = WaiterState::Async(cx.waker().clone());
                    Poll::Pending
                }
            }
        })
        .await;

        ScopeGuard::into_inner(waiter_guard);
    }

    // Enqueues a synchronous waiter on `locks` for `key` and drives `step` until acquired.
    fn enqueue_and_wait_sync_loop(
        locks: &mut MutexGuard<'_, Locks>,
        key: LockKey,
        target_state: LockState,
        is_upgrade: bool,
        mut step: impl FnMut(&mut MutexGuard<'_, Locks>, &Condvar),
    ) {
        let condvar = Condvar::new();
        let waiter_state = WaiterState::Sync(NonNull::from(&condvar));
        let waiter = if is_upgrade {
            LockWaiter::new_upgrade(key, waiter_state)
        } else {
            LockWaiter::new_lock(key, target_state, waiter_state)
        };
        let entry = locks.keys.get_mut(&key).unwrap();

        // SAFETY: `locks` is held, `waiter` is newly created, and both `waiter` and `condvar`
        // remain pinned on this stack frame until either `WaiterState::Acquired` is observed under
        // `locks` or the `ScopeGuard` below removes `waiter` on unwind.
        unsafe {
            if is_upgrade {
                entry.enqueue_head(&waiter);
            } else {
                entry.enqueue_tail(&waiter);
            }
        }

        // Guard against unwinds (e.g. host timeout panic or `on_timeout` panic).
        // `MutexGuard::unlocked` re-acquires the mutex even on unwind, so `locks` is guaranteed
        // held when this drop closure runs.
        let mut locks = scopeguard::guard(locks, |locks| {
            // SAFETY: `locks` is held and `waiter` was enqueued above.
            unsafe { locks.cleanup_waiter(&waiter) };
        });

        // SAFETY: We hold `locks`.
        while unsafe { !(*waiter.state.get()).is_acquired() } {
            step(*locks, &condvar);
        }

        ScopeGuard::into_inner(locks);
    }

    // Enqueues a synchronous waiter on `locks` and waits until acquired, calling `on_timeout`
    // (with `locks` unlocked) whenever `timeout` elapses without acquiring the lock.
    #[cfg(any(debug_assertions, test))]
    fn enqueue_and_wait_sync_with_timeout(
        locks: &mut MutexGuard<'_, Locks>,
        key: LockKey,
        target_state: LockState,
        is_upgrade: bool,
        timeout: Duration,
        on_timeout: &mut impl FnMut(),
    ) {
        let mut deadline: Option<Instant> = None;
        let mut timed_out = false;
        Self::enqueue_and_wait_sync_loop(locks, key, target_state, is_upgrade, |locks, condvar| {
            if timed_out {
                MutexGuard::unlocked(locks, &mut *on_timeout);
                timed_out = false;
                deadline = None;
                return;
            }
            let remaining = match deadline {
                Some(deadline) => deadline.saturating_duration_since(Instant::now()),
                None => {
                    if timeout.is_zero() {
                        MutexGuard::unlocked(locks, &mut *on_timeout);
                        return;
                    }
                    deadline = Some(Instant::now() + timeout);
                    timeout
                }
            };
            if remaining.is_zero() {
                MutexGuard::unlocked(locks, &mut *on_timeout);
                deadline = None;
            } else if condvar.wait_for(locks, remaining).timed_out() {
                // Defer `on_timeout` to the next loop iteration so `is_acquired()` is re-checked
                // first in case the lock was granted while timing out.
                timed_out = true;
            }
        });
    }

    // Enqueues a synchronous waiter and blocks until acquired.  Outlined as cold so the
    // uncontended fast path keeps a minimal stack frame.
    #[cold]
    #[inline(never)]
    fn enqueue_and_wait_sync(
        locks: &mut MutexGuard<'_, Locks>,
        key: LockKey,
        target_state: LockState,
        is_upgrade: bool,
        #[cfg(debug_assertions)] location: &Location<'_>,
    ) {
        #[cfg(debug_assertions)]
        Self::enqueue_and_wait_sync_with_timeout(
            locks,
            key,
            target_state,
            is_upgrade,
            ASSERT_NOT_TOO_LONG_TIMEOUT,
            &mut || {
                debug_assert_not_too_long::on_timeout(location, "LockManager sync lock timed out");
            },
        );
        #[cfg(not(debug_assertions))]
        Self::enqueue_and_wait_sync_loop(locks, key, target_state, is_upgrade, |locks, condvar| {
            condvar.wait(locks);
        });
    }
}

#[derive(Copy, Clone, Debug, PartialEq)]
enum LockState {
    // In this state, there are only readers.
    ReadLock,

    // This state is used for transactions to lock other writers (including other transactions), but
    // it still allows readers.
    Locked,

    // A writer has exclusive access; all other readers and writers are blocked.
    WriteLock,
}

impl LockManager {
    /// Acquires the locks.  It is the caller's responsibility to ensure that drop_transaction is
    /// called when a transaction is dropped i.e. the filesystem's drop_transaction method should
    /// call LockManager's drop_transaction method.
    pub async fn txn_lock<'a>(&'a self, lock_keys: LockKeys) -> TransactionLocks<'a> {
        TransactionLocks(
            debug_assert_not_too_long!(self.lock(lock_keys, LockState::Locked)).right().unwrap(),
        )
    }

    /// Synchronous equivalent of [`LockManager::txn_lock`] that blocks the calling thread until
    /// the transaction locks are acquired.  See [`LockManager`] for executor caveats.
    #[cfg_attr(debug_assertions, track_caller)]
    pub fn txn_lock_sync<'a>(&'a self, lock_keys: LockKeys) -> TransactionLocks<'a> {
        TransactionLocks(WriteGuard {
            manager: self.into(),
            lock_keys: self.lock_sync(lock_keys, LockState::Locked),
        })
    }

    // `target_state` indicates the kind of lock required.  ReadLock means acquire a read lock.
    // Locked means lock other writers, but still allow readers.  WriteLock means acquire a write
    // lock.
    async fn lock<'a>(
        &'a self,
        mut lock_keys: LockKeys,
        target_state: LockState,
    ) -> Either<ReadGuard<'a>, WriteGuard<'a>> {
        lock_keys.sort_unstable();
        lock_keys.dedup();
        let mut guard = match target_state {
            LockState::ReadLock => Left(ReadGuard {
                manager: self.into(),
                lock_keys: LockKeys::with_capacity(lock_keys.len()),
            }),
            LockState::Locked | LockState::WriteLock => Right(WriteGuard {
                manager: self.into(),
                lock_keys: LockKeys::with_capacity(lock_keys.len()),
            }),
        };
        let guard_keys = match &mut guard {
            Left(g) => &mut g.lock_keys,
            Right(g) => &mut g.lock_keys,
        };
        for lock in lock_keys.iter() {
            let lock_waiter = None;
            pin_mut!(lock_waiter);
            {
                let mut locks = self.locks.lock();
                if let Some(entry) = locks.try_lock(*lock, target_state) {
                    // Initialise a waiter and push it on the tail of the list.
                    // SAFETY: `lock_waiter` isn't used prior to this point.
                    unsafe {
                        *lock_waiter.as_mut().get_unchecked_mut() =
                            Some(LockWaiter::new_lock(*lock, target_state, WaiterState::Pending));
                    }
                    let waiter = (*lock_waiter).as_ref().unwrap();

                    // SAFETY: `self.locks` is held, `lock_waiter` is newly created, and it stays
                    // pinned until `waiter.wait(self)` completes or cleans it up on drop.
                    unsafe { entry.enqueue_tail(waiter) };
                }
            }
            if let Some(waiter) = &*lock_waiter {
                // SAFETY: `waiter` was enqueued on `self` above and has not been cleaned up.
                unsafe { waiter.wait(self).await };
            }
            guard_keys.push(*lock);
        }
        guard
    }

    // Synchronously acquires `lock_keys` in `target_state` (sorted and deduplicated) and returns
    // the acquired keys.  For any contended key, invokes `on_contend`, which must block until
    // `key` has been granted in `target_state` (returning with `locks` held) or unwind.  If
    // `on_contend` unwinds, any keys already acquired are automatically released.
    fn lock_sync_with(
        &self,
        mut lock_keys: LockKeys,
        target_state: LockState,
        mut on_contend: impl FnMut(&mut MutexGuard<'_, Locks>, LockKey),
    ) -> LockKeys {
        if lock_keys.len() == 0 {
            return lock_keys;
        }
        lock_keys.sort_unstable();
        lock_keys.dedup();

        // Reuse `lock_keys` in place (avoiding a second `Vec` allocation) while guarding against
        // unwinds so any keys already acquired before a panic are released.  Declare `acquired`
        // *before* `locks` so `locks` drops first on unwind before the guard re-acquires
        // `self.locks`.
        let mut acquired = scopeguard::guard((lock_keys, 0usize), |(mut lock_keys, count)| {
            lock_keys.truncate(count);
            let mut locks = self.locks.lock();
            match target_state {
                LockState::ReadLock => locks.drop_read_locks(lock_keys),
                LockState::Locked | LockState::WriteLock => locks.drop_write_locks(lock_keys),
            }
        });
        let mut locks = self.locks.lock();
        let count = acquired.0.len();
        for i in 0..count {
            let lock = acquired.0.as_slice()[i];
            if locks.try_lock(lock, target_state).is_some() {
                on_contend(&mut locks, lock);
            }
            acquired.1 += 1;
        }
        ScopeGuard::into_inner(acquired).0
    }

    #[cfg_attr(debug_assertions, track_caller)]
    fn lock_sync(&self, lock_keys: LockKeys, target_state: LockState) -> LockKeys {
        #[cfg(debug_assertions)]
        let location = Location::caller();
        self.lock_sync_with(lock_keys, target_state, |locks, key| {
            LockWaiter::enqueue_and_wait_sync(
                locks,
                key,
                target_state,
                false,
                #[cfg(debug_assertions)]
                location,
            );
        })
    }

    /// This should be called by the filesystem's drop_transaction implementation.
    pub fn drop_transaction(&self, transaction: &mut Transaction<'_>) {
        let mut locks = self.locks.lock();
        locks.drop_write_locks(std::mem::take(&mut transaction.txn_locks));
    }

    /// Prepares to commit by waiting for readers to finish.
    pub async fn commit_prepare(&self, transaction: &Transaction<'_>) {
        self.commit_prepare_keys(&transaction.txn_locks).await;
    }

    /// Synchronous equivalent of [`LockManager::commit_prepare`] that blocks the calling thread
    /// until all readers on the transaction's locks have finished.  See [`LockManager`] for
    /// executor caveats.
    #[cfg_attr(debug_assertions, track_caller)]
    pub fn commit_prepare_sync(&self, transaction: &Transaction<'_>) {
        self.commit_prepare_keys_sync(&transaction.txn_locks);
    }

    async fn commit_prepare_keys(&self, lock_keys: &LockKeys) {
        for lock in lock_keys.iter() {
            let lock_waiter = None;
            pin_mut!(lock_waiter);
            {
                let mut locks = self.locks.lock();
                if let Some(entry) = locks.try_upgrade(*lock) {
                    // Initialise a waiter and push it on the head of the list.
                    // SAFETY: `lock_waiter` isn't used prior to this point.
                    unsafe {
                        *lock_waiter.as_mut().get_unchecked_mut() =
                            Some(LockWaiter::new_upgrade(*lock, WaiterState::Pending));
                    }
                    let waiter = (*lock_waiter).as_ref().unwrap();

                    // SAFETY: `self.locks` is held, `lock_waiter` is newly created, and it stays
                    // pinned until `waiter.wait(self)` completes or cleans it up on drop.
                    unsafe { entry.enqueue_head(waiter) };
                }
            }

            if let Some(waiter) = &*lock_waiter {
                // SAFETY: `waiter` was enqueued on `self` above and has not been cleaned up.
                unsafe { waiter.wait(self).await };
            }
        }
    }

    #[cfg_attr(debug_assertions, track_caller)]
    fn commit_prepare_keys_sync(&self, lock_keys: &LockKeys) {
        if lock_keys.len() == 0 {
            return;
        }
        #[cfg(debug_assertions)]
        let location = Location::caller();
        let mut locks = self.locks.lock();
        for lock in lock_keys.iter() {
            if locks.try_upgrade(*lock).is_some() {
                LockWaiter::enqueue_and_wait_sync(
                    &mut locks,
                    *lock,
                    LockState::WriteLock,
                    true,
                    #[cfg(debug_assertions)]
                    location,
                );
            }
        }
    }

    /// Acquires a read lock for the given keys.  Read locks are only blocked whilst a transaction
    /// is being committed for the same locks.  They are only necessary where consistency is
    /// required between different mutations within a transaction.  For example, a write might
    /// change the size and extents for an object, in which case a read lock is required so that
    /// observed size and extents are seen together or not at all.
    pub async fn read_lock<'a>(&'a self, lock_keys: LockKeys) -> ReadGuard<'a> {
        debug_assert_not_too_long!(self.lock(lock_keys, LockState::ReadLock)).left().unwrap()
    }

    /// Acquires a write lock for the given keys.  Write locks provide exclusive access to the
    /// requested lock keys.
    pub async fn write_lock<'a>(&'a self, lock_keys: LockKeys) -> WriteGuard<'a> {
        debug_assert_not_too_long!(self.lock(lock_keys, LockState::WriteLock)).right().unwrap()
    }

    /// Synchronous equivalent of [`LockManager::read_lock`] that blocks the calling thread until
    /// the read lock is acquired.  See [`LockManager`] for executor caveats.
    #[cfg_attr(debug_assertions, track_caller)]
    pub fn read_lock_sync<'a>(&'a self, lock_keys: LockKeys) -> ReadGuard<'a> {
        ReadGuard {
            manager: self.into(),
            lock_keys: self.lock_sync(lock_keys, LockState::ReadLock),
        }
    }

    /// Synchronous equivalent of [`LockManager::write_lock`] that blocks the calling thread until
    /// the write lock is acquired.  See [`LockManager`] for executor caveats.
    #[cfg_attr(debug_assertions, track_caller)]
    pub fn write_lock_sync<'a>(&'a self, lock_keys: LockKeys) -> WriteGuard<'a> {
        WriteGuard {
            manager: self.into(),
            lock_keys: self.lock_sync(lock_keys, LockState::WriteLock),
        }
    }

    /// Downgrades locks from the WriteLock state to Locked state.  This will panic if the locks are
    /// not in the WriteLock state.
    pub fn downgrade_locks(&self, lock_keys: &LockKeys) {
        self.locks.lock().downgrade_locks(lock_keys);
    }
}

// These unsafe functions require that `locks` in LockManager is locked.
impl LockEntry {
    // Pushes `waiter` onto the tail of this entry's waiter list.
    //
    // # Safety
    //
    // - `LockManager::locks` must be held.
    // - `waiter` must not already be enqueued on any entry.
    // - `waiter` must remain pinned at its current memory address until it has acquired the lock
    //   (observed `WaiterState::Acquired` under `LockManager::locks`) or been removed via
    //   `Locks::cleanup_waiter`.
    // - If `waiter.state` is `WaiterState::Sync(condvar)`, the pointed-to `Condvar` must remain
    //   alive and valid for shared access for the same duration.
    unsafe fn enqueue_tail(&mut self, waiter: &LockWaiter) {
        // SAFETY: The caller holds `LockManager::locks` and upholds the pinning invariant.
        unsafe {
            *waiter.prev.get() = self.tail;
            *waiter.next.get() = ptr::null();
            if self.tail.is_null() {
                self.head = waiter;
            } else {
                *(*self.tail).next.get() = waiter;
            }
            self.tail = waiter;
        }
    }

    // Pushes `waiter` onto the head of this entry's waiter list (used for upgrades).
    //
    // # Safety
    //
    // - `LockManager::locks` must be held.
    // - `waiter` must not already be enqueued on any entry.
    // - `waiter` must remain pinned at its current memory address until it has acquired the lock
    //   (observed `WaiterState::Acquired` under `LockManager::locks`) or been removed via
    //   `Locks::cleanup_waiter`.
    // - If `waiter.state` is `WaiterState::Sync(condvar)`, the pointed-to `Condvar` must remain
    //   alive and valid for shared access for the same duration.
    unsafe fn enqueue_head(&mut self, waiter: &LockWaiter) {
        // SAFETY: The caller holds `LockManager::locks` and upholds the pinning invariant.
        unsafe {
            *waiter.next.get() = self.head;
            *waiter.prev.get() = ptr::null();
            if self.head.is_null() {
                self.tail = waiter;
            } else {
                *(*self.head).prev.get() = waiter;
            }
            self.head = waiter;
        }
    }

    unsafe fn wake(&mut self) {
        // If the lock's state is WriteLock, or there's nothing waiting, return early.
        if self.head.is_null() || self.state == LockState::WriteLock {
            return;
        }

        let waiter = unsafe { &*self.head };

        if waiter.is_upgrade {
            if self.read_count > 0 {
                return;
            }
        } else if !unsafe { self.is_allowed(waiter.target_state, true) } {
            return;
        }

        unsafe { self.pop_and_wake() };

        // If the waiter was a write lock, we can't wake any more up, but otherwise, we can keep
        // waking up readers.
        if waiter.target_state == LockState::WriteLock {
            return;
        }

        while !self.head.is_null() && unsafe { (*self.head).target_state } == LockState::ReadLock {
            unsafe { self.pop_and_wake() };
        }
    }

    unsafe fn pop_and_wake(&mut self) {
        let waiter = unsafe { &*self.head };

        // Pop the waiter.
        self.head = unsafe { *waiter.next.get() };
        if self.head.is_null() {
            self.tail = ptr::null()
        } else {
            unsafe { *(*self.head).prev.get() = ptr::null() };
        }

        // Adjust our state accordingly.
        if waiter.target_state == LockState::ReadLock {
            self.read_count += 1;
        } else {
            self.state = waiter.target_state;
        }

        // Now wake the task or thread.
        match mem::replace(unsafe { &mut *waiter.state.get() }, WaiterState::Acquired) {
            WaiterState::Async(waker) => waker.wake(),
            WaiterState::Sync(condvar) => {
                // SAFETY: Sync waiters keep `condvar` alive on their stack until they observe
                // `WaiterState::Acquired` under `LockManager::locks`, which we currently hold.
                unsafe { condvar.as_ref().notify_one() };
            }
            WaiterState::Pending => {}
            WaiterState::Acquired => unreachable!(),
        }
    }

    fn can_remove(&self) -> bool {
        self.state == LockState::ReadLock && self.read_count == 0
    }

    unsafe fn remove_waiter(&mut self, waiter: &LockWaiter) {
        unsafe {
            let is_first = (*waiter.prev.get()).is_null();
            if is_first {
                self.head = *waiter.next.get();
            } else {
                *(**waiter.prev.get()).next.get() = *waiter.next.get();
            }
            if (*waiter.next.get()).is_null() {
                self.tail = *waiter.prev.get();
            } else {
                *(**waiter.next.get()).prev.get() = *waiter.prev.get();
            }
            if is_first {
                // We must call wake in case we erased a pending write lock and readers can now
                // proceed.
                self.wake();
            }
        }
    }

    // Returns whether or not a lock with given `target_state` can proceed.  `is_head` should be
    // true if this is something at the head of the waiter list (or the waiter list is empty) and
    // false if there are other items on the waiter list that are prior.
    unsafe fn is_allowed(&self, target_state: LockState, is_head: bool) -> bool {
        match self.state {
            LockState::ReadLock => {
                // Allow ReadLock and Locked so long as nothing else is waiting.
                (self.read_count == 0
                    || target_state == LockState::Locked
                    || target_state == LockState::ReadLock)
                    && is_head
            }
            LockState::Locked => {
                // Always allow reads unless there's an upgrade waiting.  We have to
                // always allow reads in this state because tasks that have locks in
                // the Locked state can later try and acquire ReadLock.
                target_state == LockState::ReadLock
                    && (is_head || unsafe { !(*self.head).is_upgrade })
            }
            LockState::WriteLock => false,
        }
    }

    unsafe fn downgrade_lock(&mut self) {
        assert_eq!(std::mem::replace(&mut self.state, LockState::Locked), LockState::WriteLock);
        unsafe { self.wake() };
    }
}

#[must_use]
pub struct ReadGuard<'a> {
    manager: LockManagerRef<'a>,
    lock_keys: LockKeys,
}

impl ReadGuard<'_> {
    pub fn fs(&self) -> Option<&Arc<dyn Filesystem>> {
        if let LockManagerRef::Owned(fs) = &self.manager { Some(fs) } else { None }
    }

    pub fn into_owned(mut self, fs: Arc<dyn Filesystem>) -> ReadGuard<'static> {
        ReadGuard {
            manager: LockManagerRef::Owned(fs),
            lock_keys: std::mem::replace(&mut self.lock_keys, LockKeys::None),
        }
    }
}

impl Drop for ReadGuard<'_> {
    fn drop(&mut self) {
        let mut locks = self.manager.locks.lock();
        locks.drop_read_locks(std::mem::take(&mut self.lock_keys));
    }
}

impl fmt::Debug for ReadGuard<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReadGuard")
            .field("manager", &(&self.manager as *const _))
            .field("lock_keys", &self.lock_keys)
            .finish()
    }
}

#[must_use]
pub struct WriteGuard<'a> {
    manager: LockManagerRef<'a>,
    lock_keys: LockKeys,
}

impl WriteGuard<'_> {
    pub fn into_owned(mut self, fs: Arc<dyn Filesystem>) -> WriteGuard<'static> {
        WriteGuard {
            manager: LockManagerRef::Owned(fs),
            lock_keys: std::mem::replace(&mut self.lock_keys, LockKeys::None),
        }
    }
}

impl Drop for WriteGuard<'_> {
    fn drop(&mut self) {
        let mut locks = self.manager.locks.lock();
        locks.drop_write_locks(std::mem::take(&mut self.lock_keys));
    }
}

impl fmt::Debug for WriteGuard<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WriteGuard")
            .field("manager", &(&self.manager as *const _))
            .field("lock_keys", &self.lock_keys)
            .finish()
    }
}

enum LockManagerRef<'a> {
    Borrowed(&'a LockManager),
    Owned(Arc<dyn Filesystem>),
}

impl Deref for LockManagerRef<'_> {
    type Target = LockManager;

    fn deref(&self) -> &Self::Target {
        match self {
            LockManagerRef::Borrowed(m) => m,
            LockManagerRef::Owned(f) => f.lock_manager(),
        }
    }
}

impl<'a> From<&'a LockManager> for LockManagerRef<'a> {
    fn from(value: &'a LockManager) -> Self {
        LockManagerRef::Borrowed(value)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AssocObj, AssociatedObject, AttributeId, LockKey, LockKeys, LockManager, LockState,
        LockWaiter, Mutation, ObjectItem, ObjectManager, ObjectMutationIterator,
        ObjectStoreMutation, Options, ReservationOptions, Transaction,
        TransactionConcurrencyLimiter, TransactionSink, TxnMutation, WaiterState,
    };
    use crate::filesystem::FxFilesystem;
    use crate::object_store::allocator::{Reservation, ReservationOwner};
    use crate::object_store::directory::Directory;
    use crate::object_store::object_record::{ObjectAttributes, ObjectDescriptor};
    use crate::object_store::volume::root_volume;
    use crate::object_store::{
        AttributeKey, BytesAndNodes, ChildValue, DirType, EncryptionKeys, NewChildStoreOptions,
        ObjectKey, ObjectKind, ObjectValue, ProjectId,
    };
    use anyhow::Error;
    use async_trait::async_trait;
    use fuchsia_async as fasync;
    use fuchsia_sync::Mutex;
    use futures::channel::oneshot::channel;
    use futures::future::FutureExt;
    use futures::stream::FuturesUnordered;
    use futures::{StreamExt, join, pin_mut};
    use std::collections::BTreeSet;
    #[cfg(panic = "unwind")]
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, mpsc};
    use std::task::Poll;
    use std::thread;
    use std::time::{Duration, Instant};
    use storage_device::DeviceHolder;
    use storage_device::fake_device::FakeDevice;

    #[fuchsia::test]
    async fn test_simple() {
        let device = DeviceHolder::new(FakeDevice::new(4096, 1024));
        let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
        let mut t = fs
            .root_store()
            .new_transaction(lock_keys![], Options::default())
            .await
            .expect("new_transaction failed");
        t.add(1, Mutation::BeginFlush);
        assert!(!t.is_empty());
    }

    #[fuchsia::test]
    async fn test_locks() {
        let device = DeviceHolder::new(FakeDevice::new(4096, 1024));
        let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
        let (send1, recv1) = channel();
        let (send2, recv2) = channel();
        let (send3, recv3) = channel();
        let done = Mutex::new(false);
        let mut futures = FuturesUnordered::new();
        futures.push(
            async {
                let _t = fs
                    .root_store()
                    .new_transaction(
                        lock_keys![LockKey::object_attribute(1, 2, AttributeId::TEST_ID)],
                        Options::default(),
                    )
                    .await
                    .expect("new_transaction failed");
                send1.send(()).unwrap(); // Tell the next future to continue.
                send3.send(()).unwrap(); // Tell the last future to continue.
                recv2.await.unwrap();
                // This is a halting problem so all we can do is sleep.
                fasync::Timer::new(Duration::from_millis(100)).await;
                assert!(!*done.lock());
            }
            .boxed(),
        );
        futures.push(
            async {
                recv1.await.unwrap();
                // This should not block since it is a different key.
                let _t = fs
                    .root_store()
                    .new_transaction(
                        lock_keys![LockKey::object_attribute(2, 2, AttributeId::TEST_ID)],
                        Options::default(),
                    )
                    .await
                    .expect("new_transaction failed");
                // Tell the first future to continue.
                send2.send(()).unwrap();
            }
            .boxed(),
        );
        futures.push(
            async {
                // This should block until the first future has completed.
                recv3.await.unwrap();
                let _t = fs
                    .root_store()
                    .new_transaction(
                        lock_keys![LockKey::object_attribute(1, 2, AttributeId::TEST_ID)],
                        Options::default(),
                    )
                    .await;
                *done.lock() = true;
            }
            .boxed(),
        );
        while let Some(()) = futures.next().await {}
    }

    #[fuchsia::test]
    async fn test_read_lock_after_write_lock() {
        let device = DeviceHolder::new(FakeDevice::new(4096, 1024));
        let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
        let (send1, recv1) = channel();
        let (send2, recv2) = channel();
        let done = Mutex::new(false);
        join!(
            async {
                let t = fs
                    .root_store()
                    .new_transaction(
                        lock_keys![LockKey::object_attribute(1, 2, AttributeId::TEST_ID)],
                        Options::default(),
                    )
                    .await
                    .expect("new_transaction failed");
                send1.send(()).unwrap(); // Tell the next future to continue.
                recv2.await.unwrap();
                t.commit().await.expect("commit failed");
                *done.lock() = true;
            },
            async {
                recv1.await.unwrap();
                // Reads should not be blocked until the transaction is committed.
                let _guard = fs
                    .lock_manager()
                    .read_lock(lock_keys![LockKey::object_attribute(1, 2, AttributeId::TEST_ID)])
                    .await;
                // Tell the first future to continue.
                send2.send(()).unwrap();
                // It shouldn't proceed until we release our read lock, but it's a halting
                // problem, so sleep.
                fasync::Timer::new(Duration::from_millis(100)).await;
                assert!(!*done.lock());
            },
        );
    }

    #[fuchsia::test]
    async fn test_write_lock_after_read_lock() {
        let device = DeviceHolder::new(FakeDevice::new(4096, 1024));
        let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
        let (send1, recv1) = channel();
        let (send2, recv2) = channel();
        let done = Mutex::new(false);
        join!(
            async {
                // Reads should not be blocked until the transaction is committed.
                let _guard = fs
                    .lock_manager()
                    .read_lock(lock_keys![LockKey::object_attribute(1, 2, AttributeId::TEST_ID)])
                    .await;
                // Tell the next future to continue and then wait.
                send1.send(()).unwrap();
                recv2.await.unwrap();
                // It shouldn't proceed until we release our read lock, but it's a halting
                // problem, so sleep.
                fasync::Timer::new(Duration::from_millis(100)).await;
                assert!(!*done.lock());
            },
            async {
                recv1.await.unwrap();
                let t = fs
                    .root_store()
                    .new_transaction(
                        lock_keys![LockKey::object_attribute(1, 2, AttributeId::TEST_ID)],
                        Options::default(),
                    )
                    .await
                    .expect("new_transaction failed");
                send2.send(()).unwrap(); // Tell the first future to continue;
                t.commit().await.expect("commit failed");
                *done.lock() = true;
            },
        );
    }

    #[fuchsia::test]
    async fn test_drop_uncommitted_transaction() {
        let device = DeviceHolder::new(FakeDevice::new(4096, 1024));
        let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
        let key = lock_keys![LockKey::object(1, 1)];

        // Dropping while there's a reader.
        {
            let _write_lock = fs
                .root_store()
                .new_transaction(key.clone(), Options::default())
                .await
                .expect("new_transaction failed");
            let _read_lock = fs.lock_manager().read_lock(key.clone()).await;
        }
        // Dropping while there's no reader.
        {
            let _write_lock = fs
                .root_store()
                .new_transaction(key.clone(), Options::default())
                .await
                .expect("new_transaction failed");
        }
        // Make sure we can take the lock again (i.e. it was actually released).
        fs.root_store()
            .new_transaction(key.clone(), Options::default())
            .await
            .expect("new_transaction failed");
    }

    #[fuchsia::test]
    async fn test_drop_waiting_write_lock() {
        let manager = LockManager::default();
        let keys = lock_keys![LockKey::object(1, 1)];
        {
            let _guard = manager.lock(keys.clone(), LockState::ReadLock).await;
            if let Poll::Ready(_) =
                futures::poll!(manager.lock(keys.clone(), LockState::WriteLock).boxed())
            {
                assert!(false);
            }
        }
        let _ = manager.lock(keys, LockState::WriteLock).await;
    }

    #[fuchsia::test]
    async fn test_write_lock_blocks_everything() {
        let manager = LockManager::default();
        let keys = lock_keys![LockKey::object(1, 1)];
        {
            let _guard = manager.lock(keys.clone(), LockState::WriteLock).await;
            if let Poll::Ready(_) =
                futures::poll!(manager.lock(keys.clone(), LockState::WriteLock).boxed())
            {
                assert!(false);
            }
            if let Poll::Ready(_) =
                futures::poll!(manager.lock(keys.clone(), LockState::ReadLock).boxed())
            {
                assert!(false);
            }
        }
        {
            let _guard = manager.lock(keys.clone(), LockState::WriteLock).await;
        }
        {
            let _guard = manager.lock(keys, LockState::ReadLock).await;
        }
    }

    #[fuchsia::test]
    async fn test_downgrade_locks() {
        let manager = LockManager::default();
        let keys = lock_keys![LockKey::object(1, 1)];
        let _guard = manager.txn_lock(keys.clone()).await;
        manager.commit_prepare_keys(&keys).await;

        // Use FuturesUnordered so that we can check that the waker is woken.
        let mut read_lock: FuturesUnordered<_> =
            std::iter::once(manager.read_lock(keys.clone())).collect();

        // Trying to acquire a read lock now should be blocked.
        assert!(futures::poll!(read_lock.next()).is_pending());

        manager.downgrade_locks(&keys);

        // After downgrading, it should be possible to take a read lock.
        assert!(futures::poll!(read_lock.next()).is_ready());
    }

    #[fuchsia::test]
    async fn test_dropped_write_lock_wakes() {
        let manager = LockManager::default();
        let keys = lock_keys![LockKey::object(1, 1)];
        let _guard = manager.lock(keys.clone(), LockState::ReadLock).await;
        let mut read_lock = FuturesUnordered::new();
        read_lock.push(manager.lock(keys.clone(), LockState::ReadLock));

        {
            let write_lock = manager.lock(keys, LockState::WriteLock);
            pin_mut!(write_lock);

            // The write lock should be blocked because of the read lock.
            assert!(futures::poll!(write_lock).is_pending());

            // Another read lock should be blocked because of the write lock.
            assert!(futures::poll!(read_lock.next()).is_pending());
        }

        // Dropping the write lock should allow the read lock to proceed.
        assert!(futures::poll!(read_lock.next()).is_ready());
    }

    #[fuchsia::test]
    async fn test_drop_upgrade() {
        let manager = LockManager::default();
        let keys = lock_keys![LockKey::object(1, 1)];
        let _guard = manager.lock(keys.clone(), LockState::Locked).await;

        {
            let commit_prepare = manager.commit_prepare_keys(&keys);
            pin_mut!(commit_prepare);
            let _read_guard = manager.lock(keys.clone(), LockState::ReadLock).await;
            assert!(futures::poll!(commit_prepare).is_pending());

            // Now we test dropping read_guard which should wake commit_prepare and
            // then dropping commit_prepare.
        }

        // We should be able to still commit_prepare.
        manager.commit_prepare_keys(&keys).await;
    }

    #[fuchsia::test]
    async fn test_woken_upgrade_blocks_reads() {
        let manager = LockManager::default();
        let keys = lock_keys![LockKey::object(1, 1)];
        // Start with a transaction lock.
        let guard = manager.lock(keys.clone(), LockState::Locked).await;

        // Take a read lock.
        let read1 = manager.lock(keys.clone(), LockState::ReadLock).await;

        // Try and upgrade the transaction lock, which should not be possible because of the read.
        let commit_prepare = manager.commit_prepare_keys(&keys);
        pin_mut!(commit_prepare);
        assert!(futures::poll!(commit_prepare.as_mut()).is_pending());

        // Taking another read should also be blocked.
        let read2 = manager.lock(keys.clone(), LockState::ReadLock);
        pin_mut!(read2);
        assert!(futures::poll!(read2.as_mut()).is_pending());

        // Drop the first read and the upgrade should complete.
        std::mem::drop(read1);
        assert!(futures::poll!(commit_prepare).is_ready());

        // But the second read should still be blocked.
        assert!(futures::poll!(read2.as_mut()).is_pending());

        // If we drop the write lock now, the read should be unblocked.
        std::mem::drop(guard);
        assert!(futures::poll!(read2).is_ready());
    }

    fn count_waiters(manager: &LockManager, key: LockKey) -> usize {
        let locks = manager.locks.lock();
        let Some(entry) = locks.keys.get(&key) else {
            return 0;
        };
        let mut count = 0;
        let mut cursor = entry.head;
        while !cursor.is_null() {
            count += 1;

            // SAFETY: We hold `manager.locks`, which guards the waiter list.
            cursor = unsafe { *(*cursor).next.get() };
        }
        count
    }

    fn wait_for_waiters(
        manager: &LockManager,
        key: LockKey,
        expected: usize,
        unexpected_rxs: &[&mpsc::Receiver<()>],
    ) {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            for rx in unexpected_rxs {
                assert_eq!(
                    rx.try_recv(),
                    Err(mpsc::TryRecvError::Empty),
                    "lock acquired while conflicting lock was held",
                );
            }
            if count_waiters(manager, key) >= expected {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {expected} waiters on {key:?}",
            );
            thread::sleep(Duration::from_millis(1));
        }
    }

    fn assert_locks_empty(manager: &LockManager) {
        assert!(manager.locks.lock().keys.is_empty());
    }

    #[test]
    fn test_sync_locks_uncontended_and_shared_reads() {
        let manager = LockManager::default();

        // Empty key sets should succeed without inserting entries.
        {
            let _read = manager.read_lock_sync(lock_keys![]);
            let _write = manager.write_lock_sync(lock_keys![]);
            let _txn = manager.txn_lock_sync(lock_keys![]);
            assert_locks_empty(&manager);
        }

        // Non-adjacent duplicate keys exercise sorting before deduplication.
        let keys = lock_keys![LockKey::object(1, 3), LockKey::object(1, 2), LockKey::object(1, 3)];

        {
            let _write = manager.write_lock_sync(keys.clone());
        }
        assert_locks_empty(&manager);

        {
            let _read1 = manager.read_lock_sync(keys.clone());
            let _read2 = manager.read_lock_sync(keys.clone());
            thread::scope(|scope| {
                scope.spawn(|| {
                    let _read3 = manager.read_lock_sync(keys.clone());
                });
            });
        }
        assert_locks_empty(&manager);
    }

    #[test]
    fn test_read_lock_sync_blocks_on_write_lock() {
        let manager = LockManager::default();
        let key = LockKey::object(1, 2);
        let keys = lock_keys![key];
        let write_guard = manager.write_lock_sync(keys.clone());
        let (acquired_tx, acquired_rx) = mpsc::channel();

        thread::scope(|scope| {
            scope.spawn(|| {
                let _read_guard = manager.read_lock_sync(keys.clone());
                acquired_tx.send(()).unwrap();
            });
            wait_for_waiters(&manager, key, 1, &[&acquired_rx]);
            drop(write_guard);
            acquired_rx.recv().unwrap();
        });
        assert_locks_empty(&manager);
    }

    #[test]
    fn test_write_lock_sync_blocks_on_read_lock() {
        let manager = LockManager::default();
        let key = LockKey::object(1, 2);
        let keys = lock_keys![key];
        let read1 = manager.read_lock_sync(keys.clone());
        let read2 = manager.read_lock_sync(keys.clone());
        let (acquired_tx, acquired_rx) = mpsc::channel();

        thread::scope(|scope| {
            scope.spawn(|| {
                let _write_guard = manager.write_lock_sync(keys.clone());
                acquired_tx.send(()).unwrap();
            });
            wait_for_waiters(&manager, key, 1, &[&acquired_rx]);

            // Dropping only one of two readers must keep the write lock blocked.
            drop(read1);
            {
                let locks = manager.locks.lock();
                let entry = locks.keys.get(&key).unwrap();
                assert_eq!(entry.state, LockState::ReadLock);
                assert_eq!(entry.read_count, 1);
                assert!(!entry.head.is_null());
            }

            drop(read2);
            acquired_rx.recv().unwrap();
        });
        assert_locks_empty(&manager);
    }

    #[test]
    fn test_sync_contention_matrix() {
        let manager = LockManager::default();
        let key = LockKey::object(1, 3);
        let keys = lock_keys![key];

        // A transaction lock can be acquired immediately while a read lock is held.
        let read1 = manager.read_lock_sync(keys.clone());
        let txn1 = manager.txn_lock_sync(keys.clone());
        drop(read1);

        let (txn2_tx, txn2_rx) = mpsc::channel();
        let (txn2_drop_tx, txn2_drop_rx) = mpsc::channel();
        let (write_tx, write_rx) = mpsc::channel();

        let manager_ref = &manager;
        let keys_ref = &keys;

        thread::scope(|scope| {
            // A second transaction lock must block behind `txn1`.
            scope.spawn(move || {
                let _txn2 = manager_ref.txn_lock_sync(keys_ref.clone());
                txn2_tx.send(()).unwrap();
                txn2_drop_rx.recv().unwrap();
            });
            wait_for_waiters(&manager, key, 1, &[&txn2_rx]);

            // A write lock must also block behind `txn1` and `txn2`.
            scope.spawn(|| {
                let _write = manager.write_lock_sync(keys.clone());
                write_tx.send(()).unwrap();
            });
            wait_for_waiters(&manager, key, 2, &[&txn2_rx, &write_rx]);

            // Re-entrant reads are still allowed while `txn1` is held even with conflicting
            // non-upgrade waiters queued.
            {
                let _reentrant_read = manager.read_lock_sync(keys.clone());
            }

            // Dropping `txn1` wakes `txn2` while keeping `write` blocked.
            drop(txn1);
            txn2_rx.recv().unwrap();
            {
                let locks = manager.locks.lock();
                let entry = locks.keys.get(&key).unwrap();
                assert_eq!(entry.state, LockState::Locked);
                assert!(!entry.head.is_null());
            }

            // Dropping `txn2` wakes `write`.
            txn2_drop_tx.send(()).unwrap();
            write_rx.recv().unwrap();
        });
        assert_locks_empty(&manager);

        // Write lock blocks both another write lock and a transaction lock.
        let write1 = manager.write_lock_sync(keys.clone());
        let (write2_tx, write2_rx) = mpsc::channel();
        let (write2_drop_tx, write2_drop_rx) = mpsc::channel();
        let (txn_after_tx, txn_after_rx) = mpsc::channel();

        thread::scope(|scope| {
            scope.spawn(move || {
                let _write2 = manager_ref.write_lock_sync(keys_ref.clone());
                write2_tx.send(()).unwrap();
                write2_drop_rx.recv().unwrap();
            });
            wait_for_waiters(&manager, key, 1, &[&write2_rx]);

            scope.spawn(|| {
                let _txn = manager.txn_lock_sync(keys.clone());
                txn_after_tx.send(()).unwrap();
            });
            wait_for_waiters(&manager, key, 2, &[&write2_rx, &txn_after_rx]);

            drop(write1);
            write2_rx.recv().unwrap();
            assert_eq!(count_waiters(&manager, key), 1);

            write2_drop_tx.send(()).unwrap();
            txn_after_rx.recv().unwrap();
        });
        assert_locks_empty(&manager);
    }

    #[test]
    fn test_multi_key_lock_sync_contends_on_second_key() {
        let manager = LockManager::default();
        let key1 = LockKey::object(1, 1);
        let key2 = LockKey::object(1, 2);
        let write_guard = manager.write_lock_sync(lock_keys![key2]);
        let (acquired_tx, acquired_rx) = mpsc::channel();

        thread::scope(|scope| {
            scope.spawn(|| {
                let _read_guard = manager.read_lock_sync(lock_keys![key2, key1]);
                acquired_tx.send(()).unwrap();
            });
            wait_for_waiters(&manager, key2, 1, &[&acquired_rx]);

            // Because keys are sorted before locking, `key1` must already be acquired while
            // blocked on `key2`.
            {
                let locks = manager.locks.lock();
                let entry = locks.keys.get(&key1).unwrap();
                assert_eq!(entry.state, LockState::ReadLock);
                assert_eq!(entry.read_count, 1);
            }

            drop(write_guard);
            acquired_rx.recv().unwrap();
        });
        assert_locks_empty(&manager);

        // Inverted key order across concurrent threads must not deadlock.
        thread::scope(|scope| {
            scope.spawn(|| {
                for _ in 0..50 {
                    let _guard = manager.write_lock_sync(lock_keys![key1, key2]);
                }
            });
            scope.spawn(|| {
                for _ in 0..50 {
                    let _guard = manager.write_lock_sync(lock_keys![key2, key1]);
                }
            });
        });
        assert_locks_empty(&manager);
    }

    #[test]
    fn test_txn_lock_sync_commit_prepare_and_downgrade() {
        let manager = LockManager::default();
        let key = LockKey::object(1, 1);
        let keys = lock_keys![key];
        let txn_guard = manager.txn_lock_sync(keys.clone());

        // Readers are allowed while a transaction lock is held.
        let read1 = manager.read_lock_sync(keys.clone());
        let (upgraded_tx, upgraded_rx) = mpsc::channel();
        let (read2_tx, read2_rx) = mpsc::channel();

        thread::scope(|scope| {
            scope.spawn(|| {
                manager.commit_prepare_keys_sync(&keys);
                upgraded_tx.send(()).unwrap();
            });
            wait_for_waiters(&manager, key, 1, &[&upgraded_rx]);

            // A second reader queued behind the pending upgrade must also block.
            scope.spawn(|| {
                let _read2 = manager.read_lock_sync(keys.clone());
                read2_tx.send(()).unwrap();
            });
            wait_for_waiters(&manager, key, 2, &[&upgraded_rx, &read2_rx]);

            // Dropping the first reader lets the upgrade finish, while `read2` stays blocked.
            drop(read1);
            upgraded_rx.recv().unwrap();
            {
                let locks = manager.locks.lock();
                let entry = locks.keys.get(&key).unwrap();
                assert_eq!(entry.state, LockState::WriteLock);
                assert_eq!(entry.read_count, 0);
                assert!(!entry.head.is_null());
            }

            // `commit_prepare_keys_sync` is idempotent once upgraded.
            manager.commit_prepare_keys_sync(&keys);

            // Downgrading unblocks `read2`.
            manager.downgrade_locks(&keys);
            read2_rx.recv().unwrap();
        });

        drop(txn_guard);
        assert_locks_empty(&manager);
    }

    #[fuchsia::test]
    async fn test_commit_prepare_sync() {
        let sink = Arc::new(MockSink::default());

        // Empty-key transaction commit_prepare should be a no-op.
        let empty_txn =
            sink.clone().new_transaction(lock_keys![], Options::default()).await.unwrap();
        sink.lock_manager().commit_prepare_sync(&empty_txn);
        drop(empty_txn);
        assert_locks_empty(sink.lock_manager());

        // Multi-key transaction: `key1` upgrades immediately while `key2` contends on a reader.
        let key1 = LockKey::object(1, 1);
        let key2 = LockKey::object(1, 2);
        let txn =
            sink.clone().new_transaction(lock_keys![key2, key1], Options::default()).await.unwrap();
        let read2 = sink.lock_manager().read_lock_sync(lock_keys![key2]);
        let (upgraded_tx, upgraded_rx) = mpsc::channel();

        thread::scope(|scope| {
            scope.spawn(|| {
                sink.lock_manager().commit_prepare_sync(&txn);
                upgraded_tx.send(()).unwrap();
            });
            wait_for_waiters(sink.lock_manager(), key2, 1, &[&upgraded_rx]);

            {
                let locks = sink.lock_manager().locks.lock();
                assert_eq!(locks.keys.get(&key1).unwrap().state, LockState::WriteLock);
                assert_eq!(locks.keys.get(&key2).unwrap().state, LockState::Locked);
            }

            drop(read2);
            upgraded_rx.recv().unwrap();
        });

        // Calling `commit_prepare_sync` again once upgraded must be idempotent.
        sink.lock_manager().commit_prepare_sync(&txn);
        {
            let locks = sink.lock_manager().locks.lock();
            assert_eq!(locks.keys.get(&key1).unwrap().state, LockState::WriteLock);
            assert_eq!(locks.keys.get(&key2).unwrap().state, LockState::WriteLock);
        }

        drop(txn);
        assert_locks_empty(sink.lock_manager());
    }

    #[fuchsia::test]
    async fn test_sync_and_async_locks_interop() {
        let manager = Arc::new(LockManager::default());
        let key = LockKey::object(1, 5);
        let keys = lock_keys![key];

        // Async write lock blocks a sync read lock, then wakes it on drop.
        let async_write = manager.write_lock(keys.clone()).await;
        let (acquired_tx, acquired_rx) = mpsc::channel();
        thread::scope(|scope| {
            scope.spawn(|| {
                let _sync_read = manager.read_lock_sync(keys.clone());
                acquired_tx.send(()).unwrap();
            });
            wait_for_waiters(&manager, key, 1, &[&acquired_rx]);
            drop(async_write);
            acquired_rx.recv().unwrap();
        });
        assert_locks_empty(&manager);

        // Sync write lock blocks an async read lock, then wakes it on drop.
        let sync_write = manager.write_lock_sync(keys.clone());
        let mut async_read = FuturesUnordered::new();
        async_read.push(manager.read_lock(keys.clone()));
        assert!(futures::poll!(async_read.next()).is_pending());
        drop(sync_write);
        assert!(futures::poll!(async_read.next()).is_ready());
        assert_locks_empty(&manager);

        // Mixed FIFO queue: [SyncRead1, AsyncRead1, SyncRead2, SyncWrite, AsyncRead2].
        // Dropping the initial write lock wakes all leading readers together while keeping
        // `SyncWrite` and the trailing `AsyncRead2` blocked.
        let initial_write = manager.write_lock_sync(keys.clone());
        let (r1_tx, r1_rx) = mpsc::channel();
        let (r1_drop_tx, r1_drop_rx) = mpsc::channel();
        let (r2_tx, r2_rx) = mpsc::channel();
        let (r2_drop_tx, r2_drop_rx) = mpsc::channel();
        let (w_tx, w_rx) = mpsc::channel();
        let (w_drop_tx, w_drop_rx) = mpsc::channel();

        let r1_thread = {
            let manager = manager.clone();
            let keys = keys.clone();
            thread::spawn(move || {
                let _r1 = manager.read_lock_sync(keys);
                r1_tx.send(()).unwrap();
                r1_drop_rx.recv().unwrap();
            })
        };
        wait_for_waiters(&manager, key, 1, &[&r1_rx]);

        let mut async_read1 = FuturesUnordered::new();
        async_read1.push(manager.read_lock(keys.clone()));
        assert!(futures::poll!(async_read1.next()).is_pending());
        assert_eq!(count_waiters(&manager, key), 2);

        let r2_thread = {
            let manager = manager.clone();
            let keys = keys.clone();
            thread::spawn(move || {
                let _r2 = manager.read_lock_sync(keys);
                r2_tx.send(()).unwrap();
                r2_drop_rx.recv().unwrap();
            })
        };
        wait_for_waiters(&manager, key, 3, &[&r1_rx, &r2_rx]);

        let w_thread = {
            let manager = manager.clone();
            let keys = keys.clone();
            thread::spawn(move || {
                let _w = manager.write_lock_sync(keys);
                w_tx.send(()).unwrap();
                w_drop_rx.recv().unwrap();
            })
        };
        wait_for_waiters(&manager, key, 4, &[&r1_rx, &r2_rx, &w_rx]);

        let mut async_read2 = FuturesUnordered::new();
        async_read2.push(manager.read_lock(keys.clone()));
        assert!(futures::poll!(async_read2.next()).is_pending());
        assert_eq!(count_waiters(&manager, key), 5);

        // Drop initial write: all 3 leading readers wake; `SyncWrite` and `AsyncRead2` wait.
        drop(initial_write);
        r1_rx.recv().unwrap();
        r2_rx.recv().unwrap();
        let async_read1_guard = match futures::poll!(async_read1.next()) {
            Poll::Ready(Some(guard)) => guard,
            _ => panic!("expected leading async reader to wake"),
        };
        assert!(futures::poll!(async_read2.next()).is_pending());
        {
            let locks = manager.locks.lock();
            let entry = locks.keys.get(&key).unwrap();
            assert_eq!(entry.state, LockState::ReadLock);
            assert_eq!(entry.read_count, 3);
        }
        assert_eq!(count_waiters(&manager, key), 2);

        // Drop all 3 readers: `SyncWrite` wakes while `AsyncRead2` remains blocked.
        r1_drop_tx.send(()).unwrap();
        r2_drop_tx.send(()).unwrap();
        drop(async_read1_guard);
        r1_thread.join().unwrap();
        r2_thread.join().unwrap();
        w_rx.recv().unwrap();
        assert!(futures::poll!(async_read2.next()).is_pending());
        assert_eq!(count_waiters(&manager, key), 1);

        // Drop `SyncWrite`: trailing `AsyncRead2` wakes.
        w_drop_tx.send(()).unwrap();
        w_thread.join().unwrap();
        assert!(futures::poll!(async_read2.next()).is_ready());
        assert_locks_empty(&manager);

        // Cancelling a queued async writer ahead of a sync reader must wake the sync reader while
        // the initial read lock is still held.
        let read1 = manager.read_lock_sync(keys.clone());
        let (sync_read_tx, sync_read_rx) = mpsc::channel();
        let mut async_write = FuturesUnordered::new();
        async_write.push(manager.write_lock(keys.clone()));
        assert!(futures::poll!(async_write.next()).is_pending());

        let sync_read_thread = {
            let manager = manager.clone();
            let keys = keys.clone();
            thread::spawn(move || {
                let _sync_read = manager.read_lock_sync(keys);
                sync_read_tx.send(()).unwrap();
            })
        };
        wait_for_waiters(&manager, key, 2, &[&sync_read_rx]);

        drop(async_write);
        sync_read_rx.recv().unwrap();
        sync_read_thread.join().unwrap();
        drop(read1);
        assert_locks_empty(&manager);
    }

    #[test]
    fn test_wait_sync_with_timeout_fires_repeatedly_and_continues() {
        let manager = LockManager::default();
        let key = LockKey::object(1, 7);
        let keys = lock_keys![key];
        let write_guard = manager.write_lock_sync(keys);
        let (timed_out_tx, timed_out_rx) = mpsc::channel();

        let timeouts = thread::scope(|scope| {
            scope.spawn(move || {
                timed_out_rx.recv().unwrap();
                drop(write_guard);
            });

            let mut locks = manager.locks.lock();
            let mut timeouts = 0u32;
            LockWaiter::enqueue_and_wait_sync_with_timeout(
                &mut locks,
                key,
                LockState::ReadLock,
                false,
                Duration::from_millis(10),
                &mut || {
                    // `manager.locks` must not be held by this thread while `on_timeout` runs.
                    // Before signaling the dropper thread, no other thread touches `manager.locks`.
                    if timeouts < 2 {
                        assert!(manager.locks.try_lock().is_some());
                    } else {
                        let _guard = manager.locks.lock();
                    }
                    timeouts += 1;
                    if timeouts == 2 {
                        let _ = timed_out_tx.send(());
                    }
                },
            );
            locks.drop_lock(key, LockState::ReadLock);
            timeouts
        });

        assert!(timeouts >= 2);
        assert_locks_empty(&manager);
    }

    #[test]
    fn test_wait_sync_with_timeout_ignores_spurious_wakeup() {
        let manager = LockManager::default();
        let key = LockKey::object(1, 11);
        let keys = lock_keys![key];
        let write_guard = manager.write_lock_sync(keys);
        let mut timeouts = 0u32;

        let manager_ref = &manager;

        thread::scope(|scope| {
            scope.spawn(move || {
                wait_for_waiters(manager_ref, key, 1, &[]);

                // Send a spurious condvar notification without marking the waiter as acquired.
                {
                    let locks = manager_ref.locks.lock();
                    let entry = locks.keys.get(&key).unwrap();

                    // SAFETY: We hold `manager.locks` and verified a waiter is at `entry.head`.
                    match unsafe { &*(*entry.head).state.get() } {
                        WaiterState::Sync(condvar) => unsafe { condvar.as_ref().notify_one() },
                        _ => panic!("expected sync waiter"),
                    }
                }

                // Wait briefly, then release the lock well before the 5s timeout.
                thread::sleep(Duration::from_millis(20));
                drop(write_guard);
            });

            let mut locks = manager.locks.lock();
            LockWaiter::enqueue_and_wait_sync_with_timeout(
                &mut locks,
                key,
                LockState::ReadLock,
                false,
                Duration::from_secs(5),
                &mut || {
                    timeouts += 1;
                },
            );
            locks.drop_lock(key, LockState::ReadLock);
        });

        assert_eq!(timeouts, 0);
        assert_locks_empty(&manager);
    }

    #[cfg(panic = "unwind")]
    #[test]
    fn test_wait_sync_with_timeout_unwind_cleans_up_unacquired_waiters() {
        let manager = LockManager::default();
        let key = LockKey::object(1, 8);
        let keys = lock_keys![key];

        // 1. Unacquired write waiter unwinds -> `remove_waiter` must unblock a queued reader while
        // `read1` is still held.
        let read1 = manager.read_lock_sync(keys.clone());
        let (read2_tx, read2_rx) = mpsc::channel();

        thread::scope(|scope| {
            let unwind = catch_unwind(AssertUnwindSafe(|| {
                let mut locks = manager.locks.lock();
                LockWaiter::enqueue_and_wait_sync_with_timeout(
                    &mut locks,
                    key,
                    LockState::WriteLock,
                    false,
                    Duration::ZERO,
                    &mut || {
                        // Spawn `read2` while our write waiter is enqueued and `locks` is unlocked,
                        // wait deterministically for it to queue behind us, then panic.
                        scope.spawn(|| {
                            let _read2 = manager.read_lock_sync(keys.clone());
                            read2_tx.send(()).unwrap();
                        });
                        wait_for_waiters(&manager, key, 2, &[&read2_rx]);
                        panic!("simulated unacquired write timeout panic");
                    },
                );
            }));
            assert!(unwind.is_err());

            read2_rx.recv().unwrap();
        });
        drop(read1);
        assert_locks_empty(&manager);

        // 2. Unacquired upgrade waiter unwinds -> `remove_waiter` must unblock a queued reader
        // while `txn_guard` and `read1` are still held.
        let txn_guard = manager.txn_lock_sync(keys.clone());
        let read1 = manager.read_lock_sync(keys.clone());
        let (read2_tx, read2_rx) = mpsc::channel();

        thread::scope(|scope| {
            let unwind = catch_unwind(AssertUnwindSafe(|| {
                let mut locks = manager.locks.lock();
                LockWaiter::enqueue_and_wait_sync_with_timeout(
                    &mut locks,
                    key,
                    LockState::WriteLock,
                    true,
                    Duration::ZERO,
                    &mut || {
                        scope.spawn(|| {
                            let _read2 = manager.read_lock_sync(keys.clone());
                            read2_tx.send(()).unwrap();
                        });
                        wait_for_waiters(&manager, key, 2, &[&read2_rx]);
                        panic!("simulated unacquired upgrade timeout panic");
                    },
                );
            }));
            assert!(unwind.is_err());

            read2_rx.recv().unwrap();
        });
        drop(read1);
        drop(txn_guard);
        assert_locks_empty(&manager);
    }

    #[cfg(panic = "unwind")]
    #[test]
    fn test_wait_sync_with_timeout_unwind_cleans_up_acquired_waiters() {
        let manager = LockManager::default();
        let key = LockKey::object(1, 9);
        let keys = lock_keys![key];

        // 1. Acquired normal lock unwinds -> `cleanup_waiter` must drop the already-granted lock.
        let mut write_guard = Some(manager.write_lock_sync(keys.clone()));
        let unwind = catch_unwind(AssertUnwindSafe(|| {
            let mut locks = manager.locks.lock();
            LockWaiter::enqueue_and_wait_sync_with_timeout(
                &mut locks,
                key,
                LockState::ReadLock,
                false,
                Duration::ZERO,
                &mut || {
                    // Dropping `write_guard` grants the lock to our waiter
                    // (`WaiterState::Acquired`) right before we panic.
                    drop(write_guard.take());
                    panic!("simulated panic after lock was granted");
                },
            );
        }));
        assert!(unwind.is_err());
        assert_locks_empty(&manager);
        drop(manager.write_lock_sync(keys.clone()));

        // 2. Acquired upgrade unwinds -> `cleanup_waiter` must downgrade back to `Locked`.
        let txn_guard = manager.txn_lock_sync(keys.clone());
        let mut read1 = Some(manager.read_lock_sync(keys.clone()));
        let unwind = catch_unwind(AssertUnwindSafe(|| {
            let mut locks = manager.locks.lock();
            LockWaiter::enqueue_and_wait_sync_with_timeout(
                &mut locks,
                key,
                LockState::WriteLock,
                true,
                Duration::ZERO,
                &mut || {
                    // Dropping `read1` completes the upgrade (`WaiterState::Acquired`,
                    // `WriteLock`) right before we panic.
                    drop(read1.take());
                    panic!("simulated panic after upgrade was granted");
                },
            );
        }));
        assert!(unwind.is_err());

        // The lock must have been downgraded back to `Locked`, allowing new readers immediately.
        {
            let locks = manager.locks.lock();
            assert_eq!(locks.keys.get(&key).unwrap().state, LockState::Locked);
        }
        drop(manager.read_lock_sync(keys));
        drop(txn_guard);
        assert_locks_empty(&manager);
    }

    #[cfg(panic = "unwind")]
    #[test]
    fn test_lock_sync_multi_key_unwind_releases_acquired_keys() {
        let manager = LockManager::default();
        let key1 = LockKey::object(1, 10);
        let key2 = LockKey::object(1, 12);
        let write_guard = manager.write_lock_sync(lock_keys![key2]);

        let unwind = catch_unwind(AssertUnwindSafe(|| {
            manager.lock_sync_with(lock_keys![key2, key1], LockState::ReadLock, |locks, key| {
                assert_eq!(key, key2);
                LockWaiter::enqueue_and_wait_sync_with_timeout(
                    locks,
                    key,
                    LockState::ReadLock,
                    false,
                    Duration::ZERO,
                    &mut || panic!("simulated timeout panic on second key"),
                );
            });
        }));
        assert!(unwind.is_err());

        // `key1` was acquired before contending on `key2` and must have been released on unwind.
        drop(manager.write_lock_sync(lock_keys![key1]));
        drop(write_guard);
        assert_locks_empty(&manager);
    }

    static LOCK_KEY_1: LockKey = LockKey::flush(1);
    static LOCK_KEY_2: LockKey = LockKey::flush(2);
    static LOCK_KEY_3: LockKey = LockKey::flush(3);

    // The keys, storage method, and capacity must all match.
    fn assert_lock_keys_equal(value: &LockKeys, expected: &LockKeys) {
        match (value, expected) {
            (LockKeys::None, LockKeys::None) => {}
            (LockKeys::Inline(key1), LockKeys::Inline(key2)) => {
                if key1 != key2 {
                    panic!("{key1:?} != {key2:?}");
                }
            }
            (LockKeys::Vec(vec1), LockKeys::Vec(vec2)) => {
                if vec1 != vec2 {
                    panic!("{vec1:?} != {vec2:?}");
                }
                if vec1.capacity() != vec2.capacity() {
                    panic!(
                        "LockKeys have different capacity: {} != {}",
                        vec1.capacity(),
                        vec2.capacity()
                    );
                }
            }
            (_, _) => panic!("{value:?} != {expected:?}"),
        }
    }

    // Only the keys must match. Storage method and capacity don't matter.
    fn assert_lock_keys_equivalent(value: &LockKeys, expected: &LockKeys) {
        let value: Vec<_> = value.iter().collect();
        let expected: Vec<_> = expected.iter().collect();
        assert_eq!(value, expected);
    }

    #[test]
    fn test_lock_keys_macro() {
        assert_lock_keys_equal(&lock_keys![], &LockKeys::None);
        assert_lock_keys_equal(&lock_keys![LOCK_KEY_1], &LockKeys::Inline(LOCK_KEY_1));
        assert_lock_keys_equal(
            &lock_keys![LOCK_KEY_1, LOCK_KEY_2],
            &LockKeys::Vec(vec![LOCK_KEY_1, LOCK_KEY_2]),
        );
    }

    #[test]
    fn test_lock_keys_with_capacity() {
        assert_lock_keys_equal(&LockKeys::with_capacity(0), &LockKeys::None);
        assert_lock_keys_equal(&LockKeys::with_capacity(1), &LockKeys::None);
        assert_lock_keys_equal(&LockKeys::with_capacity(2), &LockKeys::Vec(Vec::with_capacity(2)));
    }

    #[test]
    fn test_lock_keys_len() {
        assert_eq!(lock_keys![].len(), 0);
        assert_eq!(lock_keys![LOCK_KEY_1].len(), 1);
        assert_eq!(lock_keys![LOCK_KEY_1, LOCK_KEY_2].len(), 2);
    }

    #[test]
    fn test_lock_keys_contains() {
        assert_eq!(lock_keys![].contains(&LOCK_KEY_1), false);
        assert_eq!(lock_keys![LOCK_KEY_1].contains(&LOCK_KEY_1), true);
        assert_eq!(lock_keys![LOCK_KEY_1].contains(&LOCK_KEY_2), false);
        assert_eq!(lock_keys![LOCK_KEY_1, LOCK_KEY_2].contains(&LOCK_KEY_1), true);
        assert_eq!(lock_keys![LOCK_KEY_1, LOCK_KEY_2].contains(&LOCK_KEY_2), true);
        assert_eq!(lock_keys![LOCK_KEY_1, LOCK_KEY_2].contains(&LOCK_KEY_3), false);
    }

    #[test]
    fn test_lock_keys_push() {
        let mut keys = lock_keys![];
        keys.push(LOCK_KEY_1);
        assert_lock_keys_equal(&keys, &LockKeys::Inline(LOCK_KEY_1));
        keys.push(LOCK_KEY_2);
        assert_lock_keys_equal(&keys, &LockKeys::Vec(vec![LOCK_KEY_1, LOCK_KEY_2]));
        keys.push(LOCK_KEY_3);
        assert_lock_keys_equivalent(
            &keys,
            &LockKeys::Vec(vec![LOCK_KEY_1, LOCK_KEY_2, LOCK_KEY_3]),
        );
    }

    #[test]
    fn test_lock_keys_sort_unstable() {
        let mut keys = lock_keys![];
        keys.sort_unstable();
        assert_lock_keys_equal(&keys, &lock_keys![]);

        let mut keys = lock_keys![LOCK_KEY_1];
        keys.sort_unstable();
        assert_lock_keys_equal(&keys, &lock_keys![LOCK_KEY_1]);

        let mut keys = lock_keys![LOCK_KEY_2, LOCK_KEY_1];
        keys.sort_unstable();
        assert_lock_keys_equal(&keys, &lock_keys![LOCK_KEY_1, LOCK_KEY_2]);
    }

    #[test]
    fn test_lock_keys_dedup() {
        let mut keys = lock_keys![];
        keys.dedup();
        assert_lock_keys_equal(&keys, &lock_keys![]);

        let mut keys = lock_keys![LOCK_KEY_1];
        keys.dedup();
        assert_lock_keys_equal(&keys, &lock_keys![LOCK_KEY_1]);

        let mut keys = lock_keys![LOCK_KEY_1, LOCK_KEY_1];
        keys.dedup();
        assert_lock_keys_equivalent(&keys, &lock_keys![LOCK_KEY_1]);
    }

    #[test]
    fn test_lock_keys_truncate() {
        let mut keys = lock_keys![];
        keys.truncate(5);
        assert_lock_keys_equal(&keys, &lock_keys![]);
        keys.truncate(0);
        assert_lock_keys_equal(&keys, &lock_keys![]);

        let mut keys = lock_keys![LOCK_KEY_1];
        keys.truncate(5);
        assert_lock_keys_equal(&keys, &lock_keys![LOCK_KEY_1]);
        keys.truncate(0);
        assert_lock_keys_equal(&keys, &lock_keys![]);

        let mut keys = lock_keys![LOCK_KEY_1, LOCK_KEY_2];
        keys.truncate(5);
        assert_lock_keys_equal(&keys, &lock_keys![LOCK_KEY_1, LOCK_KEY_2]);
        keys.truncate(1);
        // Although there's only 1 key after truncate the key is not stored inline.
        assert_lock_keys_equivalent(&keys, &lock_keys![LOCK_KEY_1]);
    }

    #[test]
    fn test_lock_keys_iter() {
        assert_eq!(lock_keys![].iter().collect::<Vec<_>>(), Vec::<&LockKey>::new());

        assert_eq!(lock_keys![LOCK_KEY_1].iter().collect::<Vec<_>>(), vec![&LOCK_KEY_1]);

        assert_eq!(
            lock_keys![LOCK_KEY_1, LOCK_KEY_2].iter().collect::<Vec<_>>(),
            vec![&LOCK_KEY_1, &LOCK_KEY_2]
        );
    }

    #[test]
    fn test_object_mutation_iterator() {
        let mut mutations = BTreeSet::new();
        mutations.insert(TxnMutation {
            object_id: 1,
            mutation: Mutation::BeginFlush,
            associated_object: AssocObj::None,
        });
        mutations.insert(TxnMutation {
            object_id: 1,
            mutation: Mutation::EndFlush(0),
            associated_object: AssocObj::None,
        });
        mutations.insert(TxnMutation {
            object_id: 2,
            mutation: Mutation::DeleteVolume,
            associated_object: AssocObj::None,
        });

        let mut iter = mutations.iter().peekable();

        {
            let mut obj_iter = ObjectMutationIterator::new(&mut iter).expect("expected object 1");
            assert_eq!(obj_iter.object_id(), 1);
            assert_eq!(obj_iter.next(), Some(&Mutation::BeginFlush));
            assert_eq!(obj_iter.next(), Some(&Mutation::EndFlush(0)));
            assert_eq!(obj_iter.next(), None);
        }

        {
            let mut obj_iter = ObjectMutationIterator::new(&mut iter).expect("expected object 2");
            assert_eq!(obj_iter.object_id(), 2);
            assert_eq!(obj_iter.next(), Some(&Mutation::DeleteVolume));
            assert_eq!(obj_iter.next(), None);
        }

        // No more objects
        assert!(ObjectMutationIterator::new(&mut iter).is_none());
    }

    #[test]
    fn test_object_mutation_iterator_drop_drains_remaining() {
        let mut mutations = BTreeSet::new();
        // Object 1 with 3 mutations
        mutations.insert(TxnMutation {
            object_id: 1,
            mutation: Mutation::BeginFlush,
            associated_object: AssocObj::None,
        });
        mutations.insert(TxnMutation {
            object_id: 1,
            mutation: Mutation::EndFlush(0),
            associated_object: AssocObj::None,
        });
        mutations.insert(TxnMutation {
            object_id: 1,
            mutation: Mutation::DeleteVolume,
            associated_object: AssocObj::None,
        });
        // Object 2 with 2 mutations
        mutations.insert(TxnMutation {
            object_id: 2,
            mutation: Mutation::BeginFlush,
            associated_object: AssocObj::None,
        });
        mutations.insert(TxnMutation {
            object_id: 2,
            mutation: Mutation::EndFlush(0),
            associated_object: AssocObj::None,
        });

        let mut iter = mutations.iter().peekable();

        {
            let mut obj_iter = ObjectMutationIterator::new(&mut iter).expect("expected object 1");
            assert_eq!(obj_iter.object_id(), 1);
            assert_eq!(obj_iter.next(), Some(&Mutation::BeginFlush));
            // Drop without reading EndFlush or DeleteVolume
        }

        {
            let obj_iter = ObjectMutationIterator::new(&mut iter).expect("expected object 2");
            assert_eq!(obj_iter.object_id(), 2);
            // Drop immediately without reading any mutations for object 2
        }

        // Dropping obj_iter for object 2 should have drained all object 2 mutations as well.
        assert!(ObjectMutationIterator::new(&mut iter).is_none());
    }

    #[fuchsia::test]
    async fn test_merge_bytes_and_nodes() {
        let device = DeviceHolder::new(FakeDevice::new(4096, 1024));
        let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
        let root_store = fs.root_store();
        let store_id = root_store.store_object_id();
        let mut t = root_store
            .new_transaction(lock_keys![], Options::default())
            .await
            .expect("new_transaction failed");

        let key = ObjectKey::project_usage(
            root_store.root_directory_object_id(),
            crate::object_store::ProjectId::new(1).unwrap(),
        );

        // Initial delta.
        t.merge_bytes_and_nodes(store_id, key.clone(), BytesAndNodes { bytes: 100, nodes: 2 });
        let mutation = t.get_object_mutation(store_id, key.clone()).expect("mutation expected");
        assert_eq!(mutation.op, super::Operation::Merge);
        assert_eq!(
            mutation.item.value,
            ObjectValue::BytesAndNodes(BytesAndNodes { bytes: 100, nodes: 2 })
        );

        // Second delta for the same key folds into the first rather than replacing it.
        t.merge_bytes_and_nodes(store_id, key.clone(), BytesAndNodes { bytes: 50, nodes: 1 });
        let mutation = t.get_object_mutation(store_id, key.clone()).expect("mutation expected");
        assert_eq!(mutation.op, super::Operation::Merge);
        assert_eq!(
            mutation.item.value,
            ObjectValue::BytesAndNodes(BytesAndNodes { bytes: 150, nodes: 3 })
        );

        // Negative delta brings it back down.
        t.merge_bytes_and_nodes(store_id, key.clone(), BytesAndNodes { bytes: -50, nodes: -1 });
        let mutation = t.get_object_mutation(store_id, key.clone()).expect("mutation expected");
        assert_eq!(mutation.op, super::Operation::Merge);
        assert_eq!(
            mutation.item.value,
            ObjectValue::BytesAndNodes(BytesAndNodes { bytes: 100, nodes: 2 })
        );

        // Folding to zero removes the mutation completely.
        t.merge_bytes_and_nodes(store_id, key.clone(), BytesAndNodes { bytes: -100, nodes: -2 });
        assert!(t.get_object_mutation(store_id, key.clone()).is_none());

        // Calling with (0, 0) when no mutation exists is a no-op.
        t.merge_bytes_and_nodes(store_id, key.clone(), BytesAndNodes { bytes: 0, nodes: 0 });
        assert!(t.get_object_mutation(store_id, key.clone()).is_none());
    }

    #[fuchsia::test]
    async fn test_merge_bytes_and_nodes_posix_owner() {
        let device = DeviceHolder::new(FakeDevice::new(4096, 1024));
        let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
        let root_store = fs.root_store();
        let store_id = root_store.store_object_id();
        let root_dir_id = root_store.root_directory_object_id();
        let mut t = root_store
            .new_transaction(lock_keys![], Options::default())
            .await
            .expect("new_transaction failed");

        let user_key =
            ObjectKey::posix_owner_usage(root_dir_id, crate::object_store::PosixOwner::User(1000));
        let group_key =
            ObjectKey::posix_owner_usage(root_dir_id, crate::object_store::PosixOwner::Group(1000));

        // Initial deltas for User(1000) and Group(1000) stay separate.
        t.merge_bytes_and_nodes(store_id, user_key.clone(), BytesAndNodes { bytes: 100, nodes: 2 });
        t.merge_bytes_and_nodes(store_id, group_key.clone(), BytesAndNodes { bytes: 40, nodes: 1 });
        let user_mutation =
            t.get_object_mutation(store_id, user_key.clone()).expect("user mutation expected");
        assert_eq!(user_mutation.op, super::Operation::Merge);
        assert_eq!(
            user_mutation.item.value,
            ObjectValue::BytesAndNodes(BytesAndNodes { bytes: 100, nodes: 2 })
        );
        let group_mutation =
            t.get_object_mutation(store_id, group_key.clone()).expect("group mutation expected");
        assert_eq!(group_mutation.op, super::Operation::Merge);
        assert_eq!(
            group_mutation.item.value,
            ObjectValue::BytesAndNodes(BytesAndNodes { bytes: 40, nodes: 1 })
        );

        // Second delta for User(1000) folds into User(1000) without affecting Group(1000).
        t.merge_bytes_and_nodes(store_id, user_key.clone(), BytesAndNodes { bytes: 50, nodes: 1 });
        let user_mutation =
            t.get_object_mutation(store_id, user_key.clone()).expect("user mutation expected");
        assert_eq!(
            user_mutation.item.value,
            ObjectValue::BytesAndNodes(BytesAndNodes { bytes: 150, nodes: 3 })
        );
        let group_mutation =
            t.get_object_mutation(store_id, group_key.clone()).expect("group mutation expected");
        assert_eq!(
            group_mutation.item.value,
            ObjectValue::BytesAndNodes(BytesAndNodes { bytes: 40, nodes: 1 })
        );

        // Folding to zero removes User(1000) while leaving Group(1000) intact.
        t.merge_bytes_and_nodes(
            store_id,
            user_key.clone(),
            BytesAndNodes { bytes: -150, nodes: -3 },
        );
        assert!(t.get_object_mutation(store_id, user_key.clone()).is_none());
        assert!(t.get_object_mutation(store_id, group_key.clone()).is_some());

        // Calling with (0, 0) when no mutation exists is a no-op.
        t.merge_bytes_and_nodes(store_id, user_key.clone(), BytesAndNodes { bytes: 0, nodes: 0 });
        assert!(t.get_object_mutation(store_id, user_key.clone()).is_none());
    }

    #[fuchsia::test]
    async fn test_commit_and_continue_checks_journal_space() {
        use crate::filesystem::FxFilesystemBuilder;
        use crate::hooks::Hooks;
        use crate::object_store::journal::JournalOptions;
        use crate::object_store::volume::root_volume;
        use crate::object_store::{NewChildStoreOptions, ObjectKey, ObjectValue};
        use storage_device::DeviceHolder;
        use storage_device::fake_device::FakeDevice;

        let reclaim_size = 32768;
        let device = DeviceHolder::new(FakeDevice::new(8192, 4096));
        let (mut hooks, fs_hooks) = Hooks::new();
        let fs = FxFilesystemBuilder::new()
            .hooks(fs_hooks)
            .journal_options(JournalOptions { reclaim_size, ..Default::default() })
            .format(device)
            .await
            .expect("format failed");

        let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");
        let store = root_volume
            .new_volume("test", NewChildStoreOptions::default())
            .await
            .expect("new_volume failed");

        fs.journal().force_compact().await.expect("force_compact failed");
        fs.journal().pause_compactions().await;

        let waited_for_journal_space = Arc::new(AtomicBool::new(false));
        let waited_clone = waited_for_journal_space.clone();
        let journal_clone = fs.journal().clone();
        hooks.set_waiting_for_journal_space(move || {
            waited_clone.store(true, Ordering::SeqCst);
            journal_clone.resume_compactions();
        });

        // Reserve all remaining free space so the journal has no free space to grow into beyond
        // the metadata reservation.
        let _reservation = fs.allocator().reserve_with(None, |limit| limit);

        let mut transaction = store
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), 1000)],
                Options { reservation: ReservationOptions::Borrowed, ..Default::default() },
            )
            .await
            .expect("new_transaction failed");

        // Repeatedly write mutations and continue into a new transaction so the journal must
        // extend past its reserved space unless `continue_transaction` checks for journal space
        // and waits for compaction.
        for _ in 0..64 {
            for i in 0..16 {
                transaction.add(
                    store.store_object_id(),
                    Mutation::replace_or_insert_object(
                        ObjectKey::extended_attribute(1000, format!("attr_{i}").into_bytes()),
                        ObjectValue::inline_extended_attribute(vec![0u8; 1024]),
                    ),
                );
            }
            transaction = transaction
                .commit()
                .await
                .expect("commit failed")
                .continue_transaction()
                .await
                .expect("continue_transaction failed");
        }
        transaction.commit().await.expect("commit failed");
        assert!(waited_for_journal_space.load(Ordering::SeqCst));

        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_commit_and_continue_resets_state() {
        use crate::object_store::volume::root_volume;
        use crate::object_store::{ExtentValue, NewChildStoreOptions, ObjectKey, ObjectValue};
        use storage_device::DeviceHolder;
        use storage_device::fake_device::FakeDevice;

        let device = DeviceHolder::new(FakeDevice::new(8192, 4096));
        let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
        let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");
        let store = root_volume
            .new_volume("test", NewChildStoreOptions::default())
            .await
            .expect("new_volume failed");

        let mut transaction = store
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), 1000)],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");

        assert!(!transaction.includes_write());
        transaction.add(
            store.store_object_id(),
            Mutation::merge_object(
                ObjectKey::extent(1000, AttributeId::DATA, 0..4096),
                ObjectValue::Extent(ExtentValue::deleted_extent()),
            ),
        );
        transaction.add_checksum(store.store_object_id(), 0..4096, vec![0], true);
        assert!(transaction.includes_write());
        assert!(!transaction.checksums().is_empty());

        transaction = transaction
            .commit()
            .await
            .expect("commit failed")
            .continue_transaction()
            .await
            .expect("continue_transaction failed");

        assert!(!transaction.includes_write());
        assert!(transaction.checksums().is_empty());
        assert!(transaction.is_empty());

        transaction.add_checksum(store.store_object_id(), 0..4096, vec![0], false);
        assert!(transaction.mutations().is_empty());
        assert!(!transaction.is_empty());

        transaction = transaction
            .commit()
            .await
            .expect("commit failed")
            .continue_transaction()
            .await
            .expect("continue_transaction failed");

        assert!(transaction.is_empty());

        transaction.commit().await.expect("commit failed");
        fs.close().await.expect("close failed");
    }

    struct MockSink {
        commits: AtomicU64,
        callbacks: AtomicU64,
        drops: AtomicU64,
        downgrades: AtomicU64,
        should_fail: AtomicBool,
        lock_manager: LockManager,
        transaction_limiter: TransactionConcurrencyLimiter,
    }

    impl Default for MockSink {
        fn default() -> Self {
            Self {
                commits: Default::default(),
                callbacks: Default::default(),
                drops: Default::default(),
                downgrades: Default::default(),
                should_fail: Default::default(),
                lock_manager: LockManager::default(),
                transaction_limiter: TransactionConcurrencyLimiter::new(u64::MAX),
            }
        }
    }

    struct MockReservationOwner;

    impl ReservationOwner for MockReservationOwner {
        fn release_reservation(&self, _owner_object_id: Option<u64>, _amount: u64) {}
    }

    #[async_trait]
    impl TransactionSink for MockSink {
        async fn new_transaction<'a>(
            self: Arc<Self>,
            txn_locks: LockKeys,
            options: Options<'a>,
        ) -> Result<Transaction<'a>, Error> {
            Transaction::new(self, options, txn_locks).await
        }

        async fn check_space(&self) -> Result<(), Error> {
            Ok(())
        }

        fn reserve(&self, owner_object_id: Option<u64>, amount: u64) -> Option<Reservation> {
            Some(Reservation::new(Arc::new(MockReservationOwner), owner_object_id, amount))
        }

        async fn commit(&self, _transaction: &mut Transaction<'_>) -> Result<u64, Error> {
            if self.should_fail.load(Ordering::Relaxed) {
                anyhow::bail!("mock commit failed");
            }
            let count = self.commits.fetch_add(1, Ordering::Relaxed);
            Ok(count + 1)
        }

        async fn commit_with_callback<'a>(
            &self,
            _transaction: &mut Transaction<'_>,
            callback: Box<dyn FnOnce(u64) + Send + 'a>,
        ) -> Result<u64, Error> {
            if self.should_fail.load(Ordering::Relaxed) {
                anyhow::bail!("mock commit_with_callback failed");
            }
            let count = self.commits.fetch_add(1, Ordering::Relaxed);
            let offset = count + 1;
            callback(offset);
            self.callbacks.fetch_add(1, Ordering::Relaxed);
            Ok(offset)
        }

        fn downgrade_locks(&self, _lock_keys: &LockKeys) {
            self.downgrades.fetch_add(1, Ordering::Relaxed);
        }

        fn drop_transaction(&self, transaction: &mut Transaction<'_>) {
            self.lock_manager.drop_transaction(transaction);
            self.drops.fetch_add(1, Ordering::Relaxed);
        }

        fn lock_manager(&self) -> &LockManager {
            &self.lock_manager
        }

        fn transaction_limiter(&self) -> &TransactionConcurrencyLimiter {
            &self.transaction_limiter
        }
    }

    #[fuchsia::test]
    async fn test_mock_transaction_sink_lifecycle_and_stress() {
        let sink = Arc::new(MockSink::default());

        // 1. Test standard commit
        {
            let txn = sink
                .clone()
                .new_transaction(lock_keys![LOCK_KEY_1], Options::default())
                .await
                .unwrap();
            assert_eq!(txn.commit().await.expect("commit should succeed").offset(), 1);
            assert_eq!(sink.commits.load(Ordering::Relaxed), 1);
            assert_eq!(sink.drops.load(Ordering::Relaxed), 1);
        }

        // 2. Test commit_with_callback
        {
            let txn = sink
                .clone()
                .new_transaction(lock_keys![LOCK_KEY_1], Options::default())
                .await
                .unwrap();
            let res = txn
                .commit_with_callback(|offset| {
                    assert_eq!(offset, 2);
                    "callback_executed"
                })
                .await
                .expect("commit_with_callback should succeed");
            assert_eq!(res, "callback_executed");
            assert_eq!(sink.commits.load(Ordering::Relaxed), 2);
            assert_eq!(sink.callbacks.load(Ordering::Relaxed), 1);
            assert_eq!(sink.drops.load(Ordering::Relaxed), 2);
        }

        // 3. Test CommittedTransaction with chained on_abort callbacks across multiple iterations,
        //    then abort (callbacks run newest-first).
        {
            let order = Arc::new(fuchsia_sync::Mutex::new(Vec::new()));
            let mut txn = sink
                .clone()
                .new_transaction(lock_keys![LOCK_KEY_1], Options::default())
                .await
                .unwrap();
            for i in 0..100 {
                let mut committed = txn.commit().await.expect("commit should succeed");
                if i == 0 || i == 1 {
                    let order_clone = order.clone();
                    committed.on_abort(move || {
                        order_clone.lock().push(i);
                    });
                }
                txn = committed
                    .continue_transaction()
                    .await
                    .expect("continue_transaction should succeed");
                assert!(order.lock().is_empty());
                assert_eq!(sink.commits.load(Ordering::Relaxed), 3 + i);
                assert_eq!(sink.callbacks.load(Ordering::Relaxed), 1);
                assert_eq!(sink.downgrades.load(Ordering::Relaxed), 1 + i);
            }
            std::mem::drop(txn);
            assert_eq!(*order.lock(), vec![1, 0]);
            assert_eq!(sink.drops.load(Ordering::Relaxed), 3);
        }

        // 4. Test CommittedTransaction with on_abort followed by final commit (no abort)
        {
            let aborted = Arc::new(AtomicBool::new(false));
            let txn = sink
                .clone()
                .new_transaction(lock_keys![LOCK_KEY_1], Options::default())
                .await
                .unwrap();
            let mut committed = txn.commit().await.expect("commit should succeed");
            let aborted_clone = aborted.clone();
            committed.on_abort(move || {
                aborted_clone.store(true, Ordering::Relaxed);
            });
            let txn = committed
                .continue_transaction()
                .await
                .expect("continue_transaction should succeed");
            txn.commit().await.expect("final commit should succeed");
            assert!(!aborted.load(Ordering::Relaxed));
            assert_eq!(sink.drops.load(Ordering::Relaxed), 4);
        }

        // 5. Test CommittedTransaction with on_abort followed by commit_with_callback (no abort)
        {
            let aborted = Arc::new(AtomicBool::new(false));
            let txn = sink
                .clone()
                .new_transaction(lock_keys![LOCK_KEY_1], Options::default())
                .await
                .unwrap();
            let mut committed = txn.commit().await.expect("commit should succeed");
            let aborted_clone = aborted.clone();
            committed.on_abort(move || {
                aborted_clone.store(true, Ordering::Relaxed);
            });
            let txn = committed
                .continue_transaction()
                .await
                .expect("continue_transaction should succeed");
            txn.commit_with_callback(|_| ())
                .await
                .expect("final commit_with_callback should succeed");
            assert!(!aborted.load(Ordering::Relaxed));
            assert_eq!(sink.drops.load(Ordering::Relaxed), 5);
        }

        // 6. Test drop without commit
        {
            let txn = sink
                .clone()
                .new_transaction(lock_keys![LOCK_KEY_1], Options::default())
                .await
                .unwrap();
            std::mem::drop(txn);
            assert_eq!(sink.drops.load(Ordering::Relaxed), 6);
        }

        // 7. Test failure mode on standalone commit and on final commit of a chained transaction
        {
            let aborted = Arc::new(AtomicBool::new(false));
            let txn = sink
                .clone()
                .new_transaction(lock_keys![LOCK_KEY_1], Options::default())
                .await
                .unwrap();
            let mut committed = txn.commit().await.expect("commit should succeed");
            let aborted_clone = aborted.clone();
            committed.on_abort(move || {
                aborted_clone.store(true, Ordering::Relaxed);
            });
            let txn = committed
                .continue_transaction()
                .await
                .expect("continue_transaction should succeed");

            sink.should_fail.store(true, Ordering::Relaxed);
            assert!(txn.commit().await.is_err());
            assert!(aborted.load(Ordering::Relaxed));
            assert_eq!(sink.drops.load(Ordering::Relaxed), 7);

            let txn = sink
                .clone()
                .new_transaction(lock_keys![LOCK_KEY_1], Options::default())
                .await
                .unwrap();
            assert!(txn.commit().await.is_err());
            assert_eq!(sink.drops.load(Ordering::Relaxed), 8);
        }
    }

    #[fuchsia::test]
    async fn test_update_object_mutation_value_preserves_assoc_obj() {
        struct Recorder {
            called: AtomicBool,
            saw_cleared_flag: AtomicBool,
        }

        impl AssociatedObject for Recorder {
            fn will_apply_mutation(
                &self,
                mutation: &Mutation,
                _object_id: u64,
                _manager: &ObjectManager,
            ) {
                self.called.store(true, Ordering::Relaxed);
                if let Mutation::ObjectStore(ObjectStoreMutation {
                    item:
                        ObjectItem {
                            value:
                                ObjectValue::Attribute { size: 4096, has_overwrite_extents: false },
                            ..
                        },
                    ..
                }) = mutation
                {
                    self.saw_cleared_flag.store(true, Ordering::Relaxed);
                }
            }
        }

        let device = DeviceHolder::new(FakeDevice::new(8192, 4096));
        let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
        let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");
        let store = root_volume
            .new_volume("test", NewChildStoreOptions::default())
            .await
            .expect("new_volume failed");

        let attr_key = ObjectKey::attribute(1000, AttributeId::DATA, AttributeKey::Attribute);
        let recorder =
            Recorder { called: AtomicBool::new(false), saw_cleared_flag: AtomicBool::new(false) };

        let mut transaction = store
            .new_transaction(
                lock_keys![LockKey::object_attribute(
                    store.store_object_id(),
                    1000,
                    AttributeId::DATA
                )],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");

        assert!(!transaction.update_object_mutation_value(
            store.store_object_id(),
            attr_key.clone(),
            |_| panic!("should not be called when mutation is absent"),
        ));

        transaction.add_with_object(
            store.store_object_id(),
            Mutation::replace_or_insert_object(
                attr_key.clone(),
                ObjectValue::attribute(4096, true),
            ),
            AssocObj::Borrowed(&recorder),
        );

        assert!(transaction.update_object_mutation_value(
            store.store_object_id(),
            attr_key.clone(),
            |value| {
                if let ObjectValue::Attribute { has_overwrite_extents, .. } = value {
                    *has_overwrite_extents = false;
                }
            },
        ));

        transaction.commit().await.expect("commit failed");

        assert!(recorder.called.load(Ordering::Relaxed));
        assert!(recorder.saw_cleared_flag.load(Ordering::Relaxed));
        let item = store.tree().find(&attr_key).await.expect("find failed").expect("missing attr");
        assert_eq!(item.value, ObjectValue::attribute(4096, false));

        fs.close().await.expect("close failed");
    }

    #[test]
    fn test_accept_from_remote_volume_security_invariants() {
        use super::AllocatorMutation;
        use crate::filesystem::MAX_FILE_SIZE;
        use crate::object_handle::INVALID_OBJECT_ID;
        use crate::object_store::directory::MAX_INLINE_SYMLINK_SIZE;
        use crate::object_store::object_record::{
            ChildValue, DirType, EncryptionKey, ExtendedAttributeValue, FxfsKey, ObjectAttributes,
            ObjectDescriptor, ObjectKind, PosixOwner, Timestamp,
        };
        use crate::object_store::store_object_handle::{
            MAX_INLINE_XATTR_SIZE, MAX_XATTR_NAME_SIZE,
        };
        use crate::object_store::{FSCRYPT_KEY_ID, ProjectId, VOLUME_DATA_KEY_ID};
        use fscrypt::MAX_FILENAME_LEN;
        use fxfs_crypto::{FXFS_WRAPPED_KEY_SIZE, WrappedKeyBytes};

        let oid = 100u64;
        let dir_id = 10u64;
        let graveyard_id = 20u64;
        let project_id = ProjectId::new(1).unwrap();
        let dummy_key = EncryptionKey::Fxfs(FxfsKey {
            wrapping_key_id: [0; 16],
            key: WrappedKeyBytes([0; FXFS_WRAPPED_KEY_SIZE]),
        });

        // 1. Operation::Insert is rejected (while ReplaceOrInsert is accepted) for Keys,
        //    Attribute(DATA), Child (all variants), GraveyardEntry, GraveyardAttributeEntry,
        //    ExtendedAttribute, and Project::Limit so repeated inserts cannot panic
        //    `SkipListLayer::insert`.
        let child_val = ObjectValue::Child(ChildValue {
            object_id: oid,
            object_descriptor: ObjectDescriptor::File,
        });
        let child_keys = [
            ObjectKey::child(dir_id, "f", DirType::Normal),
            ObjectKey::child(dir_id, "f", DirType::Casefold),
            ObjectKey::child(dir_id, "f", DirType::LegacyCasefold),
            ObjectKey::encrypted_child(dir_id, vec![1], None),
            ObjectKey::encrypted_child(dir_id, vec![1], Some(2)),
        ];
        for key in child_keys {
            assert!(
                !Mutation::insert_object(key.clone(), child_val.clone())
                    .accept_from_remote_volume()
            );
            assert!(
                Mutation::replace_or_insert_object(key, child_val.clone())
                    .accept_from_remote_volume()
            );
        }

        let xattr_attr = AttributeId::XATTR_RANGE_START;
        let non_insert_cases = [
            (
                ObjectKey::keys(oid),
                ObjectValue::keys(vec![(VOLUME_DATA_KEY_ID, dummy_key.clone())].into()),
            ),
            (
                ObjectKey::attribute(oid, AttributeId::DATA, AttributeKey::Attribute),
                ObjectValue::attribute(0, false),
            ),
            (ObjectKey::graveyard_entry(graveyard_id, oid), ObjectValue::Some),
            (
                ObjectKey::graveyard_attribute_entry(graveyard_id, oid, xattr_attr),
                ObjectValue::Some,
            ),
            (
                ObjectKey::extended_attribute(oid, b"user.k".to_vec()),
                ObjectValue::ExtendedAttribute(ExtendedAttributeValue::Inline(b"v".to_vec())),
            ),
            (
                ObjectKey::project_limit(dir_id, project_id),
                ObjectValue::BytesAndNodes(BytesAndNodes { bytes: 1024, nodes: 10 }),
            ),
        ];
        for (key, value) in non_insert_cases {
            assert!(
                !Mutation::insert_object(key.clone(), value.clone()).accept_from_remote_volume()
            );
            assert!(Mutation::replace_or_insert_object(key, value).accept_from_remote_volume());
        }

        // 2. INVALID_OBJECT_ID is rejected on key object_id, ChildValue, GraveyardEntry, and
        //    GraveyardAttributeEntry.
        assert!(
            !Mutation::insert_object(
                ObjectKey::object(INVALID_OBJECT_ID),
                ObjectValue::file(
                    1,
                    Timestamp::zero(),
                    Timestamp::zero(),
                    Timestamp::zero(),
                    Timestamp::zero(),
                    None,
                    None,
                ),
            )
            .accept_from_remote_volume()
        );
        assert!(
            !Mutation::replace_or_insert_object(
                ObjectKey::child(dir_id, "bad", DirType::Normal),
                ObjectValue::Child(ChildValue {
                    object_id: INVALID_OBJECT_ID,
                    object_descriptor: ObjectDescriptor::File,
                }),
            )
            .accept_from_remote_volume()
        );
        assert!(
            !Mutation::replace_or_insert_object(
                ObjectKey::graveyard_entry(graveyard_id, INVALID_OBJECT_ID),
                ObjectValue::Some,
            )
            .accept_from_remote_volume()
        );
        assert!(
            !Mutation::replace_or_insert_object(
                ObjectKey::graveyard_attribute_entry(graveyard_id, INVALID_OBJECT_ID, xattr_attr),
                ObjectValue::Some,
            )
            .accept_from_remote_volume()
        );

        // 3. ObjectDescriptor::Volume is rejected inside a child volume.
        assert!(
            !Mutation::replace_or_insert_object(
                ObjectKey::child(dir_id, "vol", DirType::Normal),
                ObjectValue::Child(ChildValue {
                    object_id: oid,
                    object_descriptor: ObjectDescriptor::Volume,
                }),
            )
            .accept_from_remote_volume()
        );

        // 4. Quota invariants: non-Merge or zero-delta usage updates and negative limits are
        //    rejected; non-zero Merge deltas are accepted.
        let usage_delta = BytesAndNodes { bytes: 4096, nodes: 1 };
        let neg_delta = BytesAndNodes { bytes: -4096, nodes: -1 };
        for usage_key in [
            ObjectKey::project_usage(dir_id, project_id),
            ObjectKey::posix_owner_usage(dir_id, PosixOwner::User(1000)),
        ] {
            assert!(
                Mutation::merge_object(usage_key.clone(), ObjectValue::BytesAndNodes(usage_delta))
                    .accept_from_remote_volume()
            );
            assert!(
                Mutation::merge_object(usage_key.clone(), ObjectValue::BytesAndNodes(neg_delta))
                    .accept_from_remote_volume()
            );
            assert!(
                !Mutation::replace_or_insert_object(
                    usage_key.clone(),
                    ObjectValue::BytesAndNodes(usage_delta),
                )
                .accept_from_remote_volume()
            );
            assert!(
                !Mutation::insert_object(
                    usage_key.clone(),
                    ObjectValue::BytesAndNodes(usage_delta),
                )
                .accept_from_remote_volume()
            );
            assert!(
                !Mutation::merge_object(
                    usage_key,
                    ObjectValue::BytesAndNodes(BytesAndNodes::default()),
                )
                .accept_from_remote_volume()
            );
        }
        assert!(
            !Mutation::replace_or_insert_object(
                ObjectKey::project_limit(dir_id, project_id),
                ObjectValue::BytesAndNodes(BytesAndNodes { bytes: -1, nodes: 0 }),
            )
            .accept_from_remote_volume()
        );

        // 5. Physical extents, internal records, and out-of-range attributes/keys are rejected.
        assert!(
            !Mutation::replace_or_insert_object(
                ObjectKey::extent(oid, AttributeId::DATA, 0..4096),
                ObjectValue::None,
            )
            .accept_from_remote_volume()
        );
        assert!(
            !Mutation::replace_or_insert_object(
                ObjectKey::attribute(oid, AttributeId::DATA, AttributeKey::Attribute),
                ObjectValue::Attribute { size: 0, has_overwrite_extents: true },
            )
            .accept_from_remote_volume()
        );
        assert!(
            !Mutation::replace_or_insert_object(
                ObjectKey::attribute(oid, AttributeId::DATA, AttributeKey::Attribute),
                ObjectValue::Attribute { size: MAX_FILE_SIZE + 1, has_overwrite_extents: false },
            )
            .accept_from_remote_volume()
        );
        assert!(
            !Mutation::replace_or_insert_object(
                ObjectKey::attribute(oid, AttributeId::FSVERITY_MERKLE, AttributeKey::Attribute),
                ObjectValue::Attribute { size: 0, has_overwrite_extents: false },
            )
            .accept_from_remote_volume()
        );
        assert!(
            !Mutation::insert_object(
                ObjectKey::object(oid),
                ObjectValue::Object {
                    kind: ObjectKind::File { refs: 1 },
                    attributes: ObjectAttributes::default(),
                    legacy_allocated_size: 4096,
                },
            )
            .accept_from_remote_volume()
        );
        assert!(
            !Mutation::insert_object(
                ObjectKey::object(oid),
                ObjectValue::Object {
                    kind: ObjectKind::Graveyard,
                    attributes: ObjectAttributes::default(),
                    legacy_allocated_size: 0,
                },
            )
            .accept_from_remote_volume()
        );
        assert!(
            !Mutation::replace_or_insert_object(
                ObjectKey::keys(oid),
                ObjectValue::keys(
                    vec![
                        (VOLUME_DATA_KEY_ID, dummy_key.clone()),
                        (VOLUME_DATA_KEY_ID, dummy_key.clone())
                    ]
                    .into()
                ),
            )
            .accept_from_remote_volume()
        );
        assert!(
            !Mutation::replace_or_insert_object(
                ObjectKey::keys(oid),
                ObjectValue::keys(vec![(FSCRYPT_KEY_ID + 10, dummy_key.clone())].into()),
            )
            .accept_from_remote_volume()
        );
        assert!(
            !Mutation::replace_or_insert_object(
                ObjectKey::keys(oid),
                ObjectValue::keys(
                    vec![(
                        VOLUME_DATA_KEY_ID,
                        EncryptionKey::LegacyFxfs(FxfsKey {
                            wrapping_key_id: [0; 16],
                            key: WrappedKeyBytes([0; FXFS_WRAPPED_KEY_SIZE]),
                        }),
                    )]
                    .into(),
                ),
            )
            .accept_from_remote_volume()
        );
        assert!(
            !Mutation::merge_object(
                ObjectKey::keys(oid),
                ObjectValue::keys(vec![(VOLUME_DATA_KEY_ID, dummy_key.clone())].into()),
            )
            .accept_from_remote_volume()
        );
        let fscrypt_key = EncryptionKey::FscryptInoLblk32File { key_identifier: [0; 16] };
        assert!(
            !Mutation::replace_or_insert_object(
                ObjectKey::keys(oid),
                ObjectValue::keys(vec![(VOLUME_DATA_KEY_ID, fscrypt_key.clone())].into()),
            )
            .accept_from_remote_volume()
        );
        assert!(
            Mutation::replace_or_insert_object(
                ObjectKey::keys(oid),
                ObjectValue::keys(vec![(FSCRYPT_KEY_ID, dummy_key)].into()),
            )
            .accept_from_remote_volume()
        );
        assert!(
            Mutation::replace_or_insert_object(
                ObjectKey::keys(oid),
                ObjectValue::keys(vec![(FSCRYPT_KEY_ID, fscrypt_key)].into()),
            )
            .accept_from_remote_volume()
        );
        assert!(
            !Mutation::replace_or_insert_object(ObjectKey::object(oid), ObjectValue::Trim)
                .accept_from_remote_volume()
        );
        assert!(
            !Mutation::replace_or_insert_object(
                ObjectKey::attribute(oid, AttributeId::BLOB_METADATA, AttributeKey::Attribute),
                ObjectValue::blob_metadata_attribute(0, 0),
            )
            .accept_from_remote_volume()
        );
        assert!(!Mutation::BeginFlush.accept_from_remote_volume());
        assert!(!Mutation::DeleteVolume.accept_from_remote_volume());
        assert!(
            !Mutation::Allocator(AllocatorMutation::MarkForDeletion(oid))
                .accept_from_remote_volume()
        );

        // 6. Length bounds on inline xattrs, inline symlinks, xattr names, and child names.
        assert!(
            Mutation::replace_or_insert_object(
                ObjectKey::extended_attribute(oid, vec![b'k'; MAX_XATTR_NAME_SIZE]),
                ObjectValue::inline_extended_attribute(vec![b'v'; MAX_INLINE_XATTR_SIZE]),
            )
            .accept_from_remote_volume()
        );
        assert!(
            !Mutation::replace_or_insert_object(
                ObjectKey::extended_attribute(oid, vec![b'k'; MAX_XATTR_NAME_SIZE + 1]),
                ObjectValue::inline_extended_attribute(vec![b'v'; MAX_INLINE_XATTR_SIZE]),
            )
            .accept_from_remote_volume()
        );
        assert!(
            !Mutation::replace_or_insert_object(
                ObjectKey::extended_attribute(oid, vec![b'k'; MAX_XATTR_NAME_SIZE]),
                ObjectValue::inline_extended_attribute(vec![b'v'; MAX_INLINE_XATTR_SIZE + 1]),
            )
            .accept_from_remote_volume()
        );
        for encrypted in [false, true] {
            let make_symlink = |len| {
                let kind = if encrypted {
                    ObjectKind::EncryptedSymlink { refs: 1, link: vec![b't'; len].into() }
                } else {
                    ObjectKind::Symlink { refs: 1, link: vec![b't'; len].into() }
                };
                Mutation::insert_object(
                    ObjectKey::object(oid),
                    ObjectValue::Object {
                        kind,
                        attributes: ObjectAttributes::default(),
                        legacy_allocated_size: 0,
                    },
                )
            };
            assert!(make_symlink(MAX_INLINE_SYMLINK_SIZE).accept_from_remote_volume());
            assert!(!make_symlink(MAX_INLINE_SYMLINK_SIZE + 1).accept_from_remote_volume());
        }
        let max_name = "a".repeat(MAX_FILENAME_LEN);
        let too_long_name = "a".repeat(MAX_FILENAME_LEN + 1);
        for (ok_key, bad_key) in [
            (
                ObjectKey::child(dir_id, &max_name, DirType::Normal),
                ObjectKey::child(dir_id, &too_long_name, DirType::Normal),
            ),
            (
                ObjectKey::child(dir_id, &max_name, DirType::Casefold),
                ObjectKey::child(dir_id, &too_long_name, DirType::Casefold),
            ),
            (
                ObjectKey::child(dir_id, &max_name, DirType::LegacyCasefold),
                ObjectKey::child(dir_id, &too_long_name, DirType::LegacyCasefold),
            ),
            (
                ObjectKey::encrypted_child(dir_id, vec![b'a'; MAX_FILENAME_LEN], None),
                ObjectKey::encrypted_child(dir_id, vec![b'a'; MAX_FILENAME_LEN + 1], None),
            ),
            (
                ObjectKey::encrypted_child(dir_id, vec![b'a'; MAX_FILENAME_LEN], Some(1)),
                ObjectKey::encrypted_child(dir_id, vec![b'a'; MAX_FILENAME_LEN + 1], Some(1)),
            ),
        ] {
            assert!(
                Mutation::replace_or_insert_object(ok_key, child_val.clone())
                    .accept_from_remote_volume()
            );
            assert!(
                !Mutation::replace_or_insert_object(bad_key, child_val.clone())
                    .accept_from_remote_volume()
            );
        }
    }

    #[test]
    fn test_accept_from_remote_volume_allocated_size_variants() {
        let oid = 1000u64;
        let obj = |legacy_allocated_size| ObjectValue::Object {
            kind: ObjectKind::File { refs: 1 },
            attributes: ObjectAttributes::default(),
            legacy_allocated_size,
        };

        assert!(
            Mutation::insert_object(ObjectKey::object(oid), obj(0)).accept_from_remote_volume()
        );
        assert!(
            !Mutation::insert_object(ObjectKey::object(oid), obj(4096)).accept_from_remote_volume()
        );
        assert!(
            Mutation::replace_or_insert_object(ObjectKey::object(oid), obj(0))
                .accept_from_remote_volume()
        );
        assert!(
            !Mutation::replace_or_insert_object(ObjectKey::object(oid), obj(4096))
                .accept_from_remote_volume()
        );
        assert!(
            !Mutation::merge_object(ObjectKey::object(oid), obj(0)).accept_from_remote_volume()
        );

        assert!(
            Mutation::merge_object(ObjectKey::object(oid), ObjectValue::None)
                .accept_from_remote_volume()
        );
        assert!(
            !Mutation::replace_or_insert_object(
                ObjectKey::allocated_size(oid),
                ObjectValue::AllocatedSize(0),
            )
            .accept_from_remote_volume()
        );
        assert!(
            !Mutation::replace_or_insert_object(
                ObjectKey::object(oid),
                ObjectValue::AllocatedSize(0),
            )
            .accept_from_remote_volume()
        );
        assert!(
            !Mutation::replace_or_insert_object(
                ObjectKey::graveyard_trim_entry(1, oid),
                ObjectValue::Some,
            )
            .accept_from_remote_volume()
        );
    }

    #[fuchsia::test]
    async fn test_skip_lock_checks_allows_valid_mutations_without_locks() {
        let device = DeviceHolder::new(FakeDevice::new(8192, 4096));
        let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
        let root_vol = root_volume(fs.clone()).await.expect("root_volume failed");
        let store = root_vol
            .new_volume("test", NewChildStoreOptions::default())
            .await
            .expect("new_volume failed");
        let store_id = store.store_object_id();
        let root_dir_id = store.root_directory_object_id();

        let file_id = {
            let mut t = store
                .new_transaction(
                    lock_keys![LockKey::object(store_id, root_dir_id)],
                    Options::default(),
                )
                .await
                .unwrap();
            let root_dir = Directory::open(&store, root_dir_id).await.unwrap();
            let file = root_dir.create_child_file(&mut t, "f").await.unwrap();
            t.commit().await.unwrap();
            file.object_id()
        };

        let mut t = store
            .new_transaction(
                LockKeys::None,
                Options { skip_lock_checks: true, ..Default::default() },
            )
            .await
            .expect("new_transaction failed");
        t.add(
            store_id,
            Mutation::replace_or_insert_object(
                ObjectKey::object(file_id),
                ObjectValue::Object {
                    kind: ObjectKind::File { refs: 1 },
                    attributes: ObjectAttributes::default(),
                    legacy_allocated_size: 0,
                },
            ),
        );
        t.add(
            store_id,
            Mutation::replace_or_insert_object(
                ObjectKey::child(root_dir_id, "alias", DirType::Normal),
                ObjectValue::Child(ChildValue {
                    object_id: file_id,
                    object_descriptor: ObjectDescriptor::File,
                }),
            ),
        );
        t.add(
            store_id,
            Mutation::replace_or_insert_object(
                ObjectKey::keys(file_id),
                ObjectValue::Keys(EncryptionKeys::default()),
            ),
        );
        t.add(
            store_id,
            Mutation::replace_or_insert_object(
                ObjectKey::extended_attribute(file_id, b"user.a".to_vec()),
                ObjectValue::inline_extended_attribute(b"val".to_vec()),
            ),
        );
        t.add(
            store_id,
            Mutation::replace_or_insert_object(
                ObjectKey::project_limit(root_dir_id, ProjectId::new(1).unwrap()),
                ObjectValue::BytesAndNodes(BytesAndNodes { bytes: 1024, nodes: 10 }),
            ),
        );
        t.merge_bytes_and_nodes(
            store_id,
            ObjectKey::project_usage(root_dir_id, ProjectId::new(1).unwrap()),
            BytesAndNodes { bytes: 4096, nodes: 1 },
        );
        t.commit().await.expect("commit with skip_lock_checks failed");

        drop(store);
        drop(root_vol);
        fs.close().await.expect("close failed");
    }

    #[cfg(debug_assertions)]
    #[fuchsia::test]
    #[should_panic(expected = "Usage is all handled by merging deltas")]
    async fn test_skip_lock_checks_enforces_merge_only_project_usage() {
        let sink = Arc::new(MockSink::default());
        let mut t = Transaction::new(
            sink,
            Options { skip_lock_checks: true, ..Default::default() },
            LockKeys::None,
        )
        .await
        .expect("new_transaction failed");
        t.add_with_object_internal(
            1,
            Mutation::replace_or_insert_object(
                ObjectKey::project_usage(1, ProjectId::new(1).unwrap()),
                ObjectValue::BytesAndNodes(BytesAndNodes { bytes: 100, nodes: 1 }),
            ),
            AssocObj::None,
        );
    }

    #[cfg(debug_assertions)]
    #[fuchsia::test]
    #[should_panic(expected = "Not holding required lock for DeleteVolume")]
    async fn test_skip_lock_checks_enforces_delete_volume_flush_lock() {
        let sink = Arc::new(MockSink::default());
        let mut t = Transaction::new(
            sink,
            Options { skip_lock_checks: true, ..Default::default() },
            LockKeys::None,
        )
        .await
        .expect("new_transaction failed");
        t.add(1, Mutation::DeleteVolume);
    }

    #[fuchsia::test]
    #[should_panic(expected = "skip_lock_checks requires LockKeys::None")]
    async fn test_skip_lock_checks_rejects_non_empty_lock_keys() {
        let sink = Arc::new(MockSink::default());
        let _t = Transaction::new(
            sink,
            Options { skip_lock_checks: true, ..Default::default() },
            lock_keys![LockKey::object(1, 1)],
        )
        .await
        .expect("new_transaction failed");
    }
}
