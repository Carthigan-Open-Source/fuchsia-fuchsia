// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

pub mod allocator;
pub mod caching_object_handle;
pub mod data_object_handle;
pub mod directory;
pub mod extent;
mod extent_mapping_iterator;
mod extent_record;
pub mod flush;
use crate::filesystem::FlushReason;
pub mod graveyard;
mod install;
pub mod journal;
mod key_manager;
pub mod merge;
pub mod object_manager;
pub mod object_record;
pub mod project_id;
mod store_object_handle;
pub mod transaction;
mod tree;
mod tree_cache;
pub mod volume;

pub use data_object_handle::{
    DataObjectHandle, DataObjectState, DirectWriter, FileExtent, FsverityDriverInfo,
    FsverityStateInner, RangeType,
};
pub use directory::{Directory, MAX_INLINE_SYMLINK_SIZE};
pub use key_manager::KeyManager;
pub use object_record::{
    ChildValue, DirType, FscryptDirInfo, FscryptPolicyFlags, LEGACY_FSCRYPT_FLAGS,
    ObjectDescriptor, PosixAttributes, Timestamp,
};
pub use store_object_handle::{
    FxfsDataKey, MAX_INLINE_XATTR_SIZE, MAX_XATTR_NAME_SIZE, MAX_XATTR_VALUE_SIZE,
    SetExtendedAttributeMode, StoreObjectHandle, enable_watchdog_backtrace,
};

use crate::errors::FxfsError;
use crate::filesystem::{
    ApplyContext, ApplyMode, Filesystem, FxFilesystem, JournalingObject, MAX_FILE_SIZE,
    SyncOptions, TruncateGuard,
};
use crate::log::*;
use crate::lsm_tree::cache::ObjectCache;
use crate::lsm_tree::merge::Merger;
use crate::lsm_tree::types::{Existence, Item, ItemRef, LayerIterator};
use crate::lsm_tree::{LSMTree, LayerSet, LockedLayer, Query, open_layers};
use crate::object_handle::{INVALID_OBJECT_ID, ObjectHandle, ObjectProperties, ReadObjectHandle};
use crate::object_store::allocator::Allocator;
use crate::object_store::graveyard::Graveyard;
use crate::object_store::journal::{JournalCheckpoint, JournalCheckpointV32, JournaledTransaction};
use crate::object_store::transaction::{
    AssocObj, AssociatedObject, LockKey, LockKeys, MutationV57, MutationV59, MutationV61,
    MutationV62, MutationV63, MutationV65, MutationV66, MutationV68, MutationV69, MutationV70,
    MutationV71, ObjectMutationIterator, ObjectStoreMutation, Operation, Options,
    ReservationOptions, Transaction, WriteGuard, lock_keys,
};
use crate::serialized_types::{
    AES_JOURNAL_ENCRYPTION_VERSION, DEFAULT_MAX_SERIALIZED_RECORD_SIZE, Migrate,
    TWO_KEY_XTS_VERSION, Version, Versioned, VersionedLatest, migrate_nodefault,
    migrate_to_version,
};
use anyhow::{Context, Error, anyhow, bail, ensure};
use async_trait::async_trait;
use fidl_fuchsia_io as fio;
use fprint::TypeFingerprint;
use fscrypt::proxy_filename::ProxyFilename;
use fuchsia_sync::Mutex;
use fxfs_crypto::ff1::Ff1;
use fxfs_crypto::{
    CipherHolder, Crypt, FXFS_KEY_SIZE, JournalCipher, JournalXtsCipher, KeyPurpose, ObjectType,
    StreamCipher, UnwrappedKey, WrappedKey, XtsKey, key_to_cipher,
};
use scopeguard::ScopeGuard;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt;
use std::num::NonZero;
use std::ops::Bound;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use storage_device::Device;
use storage_units::BlockSize;
use uuid::Uuid;

pub use extent::Extent;
pub use extent_record::{ExtentMode, ExtentValue};
pub use object_record::{
    AttributeId, AttributeKey, BytesAndNodes, EncryptionKey, EncryptionKeys,
    ExtendedAttributeValue, FsverityMetadata, FxfsKey, FxfsKeyV49, ObjectAttributes, ObjectKey,
    ObjectKeyData, ObjectKind, ObjectValue, PosixOwner, ProjectProperty, RootDigest,
};
pub use project_id::{ProjectId, ProjectIdExt};
pub use transaction::Mutation;

// For encrypted stores, the lower 32 bits of the object ID are encrypted to make side-channel
// attacks more difficult. This mask can be used to extract the hi part of the object ID.
pub(crate) const OBJECT_ID_HI_MASK: u64 = 0xffffffff00000000;

// Number of fast `Layer::key_exists` probes before falling back to exact layer seeks when
// allocating a low-32-bit object ID.
const MAX_FAST_LOW_32_BIT_ID_ATTEMPTS: usize = 32;

// Maximum number of exact random probes for a free low-32-bit object ID before returning
// `FxfsError::NoSpace`.
const MAX_EXACT_LOW_32_BIT_ID_ATTEMPTS: usize = 128;

// At time of writing, this threshold limits transactions that delete extents to about 10,000 bytes.
const TRANSACTION_MUTATION_THRESHOLD: usize = 200;

// The number of keys we want to pre-cache for flushes.  We cache up to 4 keys so that we don't need
// to call the crypt service during a flush:
// - Up to 2 flushes can occur between `prepare_commit` and acquiring `commit_mutex` on a
//   transaction T1 (one minor flush for prior journal mutations, followed by one major compaction
//   when `immutable_layer_count() > 1` and `needs_flush == false`).
// - Up to 2 flushes can occur after T1 commits without a subsequent transaction calling
//   `prepare_commit` (one minor flush for T1's mutations, followed by one major compaction when
//   `immutable_layer_count() > 1` and `needs_flush == false`).
const CACHED_KEYS_LIMIT: usize = 4;

// Encrypted files and directories use the fscrypt key (identified by `FSCRYPT_KEY_ID`) to encrypt
// file contents and filenames respectively. All non-fscrypt encrypted files otherwise default to
// using the `VOLUME_DATA_KEY_ID` key. Note, the filesystem always uses the `VOLUME_DATA_KEY_ID`
// key to encrypt large extended attributes. Thus, encrypted files and directories with large
// xattrs will have both an fscrypt and volume data key.
pub const VOLUME_DATA_KEY_ID: u64 = 0;
pub const FSCRYPT_KEY_ID: u64 = 1;

/// Handles store an owner that must implement this trait, which allows the handle to get back to
/// the store that holds its object.
///
/// Handle methods that need a local `ObjectStore` (anything that writes or touches the device,
/// the allocator, extents or the graveyard) require [`LocalHandleOwner`].
pub trait HandleOwner: Send + Sync + 'static {
    type Store: ObjectStoreTrait;

    /// Returns the store that holds the handle's object.
    fn store(&self) -> &Self::Store;
}

/// A [`HandleOwner`] backed by a local [`ObjectStore`].
pub trait LocalHandleOwner: HandleOwner<Store = ObjectStore> {}
impl<T: HandleOwner<Store = ObjectStore> + ?Sized> LocalHandleOwner for T {}

/// StoreInfo stores information about the object store.  This is stored within the parent object
/// store, and is used, for example, to get the persistent layer objects.
pub type StoreInfo = StoreInfoV69;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, TypeFingerprint, Versioned)]
pub struct StoreInfoV69 {
    /// The globally unique identifier for the associated object store. If unset, will be all zero.
    guid: [u8; 16],

    /// The last used object ID.  Note that this field is not accurate in memory; ObjectStore's
    /// last_object_id field is the one to use in that case.  Technically, this might not be the
    /// last object ID used for the latest transaction that created an object because we use this at
    /// the point of creating the object but before we commit the transaction.  Transactions can
    /// then get committed in an arbitrary order (or not at all).
    last_object_id: LastObjectIdInfoV69,

    /// Object ids for layers.  TODO(https://fxbug.dev/294077471): need a layer of indirection here
    /// so we can support snapshots.
    pub layers: Vec<u64>,

    /// The object ID for the root directory.
    root_directory_object_id: u64,

    /// The object ID for the graveyard.
    graveyard_directory_object_id: u64,

    /// The number of live objects in the store.  This should *not* be trusted; it can be invalid
    /// due to filesystem inconsistencies.
    object_count: u64,

    /// The (wrapped) key that encrypted mutations should use.
    mutations_key: Option<FxfsKeyV49>,

    /// Mutations for the store are encrypted using a stream cipher.  To decrypt the mutations, we
    /// need to know the offset in the cipher stream to start it.
    mutations_cipher_offset: u64,

    /// If we have to flush the store whilst we do not have the key, we need to write the encrypted
    /// mutations to an object. This is the object ID of that file if it exists.
    pub encrypted_mutations_object_id: u64,

    /// A directory for storing internal files in a directory structure. Holds INVALID_OBJECT_ID
    /// when the directory doesn't yet exist.
    internal_directory_object_id: u64,
}

#[derive(Migrate, Serialize, Deserialize, TypeFingerprint, Versioned)]
#[migrate_to_version(StoreInfoV69)]
#[migrate_nodefault]
pub struct StoreInfoV52 {
    guid: [u8; 16],
    last_object_id: LastObjectIdInfoV52,
    layers: Vec<u64>,
    root_directory_object_id: u64,
    graveyard_directory_object_id: u64,
    object_count: u64,
    mutations_key: Option<FxfsKeyV49>,
    mutations_cipher_offset: u64,
    encrypted_mutations_object_id: u64,
    internal_directory_object_id: u64,
}

type LastObjectIdInfo = LastObjectIdInfoV69;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, TypeFingerprint)]
enum LastObjectIdInfoV69 {
    Unencrypted {
        id: u64,
    },
    /// Legacy 32-byte raw key (unwrapped via `WrappedKey::FxfsSingleKey`).
    LegacyEncrypted {
        id: u64,
        key: FxfsKeyV49,
    },
    Low32Bit,
    /// Object IDs are encrypted to reduce the amount of information that sequential object IDs
    /// reveal (such as the number of files in the system and the ordering of their creation in
    /// time).  Only the bottom 32 bits of the object ID are encrypted whilst the top 32 bits
    /// will increment after 2^32 object IDs have been used and this allows us to roll the key.
    /// The key is unwrapped via `WrappedKey::Fxfs` (64 bytes derived by the Crypt service) and
    /// the first 32 bytes are used for FF1.
    Encrypted {
        /// The *unencrypted* value of the last object ID.
        id: u64,
        key: FxfsKeyV49,
    },
}

#[derive(Serialize, Deserialize, TypeFingerprint)]
enum LastObjectIdInfoV52 {
    Unencrypted { id: u64 },
    Encrypted { id: u64, key: FxfsKeyV49 },
    Low32Bit,
}

impl From<LastObjectIdInfoV52> for LastObjectIdInfoV69 {
    fn from(old: LastObjectIdInfoV52) -> Self {
        match old {
            LastObjectIdInfoV52::Unencrypted { id } => LastObjectIdInfoV69::Unencrypted { id },
            LastObjectIdInfoV52::Encrypted { id, key } => {
                LastObjectIdInfoV69::LegacyEncrypted { id, key }
            }
            LastObjectIdInfoV52::Low32Bit => LastObjectIdInfoV69::Low32Bit,
        }
    }
}

impl Default for LastObjectIdInfo {
    fn default() -> Self {
        LastObjectIdInfo::Unencrypted { id: 0 }
    }
}

impl StoreInfo {
    /// Returns the parent objects for this store.
    pub fn parent_objects(&self) -> Vec<u64> {
        // We should not include the ID of the store itself, since that should be referred to in the
        // volume directory.
        let mut objects = self.layers.to_vec();
        if self.encrypted_mutations_object_id != INVALID_OBJECT_ID {
            objects.push(self.encrypted_mutations_object_id);
        }
        objects
    }
}

// TODO(https://fxbug.dev/42178037): We should test or put checks in place to ensure this limit isn't exceeded.
// It will likely involve placing limits on the maximum number of layers.
pub const MAX_STORE_INFO_SERIALIZED_SIZE: usize = 131072;

// This needs to be large enough to accommodate the maximum amount of unflushed data (data that is
// in the journal but hasn't yet been written to layer files) for a store.  We set a limit because
// we want to limit the amount of memory use in the case the filesystem is corrupt or under attack.
pub const MAX_ENCRYPTED_MUTATIONS_SIZE: usize = 16 * journal::DEFAULT_RECLAIM_SIZE as usize;

#[derive(Default)]
pub struct HandleOptions {
    /// If true, transactions used by this handle will skip journal space checks.
    pub skip_journal_checks: bool,
    /// If true, data written to any attribute of this handle will not have per-block checksums
    /// stored in the extent records.  Checksums are still recorded in the journal when barriers
    /// are disabled, since they are required to detect torn writes during replay.
    pub skip_checksums: bool,
}

/// Parameters for encrypting a newly created object.
pub struct ObjectEncryptionOptions {
    pub key_id: u64,
    pub key: EncryptionKey,

    /// If `Some`, the unwrapped key is cached in `KeyManager`. If `None`, only the wrapped key
    /// record is written to the store (used for layer files stored in the unencrypted root store,
    /// whose cipher is passed explicitly by the layer/writer).
    pub unwrapped_key: Option<UnwrappedKey>,
}

pub struct StoreOptions {
    /// The store is unencrypted if store is none.
    pub crypt: Option<Arc<dyn Crypt>>,
}

impl Default for StoreOptions {
    fn default() -> Self {
        Self { crypt: None }
    }
}

#[derive(Default)]
pub struct NewChildStoreOptions {
    pub options: StoreOptions,

    /// Specifies the object ID in the root store to be used for the store.  If set to
    /// INVALID_OBJECT_ID (the default and typical case), a suitable ID will be chosen.
    pub object_id: u64,

    /// If true, reserve all 32 bit object_ids.  All new objects will start with IDs exceeding
    /// 0x1_0000_0000.
    pub reserve_32bit_object_ids: bool,

    /// Object IDs will be restricted to 32 bits.  This involves a less performant algorithm and so
    /// should not be used unless necessary.
    pub low_32_bit_object_ids: bool,

    /// If set, use this GUID for the new store.
    pub guid: Option<[u8; 16]>,

    /// Specifies the object ID to use for the store's root directory. If `None` (the default), a
    /// suitable ID will be allocated automatically.
    ///
    /// Requires `low_32_bit_object_ids` to be true and the ID to fit in 32 bits. Must not equal
    /// `graveyard_directory_object_id`.
    pub root_directory_object_id: Option<NonZero<u64>>,

    /// Specifies the object ID to use for the store's graveyard directory. If `None` (the
    /// default), a suitable ID will be allocated automatically.
    ///
    /// Requires `low_32_bit_object_ids` to be true and the ID to fit in 32 bits. Must not equal
    /// `root_directory_object_id`.
    pub graveyard_directory_object_id: Option<NonZero<u64>>,
}

pub type EncryptedMutations = EncryptedMutationsV49;

#[derive(Clone, Default, Deserialize, Serialize, TypeFingerprint)]
pub struct EncryptedMutationsV49 {
    // Information about the mutations are held here, but the actual encrypted data is held within
    // data.  For each transaction, we record the checkpoint and the count of mutations within the
    // transaction.  The checkpoint is required for the log file offset (which we need to apply the
    // mutations), and the version so that we can correctly decode the mutation after it has been
    // decrypted. The count specifies the number of serialized mutations encoded in |data|.
    transactions: Vec<(JournalCheckpointV32, u64)>,

    // The encrypted mutations.
    #[serde(with = "crate::zerocopy_serialization")]
    data: Vec<u8>,

    // If the mutations key was rolled, this holds the offset in `data` where the new key should
    // apply.
    mutations_key_roll: Vec<(usize, FxfsKeyV49)>,
}

impl std::fmt::Debug for EncryptedMutations {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> Result<(), fmt::Error> {
        f.debug_struct("EncryptedMutations")
            .field("transactions", &self.transactions)
            .field("len", &self.data.len())
            .field(
                "mutations_key_roll",
                &self.mutations_key_roll.iter().map(|k| k.0).collect::<Vec<usize>>(),
            )
            .finish()
    }
}

impl Versioned for EncryptedMutations {
    fn max_serialized_size() -> Option<u64> {
        Some(MAX_ENCRYPTED_MUTATIONS_SIZE as u64)
    }
}

impl EncryptedMutations {
    fn from_replayed_mutations(
        store_object_id: u64,
        transactions: Vec<JournaledTransaction>,
    ) -> Self {
        let mut this = Self::default();
        for JournaledTransaction { checkpoint, non_root_mutations, .. } in transactions {
            for (object_id, mutation) in non_root_mutations {
                if store_object_id == object_id {
                    if let Mutation::EncryptedObjectStore(data) = mutation {
                        this.push(&checkpoint, data);
                    } else if let Mutation::UpdateMutationsKey(key) = mutation {
                        this.mutations_key_roll.push((this.data.len(), key.into()));
                    }
                }
            }
        }
        this
    }

    fn extend(&mut self, other: &EncryptedMutations) {
        self.transactions.extend_from_slice(&other.transactions[..]);
        self.mutations_key_roll.extend(
            other
                .mutations_key_roll
                .iter()
                .map(|(offset, key)| (offset + self.data.len(), key.clone())),
        );
        self.data.extend_from_slice(&other.data[..]);
    }

    fn push(&mut self, checkpoint: &JournalCheckpoint, data: Box<[u8]>) {
        let len = data.len();
        self.data.append(&mut data.into());
        if checkpoint.version >= AES_JOURNAL_ENCRYPTION_VERSION {
            // Chunks of the same transaction share the same checkpoint, so coalesce their lengths.
            if let Some((last_checkpoint, total_len)) = self.transactions.last_mut() {
                if last_checkpoint.file_offset == checkpoint.file_offset {
                    *total_len += len as u64;
                    return;
                }
            }
            self.transactions.push((checkpoint.clone(), len as u64));
        } else {
            // If the checkpoint is the same as the last mutation we pushed, increment the count.
            if let Some((last_checkpoint, count)) = self.transactions.last_mut() {
                if last_checkpoint.file_offset == checkpoint.file_offset {
                    *count += 1;
                    return;
                }
            }
            self.transactions.push((checkpoint.clone(), 1));
        }
    }
}

pub enum LockState {
    Locked,
    Unencrypted,
    Unlocked {
        crypt: Arc<dyn Crypt>,
        cached_keys: Vec<(NonZero<u64>, EncryptionKey, UnwrappedKey)>,
        mutations_cipher: JournalCipher,
    },

    // The store is unlocked, but in a read-only state, and no flushes or other operations will be
    // performed on the store.
    UnlockedReadOnly(Arc<dyn Crypt>),

    // The store is encrypted but is now in an unusable state (due to a failure to sync the journal
    // after locking the store).  The store cannot be unlocked.
    Invalid,

    // Before we've read the StoreInfo we might not know whether the store is Locked or Unencrypted.
    // This can happen when lazily opening stores (ObjectManager::lazy_open_store).
    Unknown,

    // The store is in the process of being locked.  Whilst the store is being locked, the store
    // isn't usable; assertions will trip if any mutations are applied.
    Locking,

    // Whilst we're unlocking, we will replay encrypted mutations.  The store isn't usable until
    // it's in the Unlocked state.
    Unlocking,

    // The store has been deleted.
    Deleted,
}

impl fmt::Debug for LockState {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            LockState::Locked => "Locked",
            LockState::Unencrypted => "Unencrypted",
            LockState::Unlocked { .. } => "Unlocked",
            LockState::UnlockedReadOnly(..) => "UnlockedReadOnly",
            LockState::Invalid => "Invalid",
            LockState::Unknown => "Unknown",
            LockState::Locking => "Locking",
            LockState::Unlocking => "Unlocking",
            LockState::Deleted => "Deleted",
        })
    }
}

#[derive(PartialEq, Eq)]
enum ReservedState {
    Reserved,
    Unreserved,
}

enum LastObjectId {
    // This is used when the store is encrypted, but the key and ID isn't yet available.
    Pending,

    Unencrypted {
        id: u64,
    },

    Encrypted {
        // The *unencrypted* value of the last object ID.
        id: u64,

        // Encrypted stores will use a cipher to obfuscate the object ID.
        cipher: Box<Ff1>,
    },

    Low32Bit {
        reserved: HashMap<u32, ReservedState>,
    },
}

impl LastObjectId {
    /// Returns true if object IDs require reservations.
    fn uses_reserved_ids(&self) -> bool {
        matches!(self, LastObjectId::Low32Bit { .. })
    }

    /// Computes the next `(unencrypted_id, object_id)` pair without updating state, or `None` if
    /// the current cipher/range is exhausted or this strategy does not allocate sequentially.
    fn next_id(&self) -> Option<(u64, NonZero<u64>)> {
        match self {
            LastObjectId::Unencrypted { id } => {
                id.checked_add(1).and_then(NonZero::new).map(|next| (next.get(), next))
            }
            LastObjectId::Encrypted { id, cipher } => {
                let mut next = *id;
                let hi = next & OBJECT_ID_HI_MASK;
                loop {
                    if next as u32 == u32::MAX {
                        return None;
                    }
                    next += 1;
                    let candidate = hi | cipher.encrypt(next as u32) as u64;
                    if let Some(candidate) = NonZero::new(candidate) {
                        return Some((next, candidate));
                    }
                }
            }
            LastObjectId::Pending | LastObjectId::Low32Bit { .. } => None,
        }
    }

    /// Tries to get the next object ID.  Returns None if a new cipher is required because all
    /// object IDs that can be generated with the current cipher have been exhausted, or if only
    /// using the lower 32 bits which requires an async algorithm.
    fn try_get_next(&mut self) -> Option<NonZero<u64>> {
        let (next, object_id) = self.next_id()?;
        match self {
            LastObjectId::Unencrypted { id } | LastObjectId::Encrypted { id, .. } => *id = next,
            LastObjectId::Pending | LastObjectId::Low32Bit { .. } => unreachable!(),
        }
        Some(object_id)
    }

    /// Returns `None` if it's not possible to peek at the next object ID.
    fn peek_next(&self) -> Option<NonZero<u64>> {
        self.next_id().map(|(_, object_id)| object_id)
    }

    /// Returns the last allocated object ID, or `None` for algorithms that don't use one.
    fn id(&self) -> Option<u64> {
        match self {
            LastObjectId::Unencrypted { id } | LastObjectId::Encrypted { id, .. } => Some(*id),
            LastObjectId::Pending | LastObjectId::Low32Bit { .. } => None,
        }
    }

    /// Returns true if `id` is reserved (it must be 32 bits).
    fn is_reserved(&self, id: u64) -> bool {
        match self {
            LastObjectId::Low32Bit { reserved } => {
                u32::try_from(id).is_ok_and(|id| reserved.contains_key(&id))
            }
            _ => false,
        }
    }

    /// Reserves `id`.
    fn reserve(&mut self, id: u64) {
        match self {
            LastObjectId::Low32Bit { reserved } => {
                assert!(reserved.insert(id.try_into().unwrap(), ReservedState::Reserved).is_none())
            }
            _ => unreachable!(),
        }
    }

    /// Unreserves `id`.
    fn unreserve(&mut self, id: u64) {
        match self {
            LastObjectId::Low32Bit { reserved } => {
                // To avoid races, where a reserved ID transitions from being reserved to being
                // actually used in a committed transaction, we delay removing entries from
                // `reserved` until a suitable point.
                //
                // On thread A, we might have:
                //
                //   A1. Commit transaction (insert a record into the LSM tree that uses ID)
                //   A2. `unreserve`
                //
                // And on another thread B, we might have:
                //
                //   B1. Drain `Unreserved` entries.
                //   B2. Check tree and `reserved` to see if ID is used.
                //
                // B2 will involve calling `LsmTree::layer_set` which should be thought of as a
                // snapshot, so the change A1 might not be visible to thread B, but it won't matter
                // because `reserved` will still include the ID.  So long as each thread does the
                // operations in this order, it should be safe.
                //
                // Objects created with an explicit ID (e.g. when importing another filesystem)
                // were never reserved, so there is nothing to unreserve for them.  Callers
                // inserting explicit IDs must ensure they do not collide with concurrent
                // reservations.
                if let Ok(id) = u32::try_from(id)
                    && let Some(state) = reserved.get_mut(&id)
                {
                    *state = ReservedState::Unreserved;
                }
            }
            _ => {}
        }
    }

    fn unreserve_batch(&mut self, ids: impl IntoIterator<Item = u64>) {
        if matches!(self, LastObjectId::Low32Bit { .. }) {
            for id in ids {
                self.unreserve(id);
            }
        }
    }

    /// Removes `Unreserved` IDs from the `reserved` map.
    fn drain_unreserved(&mut self) {
        match self {
            LastObjectId::Low32Bit { reserved } => {
                reserved.retain(|_, state| *state == ReservedState::Reserved);
            }
            _ => {}
        }
    }
}

pub struct ReservedId<'a>(&'a ObjectStore, NonZero<u64>);

impl<'a> ReservedId<'a> {
    pub fn new(store: &'a ObjectStore, id: NonZero<u64>) -> Self {
        Self(store, id)
    }

    pub fn get(&self) -> u64 {
        self.1.get()
    }

    /// The caller takes responsibility for this id.
    #[must_use]
    pub fn release(self) -> NonZero<u64> {
        let id = self.1;
        std::mem::forget(self);
        id
    }
}

impl Drop for ReservedId<'_> {
    fn drop(&mut self) {
        self.0.last_object_id.lock().unreserve(self.1.get());
    }
}

/// An RAII batch of reserved object IDs allocated by [`ObjectStore::allocate_object_ids`].
///
/// Dropping the batch unreserves all IDs in a single `last_object_id` lock acquisition unless
/// [`Self::release`] is called to transfer ownership (e.g. into a remote volume lease table or
/// `Operation::Insert` transaction mutations).
pub struct ReservedIds<'a> {
    store: &'a ObjectStore,
    ids: Vec<u64>,
}

impl fmt::Debug for ReservedIds<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReservedIds")
            .field("store_object_id", &self.store.store_object_id)
            .field("ids", &self.ids)
            .finish()
    }
}

impl<'a> ReservedIds<'a> {
    fn new(store: &'a ObjectStore, capacity: usize) -> Self {
        Self { store, ids: Vec::with_capacity(capacity) }
    }

    pub fn ids(&self) -> &[u64] {
        &self.ids
    }

    pub fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }

    pub fn len(&self) -> usize {
        self.ids.len()
    }

    /// Consumes the batch without unreserving its IDs; the caller takes responsibility for
    /// either inserting each ID into a transaction via `Operation::Insert` or unreserving
    /// unused IDs via [`ObjectStore::unreserve_object_ids`].
    #[must_use]
    pub fn release(mut self) -> Vec<u64> {
        std::mem::take(&mut self.ids)
    }
}

impl Drop for ReservedIds<'_> {
    fn drop(&mut self) {
        if !self.ids.is_empty() {
            self.store.last_object_id.lock().unreserve_batch(self.ids.drain(..));
        }
    }
}

/// Where a symlink's target is stored, as returned by `resolve_symlink`.
#[derive(Debug, PartialEq)]
pub enum SymlinkTarget {
    /// The target, stored in the object record.
    Inline(Vec<u8>),
    /// The fscrypt-encrypted target, stored in the object record. `read_encrypted_symlink`
    /// decrypts it.
    Encrypted(Vec<u8>),
    /// The target is too long to store in the object record, so it's stored (possibly encrypted)
    /// in the symlink's data attribute.
    NonInline,
}

/// Reads the object record of symlink `object_id` and returns where its target is stored. This
/// only reads the tree, so it works for any store.
///
/// This does not prevent TOCTOU races; the caller is responsible for holding appropriate locks to
/// ensure the symlink is not modified or removed after it has been queried.
///
/// Returns `FxfsError::NotFound` if the object doesn't exist or has been deleted, and
/// `FxfsError::Inconsistent` if it isn't a symlink.
pub async fn resolve_symlink(
    store: &impl ObjectStoreTrait,
    object_id: u64,
) -> Result<SymlinkTarget, Error> {
    match store.tree().find(&ObjectKey::object(object_id)).await? {
        None | Some(Item { value: ObjectValue::None, .. }) => bail!(FxfsError::NotFound),
        Some(Item {
            value: ObjectValue::Object { kind: ObjectKind::EncryptedSymlink { link, .. }, .. },
            ..
        }) => Ok(SymlinkTarget::Encrypted(link.into_vec())),
        Some(Item {
            value: ObjectValue::Object { kind: ObjectKind::Symlink { link, .. }, .. },
            ..
        }) => Ok(SymlinkTarget::Inline(link.into_vec())),
        Some(Item {
            value: ObjectValue::Object { kind: ObjectKind::NonInlineSymlink { .. }, .. },
            ..
        }) => Ok(SymlinkTarget::NonInline),
        Some(item) => Err(anyhow!(FxfsError::Inconsistent)
            .context(format!("Unexpected item in symlink lookup: {item:?}"))),
    }
}

#[async_trait]
pub trait ObjectStoreTrait: Send + Sync + 'static {
    /// Returns the object ID of this store within its parent store.
    fn store_object_id(&self) -> u64;

    /// Returns true if the store is encrypted.
    fn is_encrypted(&self) -> bool;

    /// Retrieves or unwraps the fscrypt key for `object_id`.
    async fn get_fscrypt_key(&self, object_id: u64) -> Result<CipherHolder, Error>;

    /// Purges an object that is in the graveyard.
    async fn purge(
        &self,
        object_id: u64,
        truncate_guard: Option<&TruncateGuard<'_>>,
    ) -> Result<(), Error>;

    /// Purges an object that is in the graveyard asynchronously.
    fn purge_async(&self, object_id: u64);

    /// Returns a reference to the store's LSM tree.
    fn tree(&self) -> &LSMTree<ObjectKey, ObjectValue>;

    /// Returns the filesystem that this store belongs to.
    fn filesystem(&self) -> Arc<dyn Filesystem>;

    /// Returns the object's allocated size in bytes, checking `ObjectKey::allocated_size` first
    /// and falling back to `legacy_allocated_size` when no separate record exists.
    async fn get_allocated_size(
        &self,
        object_id: u64,
        legacy_allocated_size: u64,
    ) -> Result<u64, Error> {
        match self.tree().find_value(&ObjectKey::allocated_size(object_id)).await? {
            Some(ObjectValue::AllocatedSize(size)) => Ok(size),
            None => Ok(legacy_allocated_size),
            Some(_) => {
                bail!(anyhow!(FxfsError::Inconsistent).context("Unexpected allocated_size value"))
            }
        }
    }
}

enum GraveyardCountDelta {
    None,
    Increment,
    Decrement(ObjectKeyData),
}

/// An object store supports a file like interface for objects.  Objects are keyed by a 64 bit
/// identifier.  And object store has to be backed by a parent object store (which stores metadata
/// for the object store).  The top-level object store (a.k.a. the root parent object store) is
/// in-memory only.
pub struct ObjectStore {
    parent_store: Option<Arc<ObjectStore>>,
    store_object_id: u64,
    device: Arc<dyn Device>,
    block_size: BlockSize,
    filesystem: Weak<dyn Filesystem>,
    // Lock ordering: This must be taken before `lock_state`.
    store_info: Mutex<Option<StoreInfo>>,
    tree: LSMTree<ObjectKey, ObjectValue>,

    // When replaying the journal, the store cannot read StoreInfo until the whole journal
    // has been replayed, so during that time, store_info_handle will be None and records
    // just get sent to the tree. Once the journal has been replayed, we can open the store
    // and load all the other layer information.
    store_info_handle: OnceLock<DataObjectHandle<ObjectStore>>,

    // Current lock state of the store.
    // Lock ordering: This must be taken after `store_info`.
    lock_state: Mutex<LockState>,
    pub key_manager: KeyManager,

    // Enable/disable tracing.
    trace: AtomicBool,

    // Informational counters for events occurring within the store.
    counters: Mutex<ObjectStoreCounters>,

    // These are updated in performance-sensitive code paths so we use atomics instead of counters.
    device_read_ops: AtomicU64,
    device_write_ops: AtomicU64,
    logical_read_ops: AtomicU64,
    logical_write_ops: AtomicU64,
    /// Number of adjacent extent reads within `read_aligned_impl` that were physically and
    /// logically contiguous with the preceding read (matching effective key_id) and could be
    /// eliminated by read-side extent merging.
    mergeable_read_extents: AtomicU64,
    graveyard_entries: AtomicU64,
    paged_write_stats: PagedWriteStats,

    // Contains the last object ID and, optionally, a cipher to be used when generating new object
    // IDs.
    last_object_id: Mutex<LastObjectId>,

    // An optional callback to be invoked each time the ObjectStore flushes.  The callback is
    // invoked at the end of flush, while the write lock is still held.
    flush_callback: Mutex<Option<Box<dyn Fn(&ObjectStore) + Send + Sync + 'static>>>,

    // Optional hooks invoked when this store is served remotely. Held as a `Weak` reference so
    // the remote server can own `Arc<ObjectStore>` without a reference cycle.
    remote_store_hooks: Mutex<Option<Weak<dyn RemoteStoreHooks>>>,
}

#[async_trait]
pub trait RemoteStoreHooks: Send + Sync {
    /// Prepares a remotely served store for flushing and commits `begin_flush_txn`
    /// (`Mutation::BeginFlush`) if a persistent layer write is needed.
    ///
    /// Returns:
    /// - `Ok(Some(sealed_seq))` if `begin_flush_txn` was committed and the caller should proceed
    ///   with compaction, then call [`RemoteStoreHooks::end_flush`]`(sealed_seq)` followed by
    ///   [`RemoteStoreHooks::reap_old_layers`].
    /// - `Ok(None)` if no layer write is required: `begin_flush_txn` was dropped uncommitted, and
    ///   the caller should skip compaction and does not need to call
    ///   [`RemoteStoreHooks::end_flush`].
    async fn begin_flush(
        &self,
        store: &ObjectStore,
        reason: FlushReason,
        begin_flush_txn: Transaction<'_>,
    ) -> Result<Option<u32>, Error>;

    /// Called after the new persistent layers for `sealed_layer_seq` (as returned by
    /// [`RemoteStoreHooks::begin_flush`]) are installed in the tree, before
    /// [`RemoteStoreHooks::reap_old_layers`].
    async fn end_flush(&self, sealed_layer_seq: u32) -> Result<(), Error>;

    /// Closes and tombstones superseded persistent layers. Called after
    /// [`RemoteStoreHooks::end_flush`]; implementations may defer reaping until remote readers
    /// are no longer using those layers.
    async fn reap_old_layers(
        &self,
        parent_store: &Arc<ObjectStore>,
        old_layers: Vec<LockedLayer<ObjectKey, ObjectValue>>,
        txn_options: Options<'_>,
    ) -> Result<(), Error>;

    /// Called after an object in this store has been tombstoned.
    async fn did_tombstone_object(&self, _object_id: u64) {}

    /// Called after an object's attribute in this store has been tombstoned.
    async fn did_tombstone_attribute(&self, _object_id: u64, _attribute_id: AttributeId) {}

    /// Returns `true` if there are pending remote transactions that need to be flushed.
    fn has_pending_transactions(&self) -> bool {
        false
    }
}

/// Threshold below which a paged write run is classified as small (128 KiB, matching
/// `READ_AHEAD_SIZE`).
pub const SMALL_WRITE_THRESHOLD_BYTES: u64 = 128 * 1024;

/// Classification of a coalesced CoW dirty write run in `PagedObjectHandle`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PagedWriteKind {
    /// First write to a `<= block_size` file (`prev_size == 0 && final_size <= block_size`).
    SmallFileCreate,
    /// Overwrite of an existing `<= block_size` file (`prev_size > 0 && final_size <= block_size`).
    SmallFileOverwrite,
    /// Initial write to a multi-block file (`prev_size == 0 && final_size > block_size`).
    Initial,
    /// Pure EOF append to an existing multi-block file (`run.start >= align_up(prev_size)`).
    EofAppend,
    /// Append starting in the partial tail block of an existing file (`final_size > prev_size`).
    TailAppend,
    /// In-place CoW overwrite of previously written blocks in a multi-block file.
    Overwrite,
}

/// Caller trigger for a `PagedObjectHandle` flush.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PagedFlushTrigger {
    /// Explicit caller sync (`fsync`/`fdatasync`/`syncfs`/structural flush).
    Sync,
    /// Periodic background flush timer.
    Periodic,
    /// Memory-pressure reclamation or dirty-byte ceiling / heavy-writer background flush.
    Pressure,
    /// Final shutdown flush (`LastChance`).
    LastChance,
}

#[derive(Debug, Default)]
struct SizeBandCounters {
    single_block: AtomicU64,
    small: AtomicU64,
    large: AtomicU64,
}

impl SizeBandCounters {
    fn record(&self, len: u64, block_size: u64) {
        let counter = if len <= block_size {
            &self.single_block
        } else if len < SMALL_WRITE_THRESHOLD_BYTES {
            &self.small
        } else {
            &self.large
        };
        counter.fetch_add(1, Ordering::Relaxed);
    }

    fn is_empty(&self) -> bool {
        self.single_block.load(Ordering::Relaxed) == 0
            && self.small.load(Ordering::Relaxed) == 0
            && self.large.load(Ordering::Relaxed) == 0
    }

    fn record_inspect(&self, node: &fuchsia_inspect::Node, prefix: &str) {
        node.record_uint(format!("{prefix}_4k"), self.single_block.load(Ordering::Relaxed));
        node.record_uint(format!("{prefix}_small"), self.small.load(Ordering::Relaxed));
        node.record_uint(format!("{prefix}_large"), self.large.load(Ordering::Relaxed));
    }
}

#[derive(Debug, Default)]
struct TriggerCounters {
    small_appends: AtomicU64,
    small_overwrites: AtomicU64,
}

impl TriggerCounters {
    fn record(&self, kind: PagedWriteKind) {
        match kind {
            PagedWriteKind::EofAppend | PagedWriteKind::TailAppend => {
                self.small_appends.fetch_add(1, Ordering::Relaxed);
            }
            PagedWriteKind::Overwrite => {
                self.small_overwrites.fetch_add(1, Ordering::Relaxed);
            }
            _ => {}
        }
    }

    fn record_inspect(&self, node: &fuchsia_inspect::Node, prefix: &str) {
        node.record_uint(
            format!("{prefix}_small_appends"),
            self.small_appends.load(Ordering::Relaxed),
        );
        node.record_uint(
            format!("{prefix}_small_overwrites"),
            self.small_overwrites.load(Ordering::Relaxed),
        );
    }
}

/// Per-store aggregate counters classifying paged file flushes so small `<= 4 KiB` single-block
/// files are separated from multi-block appends and CoW overwrites, and small multi-block writes
/// are attributed to their flush trigger.
#[derive(Debug, Default)]
pub struct PagedWriteStats {
    small_file_creates: AtomicU64,
    small_file_overwrites: AtomicU64,
    initial: SizeBandCounters,
    eof_append: SizeBandCounters,
    tail_append: SizeBandCounters,
    overwrite: SizeBandCounters,
    sync: TriggerCounters,
    periodic: TriggerCounters,
    pressure: TriggerCounters,
    overwrite_mode_runs: AtomicU64,
}

impl PagedWriteStats {
    /// Records one coalesced CoW dirty run of `len` bytes.
    pub fn record_cow_run(
        &self,
        kind: PagedWriteKind,
        len: u64,
        block_size: BlockSize,
        trigger: PagedFlushTrigger,
    ) {
        let block_size = block_size.get();
        let band = match kind {
            PagedWriteKind::SmallFileCreate => {
                self.small_file_creates.fetch_add(1, Ordering::Relaxed);
                return;
            }
            PagedWriteKind::SmallFileOverwrite => {
                self.small_file_overwrites.fetch_add(1, Ordering::Relaxed);
                return;
            }
            PagedWriteKind::Initial => &self.initial,
            PagedWriteKind::EofAppend => &self.eof_append,
            PagedWriteKind::TailAppend => &self.tail_append,
            PagedWriteKind::Overwrite => &self.overwrite,
        };
        band.record(len, block_size);
        if len < SMALL_WRITE_THRESHOLD_BYTES {
            match trigger {
                PagedFlushTrigger::Sync => self.sync.record(kind),
                PagedFlushTrigger::Periodic => self.periodic.record(kind),
                PagedFlushTrigger::Pressure => self.pressure.record(kind),
                PagedFlushTrigger::LastChance => {}
            }
        }
    }

    /// Records one coalesced `BatchMode::Overwrite` (in-place preallocated) dirty run.
    pub fn record_overwrite_mode_run(&self) {
        self.overwrite_mode_runs.fetch_add(1, Ordering::Relaxed);
    }

    fn is_empty(&self) -> bool {
        self.small_file_creates.load(Ordering::Relaxed) == 0
            && self.small_file_overwrites.load(Ordering::Relaxed) == 0
            && self.initial.is_empty()
            && self.eof_append.is_empty()
            && self.tail_append.is_empty()
            && self.overwrite.is_empty()
            && self.overwrite_mode_runs.load(Ordering::Relaxed) == 0
    }

    pub fn record_inspect(&self, node: &fuchsia_inspect::Node) {
        node.record_uint("small_file_creates", self.small_file_creates.load(Ordering::Relaxed));
        node.record_uint(
            "small_file_overwrites",
            self.small_file_overwrites.load(Ordering::Relaxed),
        );
        self.initial.record_inspect(node, "initial");
        self.eof_append.record_inspect(node, "eof_append");
        self.tail_append.record_inspect(node, "tail_append");
        self.overwrite.record_inspect(node, "overwrite");
        self.sync.record_inspect(node, "sync");
        self.periodic.record_inspect(node, "periodic");
        self.pressure.record_inspect(node, "pressure");
        node.record_uint("overwrite_mode_runs", self.overwrite_mode_runs.load(Ordering::Relaxed));
    }
}

#[derive(Clone, Default)]
struct ObjectStoreCounters {
    mutations_applied: u64,
    mutations_dropped: u64,
    num_flushes: u64,
    last_flush_time: Option<std::time::SystemTime>,
}

impl ObjectStore {
    fn new(
        parent_store: Option<Arc<ObjectStore>>,
        store_object_id: u64,
        filesystem: Arc<dyn Filesystem>,
        store_info: Option<StoreInfo>,
        object_cache: Option<Box<dyn ObjectCache<ObjectKey, ObjectValue>>>,
        lock_state: LockState,
        last_object_id: LastObjectId,
    ) -> Arc<ObjectStore> {
        let device = filesystem.ensure_local().device();
        let block_size = filesystem.block_size();
        Arc::new(ObjectStore {
            parent_store,
            store_object_id,
            device,
            block_size,
            filesystem: Arc::downgrade(&filesystem),
            store_info: Mutex::new(store_info),
            tree: LSMTree::new(merge::merge, object_cache),
            store_info_handle: OnceLock::new(),
            lock_state: Mutex::new(lock_state),
            key_manager: KeyManager::new(),
            trace: AtomicBool::new(false),
            counters: Mutex::new(ObjectStoreCounters::default()),
            device_read_ops: AtomicU64::new(0),
            device_write_ops: AtomicU64::new(0),
            logical_read_ops: AtomicU64::new(0),
            logical_write_ops: AtomicU64::new(0),
            mergeable_read_extents: AtomicU64::new(0),
            graveyard_entries: AtomicU64::new(0),
            paged_write_stats: PagedWriteStats::default(),
            last_object_id: Mutex::new(last_object_id),
            flush_callback: Mutex::new(None),
            remote_store_hooks: Mutex::new(None),
        })
    }

    fn new_empty(
        parent_store: Option<Arc<ObjectStore>>,
        store_object_id: u64,
        filesystem: Arc<FxFilesystem>,
        object_cache: Option<Box<dyn ObjectCache<ObjectKey, ObjectValue>>>,
    ) -> Arc<Self> {
        Self::new(
            parent_store,
            store_object_id,
            filesystem,
            Some(StoreInfo::default()),
            object_cache,
            LockState::Unencrypted,
            LastObjectId::Unencrypted { id: 0 },
        )
    }

    /// Cycle breaker constructor that returns an ObjectStore without a filesystem.
    /// This should only be used from super block code.
    pub fn new_root_parent(
        device: Arc<dyn Device>,
        block_size: BlockSize,
        store_object_id: u64,
    ) -> Self {
        ObjectStore {
            parent_store: None,
            store_object_id,
            device,
            block_size,
            filesystem: Weak::<FxFilesystem>::new(),
            store_info: Mutex::new(Some(StoreInfo::default())),
            tree: LSMTree::new(merge::merge, None),
            store_info_handle: OnceLock::new(),
            lock_state: Mutex::new(LockState::Unencrypted),
            key_manager: KeyManager::new(),
            trace: AtomicBool::new(false),
            counters: Mutex::new(ObjectStoreCounters::default()),
            device_read_ops: AtomicU64::new(0),
            device_write_ops: AtomicU64::new(0),
            logical_read_ops: AtomicU64::new(0),
            logical_write_ops: AtomicU64::new(0),
            mergeable_read_extents: AtomicU64::new(0),
            graveyard_entries: AtomicU64::new(0),
            paged_write_stats: PagedWriteStats::default(),
            last_object_id: Mutex::new(LastObjectId::Unencrypted { id: 0 }),
            flush_callback: Mutex::new(None),
            remote_store_hooks: Mutex::new(None),
        }
    }

    fn remote_store_hooks(&self) -> Option<Arc<dyn RemoteStoreHooks>> {
        self.remote_store_hooks.lock().as_ref().and_then(|w| w.upgrade())
    }

    pub(crate) fn has_pending_remote_transactions(&self) -> bool {
        self.remote_store_hooks().is_some_and(|h| h.has_pending_transactions())
    }

    /// Attaches or detaches [`RemoteStoreHooks`] for this store (set dynamically because a store
    /// may outlive individual remote mounts).
    pub fn set_remote_store_hooks(&self, hooks: Option<Weak<dyn RemoteStoreHooks>>) {
        *self.remote_store_hooks.lock() = hooks;
    }

    /// Used to set filesystem on root_parent stores at bootstrap time after the filesystem has
    /// been created.
    pub fn attach_filesystem(mut this: ObjectStore, filesystem: Arc<FxFilesystem>) -> ObjectStore {
        this.filesystem = Arc::downgrade(&filesystem) as Weak<dyn Filesystem>;
        this
    }

    /// Acquires appropriate locks and starts a new transaction.  A transaction should be associated
    /// with a store, even though it may have mutations for other objects and parent stores.
    pub async fn new_transaction<'a>(
        &self,
        locks: LockKeys,
        options: Options<'a>,
    ) -> Result<Transaction<'a>, Error> {
        self.filesystem().new_transaction(locks, options).await
    }

    /// Ensures that `cached_keys` is filled up to `CACHED_KEYS_LIMIT`.
    async fn pre_cache_keys(&self) -> Result<(), Error> {
        let crypt = match &*self.lock_state.lock() {
            LockState::Unlocked { cached_keys, crypt, .. }
                if cached_keys.len() < CACHED_KEYS_LIMIT =>
            {
                crypt.clone()
            }
            _ => return Ok(()),
        };
        loop {
            let parent_store = self.parent_store.as_ref().unwrap();

            // We assert that the parent store is not using object IDs that need reservation, since
            // if it did, release() would leak the reservation below.
            assert!(!parent_store.last_object_id.lock().uses_reserved_ids());

            // Allocate a raw ID from the parent store.  Since the parent store is unencrypted, this
            // is fast and won't block.
            let raw_id = {
                let reserved_id = parent_store
                    .maybe_get_next_object_id()
                    .expect("maybe_get_next_object_id failed on parent store");
                reserved_id.release()
            };

            let (wrapped, unwrapped) = match crypt.create_key(raw_id.get(), KeyPurpose::Data).await
            {
                Ok(v) => v,
                Err(error) => {
                    log::warn!(
                        error:?,
                        store_id = self.store_object_id();
                        "Failed to pre-cache key"
                    );
                    return Err(error.into());
                }
            };

            let mut lock_state = self.lock_state.lock();
            if let LockState::Unlocked { cached_keys, .. } = &mut *lock_state {
                cached_keys.push((raw_id, EncryptionKey::Fxfs(wrapped), unwrapped));
                if cached_keys.len() >= CACHED_KEYS_LIMIT {
                    break;
                }
            } else {
                // Store was locked while we were awaiting; discard the key.
                break;
            }
        }
        Ok(())
    }

    /// Create a child store. It is a multi-step process:
    ///
    ///   1. Call `ObjectStore::new_child_store`.
    ///   2. Register the store with the object-manager.
    ///   3. Call `ObjectStore::create` to write the store-info.
    ///
    /// If the procedure fails, care must be taken to unregister store with the object-manager.
    ///
    /// The steps have to be separate because of lifetime issues when working with a transaction.
    async fn new_child_store(
        self: &Arc<Self>,
        transaction: &mut Transaction<'_>,
        options: NewChildStoreOptions,
        object_cache: Option<Box<dyn ObjectCache<ObjectKey, ObjectValue>>>,
    ) -> Result<Arc<Self>, Error> {
        ensure!(
            !options.reserve_32bit_object_ids || !options.low_32_bit_object_ids,
            FxfsError::InvalidArgs
        );
        if options.root_directory_object_id.is_some()
            || options.graveyard_directory_object_id.is_some()
        {
            ensure!(options.low_32_bit_object_ids, FxfsError::InvalidArgs);
        }
        if let Some(root_id) = options.root_directory_object_id {
            ensure!(u32::try_from(root_id.get()).is_ok(), FxfsError::InvalidArgs);
        }
        if let Some(graveyard_id) = options.graveyard_directory_object_id {
            ensure!(u32::try_from(graveyard_id.get()).is_ok(), FxfsError::InvalidArgs);
        }
        if let (Some(root_id), Some(graveyard_id)) =
            (options.root_directory_object_id, options.graveyard_directory_object_id)
        {
            ensure!(root_id != graveyard_id, FxfsError::InvalidArgs);
        }
        let handle = if let Some(object_id) = NonZero::new(options.object_id) {
            self.update_last_object_id(object_id.get());
            let handle = ObjectStore::create_object_with_id(
                self,
                transaction,
                ReservedId::new(self, object_id),
                HandleOptions::default(),
                None,
            )?;
            handle
        } else {
            ObjectStore::create_object(self, transaction, HandleOptions::default(), None).await?
        };
        let filesystem = self.filesystem();
        let id = if options.reserve_32bit_object_ids { 0x1_0000_0000 } else { 0 };
        let (last_object_id, last_object_id_in_memory) = if options.low_32_bit_object_ids {
            (LastObjectIdInfo::Low32Bit, LastObjectId::Low32Bit { reserved: HashMap::new() })
        } else if let Some(crypt) = &options.options.crypt {
            let (object_id_wrapped, object_id_unwrapped) =
                crypt.create_key(handle.object_id(), KeyPurpose::Metadata).await?;
            let object_id_key =
                XtsKey::try_from(&object_id_unwrapped).map_err(|_| FxfsError::Inconsistent)?;
            (
                LastObjectIdInfo::Encrypted { id, key: object_id_wrapped },
                LastObjectId::Encrypted {
                    id,
                    cipher: Box::new(Ff1::new(object_id_key.data_key())),
                },
            )
        } else {
            (LastObjectIdInfo::Unencrypted { id }, LastObjectId::Unencrypted { id })
        };
        let store = if let Some(crypt) = options.options.crypt {
            let (wrapped_key, unwrapped_key) =
                crypt.create_key(handle.object_id(), KeyPurpose::Metadata).await?;
            let mutations_cipher = JournalCipher::try_new_aes256_xts(&unwrapped_key, 0)
                .map_err(|_| FxfsError::Inconsistent)?;
            Self::new(
                Some(self.clone()),
                handle.object_id(),
                filesystem.clone(),
                Some(StoreInfo {
                    mutations_key: Some(wrapped_key),
                    last_object_id,
                    guid: options.guid.unwrap_or_else(|| *Uuid::new_v4().as_bytes()),
                    ..Default::default()
                }),
                object_cache,
                LockState::Unlocked { crypt, cached_keys: Vec::new(), mutations_cipher },
                last_object_id_in_memory,
            )
        } else {
            Self::new(
                Some(self.clone()),
                handle.object_id(),
                filesystem.clone(),
                Some(StoreInfo {
                    last_object_id,
                    guid: options.guid.unwrap_or_else(|| *Uuid::new_v4().as_bytes()),
                    ..Default::default()
                }),
                object_cache,
                LockState::Unencrypted,
                last_object_id_in_memory,
            )
        };
        assert!(store.store_info_handle.set(handle).is_ok());
        Ok(store)
    }

    /// Reserves an explicit 32-bit object ID on a newly created `Low32Bit` store before inserting
    /// it.
    fn reserve_explicit_object_id(&self, object_id: NonZero<u64>) -> ReservedId<'_> {
        let mut last_object_id = self.last_object_id.lock();
        assert!(last_object_id.uses_reserved_ids());
        last_object_id.reserve(object_id.get());
        ReservedId::new(self, object_id)
    }

    /// Actually creates the store in a transaction.  This will also create a root directory and
    /// graveyard directory for the store, using `root_directory_object_id` and
    /// `graveyard_directory_object_id` when provided.  See `new_child_store` above.
    async fn create<'a>(
        self: &'a Arc<Self>,
        transaction: &mut Transaction<'a>,
        root_directory_object_id: Option<NonZero<u64>>,
        graveyard_directory_object_id: Option<NonZero<u64>>,
    ) -> Result<(), Error> {
        let buf = {
            // Reserve any explicit IDs up front so automatic allocation skips them, while
            // preserving the default creation order (graveyard first, then root directory).
            let reserved_graveyard_id =
                graveyard_directory_object_id.map(|id| self.reserve_explicit_object_id(id));
            let reserved_root_id =
                root_directory_object_id.map(|id| self.reserve_explicit_object_id(id));
            let graveyard_directory_object_id = match reserved_graveyard_id {
                Some(reserved_id) => Graveyard::create_with_id(transaction, self, reserved_id),
                None => Graveyard::create(transaction, self).await?,
            };
            let root_directory = match reserved_root_id {
                Some(reserved_id) => {
                    Directory::create_with_id(transaction, self, reserved_id, DirType::Normal)
                        .await?
                }
                None => Directory::create(transaction, self, None).await?,
            };

            let serialized_info = {
                let mut store_info = self.store_info.lock();
                let store_info = store_info.as_mut().unwrap();

                store_info.graveyard_directory_object_id = graveyard_directory_object_id;
                store_info.root_directory_object_id = root_directory.object_id();

                let mut serialized_info = Vec::new();
                store_info.serialize_with_version(&mut serialized_info)?;
                serialized_info
            };
            let mut buf = self.device.allocate_buffer(serialized_info.len()).await;
            buf.copy_from_slice(&serialized_info[..]);
            buf
        };

        if self.filesystem().options().image_builder_mode.is_some() {
            // If we're in image builder mode, we want to avoid writing to disk unless explicitly
            // asked to. New object stores will have their StoreInfo written when we compact in
            // FxFilesystem::finalize().
            Ok(())
        } else {
            self.store_info_handle.get().unwrap().txn_write(transaction, 0u64, buf.as_ref()).await
        }
    }

    pub fn set_trace(&self, trace: bool) {
        let old_value = self.trace.swap(trace, Ordering::Relaxed);
        if trace != old_value {
            info!(store_id = self.store_object_id(), trace; "OS: trace",);
        }
    }

    /// Sets a callback to be invoked each time the ObjectStore flushes.  The callback is invoked at
    /// the end of flush, while the write lock is still held.
    pub fn set_flush_callback<F: Fn(&ObjectStore) + Send + Sync + 'static>(&self, callback: F) {
        let mut flush_callback = self.flush_callback.lock();
        *flush_callback = Some(Box::new(callback));
    }

    pub fn is_root(&self) -> bool {
        if let Some(parent) = &self.parent_store {
            parent.parent_store.is_none()
        } else {
            // The root parent store isn't the root store.
            false
        }
    }

    /// Populates an inspect node with store statistics.
    pub fn record_data(self: &Arc<Self>, root: &fuchsia_inspect::Node) {
        // TODO(https://fxbug.dev/293978046): Push-back or rate-limit to prevent DoS.
        root.record_bool("locked", self.is_locked());
        let counters = self.counters.lock();
        if let Some(store_info) = self.store_info() {
            root.record_string("guid", Uuid::from_bytes(store_info.guid).to_string());
        };
        root.record_uint("store_object_id", self.store_object_id);
        root.record_uint("mutations_applied", counters.mutations_applied);
        root.record_uint("mutations_dropped", counters.mutations_dropped);
        root.record_uint("num_flushes", counters.num_flushes);
        if let Some(last_flush_time) = counters.last_flush_time.as_ref() {
            root.record_uint(
                "last_flush_time_ms",
                last_flush_time
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or(std::time::Duration::ZERO)
                    .as_millis()
                    .try_into()
                    .unwrap_or(0u64),
            );
        }
        root.record_uint("device_read_ops", self.device_read_ops.load(Ordering::Relaxed));
        root.record_uint("device_write_ops", self.device_write_ops.load(Ordering::Relaxed));
        root.record_uint("logical_read_ops", self.logical_read_ops.load(Ordering::Relaxed));
        root.record_uint("logical_write_ops", self.logical_write_ops.load(Ordering::Relaxed));
        root.record_uint(
            "mergeable_read_extents",
            self.mergeable_read_extents.load(Ordering::Relaxed),
        );
        root.record_uint("graveyard_entries", self.graveyard_entries.load(Ordering::Relaxed));
        if !self.paged_write_stats.is_empty() {
            root.record_child("paged_writes", |n| self.paged_write_stats.record_inspect(n));
        }
        {
            let last_object_id = self.last_object_id.lock();
            root.record_uint("object_id_hi", last_object_id.id().unwrap_or(0) >> 32);
            root.record_bool(
                "low_32_bit_object_ids",
                matches!(&*last_object_id, LastObjectId::Low32Bit { .. }),
            );
        }

        let this = self.clone();
        root.record_child("lsm_tree", move |node| this.tree().record_inspect_data(node));
    }

    pub fn device(&self) -> &Arc<dyn Device> {
        &self.device
    }

    pub fn paged_write_stats(&self) -> &PagedWriteStats {
        &self.paged_write_stats
    }

    pub fn block_size(&self) -> BlockSize {
        self.block_size
    }

    pub fn filesystem(&self) -> Arc<dyn Filesystem> {
        self.filesystem.upgrade().unwrap()
    }

    pub fn store_object_id(&self) -> u64 {
        self.store_object_id
    }

    pub fn tree(&self) -> &LSMTree<ObjectKey, ObjectValue> {
        &self.tree
    }

    pub fn root_directory_object_id(&self) -> u64 {
        self.store_info.lock().as_ref().unwrap().root_directory_object_id
    }

    pub fn guid(&self) -> [u8; 16] {
        self.store_info.lock().as_ref().unwrap().guid
    }

    pub fn graveyard_directory_object_id(&self) -> u64 {
        self.store_info.lock().as_ref().unwrap().graveyard_directory_object_id
    }

    /// Returns the active graveyard entry (`ObjectValue::Some` or pre-V68 `ObjectValue::Trim`)
    /// for `object_id`, or `None` if this store has no graveyard or the object has no live entry.
    pub async fn graveyard_entry(&self, object_id: u64) -> Result<Option<ObjectValue>, Error> {
        let Some(graveyard_id) = self
            .store_info
            .lock()
            .as_ref()
            .map(|info| info.graveyard_directory_object_id)
            .filter(|&id| id != INVALID_OBJECT_ID)
        else {
            return Ok(None);
        };
        // `find_value` uses `OptimizedMerge` (Bloom-filtered) and strips `ObjectValue::None`.
        self.tree.find_value(&ObjectKey::graveyard_entry(graveyard_id, object_id)).await
    }

    /// Returns the active graveyard trim entry (`ObjectValue::Some`) for `object_id`, or `None`
    /// if this store has no graveyard or the object has no live trim entry.
    pub async fn graveyard_trim_entry(&self, object_id: u64) -> Result<Option<ObjectValue>, Error> {
        let Some(graveyard_id) = self
            .store_info
            .lock()
            .as_ref()
            .map(|info| info.graveyard_directory_object_id)
            .filter(|&id| id != INVALID_OBJECT_ID)
        else {
            return Ok(None);
        };
        self.tree.find_value(&ObjectKey::graveyard_trim_entry(graveyard_id, object_id)).await
    }

    pub fn internal_directory_object_id(&self) -> u64 {
        self.store_info.lock().as_ref().unwrap().internal_directory_object_id
    }
    fn set_graveyard_directory_object_id(&self, oid: u64) {
        assert_eq!(
            std::mem::replace(
                &mut self.store_info.lock().as_mut().unwrap().graveyard_directory_object_id,
                oid
            ),
            INVALID_OBJECT_ID
        );
    }

    pub fn object_count(&self) -> u64 {
        self.store_info.lock().as_ref().unwrap().object_count
    }

    pub fn key_manager(&self) -> &KeyManager {
        &self.key_manager
    }

    /// Clears all in-memory caches (LSM tree object cache, persistent layer chunk caches, and
    /// unwrapped keys) for this object store.
    pub fn clear_caches(&self) {
        self.tree.clear_cache();
        self.key_manager.clear_cached_keys();
    }

    pub fn parent_store(&self) -> Option<&Arc<ObjectStore>> {
        self.parent_store.as_ref()
    }

    /// Returns the crypt object for the store.  Returns None if the store is unencrypted.
    pub fn crypt(&self) -> Option<Arc<dyn Crypt>> {
        match &*self.lock_state.lock() {
            LockState::Locked => panic!("Store is locked"),
            LockState::Invalid
            | LockState::Unencrypted
            | LockState::Locking
            | LockState::Unlocking
            | LockState::Deleted => None,
            LockState::Unlocked { crypt, .. } => Some(crypt.clone()),
            LockState::UnlockedReadOnly(crypt) => Some(crypt.clone()),
            LockState::Unknown => {
                panic!("Store is of unknown lock state; has the journal been replayed yet?")
            }
        }
    }

    /// Returns the id of the internal directory. Returns a NotFound error if this has not been
    /// initialized.
    pub fn get_internal_directory_id(self: &Arc<Self>) -> Result<u64, Error> {
        if let Some(store_info) = self.store_info.lock().as_ref() {
            if store_info.internal_directory_object_id == INVALID_OBJECT_ID {
                Err(FxfsError::NotFound.into())
            } else {
                Ok(store_info.internal_directory_object_id)
            }
        } else {
            Err(FxfsError::Unavailable.into())
        }
    }

    pub async fn get_or_create_internal_directory_id(self: &Arc<Self>) -> Result<u64, Error> {
        // Create the transaction first to use the object store lock.
        let mut transaction = self
            .new_transaction(
                lock_keys![LockKey::InternalDirectory { store_object_id: self.store_object_id }],
                Options::default(),
            )
            .await?;
        let obj_id = self.store_info.lock().as_ref().unwrap().internal_directory_object_id;
        if obj_id != INVALID_OBJECT_ID {
            return Ok(obj_id);
        }

        // Need to create an internal directory.
        let directory = Directory::create(&mut transaction, self, None).await?;

        transaction.add(self.store_object_id, Mutation::CreateInternalDir(directory.object_id()));
        transaction.commit().await?;
        Ok(directory.object_id())
    }

    /// Returns the file size for the object without opening the object.
    async fn get_file_size(&self, object_id: u64) -> Result<u64, Error> {
        self.tree
            .find_map(
                &ObjectKey::attribute(object_id, AttributeId::DATA, AttributeKey::Attribute),
                |item| match item.value {
                    ObjectValue::Attribute { size, .. } => Ok(*size),
                    _ => Err(anyhow!(FxfsError::NotFile)),
                },
            )
            .await?
            .ok_or(FxfsError::NotFound)?
    }

    /// Returns the last allocated object ID for sequential object ID strategies (including
    /// encrypted 64-bit stores, where this is the unencrypted value), or `None` when no
    /// sequential last ID is available (such as low 32-bit IDs or locked stores).
    pub fn last_object_id(&self) -> Option<u64> {
        self.last_object_id.lock().id()
    }

    /// Provides access to the allocator to mark a specific region of the device as allocated.
    #[cfg(feature = "migration")]
    pub fn mark_allocated(
        &self,
        transaction: &mut Transaction<'_>,
        store_object_id: u64,
        device_range: std::ops::Range<u64>,
    ) -> Result<(), Error> {
        self.allocator().mark_allocated(transaction, store_object_id, device_range)
    }

    /// Opens an existing data object. Callers must ensure at most one `DataObjectHandle` exists
    /// per `obj_id` at a time (typically by caching a container such as `FxFile`, `FxBlob`, or
    /// `RemoteVmo`) because handles cache mutable object metadata. `KeyManager` key eviction is
    /// managed by the containing lifecycle layer (`NodeCache`, `RemoteNodeCache`) rather than
    /// `StoreObjectHandle::drop`.
    pub async fn open_object<S: LocalHandleOwner>(
        owner: &Arc<S>,
        obj_id: u64,
        options: HandleOptions,
    ) -> Result<DataObjectHandle<S>, Error> {
        let store = owner.store();
        let mut fsverity_descriptor = None;
        let mut overwrite_ranges = Vec::new();
        let value = store
            .tree
            .find_value(&ObjectKey::attribute(obj_id, AttributeId::DATA, AttributeKey::Attribute))
            .await?
            .ok_or(FxfsError::NotFound)?;

        let (size, track_overwrite_extents) = match value {
            ObjectValue::Attribute { size, has_overwrite_extents } => (size, has_overwrite_extents),
            ObjectValue::VerifiedAttribute { size, fsverity_metadata } => {
                fsverity_descriptor = Some(fsverity_metadata);
                // We only track the overwrite extents in memory for writes, reads handle them
                // implicitly, which means verified files (where the data won't change anymore)
                // don't need to track them.
                (size, false)
            }
            _ => bail!(anyhow!(FxfsError::Inconsistent).context("open_object: Expected attibute")),
        };

        ensure!(size <= MAX_FILE_SIZE, FxfsError::Inconsistent);

        if track_overwrite_extents && size > 0 {
            let cutoff = store.block_size.align_up(size).ok_or(FxfsError::Inconsistent)?;
            let layer_set = store.tree.layer_set();
            let mut merger = layer_set.merger();
            let mut iter = merger
                .query(Query::FullRange(&ObjectKey::attribute(
                    obj_id,
                    AttributeId::DATA,
                    AttributeKey::Extent(Extent::search_key_from_offset(0)),
                )))
                .await?;
            loop {
                match iter.get() {
                    Some(ItemRef {
                        key:
                            ObjectKey {
                                object_id,
                                data:
                                    ObjectKeyData::Attribute(
                                        AttributeId::DATA,
                                        AttributeKey::Extent(extent),
                                    ),
                            },
                        value,
                        ..
                    }) if *object_id == obj_id => {
                        if extent.start >= cutoff {
                            break;
                        }
                        match value {
                            ObjectValue::Extent(ExtentValue::None)
                            | ObjectValue::Extent(ExtentValue::Some {
                                mode: ExtentMode::Raw,
                                ..
                            })
                            | ObjectValue::Extent(ExtentValue::Some {
                                mode: ExtentMode::Cow(_),
                                ..
                            }) => (),
                            ObjectValue::Extent(ExtentValue::Some {
                                mode: ExtentMode::OverwritePartial(_),
                                ..
                            })
                            | ObjectValue::Extent(ExtentValue::Some {
                                mode: ExtentMode::Overwrite,
                                ..
                            }) => overwrite_ranges
                                .push(extent.start..std::cmp::min(extent.end, cutoff)),
                            _ => bail!(
                                anyhow!(FxfsError::Inconsistent)
                                    .context("open_object: Expected extent")
                            ),
                        }
                        iter.advance().await?;
                    }
                    _ => break,
                }
            }
        }

        let data_object_handle = DataObjectHandle::new(
            owner.clone(),
            obj_id,
            AttributeId::DATA,
            size,
            options,
            false,
            &overwrite_ranges,
        );
        if let Some(descriptor) = fsverity_descriptor {
            data_object_handle.set_fsverity_state_some(descriptor);
        }
        Ok(data_object_handle)
    }

    pub fn create_object_with_id<S: LocalHandleOwner>(
        owner: &Arc<S>,
        transaction: &mut Transaction<'_>,
        reserved_object_id: ReservedId<'_>,
        options: HandleOptions,
        encryption_options: Option<ObjectEncryptionOptions>,
    ) -> Result<DataObjectHandle<S>, Error> {
        let store = owner.store();

        // Don't permit creating unencrypted objects in an encrypted store.  The converse is OK.
        debug_assert!(store.crypt().is_none() || encryption_options.is_some());
        let now = Timestamp::now();
        let object_id = reserved_object_id.get();
        assert!(
            transaction
                .add(
                    store.store_object_id(),
                    Mutation::insert_object(
                        ObjectKey::object(reserved_object_id.release().get()),
                        ObjectValue::file(
                            1,
                            now.clone(),
                            now.clone(),
                            now.clone(),
                            now,
                            None,
                            None
                        ),
                    ),
                )
                .is_none()
        );
        if let Some(ObjectEncryptionOptions { key_id, key, unwrapped_key }) = encryption_options {
            if let Some(unwrapped_key) = unwrapped_key {
                let cipher = key_to_cipher(&key, &unwrapped_key)?;
                store.key_manager.insert_fscrypt_file_cipher(&key, cipher.clone());
                store.key_manager.insert(
                    object_id,
                    Arc::new(vec![(key_id, CipherHolder::Cipher(cipher))].into()),
                );
            }
            transaction.add(
                store.store_object_id(),
                Mutation::replace_or_insert_object(
                    ObjectKey::keys(object_id),
                    ObjectValue::keys(vec![(key_id, key)].into()),
                ),
            );
        }
        transaction.add(
            store.store_object_id(),
            Mutation::replace_or_insert_object(
                ObjectKey::attribute(object_id, AttributeId::DATA, AttributeKey::Attribute),
                // This is a new object so nothing has pre-allocated overwrite extents yet.
                ObjectValue::attribute(0, false),
            ),
        );
        Ok(DataObjectHandle::new(
            owner.clone(),
            object_id,
            AttributeId::DATA,
            0,
            options,
            false,
            &[],
        ))
    }

    /// Creates an object in the store.
    ///
    /// If the store is encrypted, the object will be automatically encrypted as well.
    /// If `wrapping_key_id` is set, the new keys will be wrapped with that specific key, and
    /// otherwise the default data key is used.
    pub async fn create_object<S: LocalHandleOwner>(
        owner: &Arc<S>,
        mut transaction: &mut Transaction<'_>,
        options: HandleOptions,
        fscrypt_info: Option<FscryptDirInfo>,
    ) -> Result<DataObjectHandle<S>, Error> {
        let store = owner.store();
        let object_id = store.get_next_object_id(transaction).await?;
        let crypt = store.crypt();
        let encryption_options = if let Some(crypt) = crypt {
            let key_id = if fscrypt_info.is_some() { FSCRYPT_KEY_ID } else { VOLUME_DATA_KEY_ID };
            let (key, unwrapped_key) = if let Some(info) = fscrypt_info {
                crypt
                    .create_key_with_id(
                        object_id.get(),
                        info.wrapping_key_id,
                        ObjectType::File,
                        info.flags.into(),
                        info.filenames_mode.into(),
                    )
                    .await?
            } else {
                let (fxfs_key, unwrapped_key) =
                    crypt.create_key(object_id.get(), KeyPurpose::Data).await?;
                (EncryptionKey::Fxfs(fxfs_key), unwrapped_key)
            };
            Some(ObjectEncryptionOptions { key_id, key, unwrapped_key: Some(unwrapped_key) })
        } else {
            None
        };
        ObjectStore::create_object_with_id(
            owner,
            &mut transaction,
            object_id,
            options,
            encryption_options,
        )
    }

    /// Creates an object with an explicitly provided wrapped key record without caching the key
    /// in `KeyManager`.
    ///
    /// There are some cases where an encrypted object needs to be created in an unencrypted store.
    /// For example, when layer files for a child store are created in the root store, but they must
    /// be encrypted using the child store's keys. Callers pass the cipher explicitly when writing
    /// or reading such objects (e.g. via `DirectWriter::new_with_cipher` and `layer_from_handle`).
    pub fn create_object_with_key<S: LocalHandleOwner>(
        owner: &Arc<S>,
        transaction: &mut Transaction<'_>,
        object_id: ReservedId<'_>,
        options: HandleOptions,
        key: EncryptionKey,
    ) -> Result<DataObjectHandle<S>, Error> {
        ObjectStore::create_object_with_id(
            owner,
            transaction,
            object_id,
            options,
            Some(ObjectEncryptionOptions { key_id: VOLUME_DATA_KEY_ID, key, unwrapped_key: None }),
        )
    }

    /// Adjusts the reference count for a given object.  If the reference count reaches zero, the
    /// object is moved into the graveyard and true is returned.
    pub async fn adjust_refs(
        &self,
        transaction: &mut Transaction<'_>,
        object_id: u64,
        delta: i64,
    ) -> Result<bool, Error> {
        self.adjust_refs_impl(transaction, object_id, delta, true).await
    }

    /// Adjusts the reference count for a given object.  If the reference count reaches zero and
    /// `add_to_graveyard` is true, the object is moved into the graveyard.  Returns whether the
    /// reference count reached zero.
    pub async fn adjust_refs_impl(
        &self,
        transaction: &mut Transaction<'_>,
        object_id: u64,
        delta: i64,
        add_to_graveyard: bool,
    ) -> Result<bool, Error> {
        let mut mutation = self.txn_get_object_mutation(transaction, object_id).await?;
        let refs = if let ObjectValue::Object {
            kind:
                ObjectKind::File { refs }
                | ObjectKind::Symlink { refs, .. }
                | ObjectKind::EncryptedSymlink { refs, .. }
                | ObjectKind::NonInlineSymlink { refs },
            ..
        } = &mut mutation.item.value
        {
            *refs =
                refs.checked_add_signed(delta).ok_or_else(|| anyhow!("refs underflow/overflow"))?;
            refs
        } else {
            bail!(FxfsError::NotFile);
        };
        if *refs == 0 {
            if add_to_graveyard {
                self.add_to_graveyard(transaction, object_id);

                // We might still need to adjust the reference count if delta was something other
                // than -1.
                if delta != -1 {
                    *refs = 1;
                    transaction.add(self.store_object_id, Mutation::ObjectStore(mutation));
                }

                // Otherwise, we don't commit the mutation as we want to keep reference count as 1
                // for objects in graveyard.
            }
            Ok(true)
        } else {
            transaction.add(self.store_object_id, Mutation::ObjectStore(mutation));
            Ok(false)
        }
    }

    /// Tombstones (purges) an object that is in the graveyard by deallocating its extents,
    /// removing its graveyard entry, and inserting an LSM-tree tombstone record
    /// (`ObjectValue::None`). If a truncate guard is not provided, one will be acquired.
    ///
    /// Callers outside of [`ObjectStore`] should generally prefer
    /// [`FxFilesystem::tombstone_object`] or [`Graveyard::queue_tombstone_object`] so that
    /// transaction reservations are configured appropriately for the store.
    pub async fn tombstone_object(
        &self,
        object_id: u64,
        txn_options: Options<'_>,
        truncate_guard: Option<&TruncateGuard<'_>>,
    ) -> Result<(), Error> {
        debug_assert!(
            self.tree.exists(&ObjectKey::object(object_id)).await?,
            "Tombstoning missing object"
        );
        debug_assert!(
            self.tree
                .exists(&ObjectKey::graveyard_entry(
                    self.graveyard_directory_object_id(),
                    object_id
                ))
                .await?,
            "Tombstoning object not in graveyard"
        );
        self.key_manager.remove(object_id).await;
        {
            let _fs;
            let _guard;
            let truncate_guard = match truncate_guard {
                Some(guard) => guard,
                None => {
                    _fs = self.filesystem();
                    _guard = _fs.truncate_guard(self.store_object_id, object_id).await;
                    &_guard
                }
            };
            self.trim_or_tombstone(object_id, true, txn_options, truncate_guard).await?;
        }
        if let Some(hooks) = self.remote_store_hooks() {
            hooks.did_tombstone_object(object_id).await;
        }
        Ok(())
    }

    /// Trim extents beyond the end of a file for all attributes.  This will remove the entry from
    /// the graveyard when done.
    pub async fn trim(
        &self,
        object_id: u64,
        truncate_guard: &TruncateGuard<'_>,
    ) -> Result<(), Error> {
        assert_ne!(self.graveyard_directory_object_id(), INVALID_OBJECT_ID);

        self.trim_or_tombstone(
            object_id,
            false,
            Options { reservation: ReservationOptions::Borrowed, ..Default::default() },
            truncate_guard,
        )
        .await
    }

    /// Trims or tombstones an object.
    async fn trim_or_tombstone(
        &self,
        object_id: u64,
        for_tombstone: bool,
        txn_options: Options<'_>,
        _truncate_guard: &TruncateGuard<'_>,
    ) -> Result<(), Error> {
        let mut next_attribute = Some(AttributeId::SORTED_START);
        while let Some(attribute_id) = next_attribute.take() {
            let mut transaction = self
                .new_transaction(
                    lock_keys![
                        LockKey::object_attribute(self.store_object_id, object_id, attribute_id),
                        LockKey::object(self.store_object_id, object_id),
                    ],
                    txn_options,
                )
                .await?;

            // A runtime `Message::Trim` may arrive after the object has already been tombstoned.
            // Because `ObjectKeyData::Object` sorts before `ObjectKeyData::Attribute`, querying
            // `Attribute` keys directly would skip past the object's mutable-layer tombstone and
            // read stale persistent-layer extents. Bail out while holding `LockKey::object`.
            if !for_tombstone && !self.tree.exists(&ObjectKey::object(object_id)).await? {
                return Ok(());
            }

            match self
                .trim_some(
                    &mut transaction,
                    object_id,
                    attribute_id,
                    if for_tombstone {
                        TrimMode::Tombstone(TombstoneMode::Object)
                    } else {
                        TrimMode::UseSize
                    },
                )
                .await?
            {
                TrimResult::Incomplete => next_attribute = Some(attribute_id),
                TrimResult::Done(next) => {
                    if next.is_none() {
                        if for_tombstone {
                            self.remove_from_graveyard(&mut transaction, object_id);
                            if self.graveyard_trim_entry(object_id).await?.is_some() {
                                self.remove_trim_from_graveyard(&mut transaction, object_id);
                            }
                        } else {
                            self.remove_trim_from_graveyard_if_done(
                                &mut transaction,
                                object_id,
                                attribute_id,
                            )
                            .await?;
                        }
                    }
                    // If this attribute was not the default attribute, it may have been added to
                    // the graveyard alongside the object. Only remove its graveyard entry if one
                    // actually exists so we do not emit a spurious tombstone or underflow
                    // `graveyard_entries`.
                    if for_tombstone
                        && attribute_id != AttributeId::DATA
                        && self
                            .tree
                            .exists(&ObjectKey::graveyard_attribute_entry(
                                self.graveyard_directory_object_id(),
                                object_id,
                                attribute_id,
                            ))
                            .await?
                    {
                        self.remove_attribute_from_graveyard(
                            &mut transaction,
                            object_id,
                            attribute_id,
                        );
                    }
                    next_attribute = next;
                }
            }

            if !transaction.mutations().is_empty() {
                transaction.commit().await?;
            }
        }
        Ok(())
    }

    /// Tombstones (purges) an object's attribute that is in the graveyard by deallocating its
    /// extents, removing its graveyard entry, and inserting an LSM-tree tombstone record
    /// (`ObjectValue::None`).
    ///
    /// Callers outside of [`ObjectStore`] should generally prefer
    /// [`FxFilesystem::tombstone_attribute`] or [`Graveyard::queue_tombstone_attribute`] so that
    /// transaction reservations are configured appropriately for the store.
    pub async fn tombstone_attribute(
        &self,
        object_id: u64,
        attribute_id: AttributeId,
        txn_options: Options<'_>,
    ) -> Result<(), Error> {
        let mut trim_result = TrimResult::Incomplete;
        while matches!(trim_result, TrimResult::Incomplete) {
            let mut transaction = self
                .new_transaction(
                    lock_keys![
                        LockKey::object_attribute(self.store_object_id, object_id, attribute_id),
                        LockKey::object(self.store_object_id, object_id),
                    ],
                    txn_options,
                )
                .await?;
            // A concurrent object tombstone may have already cleaned up this attribute and
            // removed its graveyard entry before this queued task acquired the lock.
            if !self
                .tree
                .exists(&ObjectKey::graveyard_attribute_entry(
                    self.graveyard_directory_object_id(),
                    object_id,
                    attribute_id,
                ))
                .await?
            {
                return Ok(());
            }
            trim_result = self
                .trim_some(
                    &mut transaction,
                    object_id,
                    attribute_id,
                    TrimMode::Tombstone(TombstoneMode::Attribute),
                )
                .await?;
            if let TrimResult::Done(..) = trim_result {
                self.remove_attribute_from_graveyard(&mut transaction, object_id, attribute_id)
            }
            if !transaction.mutations().is_empty() {
                transaction.commit().await?;
            }
        }
        if let Some(hooks) = self.remote_store_hooks() {
            hooks.did_tombstone_attribute(object_id, attribute_id).await;
        }
        Ok(())
    }

    /// Returns `(found_id, aligned_size)` for the first `ObjectKeyData::Attribute` key of
    /// `object_id` with id `>= min_attr_id`, where `aligned_size` is `Some` for a live
    /// `Attribute`/`VerifiedAttribute`/`BlobMetadataAttribute` and `None` otherwise (e.g. a
    /// tombstoned attribute). Returns `None` once past `Attribute` keys.
    async fn next_attribute_aligned_size(
        &self,
        merger: &mut Merger<'_, ObjectKey, ObjectValue>,
        object_id: u64,
        min_attr_id: AttributeId,
    ) -> Result<Option<(AttributeId, Option<u64>)>, Error> {
        let iter = merger
            .query(Query::FullRange(&ObjectKey::attribute(
                object_id,
                min_attr_id,
                AttributeKey::Attribute,
            )))
            .await?;
        let Some(ItemRef {
            key:
                ObjectKey {
                    object_id: key_object_id,
                    data: ObjectKeyData::Attribute(found_attr_id, found_attr_key),
                },
            value,
            ..
        }) = iter.get()
        else {
            return Ok(None);
        };
        if *key_object_id != object_id {
            return Ok(None);
        }
        let aligned_size = match (found_attr_key, value) {
            (
                AttributeKey::Attribute,
                ObjectValue::Attribute { size, .. }
                | ObjectValue::VerifiedAttribute { size, .. }
                | ObjectValue::BlobMetadataAttribute { size, .. },
            ) => Some(self.block_size.align_up(*size).ok_or(FxfsError::Inconsistent)?),
            _ => None,
        };
        Ok(Some((*found_attr_id, aligned_size)))
    }

    /// Removes the graveyard trim entry (or pre-V68 `ObjectValue::Trim` graveyard entry) for
    /// `object_id` if no attribute other than `trimmed_attribute_id` still has extents past its
    /// size.
    ///
    /// The caller must hold `LockKey::object(self.store_object_id(), object_id)` in `transaction`
    /// and have already finished trimming `trimmed_attribute_id` (or added mutations to
    /// `transaction` that do so).
    pub(crate) async fn remove_trim_from_graveyard_if_done(
        &self,
        transaction: &mut Transaction<'_>,
        object_id: u64,
        trimmed_attribute_id: AttributeId,
    ) -> Result<(), Error> {
        let has_trim_entry = self.graveyard_trim_entry(object_id).await?.is_some();
        let has_legacy_trim =
            matches!(self.graveyard_entry(object_id).await?, Some(ObjectValue::Trim));
        if !has_trim_entry && !has_legacy_trim {
            return Ok(());
        }

        let layer_set = self.tree.layer_set();
        let mut merger = layer_set.merger();
        let mut next_attribute = Some(AttributeId::SORTED_START);
        while let Some(attr_id) = next_attribute.take() {
            if attr_id == trimmed_attribute_id {
                next_attribute = attr_id.checked_next();
                continue;
            }
            let Some((found_attr_id, aligned_size)) =
                self.next_attribute_aligned_size(&mut merger, object_id, attr_id).await?
            else {
                break;
            };
            next_attribute = found_attr_id.checked_next();
            if found_attr_id == trimmed_attribute_id {
                continue;
            }
            let Some(aligned_size) = aligned_size else {
                continue;
            };
            let mut extent_iter = merger
                .query(Query::FullRange(&ObjectKey::from_extent(
                    object_id,
                    found_attr_id,
                    Extent::search_key_from_offset(aligned_size),
                )))
                .await?;
            while let Some(ItemRef {
                key:
                    ObjectKey {
                        object_id: ext_object_id,
                        data: ObjectKeyData::Attribute(ext_attr_id, AttributeKey::Extent(_)),
                    },
                value: ext_value,
                ..
            }) = extent_iter.get()
            {
                if *ext_object_id != object_id || *ext_attr_id != found_attr_id {
                    break;
                }
                if matches!(ext_value, ObjectValue::Extent(ExtentValue::Some { .. })) {
                    return Ok(());
                }
                extent_iter.advance().await?;
            }
        }

        if has_trim_entry {
            self.remove_trim_from_graveyard(transaction, object_id);
        }
        if has_legacy_trim {
            self.remove_from_graveyard(transaction, object_id);
        }
        Ok(())
    }

    /// Returns true if `(object_id, attribute_id)` has any overwrite extent in `iter` with
    /// `extent.start < upper_bound` (if `Some`).
    async fn iter_has_overwrite_extent(
        mut iter: impl LayerIterator<ObjectKey, ObjectValue>,
        object_id: u64,
        attribute_id: AttributeId,
        upper_bound: Option<u64>,
    ) -> Result<bool, Error> {
        while let Some(ItemRef {
            key:
                ObjectKey {
                    object_id: key_object_id,
                    data:
                        ObjectKeyData::Attribute(extent_attribute_id, AttributeKey::Extent(extent)),
                },
            value,
            ..
        }) = iter.get()
        {
            if *key_object_id != object_id
                || *extent_attribute_id != attribute_id
                || upper_bound.is_some_and(|bound| extent.start >= bound)
            {
                break;
            }
            if matches!(
                value,
                ObjectValue::Extent(ExtentValue::Some {
                    mode: ExtentMode::Overwrite | ExtentMode::OverwritePartial(_),
                    ..
                })
            ) {
                return Ok(true);
            }
            iter.advance().await?;
        }
        Ok(false)
    }

    /// Deletes extents for attribute `attribute_id` in object `object_id`, clearing
    /// `has_overwrite_extents` on the attribute if this batch deletes its last overwrite extent
    /// (unless the object or attribute itself is being tombstoned in this transaction).  Also see
    /// the comments for TrimMode and TrimResult.  Should hold a lock on the attribute, and the
    /// object as it performs a read-modify-write on the sizes.
    pub async fn trim_some(
        &self,
        transaction: &mut Transaction<'_>,
        object_id: u64,
        attribute_id: AttributeId,
        mode: TrimMode,
    ) -> Result<TrimResult, Error> {
        let layer_set = self.tree.layer_set();
        let mut merger = layer_set.merger();

        let aligned_offset = match mode {
            TrimMode::FromOffset(offset) => {
                self.block_size.align_up(offset).ok_or(FxfsError::Inconsistent)?
            }
            TrimMode::Tombstone(..) => 0,
            TrimMode::UseSize => {
                match self.next_attribute_aligned_size(&mut merger, object_id, attribute_id).await?
                {
                    None => return Ok(TrimResult::Done(None)),
                    Some((found_id, Some(aligned_size))) if found_id == attribute_id => {
                        aligned_size
                    }
                    // Found a different attribute; return so the caller can acquire its lock.
                    Some((found_id, Some(_))) => return Ok(TrimResult::Done(Some(found_id))),
                    // Tombstoned or non-size attribute record; skip to the next attribute.
                    Some((found_id, None)) => return Ok(TrimResult::Done(found_id.checked_next())),
                }
            }
        };

        // Loop over the extents and deallocate them.
        let mut iter = merger
            .query(Query::FullRange(&ObjectKey::from_extent(
                object_id,
                attribute_id,
                Extent::search_key_from_offset(aligned_offset),
            )))
            .await?;
        let mut end = 0;
        let allocator = self.allocator();
        let mut result = TrimResult::Done(None);
        let mut deallocated = 0;
        let mut trimmed_overwrite_extent = false;
        let mut straddled_overwrite_extent = false;
        let block_size = self.block_size;

        while let Some(item_ref) = iter.get() {
            if item_ref.key.object_id != object_id {
                break;
            }
            if let ObjectKey {
                data: ObjectKeyData::Attribute(extent_attribute_id, attribute_key),
                ..
            } = item_ref.key
            {
                if *extent_attribute_id != attribute_id {
                    result = TrimResult::Done(Some(*extent_attribute_id));
                    break;
                }
                if let (
                    AttributeKey::Extent(extent),
                    ObjectValue::Extent(ExtentValue::Some { device_offset, mode, .. }),
                ) = (attribute_key, item_ref.value)
                {
                    let start = std::cmp::max(extent.start, aligned_offset);
                    ensure!(start < extent.end, FxfsError::Inconsistent);
                    let device_offset = device_offset
                        .checked_add(start - extent.start)
                        .ok_or(FxfsError::Inconsistent)?;
                    end = extent.end;
                    let len = end - start;
                    let device_range = device_offset..device_offset + len;
                    ensure!(block_size.is_aligned(&device_range), FxfsError::Inconsistent);
                    allocator.deallocate(transaction, self.store_object_id, device_range).await?;
                    deallocated += len;
                    if matches!(mode, ExtentMode::Overwrite | ExtentMode::OverwritePartial(_)) {
                        trimmed_overwrite_extent = true;
                        if extent.start < aligned_offset {
                            straddled_overwrite_extent = true;
                        }
                    }
                    // Stop if the transaction is getting too big.
                    if transaction.mutations().len() >= TRANSACTION_MUTATION_THRESHOLD {
                        result = TrimResult::Incomplete;
                        break;
                    }
                }
            } else {
                break;
            }
            iter.advance().await?;
        }

        let finished_tombstone_object = matches!(mode, TrimMode::Tombstone(TombstoneMode::Object))
            && matches!(result, TrimResult::Done(None));
        let finished_tombstone_attribute =
            matches!(mode, TrimMode::Tombstone(TombstoneMode::Attribute))
                && !matches!(result, TrimResult::Incomplete);

        // Deletion marker records *must* be merged so as to consume all other records for the
        // object.
        if finished_tombstone_object {
            let ObjectStoreMutation {
                item:
                    Item {
                        value: ObjectValue::Object { attributes, legacy_allocated_size, .. }, ..
                    },
                ..
            } = self.txn_get_object_mutation(transaction, object_id).await?
            else {
                bail!(anyhow!(FxfsError::Inconsistent).context("Expected object value"));
            };
            let allocated_size =
                self.txn_get_allocated_size(transaction, object_id, legacy_allocated_size).await?;
            self.update_quota_usage(transaction, Some((&attributes, allocated_size)), None)?;
            transaction.add(
                self.store_object_id,
                Mutation::merge_object(ObjectKey::object(object_id), ObjectValue::None),
            );
        } else {
            if finished_tombstone_attribute {
                transaction.add(
                    self.store_object_id,
                    Mutation::merge_object(
                        ObjectKey::attribute(object_id, attribute_id, AttributeKey::Attribute),
                        ObjectValue::None,
                    ),
                );
            } else if trimmed_overwrite_extent {
                // Keep `has_overwrite_extents` consistent with on-disk extents after each batch:
                // clear it in the exact transaction that deletes the last overwrite extent.
                let mut has_remaining_overwrite_extents = straddled_overwrite_extent;
                if !has_remaining_overwrite_extents && matches!(result, TrimResult::Incomplete) {
                    iter.advance().await?;
                    has_remaining_overwrite_extents =
                        Self::iter_has_overwrite_extent(iter, object_id, attribute_id, None)
                            .await?;
                } else {
                    drop(iter);
                }
                if !has_remaining_overwrite_extents && aligned_offset > 0 {
                    let prefix_iter = merger
                        .query(Query::FullRange(&ObjectKey::from_extent(
                            object_id,
                            attribute_id,
                            Extent::search_key_from_offset(0),
                        )))
                        .await?;
                    has_remaining_overwrite_extents = Self::iter_has_overwrite_extent(
                        prefix_iter,
                        object_id,
                        attribute_id,
                        Some(aligned_offset),
                    )
                    .await?;
                }
                if !has_remaining_overwrite_extents {
                    let attr_key =
                        ObjectKey::attribute(object_id, attribute_id, AttributeKey::Attribute);
                    let updated = transaction.update_object_mutation_value(
                        self.store_object_id,
                        attr_key.clone(),
                        |value| {
                            if let ObjectValue::Attribute { has_overwrite_extents, .. } = value {
                                *has_overwrite_extents = false;
                            }
                        },
                    );
                    if !updated {
                        let mut item =
                            self.tree.find(&attr_key).await?.ok_or(FxfsError::Inconsistent)?;
                        if let ObjectValue::Attribute { has_overwrite_extents, .. } =
                            &mut item.value
                            && *has_overwrite_extents
                        {
                            *has_overwrite_extents = false;
                            transaction.add(
                                self.store_object_id,
                                Mutation::replace_or_insert_object(item.key, item.value),
                            );
                        }
                    }
                }
            }
            if deallocated > 0 {
                transaction.add(
                    self.store_object_id,
                    Mutation::merge_object(
                        ObjectKey::extent(object_id, attribute_id, aligned_offset..end),
                        ObjectValue::deleted_extent(),
                    ),
                );
                self.update_allocated_size(transaction, object_id, 0, deallocated).await?;
            }
        }
        Ok(result)
    }

    /// Returns all objects that exist in the parent store that pertain to this object store.
    /// Note that this doesn't include the object_id of the store itself which is generally
    /// referenced externally.
    pub fn parent_objects(&self) -> Vec<u64> {
        assert!(self.store_info_handle.get().is_some());
        self.store_info.lock().as_ref().unwrap().parent_objects()
    }

    /// Returns root objects for this store.
    pub fn root_objects(&self) -> Vec<u64> {
        let mut objects = Vec::new();
        let store_info = self.store_info.lock();
        let info = store_info.as_ref().unwrap();
        if info.root_directory_object_id != INVALID_OBJECT_ID {
            objects.push(info.root_directory_object_id);
        }
        if info.graveyard_directory_object_id != INVALID_OBJECT_ID {
            objects.push(info.graveyard_directory_object_id);
        }
        if info.internal_directory_object_id != INVALID_OBJECT_ID {
            objects.push(info.internal_directory_object_id);
        }
        objects
    }

    pub fn store_info(&self) -> Option<StoreInfo> {
        self.store_info.lock().as_ref().cloned()
    }

    /// Returns None if called during journal replay.
    pub fn store_info_handle_object_id(&self) -> Option<u64> {
        self.store_info_handle.get().map(|h| h.object_id())
    }

    pub fn graveyard_count(&self) -> u64 {
        self.graveyard_entries.load(Ordering::Relaxed)
    }

    fn is_graveyard_key(key: &ObjectKeyData) -> bool {
        matches!(
            key,
            ObjectKeyData::GraveyardEntry { .. }
                | ObjectKeyData::GraveyardAttributeEntry { .. }
                | ObjectKeyData::GraveyardTrimEntry { .. }
        )
    }

    pub(crate) fn is_live_graveyard_entry(key: &ObjectKeyData, value: &ObjectValue) -> bool {
        Self::is_graveyard_key(key) && matches!(value, ObjectValue::Some | ObjectValue::Trim)
    }

    fn graveyard_count_delta(item: &Item<ObjectKey, ObjectValue>) -> GraveyardCountDelta {
        if Self::is_live_graveyard_entry(&item.key.data, &item.value) {
            GraveyardCountDelta::Increment
        } else if Self::is_graveyard_key(&item.key.data) && matches!(item.value, ObjectValue::None)
        {
            GraveyardCountDelta::Decrement(item.key.data.clone())
        } else {
            GraveyardCountDelta::None
        }
    }

    fn apply_graveyard_count_delta(&self, delta: GraveyardCountDelta, op: &Operation) {
        match delta {
            GraveyardCountDelta::None => {}
            GraveyardCountDelta::Increment => {
                self.graveyard_entries.fetch_add(1, Ordering::Relaxed);
            }
            GraveyardCountDelta::Decrement(key) => {
                if self
                    .graveyard_entries
                    .try_update(Ordering::Relaxed, Ordering::Relaxed, |count| count.checked_sub(1))
                    .is_err()
                {
                    warn!(
                        store_id = self.store_object_id,
                        key:?,
                        op:?;
                        "graveyard_entries saturated at 0"
                    );
                }
            }
        }
    }

    /// Called to open a store, before replay of this store's mutations.
    async fn open(
        parent_store: &Arc<ObjectStore>,
        store_object_id: u64,
        object_cache: Option<Box<dyn ObjectCache<ObjectKey, ObjectValue>>>,
    ) -> Result<Arc<ObjectStore>, Error> {
        let handle =
            ObjectStore::open_object(parent_store, store_object_id, HandleOptions::default())
                .await?;

        let info = load_store_info(parent_store, store_object_id).await?;
        let is_encrypted = info.mutations_key.is_some();

        let mut total_layer_size = 0;
        let last_object_id;

        // TODO(https://fxbug.dev/42178043): the layer size here could be bad and cause overflow.

        // If the store is encrypted, we can't open the object tree layers now, but we need to
        // compute the size of the layers.
        if is_encrypted {
            for &oid in &info.layers {
                total_layer_size += parent_store.get_file_size(oid).await?;
            }
            if info.encrypted_mutations_object_id != INVALID_OBJECT_ID {
                total_layer_size += layer_size_from_encrypted_mutations_size(
                    parent_store.get_file_size(info.encrypted_mutations_object_id).await?,
                );
            }
            last_object_id = LastObjectId::Pending;
            ensure!(
                matches!(
                    info.last_object_id,
                    LastObjectIdInfo::LegacyEncrypted { .. }
                        | LastObjectIdInfo::Encrypted { .. }
                        | LastObjectIdInfo::Low32Bit { .. }
                ),
                FxfsError::Inconsistent
            );
        } else {
            last_object_id = match info.last_object_id {
                LastObjectIdInfo::Unencrypted { id } => LastObjectId::Unencrypted { id },
                LastObjectIdInfo::Low32Bit => LastObjectId::Low32Bit { reserved: HashMap::new() },
                _ => bail!(FxfsError::Inconsistent),
            };
        }

        let fs = parent_store.filesystem();

        let store = ObjectStore::new(
            Some(parent_store.clone()),
            store_object_id,
            fs.clone(),
            if is_encrypted { None } else { Some(info) },
            object_cache,
            if is_encrypted { LockState::Locked } else { LockState::Unencrypted },
            last_object_id,
        );

        assert!(store.store_info_handle.set(handle).is_ok(), "Failed to set store_info_handle!");

        if !is_encrypted {
            let object_tree_layer_object_ids =
                store.store_info.lock().as_ref().unwrap().layers.clone();
            total_layer_size = store
                .tree
                .append_layers(&parent_store, object_tree_layer_object_ids, None)
                .await
                .context("Failed to read object store layers")?;
        }

        fs.ensure_local().object_manager().update_layer_size(store_object_id, total_layer_size);

        Ok(store)
    }

    async fn load_store_info(&self) -> Result<StoreInfo, Error> {
        load_store_info_from_handle(self.store_info_handle.get().unwrap()).await
    }

    /// Unlocks a store so that it is ready to be used.
    /// This is not thread-safe.
    pub async fn unlock(self: &Arc<Self>, crypt: Arc<dyn Crypt>) -> Result<(), Error> {
        self.unlock_inner(crypt, /*read_only=*/ false, /*reap_graveyard=*/ true).await
    }

    /// Unlocks a store for writing without queueing an asynchronous graveyard reap. Must only be
    /// used when opening with exclusive access until closed.
    pub(crate) async fn unlock_without_reap(
        self: &Arc<Self>,
        crypt: Arc<dyn Crypt>,
    ) -> Result<(), Error> {
        self.unlock_inner(crypt, /*read_only=*/ false, /*reap_graveyard=*/ false).await
    }

    /// Unlocks a store so that it is ready to be read from.
    /// The store will generally behave like it is still locked: when flushed, the store will
    /// write out its mutations into the encrypted mutations file, rather than directly updating
    /// the layer files of the object store.
    /// Re-locking the store (which *must* be done with `Self::lock_read_only` will not trigger a
    /// flush, although the store might still be flushed during other operations.
    /// This is not thread-safe.
    pub async fn unlock_read_only(self: &Arc<Self>, crypt: Arc<dyn Crypt>) -> Result<(), Error> {
        self.unlock_inner(crypt, /*read_only=*/ true, /*reap_graveyard=*/ false).await
    }

    // This function is *not* thread-safe.  Callers must ensure mutual exclusion when unlocking.
    async fn unlock_inner(
        self: &Arc<Self>,
        crypt: Arc<dyn Crypt>,
        read_only: bool,
        reap_graveyard: bool,
    ) -> Result<(), Error> {
        // To avoid blocking compactions while waiting for a stalled crypt service during store
        // unlock, we perform all crypt operations outside of the flush lock. `CryptFields` tracks
        // the `StoreInfo` fields we depend on for these crypt operations, so we can verify they
        // haven't changed once we acquire the flush lock.
        #[derive(Debug, PartialEq)]
        struct CryptFields {
            mutations_key: Option<FxfsKey>,
            mutations_cipher_offset: u64,
            last_object_id: LastObjectIdInfo,
            layers: Vec<u64>,
        }
        impl From<&StoreInfo> for CryptFields {
            fn from(info: &StoreInfo) -> Self {
                Self {
                    mutations_key: info.mutations_key.clone(),
                    mutations_cipher_offset: info.mutations_cipher_offset,
                    last_object_id: info.last_object_id.clone(),
                    layers: info.layers.clone(),
                }
            }
        }

        // Unless we are unlocking the store as read-only, the filesystem must not be read-only.
        assert!(read_only || !self.filesystem().options().read_only);
        match &*self.lock_state.lock() {
            LockState::Locked => {}
            LockState::Unencrypted => bail!(FxfsError::InvalidArgs),
            LockState::Invalid | LockState::Deleted => bail!(FxfsError::Internal),
            LockState::Unlocked { .. } | LockState::UnlockedReadOnly(..) => {
                bail!(FxfsError::AlreadyBound)
            }
            LockState::Unknown => panic!("Store was unlocked before replay"),
            LockState::Locking => panic!("Store is being locked"),
            LockState::Unlocking => panic!("Store is being unlocked"),
        }

        // --- PHASE 1: Take the flush lock to read StoreInfo and encrypted mutations ---

        let fs = self.filesystem();
        let guard =
            fs.lock_manager().write_lock(lock_keys![LockKey::flush(self.store_object_id())]).await;

        let last_num_flushes = self.counters.lock().num_flushes;
        let mut store_info = self.load_store_info().await?;

        // Read mutations.
        let mut mutations = {
            if store_info.encrypted_mutations_object_id == INVALID_OBJECT_ID {
                EncryptedMutations::default()
            } else {
                let parent_store = self.parent_store.as_ref().unwrap();
                let handle = ObjectStore::open_object(
                    &parent_store,
                    store_info.encrypted_mutations_object_id,
                    HandleOptions::default(),
                )
                .await?;
                let mut cursor = std::io::Cursor::new(
                    handle
                        .contents(MAX_ENCRYPTED_MUTATIONS_SIZE)
                        .await
                        .context(FxfsError::Inconsistent)?,
                );
                let mut mutations = EncryptedMutations::deserialize_with_version(&mut cursor)
                    .context("Failed to deserialize EncryptedMutations")?
                    .0;
                let len = cursor.get_ref().len() as u64;
                while cursor.position() < len {
                    mutations.extend(
                        &EncryptedMutations::deserialize_with_version(&mut cursor)
                            .context("Failed to deserialize EncryptedMutations")?
                            .0,
                    );
                }
                mutations
            }
        };

        // This assumes that the journal has no buffered mutations for this store (see Self::lock).
        let journaled = EncryptedMutations::from_replayed_mutations(
            self.store_object_id,
            fs.ensure_local()
                .journal()
                .read_transactions_for_object(self.store_object_id)
                .await
                .context("Failed to read encrypted mutations from journal")?,
        );
        mutations.extend(&journaled);

        // Drop the lock before we do any crypt operations (opening layers, unwrapping/creating
        // keys, and decrypting mutations).
        std::mem::drop(guard);

        // --- PHASE 2: Perform all crypt operations and decrypt mutations outside of the lock ---

        // Open layers (uses crypt).
        let (layers, _) = open_layers(
            self.parent_store.as_ref().unwrap(),
            store_info.layers.iter().cloned(),
            Some(crypt.clone()),
        )
        .await
        .context("Failed to read object tree layer file contents")?;

        let EncryptedMutations { transactions, mut data, mutations_key_roll } = mutations;

        // Transactions are chronologically ordered by version across up to three journal
        // encryption eras:
        //   - `< AES_JOURNAL_ENCRYPTION_VERSION` (v56): ChaCha20 with 32-byte raw key
        //   - `< TWO_KEY_XTS_VERSION` (v57..v69): single-key AES-256-XTS with 32-byte raw key
        //   - `>= TWO_KEY_XTS_VERSION` (v69+): two-key AES-256-XTS with 64-byte derived key
        let chacha_split_idx = transactions
            .partition_point(|(checkpoint, _)| checkpoint.version < AES_JOURNAL_ENCRYPTION_VERSION);
        let (chacha_transactions, aes_transactions) = transactions.split_at(chacha_split_idx);
        let two_key_split_idx = aes_transactions
            .partition_point(|(checkpoint, _)| checkpoint.version < TWO_KEY_XTS_VERSION);
        let (single_key_aes_transactions, two_key_aes_transactions) =
            aes_transactions.split_at(two_key_split_idx);

        let single_key_aes_len = single_key_aes_transactions
            .iter()
            .try_fold(0usize, |total, (_, next)| total.checked_add(*next as usize))
            .ok_or(FxfsError::Inconsistent)?;
        let two_key_aes_len = two_key_aes_transactions
            .iter()
            .try_fold(0usize, |total, (_, next)| total.checked_add(*next as usize))
            .ok_or(FxfsError::Inconsistent)?;
        let total_aes_len =
            single_key_aes_len.checked_add(two_key_aes_len).ok_or(FxfsError::Inconsistent)?;
        ensure!(total_aes_len <= data.len(), FxfsError::Inconsistent);

        let chacha_data_end =
            if chacha_transactions.is_empty() { 0 } else { data.len() - total_aes_len };
        let single_key_aes_end = chacha_data_end + single_key_aes_len;

        // Unwrap mutations key for whichever era(s) need it (always unwrapping at least once to
        // authenticate the wrapping key even when `transactions` is empty).
        let mutations_key = store_info.mutations_key.clone().unwrap();
        let legacy_unwrapped_key =
            if !chacha_transactions.is_empty() || !single_key_aes_transactions.is_empty() {
                let wrapped_key = WrappedKey::FxfsSingleKey(mutations_key.clone().into());
                Some(
                    crypt
                        .unwrap_key(&wrapped_key, self.store_object_id)
                        .await
                        .context("Failed to unwrap legacy mutations key")?,
                )
            } else {
                None
            };
        let two_key_unwrapped_key =
            if !two_key_aes_transactions.is_empty() || legacy_unwrapped_key.is_none() {
                let wrapped_key = WrappedKey::Fxfs(mutations_key.into());
                Some(
                    crypt
                        .unwrap_key(&wrapped_key, self.store_object_id)
                        .await
                        .context("Failed to unwrap mutations key")?,
                )
            } else {
                None
            };

        // Unwrap last object ID key.
        let last_object_id_cipher = match &store_info.last_object_id {
            LastObjectIdInfo::LegacyEncrypted { id: _, key } => {
                let wrapped_key = WrappedKey::FxfsSingleKey(key.clone().into());
                let unwrapped = crypt
                    .unwrap_key(&wrapped_key, self.store_object_id)
                    .await
                    .context("Failed to unwrap legacy last object ID key")?;
                let ff1_key: &[u8; FXFS_KEY_SIZE] =
                    unwrapped.as_slice().try_into().map_err(|_| FxfsError::Inconsistent)?;
                Some(Box::new(Ff1::new(ff1_key)))
            }
            LastObjectIdInfo::Encrypted { id: _, key } => {
                let wrapped_key = WrappedKey::Fxfs(key.clone().into());
                let unwrapped = crypt
                    .unwrap_key(&wrapped_key, self.store_object_id)
                    .await
                    .context("Failed to unwrap last object ID key")?;
                let xts_key = XtsKey::try_from(&unwrapped).map_err(|_| FxfsError::Inconsistent)?;
                Some(Box::new(Ff1::new(xts_key.data_key())))
            }
            _ => None,
        };

        // Roll mutations key (create new key outside of lock).
        let (new_wrapped_mutations_key, new_unwrapped_mutations_key) =
            crypt.create_key(self.store_object_id, KeyPurpose::Metadata).await?;

        // Pre-cache keys outside of lock.
        let mut keys_to_cache = Vec::new();
        if !read_only && !self.filesystem().options().read_only {
            let parent_store = self.parent_store.as_ref().unwrap();
            for _ in 0..CACHED_KEYS_LIMIT {
                let raw_id = {
                    let reserved_id = parent_store
                        .maybe_get_next_object_id()
                        .expect("maybe_get_next_object_id failed on parent store");
                    reserved_id.release()
                };
                let (wrapped, unwrapped) = crypt
                    .create_key(raw_id.get(), KeyPurpose::Data)
                    .await
                    .context("Failed to pre-cache key during unlock")?;
                keys_to_cache.push((raw_id, EncryptionKey::Fxfs(wrapped), unwrapped));
            }
        }

        let mut chacha_key_rolls = Vec::new();
        let mut single_key_aes_key_rolls = Vec::new();
        let mut two_key_aes_key_rolls = Vec::new();
        for (offset, key) in mutations_key_roll {
            if offset < chacha_data_end {
                let unwrapped = crypt
                    .unwrap_key(&WrappedKey::FxfsSingleKey(key.into()), self.store_object_id)
                    .await
                    .context("Failed to unwrap mutations key roll")?;
                chacha_key_rolls.push((offset, unwrapped));
            } else if offset < single_key_aes_end {
                let unwrapped = crypt
                    .unwrap_key(&WrappedKey::FxfsSingleKey(key.into()), self.store_object_id)
                    .await
                    .context("Failed to unwrap mutations key roll")?;
                single_key_aes_key_rolls.push((offset - chacha_data_end, unwrapped));
            } else {
                let unwrapped = crypt
                    .unwrap_key(&WrappedKey::Fxfs(key.into()), self.store_object_id)
                    .await
                    .context("Failed to unwrap mutations key roll")?;
                two_key_aes_key_rolls.push((offset - single_key_aes_end, unwrapped));
            }
        }

        self.filesystem().hooks().on_unlock_resources_acquired();

        let mut mutations_to_apply = Vec::new();
        let (chacha_data, rest) = data.split_at_mut(chacha_data_end);
        let (single_key_aes_data, two_key_aes_data) =
            rest.split_at_mut(single_key_aes_end - chacha_data_end);
        let mut cipher_sequence_number = store_info.mutations_cipher_offset;

        if !chacha_transactions.is_empty() {
            ensure!(store_info.mutations_cipher_offset <= u32::MAX as u64, FxfsError::Inconsistent);
            let mut cipher = StreamCipher::try_new(
                legacy_unwrapped_key.as_ref().unwrap(),
                cipher_sequence_number,
            )
            .map_err(|_| FxfsError::Inconsistent)?;
            mutations_to_apply.append(&mut Self::decrypt_mutations_chacha20(
                &mut cipher,
                chacha_transactions,
                chacha_data,
                &chacha_key_rolls,
            )?);
            cipher_sequence_number = cipher.offset();
        }

        if !single_key_aes_transactions.is_empty() {
            let mut cipher = JournalXtsCipher::try_new_single_key(
                legacy_unwrapped_key.as_ref().unwrap(),
                cipher_sequence_number,
            )
            .map_err(|_| FxfsError::Inconsistent)?;
            mutations_to_apply.append(&mut Self::decrypt_mutations_aes256_xts(
                &mut cipher,
                single_key_aes_transactions,
                single_key_aes_data,
                &single_key_aes_key_rolls,
                JournalXtsCipher::try_new_single_key,
            )?);
            cipher_sequence_number = cipher.current_tweak();
        }

        if !two_key_aes_transactions.is_empty() {
            let mut cipher = JournalXtsCipher::try_new(
                two_key_unwrapped_key.as_ref().unwrap(),
                cipher_sequence_number,
            )
            .map_err(|_| FxfsError::Inconsistent)?;
            mutations_to_apply.append(&mut Self::decrypt_mutations_aes256_xts(
                &mut cipher,
                two_key_aes_transactions,
                two_key_aes_data,
                &two_key_aes_key_rolls,
                JournalXtsCipher::try_new,
            )?);
            cipher_sequence_number = cipher.current_tweak();
        }

        let new_mutations_cipher = if read_only {
            None
        } else {
            Some(
                JournalCipher::try_new_aes256_xts(
                    &new_unwrapped_mutations_key,
                    cipher_sequence_number,
                )
                .map_err(|_| FxfsError::Inconsistent)?,
            )
        };

        // --- PHASE 3: Re-acquire the flush lock and apply changes ---

        let do_not_use_crypt = crypt;

        let guard =
            fs.lock_manager().write_lock(lock_keys![LockKey::flush(self.store_object_id())]).await;

        // While the flush lock was dropped in Phase 2, a concurrent `flush_locked` may have run.
        // Because the store is `Locked`, no new transactions can be committed to it; `flush_locked`
        // only takes the journaled encrypted mutations we already read in Phase 1 and appends them
        // to the encrypted mutations file, advancing the store's journal checkpoint and potentially
        // updating `store_info.encrypted_mutations_object_id`. The `mutations` read in Phase 1 are
        // therefore still complete and identical, and we only need to reload `store_info` to pick
        // up any updated `encrypted_mutations_object_id` (and verify no other fields changed).
        if self.counters.lock().num_flushes != last_num_flushes {
            let new_store_info = self.load_store_info().await?;
            if CryptFields::from(&store_info) != CryptFields::from(&new_store_info) {
                return Err(
                    anyhow!(FxfsError::Inconsistent).context("Crypt fields changed during unlock")
                );
            }
            store_info = new_store_info;
        }

        let _ = std::mem::replace(&mut *self.lock_state.lock(), LockState::Unlocking);

        store_info.mutations_key = Some(new_wrapped_mutations_key);
        *self.store_info.lock() = Some(store_info.clone());

        let clean_up = scopeguard::guard((), |_| {
            *self.lock_state.lock() = LockState::Locked;
            *self.store_info.lock() = None;
            *self.last_object_id.lock() = LastObjectId::Pending;
            // Make sure we don't leave unencrypted data lying around in memory.
            self.tree.reset();
            self.graveyard_entries.store(0, Ordering::Relaxed);
        });

        // Apply layers.
        self.tree.append_open_layers(layers);

        // Set last object ID.
        match &store_info.last_object_id {
            LastObjectIdInfo::LegacyEncrypted { id, .. }
            | LastObjectIdInfo::Encrypted { id, .. } => {
                *self.last_object_id.lock() =
                    LastObjectId::Encrypted { id: *id, cipher: last_object_id_cipher.unwrap() };
            }
            LastObjectIdInfo::Low32Bit => {
                *self.last_object_id.lock() =
                    LastObjectId::Low32Bit { reserved: Default::default() }
            }
            _ => unreachable!(),
        }

        // Apply mutations.
        for (checkpoint, mutation) in mutations_to_apply {
            let context = ApplyContext { mode: ApplyMode::Replay, checkpoint };
            self.apply_mutation(mutation, &context, AssocObj::None)
                .context("failed to apply encrypted mutation")?;
        }

        // Transition to Unlocked.
        *self.lock_state.lock() = if let Some(mutations_cipher) = new_mutations_cipher {
            LockState::Unlocked {
                crypt: do_not_use_crypt,
                cached_keys: keys_to_cache,
                mutations_cipher,
            }
        } else {
            LockState::UnlockedReadOnly(do_not_use_crypt)
        };

        // To avoid unbounded memory growth, we should flush the encrypted mutations now. Otherwise
        // it's possible for more writes to be queued and for the store to be locked before we can
        // flush anything and that can repeat.
        std::mem::drop(guard);

        if !read_only && !self.filesystem().options().read_only {
            self.flush_with_reason(FlushReason::EncryptedMutations).await?;

            // Reap purged files within this store.
            if reap_graveyard {
                let _ = self.filesystem().ensure_local().graveyard().initial_reap(&self).await?;
            }
        }

        // Return and cancel the clean up.
        Ok(ScopeGuard::into_inner(clean_up))
    }

    fn decrypt_mutations_aes256_xts<E>(
        cipher: &mut JournalXtsCipher,
        transactions: &[(JournalCheckpoint, u64)],
        data: &mut [u8],
        key_rolls: &[(usize, UnwrappedKey)],
        make_cipher: impl Fn(&UnwrappedKey, u64) -> Result<JournalXtsCipher, E>,
    ) -> Result<Vec<(JournalCheckpoint, Mutation)>, Error> {
        let mut mutations_to_apply = Vec::new();
        let mut key_roll_iter = key_rolls.iter().peekable();
        let mut offset = 0;

        for (checkpoint, chunk_len) in transactions {
            ensure!(checkpoint.version >= AES_JOURNAL_ENCRYPTION_VERSION, FxfsError::Inconsistent);
            while let Some((roll_offset, unwrapped_key)) = key_roll_iter.peek() {
                if offset >= *roll_offset {
                    key_roll_iter.next();
                    *cipher = make_cipher(unwrapped_key, cipher.current_tweak())
                        .map_err(|_| FxfsError::Inconsistent)?;
                } else {
                    break;
                }
            }
            let chunk_len = *chunk_len as usize;
            ensure!(offset + chunk_len <= data.len(), FxfsError::Inconsistent);
            let chunk = &mut data[offset..offset + chunk_len];
            let transaction =
                EncryptedTransaction::decrypt_and_deserialize(cipher, chunk, checkpoint.version)?;
            for mutation in transaction.0 {
                mutations_to_apply.push((checkpoint.clone(), mutation));
            }
            offset += chunk_len;
        }
        Ok(mutations_to_apply)
    }

    fn decrypt_mutations_chacha20(
        cipher: &mut StreamCipher,
        transactions: &[(JournalCheckpoint, u64)],
        data: &mut [u8],
        key_rolls: &[(usize, UnwrappedKey)],
    ) -> Result<Vec<(JournalCheckpoint, Mutation)>, Error> {
        let mut mutations_to_apply = Vec::new();
        let mut slice = &mut data[..];
        let mut last_offset = 0;
        for (offset, unwrapped_key) in key_rolls {
            let split_offset = offset.checked_sub(last_offset).ok_or(FxfsError::Inconsistent)?;
            ensure!(split_offset <= slice.len(), FxfsError::Inconsistent);
            last_offset = *offset;
            let (old, new) = slice.split_at_mut(split_offset);
            cipher.decrypt(old);
            *cipher =
                StreamCipher::try_new(unwrapped_key, 0).map_err(|_| FxfsError::Inconsistent)?;
            slice = new;
        }
        cipher.decrypt(slice);

        let mut cursor = std::io::Cursor::new(&*data);
        for (checkpoint, count) in transactions {
            for _ in 0..*count {
                let mutation = Mutation::deserialize_from_version(&mut cursor, checkpoint.version)
                    .context("failed to deserialize encrypted mutation")?;
                mutations_to_apply.push((checkpoint.clone(), mutation));
            }
        }
        Ok(mutations_to_apply)
    }

    pub fn is_locked(&self) -> bool {
        matches!(
            *self.lock_state.lock(),
            LockState::Locked | LockState::Locking | LockState::Unknown
        )
    }

    /// NB: This is not the converse of `is_locked`, as there are lock states where neither are
    /// true.
    pub fn is_unlocked(&self) -> bool {
        matches!(
            *self.lock_state.lock(),
            LockState::Unlocked { .. } | LockState::UnlockedReadOnly(..) | LockState::Unlocking
        )
    }

    pub fn is_unknown(&self) -> bool {
        matches!(*self.lock_state.lock(), LockState::Unknown)
    }

    pub fn is_encrypted(&self) -> bool {
        self.store_info.lock().as_ref().unwrap().mutations_key.is_some()
    }

    /// Returns true if the store is unencrypted or unlocked (writable) so its layers can be
    /// compacted via `flush_unlocked`.
    pub(crate) fn can_flush_unlocked(&self) -> bool {
        matches!(&*self.lock_state.lock(), LockState::Unencrypted | LockState::Unlocked { .. })
    }

    // Locks a store.
    // This operation will take a flush lock on the store, in case any flushes are ongoing.  Any
    // ongoing store accesses might be interrupted by this.  See `Self::crypt`.
    // Callers must flush the graveyard before locking if any graveyard operations may have been
    // queued for this store (e.g. from `unlock` or tombstoning).
    // Whilst this can return an error, the store will be placed into an unusable but safe state
    // (i.e. no lingering unencrypted data) if an error is encountered.
    pub async fn lock(&self) -> Result<(), Error> {
        // We must lock flushing since it is not safe for that to be happening whilst we are locking
        // the store.
        let keys = lock_keys![LockKey::flush(self.store_object_id())];
        let fs = self.filesystem();
        let _guard = fs.lock_manager().write_lock(keys).await;

        {
            let mut lock_state = self.lock_state.lock();
            if let LockState::Unlocked { .. } = &*lock_state {
                *lock_state = LockState::Locking;
            } else {
                panic!("Unexpected lock state: {:?}", *lock_state);
            }
        }

        // Sync the journal now to ensure that any buffered mutations for this store make it out to
        // disk.  This is necessary to be able to unlock the store again.
        // We need to establish a barrier at this point (so that the journaled writes are observable
        // by any future attempts to unlock the store), hence the flush_device.
        let sync_result =
            self.filesystem().sync(SyncOptions { flush_device: true, ..Default::default() }).await;

        *self.lock_state.lock() = if let Err(error) = &sync_result {
            error!(error:?; "Failed to sync journal; store will no longer be usable");
            LockState::Invalid
        } else {
            LockState::Locked
        };
        self.key_manager.clear();
        *self.store_info.lock() = None;
        *self.last_object_id.lock() = LastObjectId::Pending;
        self.tree.reset();
        self.graveyard_entries.store(0, Ordering::Relaxed);

        sync_result
    }

    // Locks a store which was previously unlocked read-only (see `Self::unlock_read_only`).  Data
    // is not flushed, and instead any journaled mutations are buffered back into the ObjectStore
    // and will be replayed next time the store is unlocked.
    pub fn lock_read_only(&self) {
        *self.lock_state.lock() = LockState::Locked;
        *self.store_info.lock() = None;
        *self.last_object_id.lock() = LastObjectId::Pending;
        self.tree.reset();
        self.graveyard_entries.store(0, Ordering::Relaxed);
    }

    // Returns None if the object ID cipher needs to be created or rolled, or a more expensive
    // algorithm needs to be used.
    fn maybe_get_next_object_id(&self) -> Option<ReservedId<'_>> {
        self.last_object_id.lock().try_get_next().map(|id| ReservedId::new(self, id))
    }

    async fn object_id_exists_exact(
        layer_set: &LayerSet<ObjectKey, ObjectValue>,
        object_id: u64,
    ) -> Result<bool, Error> {
        let key = ObjectKey::object(object_id);
        for layer in &layer_set.layers {
            match layer.key_exists(&key).await? {
                Existence::Missing => {}
                Existence::Exists => return Ok(true),
                Existence::MaybeExists => {
                    // Any record for `object_id` in this layer, including a tombstone, means the ID
                    // is in use.
                    let iter = layer.seek(Bound::Included(&key)).await?;
                    if iter.get().is_some_and(|item| item.key.object_id == object_id) {
                        return Ok(true);
                    }
                }
            }
        }
        Ok(false)
    }

    async fn pick_free_low_32_bit_object_id(
        &self,
        layer_set: &LayerSet<ObjectKey, ObjectValue>,
    ) -> Result<NonZero<u64>, Error> {
        let mut key = ObjectKey::object(0);
        let max_attempts = MAX_FAST_LOW_32_BIT_ID_ATTEMPTS + MAX_EXACT_LOW_32_BIT_ID_ATTEMPTS;
        for attempt in 0..max_attempts {
            if attempt == MAX_FAST_LOW_32_BIT_ID_ATTEMPTS {
                debug!(
                    store_id = self.store_object_id;
                    "Low 32-bit object ID probing hit {MAX_FAST_LOW_32_BIT_ID_ATTEMPTS} \
                     consecutive candidates; falling back to exact layer seeks"
                );
            }
            let next_id = NonZero::new(rand::random_range(1..=u32::MAX) as u64).unwrap();
            if self.last_object_id.lock().is_reserved(next_id.get()) {
                continue;
            }
            key.object_id = next_id.get();
            let exists = if attempt < MAX_FAST_LOW_32_BIT_ID_ATTEMPTS {
                layer_set.key_exists(&key).await? != Existence::Missing
            } else {
                Self::object_id_exists_exact(layer_set, next_id.get()).await?
            };
            if !exists {
                return Ok(next_id);
            }
        }
        warn!(
            store_id = self.store_object_id;
            "Unable to find a free low-32-bit object ID after {max_attempts} attempts"
        );
        Err(anyhow!(FxfsError::NoSpace).context("Unable to allocate a free 32-bit object ID"))
    }

    /// Rolls the encrypted object-ID cipher to the next 32-bit epoch and writes the updated
    /// `StoreInfo` in a transaction on `parent_store`.
    async fn roll_object_id_cipher(
        &self,
        parent_transaction: Option<&Transaction<'_>>,
    ) -> Result<ReservedId<'_>, Error> {
        let parent_store = self.parent_store().ok_or(FxfsError::Inconsistent)?;
        let lock_keys =
            lock_keys![LockKey::object(parent_store.store_object_id, self.store_object_id)];

        // Create a transaction (which has a lock) and then check again.
        //
        // NOTE: Since this may be a nested transaction, we must take care to avoid deadlocks; no
        // more locks should be taken whilst we hold this lock.
        let mut transaction = parent_store
            .new_transaction(lock_keys, Options { parent_transaction, ..Default::default() })
            .await?;

        let next_id_hi = {
            let mut last_object_id = self.last_object_id.lock();
            if let Some(id) = last_object_id.try_get_next() {
                // Something else raced and created/rolled the cipher.
                return Ok(ReservedId::new(self, id));
            }

            match &*last_object_id {
                LastObjectId::Pending => bail!(FxfsError::Unavailable),
                LastObjectId::Unencrypted { .. } => bail!(FxfsError::Inconsistent),
                LastObjectId::Encrypted { id, .. } => {
                    // It shouldn't be possible for last_object_id to wrap within our lifetime,
                    // so if this happens, it's most likely due to corruption.
                    info!(store_id = self.store_object_id; "Rolling object ID key");

                    id.checked_add(1 << 32).ok_or(FxfsError::Inconsistent)? & OBJECT_ID_HI_MASK
                }
                LastObjectId::Low32Bit { .. } => unreachable!(),
            }
        };

        let crypt = self.crypt().ok_or(FxfsError::Unavailable)?;
        // Create a key.
        let (object_id_wrapped, object_id_unwrapped) =
            crypt.create_key(self.store_object_id, KeyPurpose::Metadata).await?;
        let object_id_key =
            XtsKey::try_from(&object_id_unwrapped).map_err(|_| FxfsError::Inconsistent)?;

        // Normally we would use a mutation to note the updated key, but that would complicate
        // replay.  During replay, we need to keep track of the highest used object ID and this
        // is done by watching mutations to see when we create objects, and then decrypting
        // the object ID.  This relies on the unwrapped key being available, so as soon as
        // we detect the key has changed, we would need to immediately unwrap the key via the
        // crypt service.  Currently, this isn't easy to do during replay.  An option we could
        // consider would be to include the unencrypted object ID when we create objects, which
        // would avoid us having to decrypt the object ID during replay.
        //
        // For now and for historical reasons, the approach we take is to just write a new
        // version of StoreInfo here.  We must take care that we only update the key and not any
        // other information contained within StoreInfo because other information should only be
        // updated when we flush.  We are holding the lock on the StoreInfo file, so this will
        // prevent potential races with flushing.  To make sure we only change the key, we read
        // StoreInfo from storage rather than using our in-memory copy.  This won't be
        // performant, but rolling the object ID key will be extremely rare.
        let new_store_info = StoreInfo {
            last_object_id: LastObjectIdInfo::Encrypted {
                id: next_id_hi,
                key: object_id_wrapped.clone(),
            },
            ..self.load_store_info().await?
        };

        self.write_store_info(&mut transaction, &new_store_info).await?;

        transaction
            .commit_with_callback(move |_| {
                self.store_info.lock().as_mut().unwrap().last_object_id =
                    new_store_info.last_object_id;
                match &mut *self.last_object_id.lock() {
                    LastObjectId::Encrypted { id, cipher } => {
                        **cipher = Ff1::new(object_id_key.data_key());
                        *id = next_id_hi;
                        ReservedId::new(
                            self,
                            NonZero::new(next_id_hi | cipher.encrypt(0) as u64).unwrap(),
                        )
                    }
                    _ => unreachable!(),
                }
            })
            .await
    }

    /// Returns a new object ID that can be used.  This will create an object ID cipher if needed.
    ///
    /// If the object ID key needs to be rolled, a new transaction will be created and committed.
    pub(super) async fn get_next_object_id(
        &self,
        parent_transaction: &Transaction<'_>,
    ) -> Result<ReservedId<'_>, Error> {
        let low_32_bit = {
            let mut last_object_id = self.last_object_id.lock();
            if let Some(id) = last_object_id.try_get_next() {
                return Ok(ReservedId::new(self, id));
            }
            ensure!(
                !matches!(&*last_object_id, LastObjectId::Unencrypted { .. }),
                FxfsError::Inconsistent
            );
            matches!(&*last_object_id, LastObjectId::Low32Bit { .. })
        };

        let parent_store = self.parent_store().unwrap();
        let lock_keys =
            lock_keys![LockKey::object(parent_store.store_object_id, self.store_object_id)];
        if low_32_bit {
            // NOTE: Since `parent_transaction` may already hold locks, we must take care to avoid
            // deadlocks; no more locks should be taken whilst we hold this lock.
            let fs = self.filesystem();
            let _guard = fs.lock_manager().txn_lock(lock_keys).await;

            // To avoid races, this must be before we capture the layer set.
            self.last_object_id.lock().drain_unreserved();

            let layer_set = self.tree.layer_set();
            let next_id = self.pick_free_low_32_bit_object_id(&layer_set).await?;
            self.last_object_id.lock().reserve(next_id.get());
            return Ok(ReservedId::new(self, next_id));
        } else {
            self.roll_object_id_cipher(Some(parent_transaction)).await
        }
    }

    /// Allocates up to `count` unused object IDs for an external consumer (e.g. a remote volume).
    ///
    /// Returns a [`ReservedIds`] batch containing between `1` and `count` IDs when `count > 0`,
    /// stopping early only if a partial batch has already been allocated and allocating further IDs
    /// hits a capacity/epoch error. Dropping the batch unreserves all IDs; callers that retain the
    /// IDs must call [`ReservedIds::release`] and subsequently either consume each ID in an
    /// `Operation::Insert` transaction mutation or release unused IDs via
    /// [`Self::unreserve_object_ids`].
    pub async fn allocate_object_ids(&self, count: usize) -> Result<ReservedIds<'_>, Error> {
        let mut batch = ReservedIds::new(self, count);
        if count == 0 {
            return Ok(batch);
        }
        while batch.len() < count {
            let low_32_bit = {
                let mut last_object_id = self.last_object_id.lock();
                while batch.len() < count {
                    if let Some(id) = last_object_id.try_get_next() {
                        batch.ids.push(id.get());
                    } else {
                        break;
                    }
                }
                if batch.len() == count {
                    return Ok(batch);
                }
                match &*last_object_id {
                    LastObjectId::Pending => bail!(FxfsError::Unavailable),
                    LastObjectId::Unencrypted { .. } => {
                        if !batch.is_empty() {
                            return Ok(batch);
                        }
                        bail!(FxfsError::Inconsistent);
                    }
                    LastObjectId::Low32Bit { .. } => true,
                    LastObjectId::Encrypted { .. } => false,
                }
            };

            if low_32_bit {
                let parent_store = self.parent_store().ok_or(FxfsError::Inconsistent)?;
                let fs = self.filesystem();
                let _guard = fs
                    .lock_manager()
                    .txn_lock(lock_keys![LockKey::object(
                        parent_store.store_object_id,
                        self.store_object_id
                    )])
                    .await;

                // To avoid races, this must be before we capture the layer set.
                {
                    let mut last_object_id = self.last_object_id.lock();
                    if !matches!(&*last_object_id, LastObjectId::Low32Bit { .. }) {
                        bail!(FxfsError::Unavailable);
                    }
                    last_object_id.drain_unreserved();
                }

                let layer_set = self.tree.layer_set();
                while batch.len() < count {
                    match self.pick_free_low_32_bit_object_id(&layer_set).await {
                        Ok(next_id) => {
                            self.last_object_id.lock().reserve(next_id.get());
                            batch.ids.push(next_id.get());
                        }
                        Err(e) if FxfsError::NoSpace.matches(&e) && !batch.is_empty() => break,
                        Err(e) => return Err(e),
                    }
                }
                return Ok(batch);
            } else {
                match self.roll_object_id_cipher(None).await {
                    Ok(reserved) => batch.ids.push(reserved.release().get()),
                    Err(e) => {
                        if !batch.is_empty() {
                            return Ok(batch);
                        }
                        return Err(e);
                    }
                }
            }
        }
        Ok(batch)
    }

    /// Unreserves object IDs previously allocated via [`Self::allocate_object_ids`] and released
    /// via [`ReservedIds::release`] that will not be inserted into a transaction.
    ///
    /// Unreserving is idempotent; any IDs that are not currently reserved are ignored.
    pub fn unreserve_object_ids(&self, ids: impl IntoIterator<Item = u64>) {
        self.last_object_id.lock().unreserve_batch(ids);
    }

    /// Query the next object ID that will be used. Intended for use when checking filesystem
    /// consistency. Prefer [`Self::get_next_object_id()`] for general use.
    pub(crate) fn query_next_object_id(&self) -> Option<NonZero<u64>> {
        self.last_object_id.lock().peek_next()
    }

    fn allocator(&self) -> Arc<Allocator> {
        self.filesystem().ensure_local().allocator()
    }

    // If |transaction| has an impending mutation for the underlying object, returns that.
    // Otherwise, looks up the object from the tree and constructs a ReplaceOrInsert mutation.
    // The mutation is returned rather than immediately added because callers may inspect it
    // without mutating it.
    async fn txn_get_object_mutation(
        &self,
        transaction: &Transaction<'_>,
        object_id: u64,
    ) -> Result<ObjectStoreMutation, Error> {
        let key = ObjectKey::object(object_id);
        if let Some(mutation) = transaction.get_object_mutation(self.store_object_id, key.clone()) {
            Ok(mutation.clone())
        } else {
            Ok(ObjectStoreMutation {
                item: self.tree.find(&key).await?.ok_or_else(|| {
                    anyhow!(FxfsError::Inconsistent)
                        .context("Object id missing or unexpected value")
                })?,
                op: Operation::ReplaceOrInsert,
            })
        }
    }

    async fn txn_get_allocated_size(
        &self,
        transaction: &Transaction<'_>,
        object_id: u64,
        legacy_allocated_size: u64,
    ) -> Result<u64, Error> {
        if let Some(mutation) = transaction
            .get_object_mutation(self.store_object_id, ObjectKey::allocated_size(object_id))
        {
            match mutation.item.value {
                ObjectValue::AllocatedSize(size) => Ok(size),
                _ => bail!(
                    anyhow!(FxfsError::Inconsistent).context("Unexpected allocated_size mutation")
                ),
            }
        } else {
            self.get_allocated_size(object_id, legacy_allocated_size).await
        }
    }

    pub(crate) async fn update_allocated_size(
        &self,
        transaction: &mut Transaction<'_>,
        object_id: u64,
        allocated: u64,
        deallocated: u64,
    ) -> Result<(), Error> {
        if allocated == deallocated {
            return Ok(());
        }
        let allocated_i64 = i64::try_from(allocated).map_err(|_| FxfsError::TooBig)?;
        let deallocated_i64 = i64::try_from(deallocated).map_err(|_| FxfsError::TooBig)?;
        let delta = allocated_i64 - deallocated_i64;
        // TODO(https://fxbug.dev/562121082): Revisit remote-volume quota accounting
        // (project_id / PosixOwner) when chown or quota reassignment can race with concurrent
        // dirty writeback.
        let ObjectStoreMutation {
            item: Item { value: ObjectValue::Object { attributes, legacy_allocated_size, .. }, .. },
            ..
        } = self.txn_get_object_mutation(transaction, object_id).await?
        else {
            bail!(anyhow!(FxfsError::Inconsistent).context("Expected object value"));
        };
        let current_allocated_size =
            self.txn_get_allocated_size(transaction, object_id, legacy_allocated_size).await?;
        let new_allocated_size =
            current_allocated_size.checked_add_signed(delta).ok_or_else(|| {
                anyhow!(FxfsError::Inconsistent).context("Allocated size overflow/underflow")
            })?;
        // Keep `allocated_size <= i64::MAX` so `update_quota_usage` (used during object deletion
        // and project-ID reassignment) cannot fail with `FxfsError::TooBig`.
        let _ = i64::try_from(new_allocated_size).map_err(|_| FxfsError::TooBig)?;
        transaction.add(
            self.store_object_id,
            Mutation::replace_or_insert_object(
                ObjectKey::allocated_size(object_id),
                ObjectValue::AllocatedSize(new_allocated_size),
            ),
        );
        if let Some(usage_key) = attributes.project_id.map(ObjectKeyData::project_usage) {
            self.reconcile_quota(transaction, Some(usage_key.clone()), Some(usage_key), 0, delta);
        }
        if let Some(posix) = attributes.posix_attributes {
            let user_key = ObjectKeyData::posix_owner_usage(PosixOwner::User(posix.uid));
            self.reconcile_quota(transaction, Some(user_key.clone()), Some(user_key), 0, delta);
            let group_key = ObjectKeyData::posix_owner_usage(PosixOwner::Group(posix.gid));
            self.reconcile_quota(transaction, Some(group_key.clone()), Some(group_key), 0, delta);
        }
        Ok(())
    }

    /// Like txn_get_object_mutation but with expanded visibility.
    /// Only available in migration code.
    #[cfg(feature = "migration")]
    pub async fn get_object_mutation(
        &self,
        transaction: &Transaction<'_>,
        object_id: u64,
    ) -> Result<ObjectStoreMutation, Error> {
        self.txn_get_object_mutation(transaction, object_id).await
    }

    fn update_last_object_id(&self, object_id: u64) {
        let mut last_object_id = self.last_object_id.lock();
        match &mut *last_object_id {
            LastObjectId::Pending => unreachable!(),
            LastObjectId::Unencrypted { id } => {
                if object_id > *id {
                    *id = object_id
                }
            }
            LastObjectId::Encrypted { id, cipher } => {
                // For encrypted stores, object_id will be encrypted here, so we must decrypt first.

                // If the object ID cipher has been rolled (or an out-of-epoch ID is encountered),
                // ignore IDs whose upper 32 bits don't match the active cipher's epoch.
                if object_id & OBJECT_ID_HI_MASK != *id & OBJECT_ID_HI_MASK {
                    return;
                }
                let object_id =
                    object_id & OBJECT_ID_HI_MASK | cipher.decrypt(object_id as u32) as u64;
                if object_id > *id {
                    *id = object_id;
                }
            }
            LastObjectId::Low32Bit { .. } => {}
        }
    }

    /// If possible, converts the given object ID to its unencrypted value.  Returns None if it is
    /// not possible to convert to its unencrypted value because the key is unavailable.
    pub fn to_unencrypted_object_id(&self, object_id: u64) -> Option<u64> {
        let last_object_id = self.last_object_id.lock();
        match &*last_object_id {
            LastObjectId::Pending => None,
            LastObjectId::Unencrypted { .. } | LastObjectId::Low32Bit { .. } => Some(object_id),
            LastObjectId::Encrypted { id, cipher } => {
                if id & OBJECT_ID_HI_MASK != object_id & OBJECT_ID_HI_MASK {
                    None
                } else {
                    Some(object_id & OBJECT_ID_HI_MASK | cipher.decrypt(object_id as u32) as u64)
                }
            }
        }
    }

    /// Adds the specified object to the graveyard.
    pub fn add_to_graveyard(&self, transaction: &mut Transaction<'_>, object_id: u64) {
        let graveyard_id = self.graveyard_directory_object_id();
        assert_ne!(graveyard_id, INVALID_OBJECT_ID);
        transaction.add(
            self.store_object_id,
            Mutation::replace_or_insert_object(
                ObjectKey::graveyard_entry(graveyard_id, object_id),
                ObjectValue::Some,
            ),
        );
    }

    /// Removes the specified object from the graveyard. Trim tracking is stored separately under
    /// `ObjectKeyData::GraveyardTrimEntry` (or, for pre-V68 images, `ObjectValue::Trim`).
    pub fn remove_from_graveyard(&self, transaction: &mut Transaction<'_>, object_id: u64) {
        transaction.add(
            self.store_object_id,
            Mutation::replace_or_insert_object(
                ObjectKey::graveyard_entry(self.graveyard_directory_object_id(), object_id),
                ObjectValue::None,
            ),
        );
    }

    /// Adds a trim entry for `object_id` to the graveyard.
    pub(crate) fn add_trim_to_graveyard(&self, transaction: &mut Transaction<'_>, object_id: u64) {
        let graveyard_id = self.graveyard_directory_object_id();
        assert_ne!(graveyard_id, INVALID_OBJECT_ID);
        transaction.add(
            self.store_object_id,
            Mutation::replace_or_insert_object(
                ObjectKey::graveyard_trim_entry(graveyard_id, object_id),
                ObjectValue::Some,
            ),
        );
    }

    /// Removes the graveyard trim entry for `object_id`.
    pub(crate) fn remove_trim_from_graveyard(
        &self,
        transaction: &mut Transaction<'_>,
        object_id: u64,
    ) {
        transaction.add(
            self.store_object_id,
            Mutation::replace_or_insert_object(
                ObjectKey::graveyard_trim_entry(self.graveyard_directory_object_id(), object_id),
                ObjectValue::None,
            ),
        );
    }

    /// Adds the specified attribute to the graveyard.
    pub fn add_attribute_to_graveyard(
        &self,
        transaction: &mut Transaction<'_>,
        object_id: u64,
        attribute_id: AttributeId,
    ) {
        let graveyard_id = self.graveyard_directory_object_id();
        assert_ne!(graveyard_id, INVALID_OBJECT_ID);
        transaction.add(
            self.store_object_id,
            Mutation::replace_or_insert_object(
                ObjectKey::graveyard_attribute_entry(graveyard_id, object_id, attribute_id),
                ObjectValue::Some,
            ),
        );
    }

    /// Removes the specified attribute from the graveyard. Unlike object graveyard entries,
    /// attribute graveyard entries only have one functionality (i.e. to purge deleted attributes)
    /// so the caller does not need to be concerned about replacing the graveyard attribute entry
    /// with its prior state when cancelling it. See comment on `remove_from_graveyard()`.
    pub fn remove_attribute_from_graveyard(
        &self,
        transaction: &mut Transaction<'_>,
        object_id: u64,
        attribute_id: AttributeId,
    ) {
        transaction.add(
            self.store_object_id,
            Mutation::replace_or_insert_object(
                ObjectKey::graveyard_attribute_entry(
                    self.graveyard_directory_object_id(),
                    object_id,
                    attribute_id,
                ),
                ObjectValue::None,
            ),
        );
    }

    // When the symlink is unlocked, this function decrypts `link` and returns a bag of bytes that
    // is identical to that which was passed in as the target on `create_symlink`.
    // If the symlink is locked, this function hashes the encrypted `link` with Sha256 in order to
    // get a standard length and then base64 encodes the hash and returns that to the caller.
    pub async fn read_encrypted_symlink(
        &self,
        object_id: u64,
        mut link: Vec<u8>,
    ) -> Result<Vec<u8>, Error> {
        let key = self
            .key_manager
            .get_fscrypt_key(object_id, self.crypt().unwrap().as_ref(), async || {
                self.get_keys(object_id).await
            })
            .await?;
        if let Some(key) = key.into_cipher() {
            key.decrypt_symlink(object_id, &mut link)?;
            Ok(link)
        } else {
            // Locked symlinks are encoded using a hash_code of 0.
            let proxy_filename = ProxyFilename::new_with_hash_code(0, &link);
            let proxy_filename_str: String = proxy_filename.into();
            Ok(proxy_filename_str.into_bytes())
        }
    }

    /// Returns the link of a symlink object.
    pub async fn read_symlink(&self, object_id: u64) -> Result<Vec<u8>, Error> {
        match resolve_symlink(self, object_id).await? {
            SymlinkTarget::Inline(link) => Ok(link),
            SymlinkTarget::Encrypted(link) => self.read_encrypted_symlink(object_id, link).await,
            SymlinkTarget::NonInline => {
                let store = self
                    .filesystem()
                    .ensure_local()
                    .object_manager()
                    .store(self.store_object_id)
                    .unwrap();
                let handle = StoreObjectHandle::new(
                    store,
                    object_id,
                    HandleOptions::default(),
                    /* trace: */ false,
                );
                handle.read_non_inline_symlink().await
            }
        }
    }

    /// Fail if any keys in the root store are not basic Fxfs keys. Fscrypt keys shouldn't be
    /// there and use a weaker key derivation function. Prevent accidentally using it on a volume's
    /// root key.
    fn fail_on_illegal_keys(&self, keys: &EncryptionKeys) -> Result<(), Error> {
        if !self.is_root() {
            return Ok(());
        }

        for key in keys.iter() {
            if !matches!(key.1, EncryptionKey::Fxfs(_) | EncryptionKey::FxfsSingleKey(_)) {
                return Err(
                    anyhow!(FxfsError::IntegrityError).context("Illegal key type in root store")
                );
            }
        }
        Ok(())
    }

    /// Retrieves the wrapped keys for the given object.  The keys *should* be known to exist and it
    /// will be considered an inconsistency if they don't.
    pub async fn get_keys(&self, object_id: u64) -> Result<EncryptionKeys, Error> {
        self.tree
            .find_map(&ObjectKey::keys(object_id), |item| match item.value {
                ObjectValue::Keys(keys) => {
                    self.fail_on_illegal_keys(keys)?;
                    Ok(keys.clone())
                }
                _ => Err(anyhow!(FxfsError::Inconsistent).context("open_object: Expected keys")),
            })
            .await?
            .ok_or(FxfsError::Inconsistent)?
    }

    /// Reconciles all quota usages (project ID and POSIX user/group) when an object's attributes
    /// change (e.g. allocated size update, project ID or owner update, or object tombstone or
    /// creation).
    pub fn update_quota_usage(
        &self,
        transaction: &mut Transaction<'_>,
        old: Option<(&ObjectAttributes, u64)>,
        new: Option<(&ObjectAttributes, u64)>,
    ) -> Result<(), Error> {
        let old_bytes = old
            .map(|(_, allocated_size)| i64::try_from(allocated_size))
            .transpose()
            .map_err(|_| FxfsError::TooBig)?;
        let new_bytes = new
            .map(|(_, allocated_size)| i64::try_from(allocated_size))
            .transpose()
            .map_err(|_| FxfsError::TooBig)?;
        let old_bytes = old_bytes.unwrap_or(0);
        let new_bytes = new_bytes.unwrap_or(0);

        self.reconcile_quota(
            transaction,
            old.and_then(|(attributes, _)| attributes.project_id).map(ObjectKeyData::project_usage),
            new.and_then(|(attributes, _)| attributes.project_id).map(ObjectKeyData::project_usage),
            old_bytes,
            new_bytes,
        );

        let old_posix = old.and_then(|(attributes, _)| attributes.posix_attributes);
        let new_posix = new.and_then(|(attributes, _)| attributes.posix_attributes);
        self.reconcile_quota(
            transaction,
            old_posix.map(|p| ObjectKeyData::posix_owner_usage(PosixOwner::User(p.uid))),
            new_posix.map(|p| ObjectKeyData::posix_owner_usage(PosixOwner::User(p.uid))),
            old_bytes,
            new_bytes,
        );
        self.reconcile_quota(
            transaction,
            old_posix.map(|p| ObjectKeyData::posix_owner_usage(PosixOwner::Group(p.gid))),
            new_posix.map(|p| ObjectKeyData::posix_owner_usage(PosixOwner::Group(p.gid))),
            old_bytes,
            new_bytes,
        );

        Ok(())
    }

    /// Reconciles quota usage for an object when its quota association or allocated bytes change.
    /// Emits merge mutations on the root directory to adjust bytes and node counts:
    /// - If the association is unchanged (same key), only emits a byte delta.
    /// - If transitioning from one key to another (or adding/removing), emits -old and/or +new with
    ///   node count adjustments.
    fn reconcile_quota(
        &self,
        transaction: &mut Transaction<'_>,
        old: Option<ObjectKeyData>,
        new: Option<ObjectKeyData>,
        old_bytes: i64,
        new_bytes: i64,
    ) {
        let is_usage_key = |key_data: &ObjectKeyData| {
            matches!(
                key_data,
                ObjectKeyData::Project { property: ProjectProperty::Usage, .. }
                    | ObjectKeyData::PosixOwner { .. }
            )
        };
        debug_assert!(old.as_ref().is_none_or(is_usage_key), "Expected usage key, got {old:?}");
        debug_assert!(new.as_ref().is_none_or(is_usage_key), "Expected usage key, got {new:?}");
        debug_assert!(
            match (&old, &new) {
                (Some(old_data), Some(new_data)) => matches!(
                    (old_data, new_data),
                    (ObjectKeyData::Project { .. }, ObjectKeyData::Project { .. })
                        | (
                            ObjectKeyData::PosixOwner { owner: PosixOwner::User(_) },
                            ObjectKeyData::PosixOwner { owner: PosixOwner::User(_) },
                        )
                        | (
                            ObjectKeyData::PosixOwner { owner: PosixOwner::Group(_) },
                            ObjectKeyData::PosixOwner { owner: PosixOwner::Group(_) },
                        )
                ),
                _ => true,
            },
            "Mismatched quota domains between {old:?} and {new:?}"
        );

        let store_id = self.store_object_id();
        let root_id = self.root_directory_object_id();
        match (old, new) {
            (Some(old_data), Some(new_data)) if old_data == new_data => {
                if old_bytes != new_bytes {
                    transaction.merge_bytes_and_nodes(
                        store_id,
                        ObjectKey { object_id: root_id, data: new_data },
                        BytesAndNodes { bytes: new_bytes - old_bytes, nodes: 0 },
                    );
                }
            }
            (old, new) => {
                if let Some(old_data) = old {
                    transaction.merge_bytes_and_nodes(
                        store_id,
                        ObjectKey { object_id: root_id, data: old_data },
                        BytesAndNodes { bytes: -old_bytes, nodes: -1 },
                    );
                }
                if let Some(new_data) = new {
                    transaction.merge_bytes_and_nodes(
                        store_id,
                        ObjectKey { object_id: root_id, data: new_data },
                        BytesAndNodes { bytes: new_bytes, nodes: 1 },
                    );
                }
            }
        }
    }

    /// Returns `true` if updating `node_attributes` only modifies fields that unconditionally
    /// exist on `ObjectAttributes` (`creation_time`, `modification_time`, `access_time`), so the
    /// transaction may borrow metadata space instead of requiring a funded reservation.
    ///
    /// All other fields (such as POSIX attributes, `selinux_context`, `encryption_policy`,
    /// `casefold`, or future fields) require a funded transaction because they may add new records
    /// or grow existing ones.
    pub fn can_borrow_for_update_attributes(node_attributes: &fio::MutableNodeAttributes) -> bool {
        // Fail closed on any field other than the timestamp fields above (including future fields
        // added to this non-exhaustive FIDL table) by requiring equality with a default-initialized
        // `MutableNodeAttributes`.
        *node_attributes
            == fio::MutableNodeAttributes {
                creation_time: node_attributes.creation_time,
                modification_time: node_attributes.modification_time,
                access_time: node_attributes.access_time,
                ..Default::default()
            }
    }

    pub async fn update_attributes<'a>(
        &self,
        transaction: &mut Transaction<'a>,
        object_id: u64,
        node_attributes: Option<&fio::MutableNodeAttributes>,
        change_time: Option<Timestamp>,
    ) -> Result<(), Error> {
        self.update_attributes_internal(transaction, object_id, node_attributes, change_time, None)
            .await
    }

    /// Updates object attributes in-tree and within the transaction, reconciling quota changes.
    /// If `project_id` is `None`, the project ID is left unchanged; if `Some(None)`, it is cleared;
    /// if `Some(Some(id))`, it is updated to `id`.
    pub(crate) async fn update_attributes_internal(
        &self,
        transaction: &mut Transaction<'_>,
        object_id: u64,
        node_attributes: Option<&fio::MutableNodeAttributes>,
        change_time: Option<Timestamp>,
        project_id: Option<Option<ProjectId>>,
    ) -> Result<(), Error> {
        if change_time.is_none() && project_id.is_none() {
            if let Some(attributes) = node_attributes {
                let empty_attributes = fio::MutableNodeAttributes { ..Default::default() };
                if *attributes == empty_attributes {
                    return Ok(());
                }
            } else {
                return Ok(());
            }
        }
        let mut mutation = self.txn_get_object_mutation(transaction, object_id).await?;
        let ObjectValue::Object { kind, attributes, legacy_allocated_size } =
            &mut mutation.item.value
        else {
            bail!(
                anyhow!(FxfsError::Inconsistent)
                    .context("ObjectStore.update_attributes_internal: Expected object value")
            );
        };
        if matches!(kind, ObjectKind::Graveyard) {
            bail!(FxfsError::Inconsistent);
        }
        let quota_changed = project_id.is_some_and(|p| p != attributes.project_id)
            || node_attributes.is_some_and(|n| {
                n.uid.is_some_and(|uid| attributes.posix_attributes.is_none_or(|a| a.uid != uid))
                    || n.gid
                        .is_some_and(|gid| attributes.posix_attributes.is_none_or(|a| a.gid != gid))
                    || ((n.mode.is_some() || n.rdev.is_some())
                        && attributes.posix_attributes.is_none())
            });
        let old_attributes = quota_changed.then(|| attributes.clone());
        if let Some(time) = change_time {
            attributes.change_time = time;
        }
        if let Some(project_id) = project_id {
            attributes.project_id = project_id;
        }
        if let Some(node_attributes) = node_attributes {
            if let Some(time) = node_attributes.creation_time {
                attributes.creation_time = Timestamp::from_nanos(time);
            }
            if let Some(time) = node_attributes.modification_time {
                attributes.modification_time = Timestamp::from_nanos(time);
            }
            if let Some(time) = node_attributes.access_time {
                attributes.access_time = Timestamp::from_nanos(time);
            }
            if node_attributes.mode.is_some()
                || node_attributes.uid.is_some()
                || node_attributes.gid.is_some()
                || node_attributes.rdev.is_some()
            {
                if let Some(a) = &mut attributes.posix_attributes {
                    if let Some(mode) = node_attributes.mode {
                        a.mode = mode;
                    }
                    if let Some(uid) = node_attributes.uid {
                        a.uid = uid;
                    }
                    if let Some(gid) = node_attributes.gid {
                        a.gid = gid;
                    }
                    if let Some(rdev) = node_attributes.rdev {
                        a.rdev = rdev;
                    }
                } else {
                    attributes.posix_attributes = Some(PosixAttributes {
                        mode: node_attributes.mode.unwrap_or_default(),
                        uid: node_attributes.uid.unwrap_or_default(),
                        gid: node_attributes.gid.unwrap_or_default(),
                        rdev: node_attributes.rdev.unwrap_or_default(),
                    });
                }
            }
        }
        if let Some(old_attributes) = old_attributes {
            let allocated_size =
                self.txn_get_allocated_size(transaction, object_id, *legacy_allocated_size).await?;
            self.update_quota_usage(
                transaction,
                Some((&old_attributes, allocated_size)),
                Some((attributes, allocated_size)),
            )?;
        }
        transaction.add(self.store_object_id(), Mutation::ObjectStore(mutation));
        Ok(())
    }

    // Updates and commits the changes to access time in ObjectProperties. The update matches
    // Linux's RELATIME. That is, access time is updated to the current time if access time is less
    // than or equal to the last modification or status change, or if it has been more than a day
    // since the last access.
    pub async fn update_access_time(
        &self,
        object_id: u64,
        props: &mut ObjectProperties,
    ) -> Result<(), Error> {
        let access_time = props.access_time.as_nanos();
        let modification_time = props.modification_time.as_nanos();
        let change_time = props.change_time.as_nanos();
        let now = Timestamp::now();
        if access_time <= modification_time
            || access_time <= change_time
            || access_time
                < now.as_nanos()
                    - Timestamp::from(std::time::Duration::from_secs(24 * 60 * 60)).as_nanos()
        {
            let mut transaction = self
                .new_transaction(
                    lock_keys![LockKey::object(self.store_object_id, object_id,)],
                    Options { reservation: ReservationOptions::Borrowed, ..Default::default() },
                )
                .await?;
            self.update_attributes(
                &mut transaction,
                object_id,
                Some(&fio::MutableNodeAttributes {
                    access_time: Some(now.as_nanos()),
                    ..Default::default()
                }),
                None,
            )
            .await?;
            transaction.commit().await?;
            props.access_time = now;
        }
        Ok(())
    }

    async fn write_store_info<'a>(
        &'a self,
        transaction: &mut Transaction<'a>,
        info: &StoreInfo,
    ) -> Result<(), Error> {
        let mut serialized_info = Vec::new();
        info.serialize_with_version(&mut serialized_info)?;
        let mut buf = self.device.allocate_buffer(serialized_info.len()).await;
        buf.copy_from_slice(&serialized_info);
        self.store_info_handle.get().unwrap().txn_write(transaction, 0u64, buf.as_ref()).await
    }

    pub fn mark_deleted(&self) {
        *self.lock_state.lock() = LockState::Deleted;
    }

    #[cfg(test)]
    pub(crate) fn test_set_last_object_id(&self, object_id: u64) {
        match &mut *self.last_object_id.lock() {
            LastObjectId::Unencrypted { id } | LastObjectId::Encrypted { id, .. } => {
                *id = object_id
            }
            _ => unreachable!(),
        }
    }

    /// Looks up the size of the attribute. Returns an error if either the object or attribute
    /// doesn't exist.
    pub async fn get_attribute_size(
        &self,
        object_id: u64,
        attribute_id: AttributeId,
    ) -> Result<u64, Error> {
        let size = self
            .tree
            .find_map(
                &ObjectKey::attribute(object_id, attribute_id, AttributeKey::Attribute),
                |item| match item.value {
                    ObjectValue::Attribute { size, .. }
                    | ObjectValue::VerifiedAttribute { size, .. }
                    | ObjectValue::BlobMetadataAttribute { size, .. } => Ok(*size),
                    _ => Err(anyhow!(FxfsError::Inconsistent)),
                },
            )
            .await?
            .ok_or(FxfsError::NotFound)??;
        Ok(size)
    }

    /// Purges an object that is in the graveyard.
    pub async fn purge(
        &self,
        object_id: u64,
        truncate_guard: Option<&TruncateGuard<'_>>,
    ) -> Result<(), Error> {
        self.filesystem().tombstone_object(self.store_object_id, object_id, truncate_guard).await
    }

    /// Purges an object that is in the graveyard asynchronously.
    pub fn purge_async(&self, object_id: u64) {
        self.filesystem().queue_tombstone_object(self.store_object_id, object_id);
    }

    /// Purges an object's attribute that is in the graveyard asynchronously.
    pub fn purge_attribute_async(&self, object_id: u64, attribute_id: AttributeId) {
        self.filesystem().ensure_local().graveyard().queue_tombstone_attribute(
            self.store_object_id,
            object_id,
            attribute_id,
        );
    }
}

#[async_trait]
impl ObjectStoreTrait for ObjectStore {
    fn store_object_id(&self) -> u64 {
        self.store_object_id()
    }

    fn is_encrypted(&self) -> bool {
        self.is_encrypted()
    }

    async fn get_fscrypt_key(&self, object_id: u64) -> Result<CipherHolder, Error> {
        let crypt = self.crypt().ok_or(FxfsError::NoKey)?;
        self.key_manager
            .get_fscrypt_key(object_id, crypt.as_ref(), async || self.get_keys(object_id).await)
            .await
    }

    async fn purge(
        &self,
        object_id: u64,
        truncate_guard: Option<&TruncateGuard<'_>>,
    ) -> Result<(), Error> {
        self.purge(object_id, truncate_guard).await
    }

    fn purge_async(&self, object_id: u64) {
        self.purge_async(object_id);
    }

    fn tree(&self) -> &LSMTree<ObjectKey, ObjectValue> {
        self.tree()
    }

    fn filesystem(&self) -> Arc<dyn Filesystem> {
        self.filesystem()
    }
}

#[async_trait]
impl JournalingObject for ObjectStore {
    fn apply_mutation(
        &self,
        mutation: Mutation,
        context: &ApplyContext<'_, '_>,
        _assoc_obj: AssocObj<'_>,
    ) -> Result<(), Error> {
        match &*self.lock_state.lock() {
            LockState::Locked | LockState::Locking => {
                ensure!(
                    matches!(mutation, Mutation::BeginFlush | Mutation::EndFlush(_))
                        || matches!(
                            mutation,
                            Mutation::EncryptedObjectStore(_) | Mutation::UpdateMutationsKey(_)
                                if context.mode.is_replay()
                        ),
                    anyhow!(FxfsError::Inconsistent)
                        .context(format!("Unexpected mutation for encrypted store: {mutation:?}"))
                );
            }
            LockState::Invalid
            | LockState::Unlocking
            | LockState::Unencrypted
            | LockState::Unlocked { .. }
            | LockState::UnlockedReadOnly(..)
            | LockState::Deleted => {}
            lock_state @ _ => panic!("Unexpected lock state: {lock_state:?}"),
        }
        match mutation {
            Mutation::ObjectStore(ObjectStoreMutation { item, op }) => {
                let graveyard_delta = if !context.mode.is_replay() {
                    Self::graveyard_count_delta(&item)
                } else {
                    GraveyardCountDelta::None
                };
                match &op {
                    Operation::Insert => {
                        let mut unreserve_id = INVALID_OBJECT_ID;
                        // If we are inserting an object record for the first time, it signifies the
                        // birth of the object so we need to adjust the object count.
                        if matches!(item.value, ObjectValue::Object { .. }) {
                            {
                                let info = &mut self.store_info.lock();
                                let object_count = &mut info.as_mut().unwrap().object_count;
                                *object_count = object_count.saturating_add(1);
                            }
                            if context.mode.is_replay() {
                                self.update_last_object_id(item.key.object_id);
                            } else {
                                unreserve_id = item.key.object_id;
                            }
                        }
                        self.tree.insert(item)?;
                        if unreserve_id != INVALID_OBJECT_ID {
                            // To avoid races, this *must* be after the `tree.insert(..)` above.
                            self.last_object_id.lock().unreserve(unreserve_id);
                        }
                    }
                    Operation::ReplaceOrInsert => {
                        self.tree.replace_or_insert(item);
                    }
                    Operation::Merge => {
                        if item.is_tombstone() {
                            let info = &mut self.store_info.lock();
                            let object_count = &mut info.as_mut().unwrap().object_count;
                            *object_count = object_count.saturating_sub(1);
                            if !context.mode.is_replay() {
                                // Evict the object's keys from `key_manager` when applying the
                                // tombstone mutation at commit time (rather than when building the
                                // transaction). This ensures keys are cleaned up for both
                                // single-transaction purges and graveyard tombstones, while
                                // ensuring uncommitted transactions that get rolled back have no
                                // side effects on `key_manager`.
                                let _ = self.key_manager.remove(item.key.object_id);
                            }
                        }
                        let lower_bound = item.key.key_for_merge_into();
                        self.tree.merge_into(item, &lower_bound);
                    }
                }
                self.apply_graveyard_count_delta(graveyard_delta, &op);
            }
            Mutation::BeginFlush => {
                ensure!(self.parent_store.is_some(), FxfsError::Inconsistent);
                self.tree.seal();
            }
            Mutation::EndFlush(_) => ensure!(self.parent_store.is_some(), FxfsError::Inconsistent),
            Mutation::EncryptedObjectStore(_) | Mutation::UpdateMutationsKey(_) => {
                // We will process these during Self::unlock.
                ensure!(
                    !matches!(&*self.lock_state.lock(), LockState::Unencrypted),
                    FxfsError::Inconsistent
                );
            }
            Mutation::CreateInternalDir(object_id) => {
                ensure!(object_id != INVALID_OBJECT_ID, FxfsError::Inconsistent);
                self.store_info.lock().as_mut().unwrap().internal_directory_object_id = object_id;
            }
            _ => bail!("unexpected mutation: {:?}", mutation),
        }
        self.counters.lock().mutations_applied += 1;
        Ok(())
    }

    fn drop_mutation(&self, mutation: Mutation, _transaction: &Transaction<'_>) {
        self.counters.lock().mutations_dropped += 1;
        if let Mutation::ObjectStore(ObjectStoreMutation {
            item: Item { key: ObjectKey { object_id, .. }, value: ObjectValue::Object { .. }, .. },
            op: Operation::Insert,
        }) = mutation
        {
            self.last_object_id.lock().unreserve(object_id);
        }
    }

    async fn prepare_commit<'a>(
        &self,
        filesystem: &'a FxFilesystem,
        _transaction: &Transaction<'_>,
    ) -> Result<Option<WriteGuard<'a>>, Error> {
        // Short circuit check to see if this is an encrypted store.
        if !matches!(&*self.lock_state.lock(), LockState::Unlocked { .. }) {
            return Ok(None);
        }

        // We must acquire the keys lock before we can access or modify `cached_keys`.  This guard
        // is returned and held until the transaction commits, ensuring that the keys we cache (or
        // existing keys) remain valid and are not interfered with by other transactions.
        let keys = lock_keys![LockKey::pre_cache_keys(self.store_object_id())];
        let guard = filesystem.lock_manager().write_lock(keys).await;

        self.pre_cache_keys().await?;

        Ok(Some(guard))
    }

    /// Push all in-memory structures to the device. This is not necessary for sync since the
    /// journal will take care of it.  This is supposed to be called when there is either memory or
    /// space pressure (flushing the store will persist in-memory data and allow the journal file to
    /// be trimmed).
    ///
    /// Also returns the earliest version of a struct in the filesystem (when known).
    async fn flush(&self, reason: FlushReason) -> Result<Version, Error> {
        self.flush_with_reason(reason).await
    }

    fn write_mutations(
        &self,
        mutations: ObjectMutationIterator<'_, '_>,
        mut writer: journal::Writer<'_>,
    ) {
        let mut lock_state = self.lock_state.lock();
        if let LockState::Unlocked { mutations_cipher, .. } = &mut *lock_state {
            let mut encrypted_transaction = EncryptedTransaction::new();
            for mutation in mutations.cloned() {
                // Intentionally enumerating all variants to force a decision on any new variants.
                // Encrypt all mutations that could affect an encrypted object store contents or
                // the `StoreInfo` of the encrypted object store. During `unlock()` any mutations
                // which haven't been encrypted won't be replayed after reading `StoreInfo`.
                match mutation {
                    // Whilst CreateInternalDir is a mutation for `StoreInfo`, which isn't
                    // encrypted, we still choose to encrypt the mutation because it makes it
                    // easier to deal with replay. When we replay mutations for an encrypted store,
                    // the only thing we keep in memory are the encrypted mutations; we don't keep
                    // `StoreInfo` or changes to it in memory. So, by encrypting the
                    // CreateInternalDir mutation here, it means we don't have to track both
                    // encrypted mutations bound for the LSM tree and unencrypted mutations for
                    // `StoreInfo` to use in `unlock()`. It'll just bundle CreateInternalDir
                    // mutations with the other encrypted mutations and handled them all in
                    // sequence during `unlock()`.
                    Mutation::ObjectStore(_) | Mutation::CreateInternalDir(_) => {
                        encrypted_transaction.0.push(mutation)
                    }

                    // `EncryptedObjectStore` and `UpdateMutationsKey` are both obviously
                    // associated with encrypted object stores, but are either the encrypted
                    // mutation data itself or metadata governing how the data will be encrypted.
                    // They should only be produced here.
                    Mutation::EncryptedObjectStore(_) | Mutation::UpdateMutationsKey(_) => {
                        debug_assert!(
                            false,
                            "Only this method should generate encrypted mutations"
                        );
                    }
                    Mutation::UpdateBorrowed(_) => {
                        unreachable!(
                            "UpdateBorrowed is only produced when replaying legacy journals"
                        );
                    }

                    // `BeginFlush` and `EndFlush` are not needed during `unlock()` and are needed
                    // during the initial journal replay, so should not be encrypted. `Allocator`
                    // and `DeleteVolume` mutations are never associated with an encrypted store as
                    // we do not encrypt the allocator or root/root-parent stores so we can avoid
                    // the locking.
                    Mutation::Allocator(_)
                    | Mutation::BeginFlush
                    | Mutation::EndFlush(_)
                    | Mutation::DeleteVolume => {
                        writer.write(mutation);
                    }
                }
            }
            if !encrypted_transaction.0.is_empty() {
                // If this is the first time we've used this key, we must write the key out.
                if mutations_cipher.key_is_new() {
                    writer.write(Mutation::update_mutations_key(
                        self.store_info
                            .lock()
                            .as_ref()
                            .unwrap()
                            .mutations_key
                            .as_ref()
                            .unwrap()
                            .clone(),
                    ));
                }
                for encrypted in encrypted_transaction.serialize_and_encrypt(mutations_cipher) {
                    writer.write(Mutation::EncryptedObjectStore(encrypted));
                }
            }
        } else {
            for mutation in mutations {
                writer.write(mutation.clone());
            }
        }
    }
}

/// The plaintext serialization of the mutations for a transaction that are encrypted then wrapped
/// in `Mutation::EncryptedObjectStore`.
pub type EncryptedTransaction = EncryptedTransactionV71;

static_assertions::const_assert!(EncryptedTransaction::MAX_CHUNK_SIZE % 16 == 0);
impl EncryptedTransaction {
    /// The maximum size of encrypted mutation data chunked into a single
    /// `Mutation::EncryptedObjectStore`. This must be a multiple of 16 bytes (AES block size) and
    /// must fit within `DEFAULT_MAX_SERIALIZED_RECORD_SIZE` after accounting for `JournalRecord`
    /// and `Mutation` serialization overhead.
    const MAX_CHUNK_SIZE: usize = DEFAULT_MAX_SERIALIZED_RECORD_SIZE as usize - 48;

    fn new() -> Self {
        Self(Vec::new())
    }

    fn serialize_and_encrypt<'a>(
        &self,
        cipher: &'a mut JournalCipher,
    ) -> impl Iterator<Item = Box<[u8]>> + 'a {
        let mut buffer = Vec::new();
        self.serialize_into(&mut buffer).unwrap();
        // Need to limit the size of the mutations. Cut them into chunks.
        (0..buffer.len()).step_by(Self::MAX_CHUNK_SIZE).map(move |offset| {
            let end = std::cmp::min(offset + Self::MAX_CHUNK_SIZE, buffer.len());
            Box::from(cipher.encrypt(&buffer[offset..end]))
        })
    }

    fn decrypt_and_deserialize(
        cipher: &mut JournalXtsCipher,
        data: &mut [u8],
        version: Version,
    ) -> Result<Self, Error> {
        // Limited by maximum mutation size. So need to rebuild the transaction.
        let (sub_chunks, remainder) = data.as_chunks_mut::<{ Self::MAX_CHUNK_SIZE }>();
        for chunk in sub_chunks {
            cipher.decrypt(chunk.as_mut_slice());
        }
        if remainder.len() > 0 {
            cipher.decrypt(remainder);
        }
        let mut chunk_cursor = std::io::Cursor::new(&*data);
        Self::deserialize_from_version(&mut chunk_cursor, version)
            .context("failed to deserialize encrypted transaction")
    }
}

// When this type is incremented, it must increment `Mutation` since this data will actually be
// wrapped in Mutation and the version associated with it will come from some parent type above
// Mutation.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct EncryptedTransactionV71(pub Vec<MutationV71>);

impl TypeFingerprint for EncryptedTransactionV71 {
    fn fingerprint() -> String {
        format!(
            "struct{{MAX_CHUNK_SIZE: {}, {}}}",
            // The MAX_CHUNK_SIZE is an important part of the format.
            Self::MAX_CHUNK_SIZE,
            Vec::<MutationV71>::fingerprint()
        )
    }
}

impl Versioned for EncryptedTransactionV71 {
    // This can serialize much larger sizes. They will be broken up before being wrapped in
    // EncryptedObjectStore.
    fn max_serialized_size() -> Option<u64> {
        None
    }
}

#[derive(Serialize, Deserialize)]
pub struct EncryptedTransactionV70(pub Vec<MutationV70>);

impl TypeFingerprint for EncryptedTransactionV70 {
    fn fingerprint() -> String {
        format!(
            "struct{{MAX_CHUNK_SIZE: {}, {}}}",
            EncryptedTransaction::MAX_CHUNK_SIZE,
            Vec::<MutationV70>::fingerprint()
        )
    }
}

impl Versioned for EncryptedTransactionV70 {
    fn max_serialized_size() -> Option<u64> {
        None
    }
}

impl From<EncryptedTransactionV70> for EncryptedTransactionV71 {
    fn from(old: EncryptedTransactionV70) -> Self {
        Self(old.0.into_iter().map(Into::into).collect())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EncryptedTransactionV69(pub Vec<MutationV69>);

impl TypeFingerprint for EncryptedTransactionV69 {
    fn fingerprint() -> String {
        format!(
            "struct{{MAX_CHUNK_SIZE: {}, {}}}",
            EncryptedTransaction::MAX_CHUNK_SIZE,
            Vec::<MutationV69>::fingerprint()
        )
    }
}

impl Versioned for EncryptedTransactionV69 {
    fn max_serialized_size() -> Option<u64> {
        None
    }
}

impl From<EncryptedTransactionV69> for EncryptedTransactionV70 {
    fn from(old: EncryptedTransactionV69) -> Self {
        Self(old.0.into_iter().map(Into::into).collect())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EncryptedTransactionV68(pub Vec<MutationV68>);

impl TypeFingerprint for EncryptedTransactionV68 {
    fn fingerprint() -> String {
        format!(
            "struct{{MAX_CHUNK_SIZE: {}, {}}}",
            EncryptedTransaction::MAX_CHUNK_SIZE,
            Vec::<MutationV68>::fingerprint()
        )
    }
}

impl Versioned for EncryptedTransactionV68 {
    fn max_serialized_size() -> Option<u64> {
        None
    }
}

impl From<EncryptedTransactionV68> for EncryptedTransactionV69 {
    fn from(old: EncryptedTransactionV68) -> Self {
        Self(old.0.into_iter().map(Into::into).collect())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EncryptedTransactionV66(pub Vec<MutationV66>);

impl TypeFingerprint for EncryptedTransactionV66 {
    fn fingerprint() -> String {
        format!(
            "struct{{MAX_CHUNK_SIZE: {}, {}}}",
            EncryptedTransaction::MAX_CHUNK_SIZE,
            Vec::<MutationV66>::fingerprint()
        )
    }
}

impl Versioned for EncryptedTransactionV66 {
    fn max_serialized_size() -> Option<u64> {
        None
    }
}

impl From<EncryptedTransactionV66> for EncryptedTransactionV68 {
    fn from(old: EncryptedTransactionV66) -> Self {
        Self(old.0.into_iter().map(Into::into).collect())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EncryptedTransactionV65(pub Vec<MutationV65>);

impl TypeFingerprint for EncryptedTransactionV65 {
    fn fingerprint() -> String {
        format!(
            "struct{{MAX_CHUNK_SIZE: {}, {}}}",
            EncryptedTransaction::MAX_CHUNK_SIZE,
            Vec::<MutationV65>::fingerprint()
        )
    }
}

impl Versioned for EncryptedTransactionV65 {
    fn max_serialized_size() -> Option<u64> {
        None
    }
}

impl From<EncryptedTransactionV65> for EncryptedTransactionV66 {
    fn from(old: EncryptedTransactionV65) -> Self {
        Self(old.0.into_iter().map(Into::into).collect())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EncryptedTransactionV63(pub Vec<MutationV63>);

impl TypeFingerprint for EncryptedTransactionV63 {
    fn fingerprint() -> String {
        format!(
            "struct{{MAX_CHUNK_SIZE: {}, {}}}",
            EncryptedTransaction::MAX_CHUNK_SIZE,
            Vec::<MutationV63>::fingerprint()
        )
    }
}

impl Versioned for EncryptedTransactionV63 {
    fn max_serialized_size() -> Option<u64> {
        None
    }
}

impl From<EncryptedTransactionV63> for EncryptedTransactionV65 {
    fn from(old: EncryptedTransactionV63) -> Self {
        Self(old.0.into_iter().map(Into::into).collect())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EncryptedTransactionV62(pub Vec<MutationV62>);

impl TypeFingerprint for EncryptedTransactionV62 {
    fn fingerprint() -> String {
        format!(
            "struct{{MAX_CHUNK_SIZE: {}, {}}}",
            EncryptedTransaction::MAX_CHUNK_SIZE,
            Vec::<MutationV62>::fingerprint()
        )
    }
}

impl Versioned for EncryptedTransactionV62 {
    fn max_serialized_size() -> Option<u64> {
        None
    }
}

impl From<EncryptedTransactionV62> for EncryptedTransactionV63 {
    fn from(old: EncryptedTransactionV62) -> Self {
        Self(old.0.into_iter().map(Into::into).collect())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EncryptedTransactionV61(pub Vec<MutationV61>);

impl TypeFingerprint for EncryptedTransactionV61 {
    fn fingerprint() -> String {
        format!(
            "struct{{MAX_CHUNK_SIZE: {}, {}}}",
            EncryptedTransaction::MAX_CHUNK_SIZE,
            Vec::<MutationV61>::fingerprint()
        )
    }
}

impl Versioned for EncryptedTransactionV61 {
    fn max_serialized_size() -> Option<u64> {
        None
    }
}

impl From<EncryptedTransactionV61> for EncryptedTransactionV62 {
    fn from(old: EncryptedTransactionV61) -> Self {
        Self(old.0.into_iter().map(Into::into).collect())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EncryptedTransactionV59(pub Vec<MutationV59>);

impl TypeFingerprint for EncryptedTransactionV59 {
    fn fingerprint() -> String {
        format!(
            "struct{{MAX_CHUNK_SIZE: {}, {}}}",
            EncryptedTransaction::MAX_CHUNK_SIZE,
            Vec::<MutationV59>::fingerprint()
        )
    }
}

impl Versioned for EncryptedTransactionV59 {
    fn max_serialized_size() -> Option<u64> {
        None
    }
}

impl From<EncryptedTransactionV59> for EncryptedTransactionV61 {
    fn from(old: EncryptedTransactionV59) -> Self {
        Self(old.0.into_iter().map(Into::into).collect())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EncryptedTransactionV57(pub Vec<MutationV57>);

impl TypeFingerprint for EncryptedTransactionV57 {
    fn fingerprint() -> String {
        format!(
            "struct{{MAX_CHUNK_SIZE: {}, {}}}",
            EncryptedTransaction::MAX_CHUNK_SIZE,
            Vec::<MutationV57>::fingerprint()
        )
    }
}

impl Versioned for EncryptedTransactionV57 {
    fn max_serialized_size() -> Option<u64> {
        None
    }
}

impl From<EncryptedTransactionV57> for EncryptedTransactionV59 {
    fn from(old: EncryptedTransactionV57) -> Self {
        Self(old.0.into_iter().map(Into::into).collect())
    }
}

impl Drop for ObjectStore {
    fn drop(&mut self) {
        let mut last_object_id = self.last_object_id.lock();
        last_object_id.drain_unreserved();
        match &*last_object_id {
            LastObjectId::Low32Bit { reserved, .. } => debug_assert!(reserved.is_empty()),
            _ => {}
        }
    }
}

impl HandleOwner for ObjectStore {
    type Store = Self;

    fn store(&self) -> &Self {
        self
    }
}

fn layer_size_from_encrypted_mutations_size(size: u64) -> u64 {
    // This is similar to reserved_space_from_journal_usage. It needs to be a worst case estimate of
    // the layer size so that the metadata space reserved for it is >= what will be required once
    // the encrypted mutations have been written to layer files and <= what
    // reserved_space_from_journal_usage would use.  We can't just use
    // reserved_space_from_journal_usage because the encrypted mutations file includes some extra
    // data (it includes the checkpoints) that isn't written in the same way to the journal.
    size * 3
}

impl AssociatedObject for ObjectStore {}

/// Argument to the trim_some method.
#[derive(Debug)]
pub enum TrimMode {
    /// Trim extents beyond the current size.
    UseSize,

    /// Trim extents beyond the supplied offset.
    FromOffset(u64),

    /// Remove the object (or attribute) from the store once it is fully trimmed.
    Tombstone(TombstoneMode),
}

/// Sets the mode for tombstoning (either at the object or attribute level).
#[derive(Debug)]
pub enum TombstoneMode {
    Object,
    Attribute,
}

/// Result of the trim_some method.
#[derive(Debug)]
pub enum TrimResult {
    /// We reached the limit of the transaction and more extents might follow.
    Incomplete,

    /// We finished this attribute.  Returns the ID of the next attribute for the same object if
    /// there is one.
    Done(Option<AttributeId>),
}

/// Loads store info.
pub async fn load_store_info(
    parent: &Arc<ObjectStore>,
    store_object_id: u64,
) -> Result<StoreInfo, Error> {
    load_store_info_from_handle(
        &ObjectStore::open_object(parent, store_object_id, HandleOptions::default()).await?,
    )
    .await
}

async fn load_store_info_from_handle(
    handle: &DataObjectHandle<impl LocalHandleOwner>,
) -> Result<StoreInfo, Error> {
    Ok(if handle.get_size() > 0 {
        let serialized_info = handle.contents(MAX_STORE_INFO_SERIALIZED_SIZE).await?;
        let mut cursor = std::io::Cursor::new(serialized_info);
        let (store_info, _) = StoreInfo::deserialize_with_version(&mut cursor)
            .context("Failed to deserialize StoreInfo")?;
        store_info
    } else {
        // The store_info will be absent for a newly created and empty object store.
        StoreInfo::default()
    })
}

#[cfg(test)]
mod tests {
    use super::{
        AttributeId, DirectWriter, EncryptedMutations, EncryptedTransaction, FsverityMetadata,
        HandleOptions, LastObjectId, LastObjectIdInfo, LockKey, LockState,
        MAX_EXACT_LOW_32_BIT_ID_ATTEMPTS, MAX_FAST_LOW_32_BIT_ID_ATTEMPTS,
        MAX_STORE_INFO_SERIALIZED_SIZE, Mutation, NewChildStoreOptions, OBJECT_ID_HI_MASK,
        ObjectEncryptionOptions, ObjectStore, ObjectStoreMutation, ObjectStoreTrait,
        PagedFlushTrigger, PagedWriteKind, ProjectId, RootDigest, SMALL_WRITE_THRESHOLD_BYTES,
        StoreInfo, StoreOptions, VOLUME_DATA_KEY_ID,
    };
    use crate::drop_event::DropEvent;
    use crate::errors::FxfsError;
    use crate::filesystem::{
        FlushReason, ForceMajor, FxFilesystem, FxFilesystemBuilder, MAX_IN_FLIGHT_TRANSACTIONS,
        OpenFxFilesystem, SyncOptions,
    };
    use crate::fsck::{FsckOptions, fsck, fsck_volume, fsck_volume_with_options};
    use crate::hooks::{Hooks, HooksHandle};
    use crate::lsm_tree::types::{
        BoxedLayerIterator, Existence, ItemRef, Layer, LayerIterator, MaybeContainsKey,
    };
    use crate::lsm_tree::{Query, open_layers};
    use crate::object_handle::{
        INVALID_OBJECT_ID, LayerObject, ObjectHandle, WriteBytes, WriteObjectHandle,
    };
    use crate::object_store::directory::{Directory, replace_child};
    use crate::object_store::journal::super_block::SuperBlockInstance;
    use crate::object_store::journal::{JournalCheckpoint, JournalOptions};
    use crate::object_store::object_record::{
        AttributeKey, BytesAndNodes, DirTypeV54, EncryptionKeyV56, EncryptionKeysV56,
        ObjectAttributes, ObjectAttributesV49, ObjectDescriptor, ObjectItem, ObjectItemV56,
        ObjectKey, ObjectKeyData, ObjectKeyDataV54, ObjectKeyV54, ObjectKind, ObjectKindV54,
        ObjectKindV62, ObjectValue, ObjectValueV56, ObjectValueV65, ObjectValueV66, ObjectValueV68,
        ObjectValueV69, PosixAttributes, PosixOwner, Timestamp,
    };
    use crate::object_store::store_object_handle::{
        MAX_INLINE_XATTR_SIZE, SetExtendedAttributeMode,
    };
    use crate::object_store::transaction::{
        MutationV56, ObjectStoreMutationV56, Options, lock_keys,
    };
    use crate::object_store::volume::root_volume;
    use crate::serialized_types::{
        DEFAULT_MAX_SERIALIZED_RECORD_SIZE, Version, Versioned, VersionedLatest,
    };
    use crate::testing;
    use assert_matches::assert_matches;
    use async_trait::async_trait;
    use fuchsia_async as fasync;
    use fuchsia_inspect::Inspector;
    use fuchsia_inspect::reader::{Property, read as read_inspect};
    use fuchsia_sync::Mutex;
    use futures::channel::oneshot;
    use futures::{FutureExt, join};
    use fxfs_crypto::ff1::Ff1;
    use fxfs_crypto::{
        Crypt, EncryptionKey, FXFS_KEY_SIZE, FXFS_WRAPPED_KEY_SIZE, FxfsKey, JournalCipher,
        JournalXtsCipher, KeyPurpose, ObjectType, StreamCipher, UnwrappedKey, WrappedKey,
        WrappedKeyBytes, WrappingKeyId,
    };
    use fxfs_insecure_crypto::new_insecure_crypt;
    use std::num::NonZero;
    use std::ops::Bound;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU64, AtomicUsize, Ordering};
    use std::time::Duration;
    use storage_device::DeviceHolder;
    use storage_device::fake_device::FakeDevice;
    use test_case::test_case;
    use zx_status as zx;

    const TEST_DEVICE_BLOCK_SIZE: u32 = 512;

    async fn test_filesystem_with_hooks(hooks: Arc<HooksHandle>) -> OpenFxFilesystem {
        let device = DeviceHolder::new(FakeDevice::new(8192, TEST_DEVICE_BLOCK_SIZE));
        FxFilesystemBuilder::new().hooks(hooks).format(device).await.expect("format failed")
    }

    async fn test_filesystem() -> OpenFxFilesystem {
        test_filesystem_with_hooks(Default::default()).await
    }

    #[fuchsia::test]
    async fn test_verified_file_with_verified_attribute() {
        let fs: OpenFxFilesystem = test_filesystem().await;
        let mut transaction = fs
            .root_store()
            .new_transaction(lock_keys![], Options::default())
            .await
            .expect("new_transaction failed");
        let store = fs.root_store();
        let object = Arc::new(
            ObjectStore::create_object(&store, &mut transaction, HandleOptions::default(), None)
                .await
                .expect("create_object failed"),
        );

        transaction.add(
            store.store_object_id(),
            Mutation::replace_or_insert_object(
                ObjectKey::attribute(
                    object.object_id(),
                    AttributeId::DATA,
                    AttributeKey::Attribute,
                ),
                ObjectValue::verified_attribute(
                    0,
                    FsverityMetadata::Internal(RootDigest::Sha256([0; 32]), vec![]),
                ),
            ),
        );

        transaction.add(
            store.store_object_id(),
            Mutation::replace_or_insert_object(
                ObjectKey::attribute(
                    object.object_id(),
                    AttributeId::FSVERITY_MERKLE,
                    AttributeKey::Attribute,
                ),
                ObjectValue::attribute(0, false),
            ),
        );

        transaction.commit().await.unwrap();

        let handle = ObjectStore::open_object(&store, object.object_id(), HandleOptions::default())
            .await
            .expect("open_object failed");

        assert!(handle.is_verified_file());

        fs.close().await.expect("Close failed");
    }

    #[fuchsia::test]
    async fn test_verified_file_without_verified_attribute() {
        let fs: OpenFxFilesystem = test_filesystem().await;
        let mut transaction = fs
            .root_store()
            .new_transaction(lock_keys![], Options::default())
            .await
            .expect("new_transaction failed");
        let store = fs.root_store();
        let object = Arc::new(
            ObjectStore::create_object(&store, &mut transaction, HandleOptions::default(), None)
                .await
                .expect("create_object failed"),
        );

        transaction.commit().await.unwrap();

        let handle = ObjectStore::open_object(&store, object.object_id(), HandleOptions::default())
            .await
            .expect("open_object failed");

        assert!(!handle.is_verified_file());

        fs.close().await.expect("Close failed");
    }

    #[fuchsia::test]
    async fn test_create_and_open_store() {
        let fs = test_filesystem().await;
        let store_id = {
            let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");
            root_volume
                .new_volume(
                    "test",
                    NewChildStoreOptions {
                        options: StoreOptions { crypt: Some(Arc::new(new_insecure_crypt())) },
                        ..Default::default()
                    },
                )
                .await
                .expect("new_volume failed")
                .store_object_id()
        };

        fs.close().await.expect("close failed");
        let device = fs.take_device().await;
        device.reopen(false);
        let fs = FxFilesystem::open(device).await.expect("open failed");

        {
            let store = fs.object_manager().store(store_id).expect("store not found");
            store.unlock(Arc::new(new_insecure_crypt())).await.expect("unlock failed");
        }
        fs.close().await.expect("Close failed");
    }

    #[fuchsia::test]
    async fn test_create_and_open_internal_dir() {
        let fs = test_filesystem().await;
        let dir_id;
        let store_id;
        {
            let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");
            let store = root_volume
                .new_volume(
                    "test",
                    NewChildStoreOptions {
                        options: StoreOptions { crypt: Some(Arc::new(new_insecure_crypt())) },
                        ..Default::default()
                    },
                )
                .await
                .expect("new_volume failed");
            dir_id =
                store.get_or_create_internal_directory_id().await.expect("Create internal dir");
            store_id = store.store_object_id();
        }

        fs.close().await.expect("close failed");
        let device = fs.take_device().await;
        device.reopen(false);
        let fs = FxFilesystem::open(device).await.expect("open failed");

        {
            let store = fs.object_manager().store(store_id).expect("store not found");
            store.unlock(Arc::new(new_insecure_crypt())).await.expect("unlock failed");
            assert_eq!(
                dir_id,
                store.get_or_create_internal_directory_id().await.expect("Retrieving dir")
            );
            let obj = store
                .tree()
                .find_value(&ObjectKey::object(dir_id))
                .await
                .expect("Searching tree for dir")
                .unwrap();
            assert_matches!(obj, ObjectValue::Object { kind: ObjectKind::Directory { .. }, .. });
        }
        fs.close().await.expect("Close failed");
    }

    #[fuchsia::test]
    async fn test_create_and_open_internal_dir_unencrypted() {
        let fs = test_filesystem().await;
        let dir_id;
        let store_id;
        {
            let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");
            let store = root_volume
                .new_volume("test", NewChildStoreOptions::default())
                .await
                .expect("new_volume failed");
            dir_id =
                store.get_or_create_internal_directory_id().await.expect("Create internal dir");
            store_id = store.store_object_id();
        }

        fs.close().await.expect("close failed");
        let device = fs.take_device().await;
        device.reopen(false);
        let fs = FxFilesystem::open(device).await.expect("open failed");

        {
            let store = fs.object_manager().store(store_id).expect("store not found");
            assert_eq!(
                dir_id,
                store.get_or_create_internal_directory_id().await.expect("Retrieving dir")
            );
            let obj = store
                .tree()
                .find_value(&ObjectKey::object(dir_id))
                .await
                .expect("Searching tree for dir")
                .unwrap();
            assert_matches!(obj, ObjectValue::Object { kind: ObjectKind::Directory { .. }, .. });
        }
        fs.close().await.expect("Close failed");
    }

    #[fuchsia::test(threads = 10)]
    async fn test_old_layers_are_purged() {
        let fs = test_filesystem().await;

        let store = fs.root_store();
        let mut transaction = fs
            .root_store()
            .new_transaction(lock_keys![], Options::default())
            .await
            .expect("new_transaction failed");
        let object = Arc::new(
            ObjectStore::create_object(&store, &mut transaction, HandleOptions::default(), None)
                .await
                .expect("create_object failed"),
        );
        transaction.commit().await.expect("commit failed");

        store.flush().await.expect("flush failed");

        let mut buf = object.allocate_buffer(5).await;
        buf.copy_from_slice(b"hello");
        object.write_or_append(Some(0), buf.as_ref()).await.expect("write failed");

        // Getting the layer-set should cause the flush to stall.
        let layer_set = store.tree().layer_set();

        let done = Mutex::new(false);
        let mut object_id = 0;

        join!(
            async {
                store.flush().await.expect("flush failed");
                assert!(*done.lock());
            },
            async {
                // This is a halting problem so all we can do is sleep.
                fasync::Timer::new(Duration::from_secs(1)).await;
                *done.lock() = true;
                object_id = layer_set.layers.last().unwrap().handle().unwrap().object_id();
                std::mem::drop(layer_set);
            }
        );

        if let Err(e) = ObjectStore::open_object(
            &store.parent_store.as_ref().unwrap(),
            object_id,
            HandleOptions::default(),
        )
        .await
        {
            assert!(FxfsError::NotFound.matches(&e));
        } else {
            panic!("open_object succeeded");
        }
    }

    #[fuchsia::test]
    async fn test_tombstone_deletes_data() {
        let fs = test_filesystem().await;
        let root_store = fs.root_store();
        let child_id = {
            let mut transaction = fs
                .root_store()
                .new_transaction(lock_keys![], Options::default())
                .await
                .expect("new_transaction failed");
            let child = ObjectStore::create_object(
                &root_store,
                &mut transaction,
                HandleOptions::default(),
                None,
            )
            .await
            .expect("create_object failed");
            root_store.add_to_graveyard(&mut transaction, child.object_id());
            transaction.commit().await.expect("commit failed");

            // Allocate an extent in the file.
            let mut buffer = child.allocate_buffer(8192).await;
            buffer.fill(0xaa);
            child.write_or_append(Some(0), buffer.as_ref()).await.expect("write failed");

            child.object_id()
        };

        root_store
            .tombstone_object(child_id, Options::default(), None)
            .await
            .expect("tombstone failed");

        // Let fsck check allocations.
        fsck(fs.clone()).await.expect("fsck failed");
    }

    #[fuchsia::test]
    async fn test_tombstone_purges_keys() {
        let fs = test_filesystem().await;
        let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");
        let store = root_volume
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
            .expect("new_volume failed");
        let mut transaction = fs
            .root_store()
            .new_transaction(lock_keys![], Options::default())
            .await
            .expect("new_transaction failed");
        let child =
            ObjectStore::create_object(&store, &mut transaction, HandleOptions::default(), None)
                .await
                .expect("create_object failed");
        store.add_to_graveyard(&mut transaction, child.object_id());
        transaction.commit().await.expect("commit failed");
        assert!(store.key_manager.get(child.object_id()).await.unwrap().is_some());
        store
            .tombstone_object(child.object_id(), Options::default(), None)
            .await
            .expect("tombstone_object failed");
        assert!(store.key_manager.get(child.object_id()).await.unwrap().is_none());
        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_layer_keys_not_stored_in_key_manager() {
        let fs = test_filesystem().await;
        let root_store = fs.root_store();
        let crypt = Arc::new(new_insecure_crypt());

        let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");
        let store = root_volume
            .new_volume(
                "test",
                NewChildStoreOptions {
                    options: StoreOptions { crypt: Some(crypt.clone()), ..StoreOptions::default() },
                    ..NewChildStoreOptions::default()
                },
            )
            .await
            .expect("new_volume failed");
        let mut transaction = store
            .new_transaction(lock_keys![], Options::default())
            .await
            .expect("new_transaction failed");
        let child =
            ObjectStore::create_object(&store, &mut transaction, HandleOptions::default(), None)
                .await
                .expect("create_object failed");
        let child_id = child.object_id();
        transaction.commit().await.expect("commit failed");
        store.flush().await.expect("flush failed");

        let layer_oid = store.tree().immutable_layer_set().layers[0].handle().unwrap().object_id();
        assert!(root_store.key_manager().get(layer_oid).await.unwrap().is_none());

        // Clearing root_store caches must not disrupt reading from the encrypted child store.
        root_store.clear_caches();
        store.tree().clear_cache();
        assert!(store.tree().find(&ObjectKey::object(child_id)).await.unwrap().is_some());

        // Locking and unlocking re-opens encrypted layers without inserting into KeyManager.
        store.lock().await.expect("lock failed");
        store.unlock(crypt).await.expect("unlock failed");
        assert!(root_store.key_manager().get(layer_oid).await.unwrap().is_none());
        assert!(store.tree().find(&ObjectKey::object(child_id)).await.unwrap().is_some());

        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_major_compaction_discards_unnecessary_records() {
        let fs = test_filesystem().await;
        let root_store = fs.root_store();
        let child_id = {
            let mut transaction = fs
                .root_store()
                .new_transaction(lock_keys![], Options::default())
                .await
                .expect("new_transaction failed");
            let child = ObjectStore::create_object(
                &root_store,
                &mut transaction,
                HandleOptions::default(),
                None,
            )
            .await
            .expect("create_object failed");
            root_store.add_to_graveyard(&mut transaction, child.object_id());
            transaction.commit().await.expect("commit failed");

            // Allocate an extent in the file.
            let mut buffer = child.allocate_buffer(8192).await;
            buffer.fill(0xaa);
            child.write_or_append(Some(0), buffer.as_ref()).await.expect("write failed");

            child.object_id()
        };

        root_store
            .tombstone_object(child_id, Options::default(), None)
            .await
            .expect("tombstone failed");
        {
            let layers = root_store.tree.layer_set();
            let mut merger = layers.merger();
            let iter = merger
                .query(Query::FullRange(&ObjectKey::object(child_id)))
                .await
                .expect("seek failed");
            // Find at least one object still in the tree.
            match iter.get() {
                Some(ItemRef { key: ObjectKey { object_id, .. }, .. })
                    if *object_id == child_id => {}
                _ => panic!("Objects should still be in the tree."),
            }
        }
        root_store.flush().await.expect("flush failed");

        // There should be no records for the object.
        let layers = root_store.tree.layer_set();
        let mut merger = layers.merger();
        let iter = merger
            .query(Query::FullRange(&ObjectKey::object(child_id)))
            .await
            .expect("seek failed");
        match iter.get() {
            None => {}
            Some(ItemRef { key: ObjectKey { object_id, .. }, .. }) => {
                assert_ne!(*object_id, child_id)
            }
        }
    }

    #[fuchsia::test]
    async fn test_overlapping_extents_in_different_layers() {
        let fs = test_filesystem().await;
        let store = fs.root_store();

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
        let root_directory =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open failed");
        let object = root_directory
            .create_child_file(&mut transaction, "test")
            .await
            .expect("create_child_file failed");
        transaction.commit().await.expect("commit failed");

        let buf = object.allocate_buffer(16384).await;
        object.write_or_append(Some(0), buf.as_ref()).await.expect("write failed");

        store.flush().await.expect("flush failed");

        object.write_or_append(Some(0), buf.subslice(0..4096)).await.expect("write failed");

        // At this point, we should have an extent for 0..16384 in a layer that has been flushed,
        // and an extent for 0..4096 that partially overwrites it.  Writing to 0..16384 should
        // overwrite both of those extents.
        object.write_or_append(Some(0), buf.as_ref()).await.expect("write failed");

        fsck(fs.clone()).await.expect("fsck failed");
    }

    #[fuchsia::test(threads = 10)]
    async fn test_encrypted_mutations() {
        async fn one_iteration(
            fs: OpenFxFilesystem,
            crypt: Arc<dyn Crypt>,
            iteration: u64,
        ) -> OpenFxFilesystem {
            async fn reopen(fs: OpenFxFilesystem) -> OpenFxFilesystem {
                fs.close().await.expect("Close failed");
                let device = fs.take_device().await;
                device.reopen(false);
                FxFilesystem::open(device).await.expect("FS open failed")
            }

            let fs = reopen(fs).await;

            let (store_object_id, object_id) = {
                let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");
                let store = root_volume
                    .volume(
                        "test",
                        StoreOptions { crypt: Some(crypt.clone()), ..StoreOptions::default() },
                    )
                    .await
                    .expect("volume failed");

                let mut transaction = fs
                    .root_store()
                    .new_transaction(
                        lock_keys![LockKey::object(
                            store.store_object_id(),
                            store.root_directory_object_id(),
                        )],
                        Options::default(),
                    )
                    .await
                    .expect("new_transaction failed");
                let root_directory = Directory::open(&store, store.root_directory_object_id())
                    .await
                    .expect("open failed");
                let object = root_directory
                    .create_child_file(&mut transaction, &format!("test {}", iteration))
                    .await
                    .expect("create_child_file failed");
                transaction.commit().await.expect("commit failed");

                let mut buf = object.allocate_buffer(1000).await;
                for (i, byte) in buf.as_mut_ptr_slice().iter_as_mut::<u8>().enumerate() {
                    byte.write(i as u8);
                }
                object.write_or_append(Some(0), buf.as_ref()).await.expect("write failed");

                (store.store_object_id(), object.object_id())
            };

            let fs = reopen(fs).await;

            let check_object = |fs: Arc<FxFilesystem>| {
                let crypt = crypt.clone();
                async move {
                    let root_volume = root_volume(fs).await.expect("root_volume failed");
                    let volume = root_volume
                        .volume(
                            "test",
                            StoreOptions { crypt: Some(crypt), ..StoreOptions::default() },
                        )
                        .await
                        .expect("volume failed");

                    let object =
                        ObjectStore::open_object(&volume, object_id, HandleOptions::default())
                            .await
                            .expect("open_object failed");
                    let buf = object.read_bytes(0..1000).await.expect("read failed");
                    assert_eq!(buf.len(), 1000);
                    for (i, &byte) in buf.iter().enumerate() {
                        assert_eq!(byte, i as u8);
                    }
                }
            };

            check_object(fs.clone()).await;

            let fs = reopen(fs).await;

            // At this point the "test" volume is locked.  Before checking the object, flush the
            // filesystem.  This should leave a file with encrypted mutations.
            fs.object_manager()
                .flush(FlushReason::Journal(ForceMajor::False))
                .await
                .expect("flush failed");

            assert_ne!(
                fs.object_manager()
                    .store(store_object_id)
                    .unwrap()
                    .load_store_info()
                    .await
                    .expect("load_store_info failed")
                    .encrypted_mutations_object_id,
                INVALID_OBJECT_ID
            );

            check_object(fs.clone()).await;

            // Checking the object should have triggered a flush and so now there should be no
            // encrypted mutations object.
            assert_eq!(
                fs.object_manager()
                    .store(store_object_id)
                    .unwrap()
                    .load_store_info()
                    .await
                    .expect("load_store_info failed")
                    .encrypted_mutations_object_id,
                INVALID_OBJECT_ID
            );

            let fs = reopen(fs).await;

            fsck(fs.clone()).await.expect("fsck failed");

            let fs = reopen(fs).await;

            check_object(fs.clone()).await;

            fs
        }

        let mut fs = test_filesystem().await;
        let crypt = Arc::new(new_insecure_crypt());

        {
            let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");
            let _store = root_volume
                .new_volume(
                    "test",
                    NewChildStoreOptions {
                        options: StoreOptions {
                            crypt: Some(crypt.clone()),
                            ..StoreOptions::default()
                        },
                        ..Default::default()
                    },
                )
                .await
                .expect("new_volume failed");
        }

        // Run a few iterations so that we test changes with the stream cipher offset.
        for i in 0..5 {
            fs = one_iteration(fs, crypt.clone(), i).await;
        }
    }

    #[test_case(true; "with a flush")]
    #[test_case(false; "without a flush")]
    #[fuchsia::test(threads = 10)]
    async fn test_object_id_cipher_roll(with_flush: bool) {
        let fs = test_filesystem().await;
        let crypt = Arc::new(new_insecure_crypt());

        let expected_key = {
            let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");
            let store = root_volume
                .new_volume(
                    "test",
                    NewChildStoreOptions {
                        options: StoreOptions {
                            crypt: Some(crypt.clone()),
                            ..StoreOptions::default()
                        },
                        ..Default::default()
                    },
                )
                .await
                .expect("new_volume failed");

            // Create some files so that our in-memory copy of StoreInfo has changes (the object
            // count) pending a flush.
            let root_dir_id = store.root_directory_object_id();
            let root_dir =
                Arc::new(Directory::open(&store, root_dir_id).await.expect("open failed"));
            let mut transaction = store
                .new_transaction(
                    lock_keys![LockKey::object(store.store_object_id(), root_dir_id)],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            for i in 0..10 {
                root_dir.create_child_file(&mut transaction, &format!("file {i}")).await.unwrap();
            }
            transaction.commit().await.expect("commit failed");

            let orig_store_info = store.store_info().unwrap();

            // Hack the last object ID to force a roll of the object ID cipher.
            {
                let mut last_object_id = store.last_object_id.lock();
                match &mut *last_object_id {
                    LastObjectId::Encrypted { id, .. } => {
                        assert_eq!(*id & OBJECT_ID_HI_MASK, 0);
                        *id |= 0xffffffff;
                    }
                    _ => unreachable!(),
                }
            }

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
            let root_directory = Directory::open(&store, store.root_directory_object_id())
                .await
                .expect("open failed");
            let object = root_directory
                .create_child_file(&mut transaction, "test")
                .await
                .expect("create_child_file failed");
            transaction.commit().await.expect("commit failed");

            assert_eq!(object.object_id() & OBJECT_ID_HI_MASK, 1u64 << 32);

            // Check that the key has been changed.
            let key = match (
                store.store_info().unwrap().last_object_id,
                orig_store_info.last_object_id,
            ) {
                (
                    LastObjectIdInfo::Encrypted { key, id },
                    LastObjectIdInfo::Encrypted { key: orig_key, .. },
                ) => {
                    assert_ne!(key, orig_key);
                    assert_eq!(id, 1u64 << 32);
                    key
                }
                _ => unreachable!(),
            };

            if with_flush {
                fs.journal().force_compact().await.unwrap();
            }

            let last_object_id = store.last_object_id.lock();
            assert_eq!(last_object_id.id(), Some(1u64 << 32));
            key
        };

        fs.close().await.expect("Close failed");
        let device = fs.take_device().await;
        device.reopen(false);
        let fs = FxFilesystem::open(device).await.expect("open failed");
        let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");
        let store = root_volume
            .volume("test", StoreOptions { crypt: Some(crypt.clone()), ..StoreOptions::default() })
            .await
            .expect("volume failed");

        assert_matches!(store.store_info().unwrap().last_object_id, LastObjectIdInfo::Encrypted { key, .. } if key == expected_key);
        assert_eq!(store.last_object_id.lock().id(), Some(1u64 << 32));

        fsck(fs.clone()).await.expect("fsck failed");
        fsck_volume(&fs, store.store_object_id(), None).await.expect("fsck_volume failed");
    }

    #[fuchsia::test]
    async fn test_object_id_cipher_roll_no_space() {
        let fs = test_filesystem().await;
        let crypt = Arc::new(new_insecure_crypt());

        {
            let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");
            let store = root_volume
                .new_volume(
                    "test",
                    NewChildStoreOptions {
                        options: StoreOptions {
                            crypt: Some(crypt.clone()),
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

            // Force the next object ID allocation to roll the object ID cipher.
            match &mut *store.last_object_id.lock() {
                LastObjectId::Encrypted { id, .. } => {
                    *id |= 0xffffffff;
                }
                _ => unreachable!(),
            }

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

            // Reserve all remaining free space in the allocator so that rolling the object ID
            // cipher fails with NoSpace rather than borrowing metadata space.
            let reservation = fs.allocator().reserve_with(None, |limit| limit);
            let err = root_directory
                .create_child_file(&mut transaction, "test")
                .await
                .err()
                .expect("create_child_file should fail with NoSpace");
            assert!(FxfsError::NoSpace.matches(&err), "unexpected error: {err:?}");

            std::mem::drop(reservation);

            let object = root_directory
                .create_child_file(&mut transaction, "test")
                .await
                .expect("create_child_file failed");
            transaction.commit().await.expect("commit failed");

            assert_eq!(object.object_id() & OBJECT_ID_HI_MASK, 1u64 << 32);
        }

        fsck(fs.clone()).await.expect("fsck failed");
        fs.close().await.expect("Close failed");
    }

    #[fuchsia::test]
    async fn test_object_id_cipher_roll_checks_journal_space() {
        let reclaim_size = 32768;
        let device = DeviceHolder::new(FakeDevice::new(8192, TEST_DEVICE_BLOCK_SIZE));
        let (mut hooks, fs_hooks) = Hooks::new();
        let fs = FxFilesystemBuilder::new()
            .hooks(fs_hooks)
            .journal_options(JournalOptions { reclaim_size, ..Default::default() })
            .format(device)
            .await
            .expect("format failed");

        {
            let crypt = Arc::new(new_insecure_crypt());
            let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");
            let store = root_volume
                .new_volume(
                    "test",
                    NewChildStoreOptions {
                        options: StoreOptions { crypt: Some(crypt), ..StoreOptions::default() },
                        ..Default::default()
                    },
                )
                .await
                .expect("new_volume failed");
            let root_directory = Directory::open(&store, store.root_directory_object_id())
                .await
                .expect("open failed");

            let write_xattrs = || async {
                for _ in 0..4 {
                    let mut t = store
                        .new_transaction(
                            lock_keys![LockKey::object(store.store_object_id(), 1000)],
                            Options::default(),
                        )
                        .await
                        .expect("new_transaction failed");
                    for i in 0..18 {
                        t.add(
                            store.store_object_id(),
                            Mutation::replace_or_insert_object(
                                ObjectKey::extended_attribute(
                                    1000,
                                    format!("attr_{i}").into_bytes(),
                                ),
                                ObjectValue::inline_extended_attribute(vec![0u8; 1024]),
                            ),
                        );
                    }
                    t.commit().await.expect("commit failed");
                }
            };

            // Warm up the store and journal so initial borrowed metadata space is paid down.
            write_xattrs().await;
            fs.journal().force_compact().await.expect("force_compact failed");
            fs.journal().force_compact().await.expect("force_compact failed");
            fs.journal().pause_compactions().await;

            // Start the outer transaction before the journal fills up.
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

            // Fill the journal past `2 * reclaim_size` while compactions are paused so that space
            // is tied up in the metadata reservation for uncompacted journal mutations.
            write_xattrs().await;

            let journal_clone = fs.journal().clone();
            hooks.set_waiting_for_journal_space(move || {
                journal_clone.resume_compactions();
            });

            // Reserve all remaining free space in the allocator so that rolling the object ID
            // cipher can only succeed if the nested transaction waits for journal compaction to
            // reclaim space.
            let _reservation = fs.allocator().reserve_with(None, |limit| limit);

            // Force the next object ID allocation to roll the object ID cipher.
            match &mut *store.last_object_id.lock() {
                LastObjectId::Encrypted { id, .. } => *id |= 0xffffffff,
                _ => unreachable!(),
            }

            let object = root_directory
                .create_child_file(&mut transaction, "test")
                .await
                .expect("create_child_file failed");
            transaction.commit().await.expect("commit failed");

            assert_eq!(object.object_id() & OBJECT_ID_HI_MASK, 1u64 << 32);
        }

        fsck(fs.clone()).await.expect("fsck failed");
        fs.close().await.expect("Close failed");
    }

    #[test_case(false; "cipher_roll")]
    #[test_case(true; "low_32_bit")]
    #[fuchsia::test]
    async fn test_get_next_object_id_with_max_in_flight_transactions(low_32_bit_object_ids: bool) {
        let fs = test_filesystem().await;
        let crypt = Arc::new(new_insecure_crypt());

        let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");
        let store = root_volume
            .new_volume(
                "test",
                NewChildStoreOptions {
                    options: StoreOptions { crypt: Some(crypt), ..StoreOptions::default() },
                    low_32_bit_object_ids,
                    ..Default::default()
                },
            )
            .await
            .expect("new_volume failed");

        if !low_32_bit_object_ids {
            // Force the next object ID allocation to roll the object ID cipher.
            match &mut *store.last_object_id.lock() {
                LastObjectId::Encrypted { id, .. } => *id |= 0xffffffff,
                _ => unreachable!(),
            }
        }

        let mut transactions = Vec::new();
        for _ in 0..MAX_IN_FLIGHT_TRANSACTIONS {
            transactions.push(
                store
                    .new_transaction(lock_keys![], Options::default())
                    .await
                    .expect("new_transaction failed"),
            );
        }

        ObjectStore::create_object(
            &store,
            transactions.last_mut().unwrap(),
            HandleOptions::default(),
            None,
        )
        .await
        .expect("create_object failed");

        for transaction in transactions {
            transaction.commit().await.expect("commit failed");
        }

        fs.close().await.expect("Close failed");
    }

    #[fuchsia::test(threads = 2)]
    async fn test_race_object_id_cipher_roll_and_flush() {
        let fs = test_filesystem().await;
        let crypt = Arc::new(new_insecure_crypt());

        let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");
        let store = root_volume
            .new_volume(
                "test",
                NewChildStoreOptions {
                    options: StoreOptions { crypt: Some(crypt.clone()), ..StoreOptions::default() },
                    ..Default::default()
                },
            )
            .await
            .expect("new_volume failed");

        assert!(matches!(&*store.last_object_id.lock(), LastObjectId::Encrypted { .. }));

        // Create some files so that our in-memory copy of StoreInfo has changes (the object
        // count) pending a flush.
        let root_dir_id = store.root_directory_object_id();
        let root_dir = Arc::new(Directory::open(&store, root_dir_id).await.expect("open failed"));

        let _executor_tasks = testing::force_executor_threads_to_run(2).await;

        for j in 0..100 {
            let mut transaction = store
                .new_transaction(
                    lock_keys![LockKey::object(store.store_object_id(), root_dir_id)],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            root_dir.create_child_file(&mut transaction, &format!("file {j}")).await.unwrap();
            transaction.commit().await.expect("commit failed");

            let task = {
                let fs = fs.clone();
                fasync::Task::spawn(async move {
                    fs.journal().force_compact().await.unwrap();
                })
            };

            // Hack the last object ID to force a roll of the object ID cipher.
            {
                let mut last_object_id = store.last_object_id.lock();
                let LastObjectId::Encrypted { id, .. } = &mut *last_object_id else {
                    unreachable!()
                };
                assert_eq!(*id >> 32, j);
                *id |= 0xffffffff;
            }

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
            let root_directory = Directory::open(&store, store.root_directory_object_id())
                .await
                .expect("open failed");
            root_directory
                .create_child_file(&mut transaction, "test {j}")
                .await
                .expect("create_child_file failed");
            transaction.commit().await.expect("commit failed");

            task.await;

            // Check that the key has been changed.
            let new_store_info = store.load_store_info().await.unwrap();

            let LastObjectIdInfo::Encrypted { id, key } = new_store_info.last_object_id else {
                unreachable!()
            };
            assert_eq!(id >> 32, j + 1);
            let LastObjectIdInfo::Encrypted { key: in_memory_key, .. } =
                store.store_info().unwrap().last_object_id
            else {
                unreachable!()
            };
            assert_eq!(key, in_memory_key);
        }

        fs.close().await.expect("Close failed");
    }

    #[fuchsia::test]
    async fn test_object_id_no_roll_for_unencrypted_store() {
        let fs = test_filesystem().await;

        {
            let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");
            let store = root_volume
                .new_volume("test", NewChildStoreOptions::default())
                .await
                .expect("new_volume failed");

            // Hack the last object ID.
            {
                let mut last_object_id = store.last_object_id.lock();
                match &mut *last_object_id {
                    LastObjectId::Unencrypted { id } => {
                        assert_eq!(*id & OBJECT_ID_HI_MASK, 0);
                        *id |= 0xffffffff;
                    }
                    _ => unreachable!(),
                }
            }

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
            let root_directory = Directory::open(&store, store.root_directory_object_id())
                .await
                .expect("open failed");
            let object = root_directory
                .create_child_file(&mut transaction, "test")
                .await
                .expect("create_child_file failed");
            transaction.commit().await.expect("commit failed");

            assert_eq!(object.object_id(), 0x1_0000_0000);

            // Check that there is still no key.
            assert_matches!(
                store.store_info().unwrap().last_object_id,
                LastObjectIdInfo::Unencrypted { .. }
            );

            assert_eq!(store.last_object_id.lock().id(), Some(0x1_0000_0000));
        };

        fs.close().await.expect("Close failed");
        let device = fs.take_device().await;
        device.reopen(false);
        let fs = FxFilesystem::open(device).await.expect("open failed");
        let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");
        let store =
            root_volume.volume("test", StoreOptions::default()).await.expect("volume failed");

        assert_eq!(store.last_object_id.lock().id(), Some(0x1_0000_0000));
    }

    #[fuchsia::test]
    fn test_object_id_is_not_invalid_object_id() {
        let key = [0; FXFS_KEY_SIZE];
        // 1106634048 results in INVALID_OBJECT_ID with this key.
        let mut last_object_id =
            LastObjectId::Encrypted { id: 1106634047, cipher: Box::new(Ff1::new(&key)) };
        assert!(last_object_id.try_get_next().is_some());
        assert!(last_object_id.try_get_next().is_some());
    }

    #[fuchsia::test]
    async fn test_last_object_id_is_correct_after_unlock() {
        let fs = test_filesystem().await;
        let crypt = Arc::new(new_insecure_crypt());

        let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");
        let store = root_volume
            .new_volume(
                "test",
                NewChildStoreOptions {
                    options: StoreOptions { crypt: Some(crypt.clone()), ..StoreOptions::default() },
                    ..Default::default()
                },
            )
            .await
            .expect("new_volume failed");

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
        let root_directory =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open failed");
        root_directory
            .create_child_file(&mut transaction, "test")
            .await
            .expect("create_child_file failed");
        transaction.commit().await.expect("commit failed");

        // Compact so that StoreInfo is written.
        fs.journal().force_compact().await.unwrap();

        let last_object_id = store.last_object_id.lock().id();

        store.lock().await.unwrap();
        store.unlock(crypt.clone()).await.unwrap();

        assert_eq!(store.last_object_id.lock().id(), last_object_id);
    }

    #[fuchsia::test(threads = 20)]
    async fn test_race_when_rolling_last_object_id_cipher() {
        // NOTE: This test is trying to test a race, so if it fails, it might be flaky.

        const NUM_THREADS: usize = 20;

        let fs = test_filesystem().await;
        let crypt = Arc::new(new_insecure_crypt());

        let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");
        let store = root_volume
            .new_volume(
                "test",
                NewChildStoreOptions {
                    options: StoreOptions { crypt: Some(crypt.clone()), ..StoreOptions::default() },
                    ..Default::default()
                },
            )
            .await
            .expect("new_volume failed");

        let store_id = store.store_object_id();
        let root_dir_id = store.root_directory_object_id();

        let root_directory =
            Arc::new(Directory::open(&store, root_dir_id).await.expect("open failed"));

        // Create directories.
        let mut directories = Vec::new();
        for _ in 0..NUM_THREADS {
            let mut transaction = fs
                .root_store()
                .new_transaction(
                    lock_keys![LockKey::object(store_id, root_dir_id,)],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            directories.push(
                root_directory
                    .create_child_dir(&mut transaction, "test")
                    .await
                    .expect("create_child_file failed"),
            );
            transaction.commit().await.expect("commit failed");
        }

        // Hack the last object ID so that the next ID will require a roll.
        match &mut *store.last_object_id.lock() {
            LastObjectId::Encrypted { id, .. } => *id |= 0xffff_ffff,
            _ => unreachable!(),
        }

        let scope = fasync::Scope::new();

        let _executor_tasks = testing::force_executor_threads_to_run(NUM_THREADS).await;

        for dir in directories {
            let fs = fs.clone();
            scope.spawn(async move {
                let mut transaction = fs
                    .root_store()
                    .new_transaction(
                        lock_keys![LockKey::object(store_id, dir.object_id(),)],
                        Options::default(),
                    )
                    .await
                    .expect("new_transaction failed");
                dir.create_child_file(&mut transaction, "test")
                    .await
                    .expect("create_child_file failed");
                transaction.commit().await.expect("commit failed");
            });
        }

        scope.on_no_tasks().await;

        assert_eq!(store.last_object_id.lock().id(), Some(0x1_0000_0000 + NUM_THREADS as u64 - 1));
    }

    #[fuchsia::test(threads = 10)]
    async fn test_lock_store() {
        let fs = test_filesystem().await;
        let crypt = Arc::new(new_insecure_crypt());

        let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");
        let store = root_volume
            .new_volume(
                "test",
                NewChildStoreOptions {
                    options: StoreOptions { crypt: Some(crypt.clone()), ..StoreOptions::default() },
                    ..NewChildStoreOptions::default()
                },
            )
            .await
            .expect("new_volume failed");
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
        let root_directory =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open failed");
        root_directory
            .create_child_file(&mut transaction, "test")
            .await
            .expect("create_child_file failed");
        transaction.commit().await.expect("commit failed");
        store.lock().await.expect("lock failed");

        store.unlock(crypt).await.expect("unlock failed");
        root_directory.lookup("test").await.expect("lookup failed").expect("not found");
    }

    #[fuchsia::test(threads = 10)]
    async fn test_unlock_read_only() {
        let fs = test_filesystem().await;
        let crypt = Arc::new(new_insecure_crypt());

        let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");
        let store = root_volume
            .new_volume(
                "test",
                NewChildStoreOptions {
                    options: StoreOptions { crypt: Some(crypt.clone()), ..StoreOptions::default() },
                    ..NewChildStoreOptions::default()
                },
            )
            .await
            .expect("new_volume failed");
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
        let root_directory =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open failed");
        root_directory
            .create_child_file(&mut transaction, "test")
            .await
            .expect("create_child_file failed");
        transaction.commit().await.expect("commit failed");
        store.lock().await.expect("lock failed");

        store.unlock_read_only(crypt.clone()).await.expect("unlock failed");
        root_directory.lookup("test").await.expect("lookup failed").expect("not found");

        // Flushing a read-only unlocked store (e.g. from a background compaction while fsck is
        // running on the volume) should behave as if the store were still locked and succeed so the
        // rest of the filesystem can continue operating normally.
        assert_eq!(store.store_info().unwrap().encrypted_mutations_object_id, INVALID_OBJECT_ID);
        store.flush().await.expect("flush failed");
        assert_ne!(store.store_info().unwrap().encrypted_mutations_object_id, INVALID_OBJECT_ID);
        store.lock_read_only();
        store.unlock_read_only(crypt).await.expect("unlock failed");
        root_directory.lookup("test").await.expect("lookup failed").expect("not found");
    }

    #[fuchsia::test]
    async fn test_mutations_cipher_dropped_on_lock() {
        let fs = test_filesystem().await;
        let crypt = Arc::new(new_insecure_crypt());

        let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");
        let store = root_volume
            .new_volume(
                "test",
                NewChildStoreOptions {
                    options: StoreOptions { crypt: Some(crypt.clone()), ..StoreOptions::default() },
                    ..NewChildStoreOptions::default()
                },
            )
            .await
            .expect("new_volume failed");

        // When created/unlocked, mutations_cipher is present in LockState::Unlocked
        // and last_object_id is Encrypted.
        assert_matches!(*store.lock_state.lock(), LockState::Unlocked { .. });
        assert!(matches!(&*store.last_object_id.lock(), LastObjectId::Encrypted { .. }));

        // When locked, LockState transitions to Locked, dropping mutations_cipher,
        // and last_object_id is reset to Pending.
        store.lock().await.expect("lock failed");
        assert_matches!(*store.lock_state.lock(), LockState::Locked);
        assert!(matches!(&*store.last_object_id.lock(), LastObjectId::Pending));

        // When unlocked again, mutations_cipher is re-created in LockState::Unlocked
        // and last_object_id is restored to Encrypted.
        store.unlock(crypt).await.expect("unlock failed");
        assert_matches!(*store.lock_state.lock(), LockState::Unlocked { .. });
        assert!(matches!(&*store.last_object_id.lock(), LastObjectId::Encrypted { .. }));
    }

    #[fuchsia::test(threads = 10)]
    async fn test_key_rolled_when_unlocked() {
        let fs = test_filesystem().await;
        let crypt = Arc::new(new_insecure_crypt());

        let object_id;
        {
            let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");
            let store = root_volume
                .new_volume(
                    "test",
                    NewChildStoreOptions {
                        options: StoreOptions {
                            crypt: Some(crypt.clone()),
                            ..StoreOptions::default()
                        },
                        ..Default::default()
                    },
                )
                .await
                .expect("new_volume failed");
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
            let root_directory = Directory::open(&store, store.root_directory_object_id())
                .await
                .expect("open failed");
            object_id = root_directory
                .create_child_file(&mut transaction, "test")
                .await
                .expect("create_child_file failed")
                .object_id();
            transaction.commit().await.expect("commit failed");
        }

        fs.close().await.expect("Close failed");
        let mut device = fs.take_device().await;

        // Repeatedly remount so that we can be sure that we can remount when there are many
        // mutations keys.
        for _ in 0..100 {
            device.reopen(false);
            let fs = FxFilesystem::open(device).await.expect("open failed");
            {
                let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");
                let store = root_volume
                    .volume(
                        "test",
                        StoreOptions { crypt: Some(crypt.clone()), ..StoreOptions::default() },
                    )
                    .await
                    .expect("open_volume failed");

                // The key should get rolled every time we unlock.
                {
                    let lock_state = store.lock_state.lock();
                    let LockState::Unlocked { mutations_cipher, .. } = &*lock_state else {
                        panic!("Unexpected lock state: {lock_state:?}");
                    };
                    assert!(mutations_cipher.key_is_new());
                }

                // Make sure there's an encrypted mutation.
                let handle = ObjectStore::open_object(&store, object_id, HandleOptions::default())
                    .await
                    .expect("open_object failed");
                let buffer = handle.allocate_buffer(100).await;
                handle
                    .write_or_append(Some(0), buffer.as_ref())
                    .await
                    .expect("write_or_append failed");
            }
            fs.close().await.expect("Close failed");
            device = fs.take_device().await;
        }
    }

    #[test]
    fn test_store_info_max_serialized_size() {
        let info = StoreInfo {
            guid: [0xff; 16],
            last_object_id: LastObjectIdInfo::Encrypted {
                id: 0x1234567812345678,
                key: FxfsKey {
                    wrapping_key_id: 0x1234567812345678u128.to_le_bytes(),
                    key: WrappedKeyBytes::from([0xff; FXFS_WRAPPED_KEY_SIZE]),
                },
            },
            // Worst case, each layer should be 3/4 the size of the layer below it (because of the
            // compaction policy we're using).  If the smallest layer is 8,192 bytes, then 120
            // layers would take up a size that exceeds a 64 bit unsigned integer, so if this fits,
            // any size should fit.
            layers: vec![0x1234567812345678; 120],
            root_directory_object_id: 0x1234567812345678,
            graveyard_directory_object_id: 0x1234567812345678,
            object_count: 0x1234567812345678,
            mutations_key: Some(FxfsKey {
                wrapping_key_id: 0x1234567812345678u128.to_le_bytes(),
                key: WrappedKeyBytes::from([0xff; FXFS_WRAPPED_KEY_SIZE]),
            }),
            mutations_cipher_offset: 0x1234567812345678,
            encrypted_mutations_object_id: 0x1234567812345678,
            internal_directory_object_id: INVALID_OBJECT_ID,
        };
        let mut serialized_info = Vec::new();
        info.serialize_with_version(&mut serialized_info).unwrap();
        assert!(
            serialized_info.len() <= MAX_STORE_INFO_SERIALIZED_SIZE,
            "{}",
            serialized_info.len()
        );
    }

    async fn reopen_after_crypt_failure_inner(read_only: bool) {
        let fs = test_filesystem().await;
        let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");

        let store = {
            let crypt = Arc::new(new_insecure_crypt());
            let store = root_volume
                .new_volume(
                    "vol",
                    NewChildStoreOptions {
                        options: StoreOptions {
                            crypt: Some(crypt.clone()),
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
            let mut transaction = fs
                .root_store()
                .new_transaction(
                    lock_keys![LockKey::object(
                        store.store_object_id(),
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

            crypt.shutdown();
            let mut transaction = fs
                .root_store()
                .new_transaction(
                    lock_keys![LockKey::object(
                        store.store_object_id(),
                        root_directory.object_id()
                    )],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            root_directory
                .create_child_file(&mut transaction, "test2")
                .await
                .map(|_| ())
                .expect_err("create_child_file should fail");
            store.lock().await.expect("lock failed");
            store
        };

        let crypt = Arc::new(new_insecure_crypt());
        if read_only {
            store.unlock_read_only(crypt).await.expect("unlock failed");
        } else {
            store.unlock(crypt).await.expect("unlock failed");
        }
        let root_directory =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open failed");
        root_directory.lookup("test").await.expect("lookup failed").expect("not found");
    }

    #[fuchsia::test(threads = 10)]
    async fn test_reopen_after_crypt_failure() {
        reopen_after_crypt_failure_inner(false).await;
    }

    #[fuchsia::test(threads = 10)]
    async fn test_reopen_read_only_after_crypt_failure() {
        reopen_after_crypt_failure_inner(true).await;
    }

    #[fuchsia::test(threads = 10)]
    #[should_panic(expected = "Insufficient reservation space")]
    #[cfg(debug_assertions)]
    async fn large_transaction_causes_panic_in_debug_builds() {
        let fs = test_filesystem().await;
        let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");
        let store = root_volume
            .new_volume("vol", NewChildStoreOptions::default())
            .await
            .expect("new_volume failed");
        let root_directory =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open failed");
        let mut transaction = fs
            .root_store()
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), root_directory.object_id())],
                Options::default(),
            )
            .await
            .expect("transaction");
        for i in 0..500 {
            root_directory
                .create_symlink(&mut transaction, b"link", &format!("{}", i))
                .await
                .expect("symlink");
        }
        assert_eq!(transaction.commit().await.expect("commit").offset(), 0);
    }

    #[fuchsia::test]
    async fn test_crypt_failure_does_not_fuse_journal() {
        let fs = test_filesystem().await;

        {
            // Create two stores and a record for each store, so the journal will need to flush them
            // both later.
            let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");
            let store1 = root_volume
                .new_volume(
                    "vol1",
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
            let crypt = Arc::new(new_insecure_crypt());
            let store2 = root_volume
                .new_volume(
                    "vol2",
                    NewChildStoreOptions {
                        options: StoreOptions { crypt: Some(crypt.clone()) },
                        ..Default::default()
                    },
                )
                .await
                .expect("new_volume failed");
            for store in [&store1, &store2] {
                let root_directory = Directory::open(store, store.root_directory_object_id())
                    .await
                    .expect("open failed");
                let mut transaction = store
                    .new_transaction(
                        lock_keys![LockKey::object(
                            store.store_object_id(),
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
            }

            // Shut down the crypt instance for store2.
            crypt.shutdown();

            // Compact. This flushes store2 (using cached key) and store1.  This consumes 1 cached
            // key from store2.
            fs.journal().force_compact().await.expect("compact failed");

            // Write to store2 again. This should fail because store2 needs to top up its cached
            // keys, which requires calling the (dead) crypt service.
            let root_directory2 = Directory::open(&store2, store2.root_directory_object_id())
                .await
                .expect("open failed");
            let (child_id, _, _) = root_directory2
                .lookup("test")
                .await
                .expect("lookup failed")
                .expect("test file not found");
            let mut transaction2 = store2
                .new_transaction(
                    lock_keys![
                        LockKey::object(store2.store_object_id(), root_directory2.object_id()),
                        LockKey::object(store2.store_object_id(), child_id),
                    ],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            replace_child(&mut transaction2, None, (&root_directory2, "test"))
                .await
                .expect("replace_child failed");
            assert!(transaction2.commit().await.is_err());

            // Write to store1 should still succeed (its crypt is not dead).
            let root_directory1 = Directory::open(&store1, store1.root_directory_object_id())
                .await
                .expect("open failed");
            let mut transaction1 = store1
                .new_transaction(
                    lock_keys![LockKey::object(
                        store1.store_object_id(),
                        root_directory1.object_id()
                    )],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            root_directory1
                .create_child_file(&mut transaction1, "test2")
                .await
                .expect("create_child_file failed");
            transaction1.commit().await.expect("commit failed");

            // Compact again. Should succeed.
            fs.journal().force_compact().await.expect("compact failed");
        }

        // Close and reopen to verify.
        fs.close().await.expect("close failed");
        let device = fs.take_device().await;
        device.reopen(false);
        let fs = FxFilesystem::open(device).await.expect("open failed");
        let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");

        // vol1 should have "test" and "test2".
        let store1 = root_volume
            .volume(
                "vol1",
                StoreOptions {
                    crypt: Some(Arc::new(new_insecure_crypt())),
                    ..StoreOptions::default()
                },
            )
            .await
            .expect("volume failed");
        let root_directory1 =
            Directory::open(&store1, store1.root_directory_object_id()).await.expect("open failed");
        assert!(root_directory1.lookup("test").await.expect("lookup failed").is_some());
        assert!(root_directory1.lookup("test2").await.expect("lookup failed").is_some());

        // vol2 should only have "test".
        let store2 = root_volume
            .volume(
                "vol2",
                StoreOptions {
                    crypt: Some(Arc::new(new_insecure_crypt())),
                    ..StoreOptions::default()
                },
            )
            .await
            .expect("volume failed");
        let root_directory2 =
            Directory::open(&store2, store2.root_directory_object_id()).await.expect("open failed");
        assert!(root_directory2.lookup("test").await.expect("lookup failed").is_some());
        assert!(root_directory2.lookup("test2").await.expect("lookup failed").is_none());

        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_crypt_failure_during_unlock_race() {
        let fs = test_filesystem().await;

        let store_object_id = {
            let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");
            let store = root_volume
                .new_volume(
                    "vol",
                    NewChildStoreOptions {
                        options: StoreOptions { crypt: Some(Arc::new(new_insecure_crypt())) },
                        ..Default::default()
                    },
                )
                .await
                .expect("new_volume failed");
            let root_directory = Directory::open(&store, store.root_directory_object_id())
                .await
                .expect("open failed");
            let mut transaction = fs
                .root_store()
                .new_transaction(
                    lock_keys![LockKey::object(
                        store.store_object_id(),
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
            store.store_object_id()
        };

        fs.close().await.expect("close failed");
        let device = fs.take_device().await;
        device.reopen(false);

        let fs = FxFilesystem::open(device).await.expect("open failed");
        {
            let fs_clone = fs.clone();
            let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");

            let crypt = Arc::new(new_insecure_crypt());
            let crypt_clone = crypt.clone();
            join!(
                async move {
                    // Unlock might fail, so ignore errors.
                    let _ =
                        root_volume.volume("vol", StoreOptions { crypt: Some(crypt_clone) }).await;
                },
                async move {
                    // Block until unlock is finished but before flushing due to unlock is finished, to
                    // maximize the chances of weirdness.
                    let keys = lock_keys![LockKey::flush(store_object_id)];
                    let _ = fs_clone.lock_manager().write_lock(keys).await;
                    crypt.shutdown();
                }
            );
        }

        fs.close().await.expect("close failed");
        let device = fs.take_device().await;
        device.reopen(false);

        let fs = FxFilesystem::open(device).await.expect("open failed");
        let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");
        let store = root_volume
            .volume(
                "vol",
                StoreOptions {
                    crypt: Some(Arc::new(new_insecure_crypt())),
                    ..StoreOptions::default()
                },
            )
            .await
            .expect("open volume failed");
        let root_directory =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open failed");
        assert!(root_directory.lookup("test").await.expect("lookup failed").is_some());

        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_low_32_bit_object_ids() {
        let device = DeviceHolder::new(FakeDevice::new(16384, TEST_DEVICE_BLOCK_SIZE));
        let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");

        {
            let root_vol = root_volume(fs.clone()).await.expect("root_volume failed");

            let store = root_vol
                .new_volume(
                    "test",
                    NewChildStoreOptions { low_32_bit_object_ids: true, ..Default::default() },
                )
                .await
                .expect("new_volume failed");

            let root_dir = Directory::open(&store, store.root_directory_object_id())
                .await
                .expect("open failed");

            let mut ids = std::collections::HashSet::new();

            for i in 0..100 {
                let mut transaction = fs
                    .root_store()
                    .new_transaction(
                        lock_keys![LockKey::object(store.store_object_id(), root_dir.object_id())],
                        Options::default(),
                    )
                    .await
                    .expect("new_transaction failed");

                for j in 0..100 {
                    let object = root_dir
                        .create_child_dir(&mut transaction, &format!("{i}.{j}"))
                        .await
                        .expect("create_child_file failed");

                    assert!(object.object_id() < 1 << 32);
                    assert_ne!(object.object_id(), INVALID_OBJECT_ID);
                    assert!(ids.insert(object.object_id()));
                }

                transaction.commit().await.expect("commit failed");
            }

            assert_matches!(store.store_info().unwrap().last_object_id, LastObjectIdInfo::Low32Bit);

            fsck_volume(&fs, store.store_object_id(), None).await.expect("fsck_volume failed");
        }

        // Verify persistence
        fs.close().await.expect("Close failed");
        let device = fs.take_device().await;
        device.reopen(false);
        let fs = FxFilesystem::open(device).await.expect("open failed");
        let root_vol = root_volume(fs.clone()).await.expect("root_volume failed");
        let store = root_vol.volume("test", StoreOptions::default()).await.expect("volume failed");

        // Check that we can still create files and they have low 32-bit IDs.
        let root_dir =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open failed");
        let mut transaction = fs
            .root_store()
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), root_dir.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");

        let object = root_dir
            .create_child_file(&mut transaction, "persistence_check")
            .await
            .expect("create_child_file failed");
        assert!(object.object_id() < 1 << 32);

        transaction.commit().await.expect("commit failed");

        assert_matches!(store.store_info().unwrap().last_object_id, LastObjectIdInfo::Low32Bit);
    }

    #[fuchsia::test]
    async fn test_low_32_bit_object_ids_with_explicit_ids() {
        let device = DeviceHolder::new(FakeDevice::new(16384, TEST_DEVICE_BLOCK_SIZE));
        let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
        let root_vol = root_volume(fs.clone()).await.expect("root_volume failed");
        let store = root_vol
            .new_volume(
                "test",
                NewChildStoreOptions { low_32_bit_object_ids: true, ..Default::default() },
            )
            .await
            .expect("new_volume failed");

        // Insert objects with explicit IDs (both within and above u32::MAX), as filesystem
        // migration does with the source filesystem's inode numbers.  Neither ID was reserved.
        const EXPLICIT_ID: u64 = 1234;
        const HIGH_EXPLICIT_ID: u64 = (1u64 << 32) + 1;
        let now = Timestamp::now();
        for explicit_id in [EXPLICIT_ID, HIGH_EXPLICIT_ID] {
            let mut transaction = fs
                .root_store()
                .new_transaction(
                    lock_keys![LockKey::object(store.store_object_id(), explicit_id)],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            transaction.add(
                store.store_object_id(),
                Mutation::insert_object(
                    ObjectKey::object(explicit_id),
                    ObjectValue::file(1, now, now, now, now, None, None),
                ),
            );
            transaction.commit().await.expect("commit failed");
        }

        // Reserve an ID via normal creation, then drop the uncommitted transaction so the ID is
        // unreserved but still waiting to be drained.  Explicitly inserting that same ID before
        // the next drain must not cause drain_unreserved to panic on a duplicate unreserve.
        let root_dir =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open failed");
        let dropped_id = {
            let mut transaction = fs
                .root_store()
                .new_transaction(
                    lock_keys![LockKey::object(store.store_object_id(), root_dir.object_id())],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            let object = root_dir
                .create_child_file(&mut transaction, "dropped")
                .await
                .expect("create failed");
            object.object_id()
        };
        let mut transaction = fs
            .root_store()
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), dropped_id)],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        transaction.add(
            store.store_object_id(),
            Mutation::insert_object(
                ObjectKey::object(dropped_id),
                ObjectValue::file(1, now, now, now, now, None, None),
            ),
        );
        transaction.commit().await.expect("commit failed");

        // Allocating the next ID drains the unreserved IDs, which must succeed without reusing any
        // of the explicitly inserted IDs.
        let mut transaction = fs
            .root_store()
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), root_dir.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        let object =
            root_dir.create_child_file(&mut transaction, "file").await.expect("create failed");
        assert_ne!(object.object_id(), EXPLICIT_ID);
        assert_ne!(object.object_id(), dropped_id);
        transaction.commit().await.expect("commit failed");

        fs.close().await.expect("close failed");
    }

    struct StallingCrypt {
        delegate: Arc<dyn Crypt>,
        unwrap_count: AtomicUsize,
        unwrap_stall_counter: AtomicIsize,
        unwrap_stalled_tx: Mutex<Option<oneshot::Sender<oneshot::Sender<()>>>>,
        create_key_stalled_tx: Mutex<Option<oneshot::Sender<oneshot::Sender<()>>>>,
    }

    impl StallingCrypt {
        fn new(delegate: Arc<dyn Crypt>) -> Self {
            Self {
                delegate,
                unwrap_count: AtomicUsize::new(0),
                unwrap_stall_counter: AtomicIsize::new(-1),
                unwrap_stalled_tx: Mutex::new(None),
                create_key_stalled_tx: Mutex::new(None),
            }
        }

        fn reset_unwrap_count(&self) {
            self.unwrap_count.store(0, Ordering::Relaxed);
        }

        fn unwrap_count(&self) -> usize {
            self.unwrap_count.load(Ordering::Relaxed)
        }

        fn stall_on_unwrap(
            self: &Arc<Self>,
            index: usize,
        ) -> oneshot::Receiver<oneshot::Sender<()>> {
            let (tx, rx) = oneshot::channel();
            self.unwrap_stall_counter.store(index as isize, Ordering::Relaxed);
            *self.unwrap_stalled_tx.lock() = Some(tx);
            rx
        }

        fn stall_on_create_key(self: &Arc<Self>) -> oneshot::Receiver<oneshot::Sender<()>> {
            let (tx, rx) = oneshot::channel();
            *self.create_key_stalled_tx.lock() = Some(tx);
            rx
        }
    }

    #[async_trait]
    impl Crypt for StallingCrypt {
        async fn create_key(
            &self,
            owner: u64,
            purpose: KeyPurpose,
        ) -> Result<(FxfsKey, UnwrappedKey), zx::Status> {
            if matches!(purpose, KeyPurpose::Data) {
                let stalled_tx = self.create_key_stalled_tx.lock().take();
                if let Some(tx) = stalled_tx {
                    let (continue_tx, continue_rx) = oneshot::channel();
                    let _ = tx.send(continue_tx);
                    let _ = continue_rx.await;
                }
            }
            self.delegate.create_key(owner, purpose).await
        }

        async fn unwrap_key(
            &self,
            wrapped_key: &WrappedKey,
            owner: u64,
        ) -> Result<UnwrappedKey, zx::Status> {
            self.unwrap_count.fetch_add(1, Ordering::Relaxed);
            let count = self.unwrap_stall_counter.fetch_sub(1, Ordering::Relaxed);
            log::info!("unwrap_key called, count was {}, owner {}", count, owner);
            if count == 0 {
                log::info!("unwrap_key stalling");
                let stalled_tx = self.unwrap_stalled_tx.lock().take();
                if let Some(tx) = stalled_tx {
                    let (continue_tx, continue_rx) = oneshot::channel();
                    let _ = tx.send(continue_tx);
                    let _ = continue_rx.await;
                }
                log::info!("unwrap_key resumed");
            }
            self.delegate.unwrap_key(wrapped_key, owner).await
        }

        async fn create_key_with_id(
            &self,
            owner: u64,
            wrapping_key_id: WrappingKeyId,
            object_type: ObjectType,
            flags: fidl_fuchsia_io::FscryptPolicyFlags,
            filenames_mode: fidl_fuchsia_io::FscryptFilenamesMode,
        ) -> Result<(EncryptionKey, UnwrappedKey), zx::Status> {
            self.delegate
                .create_key_with_id(owner, wrapping_key_id, object_type, flags, filenames_mode)
                .await
        }
    }

    #[fuchsia::test]
    async fn test_fsck_during_key_pre_cache_stall() {
        let device = DeviceHolder::new(FakeDevice::new(16384, TEST_DEVICE_BLOCK_SIZE));
        let fs = FxFilesystemBuilder::new().format(device).await.expect("format failed");

        // Initialize crypt without blocker so new_volume doesn't stall.
        let crypt = Arc::new(StallingCrypt::new(Arc::new(new_insecure_crypt())));

        let root_vol = root_volume(fs.clone()).await.expect("root_volume failed");
        let store = root_vol
            .new_volume(
                "test",
                NewChildStoreOptions {
                    options: StoreOptions { crypt: Some(crypt.clone()), ..StoreOptions::default() },
                    ..Default::default()
                },
            )
            .await
            .expect("new_volume failed");

        // Now install the blocker.
        let stalled_rx = crypt.stall_on_create_key();

        // The volume was created, so it has 2 cached keys.
        // We want to exhaust them so that the next transaction tries to pre-cache more.
        {
            let mut lock_state = store.lock_state.lock();
            if let super::LockState::Unlocked { cached_keys, .. } = &mut *lock_state {
                cached_keys.clear();
            }
        }

        // Start a transaction in the background. It will try to pre-cache keys,
        // and should stall on the crypt service.
        let store_clone = store.clone();
        let root_dir_id = store.root_directory_object_id();

        let tx_join_handle = fasync::Task::spawn(async move {
            let root_dir = Directory::open(&store_clone, root_dir_id).await.expect("open failed");
            let mut transaction = store_clone
                .new_transaction(
                    lock_keys![LockKey::object(
                        store_clone.store_object_id(),
                        root_dir.object_id()
                    )],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            let name = "foo";
            root_dir
                .create_child_file(&mut transaction, name)
                .await
                .expect("create_child_file failed");
            transaction.commit().await.expect("commit failed");
        });

        // Wait until the transaction has actually stalled on crypt.
        let continue_tx = stalled_rx.await.expect("stalled_rx failed");

        // While it is blocked, we should still be able to run fsck.
        fsck(fs.clone()).await.expect("fsck failed");

        // Unblock the crypt service so the transaction can complete.
        let _ = continue_tx.send(());
        tx_join_handle.await;

        fs.close().await.expect("Close failed");
    }

    #[fuchsia::test]
    async fn test_failed_rmdir_does_not_cancel_or_evict_open_directory_key() {
        let device = DeviceHolder::new(FakeDevice::new(16384, TEST_DEVICE_BLOCK_SIZE));
        let insecure_crypt = Arc::new(new_insecure_crypt());
        let crypt = Arc::new(StallingCrypt::new(insecure_crypt.clone()));
        let xattr_value = vec![0xab; 512];

        const FSCRYPT_KEY_ID_VALUE: [u8; 16] = [0x11; 16];
        insecure_crypt.add_wrapping_key(FSCRYPT_KEY_ID_VALUE, [0x22; 32].into()).unwrap();

        let fs = FxFilesystemBuilder::new().format(device).await.expect("format failed");
        {
            let root_vol = root_volume(fs.clone()).await.expect("root_volume failed");
            let store = root_vol
                .new_volume(
                    "test",
                    NewChildStoreOptions {
                        options: StoreOptions {
                            crypt: Some(crypt.clone()),
                            ..StoreOptions::default()
                        },
                        ..Default::default()
                    },
                )
                .await
                .expect("new_volume failed");
            let root_dir =
                Directory::open(&store, store.root_directory_object_id()).await.expect("open root");
            let sub_dir = {
                let mut transaction = store
                    .new_transaction(
                        lock_keys![LockKey::object(store.store_object_id(), root_dir.object_id())],
                        Options::default(),
                    )
                    .await
                    .expect("new_transaction failed");
                let sub_dir = root_dir
                    .create_child_dir(&mut transaction, "sub")
                    .await
                    .expect("create_child_dir failed");
                transaction.commit().await.expect("commit failed");
                sub_dir
            };
            let sub_id = sub_dir.object_id();
            {
                let mut transaction = store
                    .new_transaction(
                        lock_keys![LockKey::object(store.store_object_id(), sub_id)],
                        Options::default(),
                    )
                    .await
                    .expect("new_transaction failed");
                sub_dir
                    .create_child_file(&mut transaction, "keep")
                    .await
                    .expect("create_child_file failed");
                transaction.commit().await.expect("commit failed");
            }
            sub_dir
                .set_extended_attribute(
                    b"user.large".to_vec(),
                    xattr_value.clone(),
                    SetExtendedAttributeMode::Create,
                )
                .await
                .expect("set_extended_attribute failed");

            // Create a non-empty fscrypt directory as well so we verify `replace_child` checks
            // emptiness directly in the tree without unwrapping the directory's fscrypt key.
            let fscrypt_dir = {
                let mut transaction = store
                    .new_transaction(
                        lock_keys![LockKey::object(store.store_object_id(), root_dir.object_id())],
                        Options::default(),
                    )
                    .await
                    .expect("new_transaction failed");
                let dir = root_dir
                    .create_child_dir(&mut transaction, "fscrypt_sub")
                    .await
                    .expect("create_child_dir failed");
                transaction.commit().await.expect("commit failed");
                let mut transaction = store
                    .new_transaction(
                        lock_keys![LockKey::object(store.store_object_id(), dir.object_id())],
                        Options::default(),
                    )
                    .await
                    .expect("new_transaction failed");
                dir.set_wrapping_key(&mut transaction, FSCRYPT_KEY_ID_VALUE)
                    .await
                    .expect("set_wrapping_key failed");
                transaction.commit().await.expect("commit failed");
                let fscrypt_dir_id = dir.object_id();
                drop(dir);
                let dir = Directory::open(&store, fscrypt_dir_id).await.expect("open fscrypt dir");
                let mut transaction = store
                    .new_transaction(
                        lock_keys![LockKey::object(store.store_object_id(), fscrypt_dir_id)],
                        Options::default(),
                    )
                    .await
                    .expect("new_transaction failed");
                dir.create_child_file(&mut transaction, "fscrypt_keep")
                    .await
                    .expect("create_child_file failed");
                transaction.commit().await.expect("commit failed");
                dir
            };
            drop(fscrypt_dir);

            // Evict cached keys in place while keeping `sub_dir` open.
            store.clear_caches();
            crypt.reset_unwrap_count();
            let stalled_rx = crypt.stall_on_unwrap(0);

            // A concurrent failed `rmdir` (`replace_child` on a non-empty directory) checks the
            // LSM tree directly without constructing a temporary `Directory`/`StoreObjectHandle`,
            // so it neither cancels an open directory handle's in-flight key unwrap nor triggers
            // extra unwraps.
            let get_xattr_fut = sub_dir.get_extended_attribute(b"user.large".to_vec());
            let failed_rmdir_fut = async {
                let continue_tx = stalled_rx.await.expect("stalled_rx failed");
                let mut ctx = root_dir
                    .acquire_context_for_replace(None, "sub", true, &[])
                    .await
                    .expect("acquire_context_for_replace failed");
                let err = replace_child(&mut ctx.transaction, None, (&root_dir, "sub"))
                    .await
                    .expect_err("replace_child on non-empty directory must fail");
                assert!(FxfsError::NotEmpty.matches(&err), "unexpected error: {err:?}");
                drop(ctx);
                let _ = continue_tx.send(());
            };
            let (got_xattr, ()) = join!(get_xattr_fut, failed_rmdir_fut);
            assert_eq!(
                got_xattr.expect("concurrent failed rmdir must not cancel xattr read"),
                xattr_value
            );
            assert_eq!(crypt.unwrap_count(), 1);

            // A subsequent failed `rmdir` (on both volume-encrypted and fscrypt directories) must
            // neither evict cached keys nor unwrap the fscrypt directory key.
            for name in ["sub", "fscrypt_sub"] {
                let mut ctx = root_dir
                    .acquire_context_for_replace(None, name, true, &[])
                    .await
                    .expect("acquire_context_for_replace failed");
                let err = replace_child(&mut ctx.transaction, None, (&root_dir, name))
                    .await
                    .expect_err("replace_child on non-empty directory must fail");
                assert!(FxfsError::NotEmpty.matches(&err), "unexpected error: {err:?}");
            }
            assert_eq!(
                sub_dir
                    .get_extended_attribute(b"user.large".to_vec())
                    .await
                    .expect("cached xattr read failed"),
                xattr_value
            );
            assert_eq!(crypt.unwrap_count(), 1);

            // Dropping a bare `Directory` (outside `NodeCache`) leaves its key in `KeyManager`'s
            // timed cache until `clear_caches()` (or timer expiry/tombstone).
            drop(sub_dir);
            assert!(store.key_manager().get(sub_id).await.unwrap().is_some());
            store.clear_caches();
            assert!(store.key_manager().get(sub_id).await.unwrap().is_none());
        }
        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_concurrent_non_inline_read_symlink() {
        let device = DeviceHolder::new(FakeDevice::new(16384, TEST_DEVICE_BLOCK_SIZE));
        let crypt = Arc::new(StallingCrypt::new(Arc::new(new_insecure_crypt())));
        let target = vec![b's'; 512];

        let fs = FxFilesystemBuilder::new().format(device).await.expect("format failed");
        {
            let root_vol = root_volume(fs.clone()).await.expect("root_volume failed");
            let store = root_vol
                .new_volume(
                    "test",
                    NewChildStoreOptions {
                        options: StoreOptions {
                            crypt: Some(crypt.clone()),
                            ..StoreOptions::default()
                        },
                        ..Default::default()
                    },
                )
                .await
                .expect("new_volume failed");
            let root_dir =
                Directory::open(&store, store.root_directory_object_id()).await.expect("open root");
            let mut transaction = store
                .new_transaction(
                    lock_keys![LockKey::object(store.store_object_id(), root_dir.object_id())],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            let sym_id = root_dir
                .create_symlink(&mut transaction, &target, "sym")
                .await
                .expect("create_symlink failed");
            transaction.commit().await.expect("commit failed");

            // Case A: Two concurrent `ObjectStore::read_symlink` calls on a cold non-inline
            // symlink coalesce the `unwrap_key` call and leave the key in `KeyManager`'s timed
            // cache (matching `read_encrypted_symlink`).
            store.clear_caches();
            crypt.reset_unwrap_count();
            let stalled_rx = crypt.stall_on_unwrap(0);

            let read_a_task = fasync::Task::spawn({
                let store = store.clone();
                async move { store.read_symlink(sym_id).await }
            });
            let continue_tx = stalled_rx.await.expect("stalled_rx failed");

            let mut read_b_fut = std::pin::pin!(store.read_symlink(sym_id));
            assert!(futures::poll!(read_b_fut.as_mut()).is_pending());

            let _ = continue_tx.send(());
            assert_eq!(read_a_task.await.expect("read_a failed"), target);
            assert_eq!(read_b_fut.await.expect("read_b failed"), target);
            assert_eq!(crypt.unwrap_count(), 1);
            assert!(store.key_manager().get(sym_id).await.unwrap().is_some());

            // Case B: Dropping one concurrent `ObjectStore::read_symlink` future while its unwrap
            // is in flight must not cancel the surviving caller.
            store.clear_caches();
            crypt.reset_unwrap_count();
            let stalled_rx = crypt.stall_on_unwrap(0);

            let read_a_task = fasync::Task::spawn({
                let store = store.clone();
                async move { store.read_symlink(sym_id).await }
            });
            let continue_tx = stalled_rx.await.expect("stalled_rx failed");

            {
                let mut read_b_fut = std::pin::pin!(store.read_symlink(sym_id));
                assert!(futures::poll!(read_b_fut.as_mut()).is_pending());
            }

            let _ = continue_tx.send(());
            assert_eq!(
                read_a_task
                    .await
                    .expect("dropped peer read_symlink must not cancel healthy reader"),
                target
            );
            assert_eq!(crypt.unwrap_count(), 1);
            assert!(store.key_manager().get(sym_id).await.unwrap().is_some());

            // Tombstoning the symlink evicts its cached key from `KeyManager`.
            {
                let mut ctx = root_dir
                    .acquire_context_for_replace(None, "sym", false, &[])
                    .await
                    .expect("acquire_context_for_replace failed");
                replace_child(&mut ctx.transaction, None, (&root_dir, "sym"))
                    .await
                    .expect("unlink sym failed");
                ctx.transaction.commit().await.expect("commit failed");
            }
            store
                .tombstone_object(sym_id, Options::default(), None)
                .await
                .expect("tombstone_object failed");
            assert!(store.key_manager().get(sym_id).await.unwrap().is_none());
        }
        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_writes_to_other_store_not_blocked_by_stall() {
        let device = DeviceHolder::new(FakeDevice::new(16384, TEST_DEVICE_BLOCK_SIZE));
        let fs = FxFilesystemBuilder::new()
            .journal_options(JournalOptions { reclaim_size: 16_384, ..Default::default() })
            .format(device)
            .await
            .expect("format failed");

        // Initialize crypt for store1 with a blocker.
        // We will enable it after volume creation.
        let crypt1 = Arc::new(StallingCrypt::new(Arc::new(new_insecure_crypt())));

        // Initialize normal crypt for store2.
        let crypt2 = Arc::new(new_insecure_crypt());

        let root_vol = root_volume(fs.clone()).await.expect("root_volume failed");

        let store1 = root_vol
            .new_volume(
                "test1",
                NewChildStoreOptions {
                    options: StoreOptions {
                        crypt: Some(crypt1.clone()),
                        ..StoreOptions::default()
                    },
                    ..Default::default()
                },
            )
            .await
            .expect("new_volume failed");

        store1.flush().await.expect("flush failed");

        let store2 = root_vol
            .new_volume(
                "test2",
                NewChildStoreOptions {
                    options: StoreOptions {
                        crypt: Some(crypt2.clone()),
                        ..StoreOptions::default()
                    },
                    ..Default::default()
                },
            )
            .await
            .expect("new_volume failed");

        // Now install the blocker on crypt1.
        let stalled_rx = crypt1.stall_on_create_key();

        // Exhaust cached keys for store1 so next txn tries to pre-cache.
        {
            let mut lock_state = store1.lock_state.lock();
            if let super::LockState::Unlocked { cached_keys, .. } = &mut *lock_state {
                cached_keys.clear();
            }
        }

        // Start a transaction on store1 in the background.
        // It should stall on crypt1.
        let store1_clone = store1.clone();
        let root_dir1_id = store1.root_directory_object_id();

        let tx_join_handle = fasync::Task::spawn(async move {
            let root_dir1 =
                Directory::open(&store1_clone, root_dir1_id).await.expect("open failed");
            let mut transaction = store1_clone
                .new_transaction(
                    lock_keys![LockKey::object(
                        store1_clone.store_object_id(),
                        root_dir1.object_id()
                    )],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            root_dir1
                .create_child_file(&mut transaction, "foo")
                .await
                .expect("create_child_file failed");
            transaction.commit().await.expect("commit failed");
        });

        // Wait until store1 transaction has actually stalled.
        let continue_tx = stalled_rx.await.expect("stalled_rx failed");

        // While store1 is blocked, we should still be able to write to store2.
        let root_dir2 =
            Directory::open(&store2, store2.root_directory_object_id()).await.expect("open failed");
        let long_name = "a".repeat(255);
        let mut i = 0;
        while store2.counters.lock().num_flushes < 3 {
            if i > 200 {
                panic!(
                    "Failed to trigger 3 compactions after 200 transactions. Flushes: {}",
                    store2.counters.lock().num_flushes
                );
            }
            let mut transaction = store2
                .new_transaction(
                    lock_keys![LockKey::object(store2.store_object_id(), root_dir2.object_id())],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            root_dir2
                .create_child_file(&mut transaction, &format!("{}-{:03}", long_name, i))
                .await
                .expect("create_child_file failed");
            transaction.commit().await.expect("commit failed");
            i += 1;
            fasync::Timer::new(std::time::Duration::from_millis(5)).await;
        }

        // Unblock crypt1.
        let _ = continue_tx.send(());
        tx_join_handle.await;

        fs.close().await.expect("Close failed");
    }

    #[fuchsia::test]
    async fn test_concurrent_transactions_exhaust_cached_keys() {
        let fs = test_filesystem().await;

        let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");
        let crypt = Arc::new(new_insecure_crypt());
        let store = root_volume
            .new_volume(
                "vol",
                NewChildStoreOptions {
                    options: StoreOptions { crypt: Some(crypt.clone()), ..Default::default() },
                    ..Default::default()
                },
            )
            .await
            .expect("new_volume failed");

        let root_directory =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open failed");

        // Create three directories first, so we can run transactions concurrently
        // without blocking on directory locks.
        let mut transaction = store
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), root_directory.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        let dir1 = root_directory
            .create_child_dir(&mut transaction, "dir1")
            .await
            .expect("create_child_dir failed");
        let dir2 = root_directory
            .create_child_dir(&mut transaction, "dir2")
            .await
            .expect("create_child_dir failed");
        let dir3 = root_directory
            .create_child_dir(&mut transaction, "dir3")
            .await
            .expect("create_child_dir failed");
        transaction.commit().await.expect("commit failed");

        // Start three transactions. They will all see that the cached keys are full
        // (size 2) after the first one tops them up, so they will all succeed to start
        // without calling crypt again (except the first one which tops up).

        // Transaction 1
        let mut transaction1 = store
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), dir1.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction 1 failed");
        dir1.create_child_file(&mut transaction1, "file1")
            .await
            .expect("create_child_file 1 failed");

        // Transaction 2
        let mut transaction2 = store
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), dir2.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction 2 failed");
        dir2.create_child_file(&mut transaction2, "file2")
            .await
            .expect("create_child_file 2 failed");

        // Transaction 3
        let mut transaction3 = store
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), dir3.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction 3 failed");
        dir3.create_child_file(&mut transaction3, "file3")
            .await
            .expect("create_child_file 3 failed");

        // Now shut down the crypt service.
        crypt.shutdown();

        // Commit transaction 1 and compact. This should succeed and consume 1 cached key.
        transaction1.commit().await.expect("commit 1 failed");
        fs.journal().force_compact().await.expect("compact 1 failed");

        // Commit transaction 2 should FAIL because it tries to top up (since cache size is 1 < 2)
        // and the crypt service is dead.
        assert!(transaction2.commit().await.is_err());

        fs.close().await.expect("Close failed");
    }

    #[fuchsia::test(threads = 10)]
    async fn test_key_exhaustion_race() {
        let fs;
        let in_hook = AtomicBool::new(false);
        let (mut hooks, fs_hooks) = Hooks::new();
        fs = test_filesystem_with_hooks(fs_hooks).await;

        let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");
        let crypt = Arc::new(new_insecure_crypt());
        let store = root_volume
            .new_volume(
                "vol",
                NewChildStoreOptions {
                    options: StoreOptions { crypt: Some(crypt.clone()), ..Default::default() },
                    ..Default::default()
                },
            )
            .await
            .expect("new_volume failed");

        let root_directory =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open failed");

        // Commit a transaction to ensure the store has dirty mutations and needs a flush.
        let mut transaction = store
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), root_directory.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        root_directory
            .create_child_dir(&mut transaction, "dir")
            .await
            .expect("create_child_dir failed");
        transaction.commit().await.expect("commit failed");

        let fs_ref = &fs;
        let in_hook_ref = &in_hook;
        hooks.set_before_commit(move || async move {
            if in_hook_ref.swap(true, Ordering::Relaxed) {
                return;
            }

            // Run compaction. Since this hook runs before the next transaction acquires the
            // commit lock, this compaction will flush the mutations committed above and consume
            // one cached key.
            fs_ref.journal().force_compact().await.expect("compact failed");
        });

        // Start a second transaction. When we commit this transaction, the hook we set up above
        // will trigger.
        let mut transaction = store
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), root_directory.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        root_directory
            .create_child_file(&mut transaction, "file1")
            .await
            .expect("create_child_file failed");

        // When we commit:
        // 1. `prepare_commit` runs. It checks the key cache. If the limit is 1, it sees 1 key
        //    (which is >= the limit), so it does not top up. If the limit is 2, it sees 2 keys
        //    (which is >= the limit), so it also does not top up.
        // 2. The hook runs compaction. Compaction flushes the first transaction's mutations,
        //    consuming one cached key.
        // 3. This transaction commits. The store is marked as needing a flush. If the limit was
        //    1, the cache is now empty. If the limit was 2, the cache has 1 key left.
        transaction.commit().await.expect("commit failed");

        // Run compaction again. It will try to flush the second transaction's mutations.
        // If the limit is 1, this will fail because the cache is empty.
        // If the limit is 2, `prepare_commit` would have topped up the cache to 2 keys, so
        // compaction would have left 1 key, and this compaction will succeed.
        fs.journal().force_compact().await.expect("compaction failed");

        fs.close().await.expect("Close failed");
    }

    #[fuchsia::test(threads = 10)]
    async fn test_unlock_pre_cache_stall_does_not_block_other_stores() {
        let device = DeviceHolder::new(FakeDevice::new(16384, TEST_DEVICE_BLOCK_SIZE));
        let fs = FxFilesystemBuilder::new()
            .journal_options(JournalOptions { reclaim_size: 16_384, ..Default::default() })
            .format(device)
            .await
            .expect("format failed");

        let crypt1 = Arc::new(StallingCrypt::new(Arc::new(new_insecure_crypt())));
        let crypt2 = Arc::new(new_insecure_crypt());

        let root_vol = root_volume(fs.clone()).await.expect("root_volume failed");

        let store1 = root_vol
            .new_volume(
                "test1",
                NewChildStoreOptions {
                    options: StoreOptions {
                        crypt: Some(crypt1.clone()),
                        ..StoreOptions::default()
                    },
                    ..Default::default()
                },
            )
            .await
            .expect("new_volume failed");

        // Write some data to store1 and lock it.
        {
            let mut transaction = store1
                .new_transaction(
                    lock_keys![LockKey::object(
                        store1.store_object_id(),
                        store1.root_directory_object_id()
                    )],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            let root_dir1 = Directory::open(&store1, store1.root_directory_object_id())
                .await
                .expect("open failed");
            root_dir1
                .create_child_file(&mut transaction, "foo")
                .await
                .expect("create_child_file failed");
            transaction.commit().await.expect("commit failed");
        }
        store1.lock().await.expect("lock failed");

        let store2 = root_vol
            .new_volume(
                "test2",
                NewChildStoreOptions {
                    options: StoreOptions {
                        crypt: Some(crypt2.clone()),
                        ..StoreOptions::default()
                    },
                    ..Default::default()
                },
            )
            .await
            .expect("new_volume failed");

        // Now install the blocker on crypt1.
        let stalled_rx = crypt1.stall_on_create_key();

        // Start unlocking store1 in the background. It should stall on crypt1 during
        // pre_cache_keys.
        let store1_clone = store1.clone();
        let crypt1_clone = crypt1.clone();
        let unlock_join_handle = fasync::Task::spawn(async move {
            store1_clone.unlock(crypt1_clone).await.expect("unlock failed");
        });

        // Wait until store1 unlock has actually stalled.
        let continue_tx = stalled_rx.await.expect("stalled_rx failed");

        // While store1's unlock is blocked, we should still be able to write to store2
        // and trigger compactions.
        let root_dir2 =
            Directory::open(&store2, store2.root_directory_object_id()).await.expect("open failed");
        let long_name = "a".repeat(255);
        let mut i = 0;
        while store2.counters.lock().num_flushes < 3 {
            if i > 200 {
                panic!(
                    "Failed to trigger 3 compactions after 200 transactions. Flushes: {}",
                    store2.counters.lock().num_flushes
                );
            }
            let mut transaction = store2
                .new_transaction(
                    lock_keys![LockKey::object(store2.store_object_id(), root_dir2.object_id())],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            root_dir2
                .create_child_file(&mut transaction, &format!("{}-{:03}", long_name, i))
                .await
                .expect("create_child_file failed");
            transaction.commit().await.expect("commit failed");
            i += 1;
            fasync::Timer::new(std::time::Duration::from_millis(5)).await;
        }

        // Unblock crypt1.
        let _ = continue_tx.send(());
        unlock_join_handle.await;

        fs.close().await.expect("Close failed");
    }

    async fn run_unlock_stall_test(unwrap_stall_index: usize) -> bool {
        log::info!("Starting run_unlock_stall_test for index {}", unwrap_stall_index);
        let device = DeviceHolder::new(FakeDevice::new(16384, TEST_DEVICE_BLOCK_SIZE));
        let crypt1 = Arc::new(new_insecure_crypt());
        let crypt2 = Arc::new(new_insecure_crypt());
        let (store1_id, device) = {
            let fs = FxFilesystemBuilder::new()
                .journal_options(JournalOptions { reclaim_size: 16_384, ..Default::default() })
                .format(device)
                .await
                .expect("format failed");

            let store1_id = {
                let root_vol = root_volume(fs.clone()).await.expect("root_volume failed");

                let store1 = root_vol
                    .new_volume(
                        "test1",
                        NewChildStoreOptions {
                            options: StoreOptions {
                                crypt: Some(crypt1.clone()),
                                ..StoreOptions::default()
                            },
                            ..Default::default()
                        },
                    )
                    .await
                    .expect("new_volume failed");

                root_vol
                    .new_volume(
                        "test2",
                        NewChildStoreOptions {
                            options: StoreOptions {
                                crypt: Some(crypt2.clone()),
                                ..StoreOptions::default()
                            },
                            ..Default::default()
                        },
                    )
                    .await
                    .expect("new_volume failed");

                let root_dir1 = Directory::open(&store1, store1.root_directory_object_id())
                    .await
                    .expect("open failed");

                for i in 0..8 {
                    let mut transaction = store1
                        .new_transaction(
                            lock_keys![LockKey::object(
                                store1.store_object_id(),
                                root_dir1.object_id()
                            )],
                            Options::default(),
                        )
                        .await
                        .expect("new_transaction failed");
                    let name = format!("file_{i}");
                    root_dir1
                        .create_child_file(&mut transaction, &name)
                        .await
                        .expect("create_child_file failed");
                    transaction.commit().await.expect("commit failed");
                }

                // Flush store1 to roll the key.
                store1.flush().await.expect("flush failed");

                // Now write something after the flush, so it is encrypted with the new key
                // and remains in the journal.
                {
                    let mut transaction = store1
                        .new_transaction(
                            lock_keys![LockKey::object(
                                store1.store_object_id(),
                                root_dir1.object_id()
                            )],
                            Options::default(),
                        )
                        .await
                        .expect("new_transaction failed");
                    root_dir1
                        .create_child_file(&mut transaction, "file_after_flush")
                        .await
                        .expect("create_child_file failed");
                    transaction.commit().await.expect("commit failed");
                }
                store1.store_object_id()
            };

            fs.close().await.expect("Close failed");
            let device = fs.take_device().await;
            (store1_id, device)
        };
        device.reopen(false);

        log::info!("Opening filesystem");
        let fs = FxFilesystemBuilder::new()
            .journal_options(JournalOptions { reclaim_size: 16_384, ..Default::default() })
            .open(device)
            .await
            .expect("open failed");
        log::info!("Opened filesystem, getting root volume");
        let root_vol = root_volume(fs.clone()).await.expect("root_volume failed");
        log::info!("Got root volume");

        log::info!("Re-opening store2");
        // Re-open store2.
        let store2 = root_vol
            .volume("test2", StoreOptions { crypt: Some(crypt2), ..StoreOptions::default() })
            .await
            .expect("volume failed");
        log::info!("Re-opened store2");

        // Prepare stalling crypt for store1.
        let stalling_crypt1 = Arc::new(StallingCrypt::new(crypt1));
        let stalled_rx = stalling_crypt1.stall_on_unwrap(unwrap_stall_index);

        // Get store1 handle from object manager without unlocking.
        let store1 = fs.object_manager().store(store1_id).unwrap();

        log::info!("Spawning store1 unlock task");
        // Start unlocking store1 in the background.
        let store1_clone = store1.clone();
        let stalling_crypt1_clone = stalling_crypt1.clone();
        let unlock_join_handle = fasync::Task::spawn(async move {
            log::info!("store1 unlock task started");
            store1_clone.unlock(stalling_crypt1_clone).await.expect("unlock failed");
            log::info!("store1 unlock task finished");
        });

        // Wait for either the stall to occur or unlock to complete.
        let continue_tx = futures::select! {
            res = stalled_rx.fuse() => {
                log::info!("Stalled at index {}", unwrap_stall_index);
                Some(res.expect("stalled_rx failed"))
            }
            _ = unlock_join_handle.fuse() => {
                log::info!("Unlock completed without stalling at index {}", unwrap_stall_index);
                None
            }
        };

        let stalled = continue_tx.is_some();

        if let Some(continue_tx) = continue_tx {
            log::info!("Writing to store2 while stalled at index {}", unwrap_stall_index);
            // While store1's unlock is blocked, try to write to store2 and trigger compactions.
            let root_dir2 = Directory::open(&store2, store2.root_directory_object_id())
                .await
                .expect("open failed");
            let long_name = "a".repeat(255);
            let mut i = 0;
            while store2.counters.lock().num_flushes < 3 {
                if i > 200 {
                    panic!(
                        "Failed to trigger 3 compactions after 200 transactions. Flushes: {}",
                        store2.counters.lock().num_flushes
                    );
                }
                let mut transaction = store2
                    .new_transaction(
                        lock_keys![LockKey::object(
                            store2.store_object_id(),
                            root_dir2.object_id()
                        )],
                        Options::default(),
                    )
                    .await
                    .expect("new_transaction failed");
                root_dir2
                    .create_child_file(&mut transaction, &format!("{}-{:03}", long_name, i))
                    .await
                    .expect("create_child_file failed");
                transaction.commit().await.expect("commit failed");
                i += 1;
                fasync::Timer::new(std::time::Duration::from_millis(5)).await;
            }

            log::info!("Unblocking store1 at index {}", unwrap_stall_index);
            // Unblock store1 unlock.
            let _ = continue_tx.send(());
        }

        fs.close().await.expect("Close failed");
        log::info!(
            "Finished run_unlock_stall_test for index {}, stalled: {}",
            unwrap_stall_index,
            stalled
        );
        stalled
    }

    #[fuchsia::test(threads = 10)]
    async fn test_unlock_replay_stall_does_not_block_other_stores() {
        let mut unwrap_stall_index = 0;
        loop {
            let stalled = run_unlock_stall_test(unwrap_stall_index).await;
            if !stalled {
                break;
            }
            unwrap_stall_index += 1;
        }
    }

    #[fuchsia::test(threads = 10)]
    async fn test_unlock_flush_race() {
        let device = DeviceHolder::new(FakeDevice::new(16384, TEST_DEVICE_BLOCK_SIZE));
        let crypt = Arc::new(new_insecure_crypt());

        // Phase 1: Format and set up store1 with some mutations.
        let (store1_id, device) = {
            let (store1_id, fs) = {
                let fs = FxFilesystemBuilder::new().format(device).await.expect("format failed");
                let root_vol = root_volume(fs.clone()).await.expect("root_volume failed");
                let store1 = root_vol
                    .new_volume(
                        "test1",
                        NewChildStoreOptions {
                            options: StoreOptions {
                                crypt: Some(crypt.clone()),
                                ..StoreOptions::default()
                            },
                            ..Default::default()
                        },
                    )
                    .await
                    .expect("new_volume failed");

                let root_dir = Directory::open(&store1, store1.root_directory_object_id())
                    .await
                    .expect("open failed");
                let mut transaction = store1
                    .new_transaction(
                        lock_keys![LockKey::object(store1.store_object_id(), root_dir.object_id())],
                        Options::default(),
                    )
                    .await
                    .expect("new_transaction failed");
                root_dir
                    .create_child_file(&mut transaction, "file1")
                    .await
                    .expect("create_child_file failed");
                transaction.commit().await.expect("commit failed");

                (store1.store_object_id(), fs)
            };
            fs.close().await.expect("Close failed");
            let device = fs.take_device().await;
            (store1_id, device)
        };
        device.reopen(false);

        // Phase 2: Reopen and unlock with a race.
        let fs;
        let store1;
        let (mut hooks, fs_hooks) = Hooks::new();
        fs = FxFilesystemBuilder::new().hooks(fs_hooks).open(device).await.expect("open failed");

        store1 = fs.object_manager().store(store1_id).unwrap();

        // Set up the callback to trigger a flush of store1 during unlock (when flush
        // lock is dropped).
        hooks.set_unlock_resources_acquired(|| {
            futures::executor::block_on(store1.flush()).expect("flush failed");
        });

        store1.unlock(crypt).await.expect("unlock failed");

        fs.journal().force_compact().await.expect("compact failed");

        fsck(fs.clone()).await.expect("fsck failed");

        fs.close().await.expect("Close failed");
    }

    #[fuchsia::test]
    async fn test_open_object_with_illegal_key_in_root_store() {
        let fs = test_filesystem().await;
        let crypt = Arc::new(new_insecure_crypt());
        let object_id = {
            let store = fs.root_store();
            let mut transaction = store
                .new_transaction(lock_keys![], Options::default())
                .await
                .expect("new_transaction failed");

            let reserved_id =
                store.get_next_object_id(&transaction).await.expect("get_next_object_id failed");
            let object_id = reserved_id.get();

            let (fxfs_key, unwrapped_key) =
                crypt.create_key(object_id, KeyPurpose::Data).await.expect("create_key failed");

            let handle = ObjectStore::create_object_with_id(
                &store,
                &mut transaction,
                reserved_id,
                HandleOptions::default(),
                Some(ObjectEncryptionOptions {
                    key_id: 0,
                    key: EncryptionKey::Fxfs(fxfs_key),
                    unwrapped_key: Some(unwrapped_key),
                }),
            )
            .expect("create_object_with_id failed");
            transaction.commit().await.expect("commit failed");

            let buf = handle.allocate_buffer(fs.block_size().get() as usize).await;
            handle.write_or_append(None, buf.as_ref()).await.expect("Write some data");

            // Manually overwrite keys to be appended with an illegal key type. It won't even
            // attempt to use the key since nothing references it, but it will still cause the
            // failure.
            let old_keys = store.get_keys(object_id).await.expect("Old keys should work fine");
            let mut new_keys =
                vec![(1, EncryptionKey::FscryptInoLblk32File { key_identifier: [0; 16] })];
            for key in old_keys.iter() {
                new_keys.push(key.clone());
            }
            let mut transaction = store
                .new_transaction(
                    lock_keys![LockKey::Object {
                        store_object_id: store.store_object_id,
                        object_id
                    }],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            transaction.add(
                store.store_object_id(),
                Mutation::replace_or_insert_object(
                    ObjectKey::keys(object_id),
                    ObjectValue::keys(new_keys.into()),
                ),
            );
            transaction.commit().await.expect("commit failed");

            object_id
        };

        fs.close().await.expect("close failed");
        let device = fs.take_device().await;
        device.reopen(false);
        let fs = FxFilesystem::open(device).await.expect("open failed");

        let store = fs.root_store();
        assert!(matches!(
            open_layers::<ObjectKey, ObjectValue>(&store, [object_id], Some(crypt)).await,
            Err(e) if FxfsError::IntegrityError.matches(&e)
        ));

        let res = store.get_keys(object_id).await;
        assert!(matches!(res, Err(e) if FxfsError::IntegrityError.matches(&e)));
    }

    // Tests mixing the old encryption format with the new by writing an encrypted mutations object
    // in the old format and manually attaching it to the object store.
    #[fuchsia::test]
    async fn test_encrypted_mutations_mixed_versions() {
        let fs = test_filesystem().await;
        let crypt = Arc::new(new_insecure_crypt());

        // Create a new encrypted child store "test" and flush so its root directory is in layers.
        let (store_object_id, root_dir_id, unwrapped_key) = {
            let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");
            let store = root_volume
                .new_volume(
                    "test",
                    NewChildStoreOptions {
                        options: StoreOptions {
                            crypt: Some(crypt.clone()),
                            ..StoreOptions::default()
                        },
                        ..Default::default()
                    },
                )
                .await
                .expect("new_volume failed");
            let store_object_id = store.store_object_id();
            let root_dir_id = store.root_directory_object_id();
            let store_info = store.store_info().unwrap();
            let key = store_info.mutations_key.as_ref().unwrap().clone();
            let unwrapped_key = crypt
                .unwrap_key(&WrappedKey::FxfsSingleKey(key.into()), store_object_id)
                .await
                .expect("unwrap_key failed");

            // Flush the filesystem so that the store creation and root directory are saved to layers.
            fs.object_manager()
                .flush(FlushReason::Journal(ForceMajor::False))
                .await
                .expect("flush failed");

            (store_object_id, root_dir_id, unwrapped_key)
        };

        // Generate mutations for the encrypted mutations object, then serialize and encrypt them
        // as the old version (ChaCha20) encrypted mutations object.
        let store = fs.object_manager().store(store_object_id).unwrap();
        let (old_file_oid, chacha_offset) = {
            let mut transaction = store
                .new_transaction(
                    lock_keys![LockKey::object(store_object_id, root_dir_id)],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            let root_directory =
                Directory::open(&store, root_dir_id).await.expect("open root dir failed");
            let old_file = root_directory
                .create_child_file(&mut transaction, "old_file")
                .await
                .expect("create_child_file failed");
            let oid = old_file.object_id();

            let mutations = transaction.take_mutations();
            let num_mutations = mutations.len() as u64;
            let mut old_data = Vec::new();
            for item in &mutations {
                to_v56_mutation(&item.mutation)
                    .serialize_into(&mut old_data)
                    .expect("serialize failed");
            }

            let mut stream_cipher = StreamCipher::new(&unwrapped_key, 0);
            stream_cipher.encrypt(&mut old_data);

            let old_version = Version { major: 56, minor: 0 };
            let encrypted_mutations = EncryptedMutations {
                transactions: vec![(
                    JournalCheckpoint { file_offset: 0, checksum: 0, version: old_version },
                    num_mutations,
                )],
                data: old_data,
                mutations_key_roll: Vec::new(),
            };

            // Write `encrypted_mutations` to parent store using DirectWriter and attach to StoreInfo.
            let parent_store = store.parent_store().unwrap();
            let mut create_txn = parent_store
                .new_transaction(lock_keys![], Options::default())
                .await
                .expect("new_transaction failed");
            let handle = ObjectStore::create_object(
                &parent_store,
                &mut create_txn,
                HandleOptions::default(),
                None,
            )
            .await
            .expect("create_object failed");
            create_txn.commit().await.expect("commit failed");

            let mut writer = DirectWriter::new(&handle, Options::default()).await;
            let mut buffer = Vec::new();
            encrypted_mutations.serialize_with_version(&mut buffer).expect("serialize failed");
            writer.write_bytes(&buffer).await.expect("write_bytes failed");
            writer.complete().await.expect("writer complete failed");

            let mut store_info = store.load_store_info().await.unwrap();
            store_info.encrypted_mutations_object_id = handle.object_id();
            store_info.mutations_cipher_offset = 0;

            let mut update_txn = parent_store
                .new_transaction(
                    lock_keys![LockKey::object(
                        parent_store.store_object_id(),
                        store.store_info_handle_object_id().unwrap(),
                    )],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            store
                .write_store_info(&mut update_txn, &store_info)
                .await
                .expect("write_store_info failed");
            *store.store_info.lock() = Some(store_info);
            update_txn.commit().await.expect("commit failed");

            (oid, stream_cipher.offset())
        };

        // Roll the mutations key for AES picking up where ChaCha20 left off, and write a
        // transaction in the journal.
        let (new_wrapped_key, new_unwrapped_key) = crypt
            .create_key(store_object_id, KeyPurpose::Metadata)
            .await
            .expect("create_key failed");
        if let LockState::Unlocked { mutations_cipher, .. } = &mut *store.lock_state.lock() {
            *mutations_cipher = JournalCipher::new_aes256_xts(&new_unwrapped_key, chacha_offset);
        } else {
            panic!("Unexpected lock state");
        }
        store.store_info.lock().as_mut().unwrap().mutations_key = Some(new_wrapped_key);

        let new_file_oid = {
            let mut transaction = store
                .new_transaction(
                    lock_keys![LockKey::object(store_object_id, root_dir_id)],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            let root_directory =
                Directory::open(&store, root_dir_id).await.expect("open root dir failed");
            let new_file = root_directory
                .create_child_file(&mut transaction, "new_file")
                .await
                .expect("create_child_file failed");
            transaction.commit().await.expect("commit failed");
            new_file.object_id()
        };

        // Close and reopen the filesystem *without* flushing the child store.
        fs.close().await.expect("close failed");
        let device = fs.take_device().await;
        device.reopen(false);
        let fs = FxFilesystem::open(device).await.expect("FS open failed");

        // Mount/unlock the encrypted volume and verify that both files exist and can be opened.
        let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");
        let volume = root_volume
            .volume("test", StoreOptions { crypt: Some(crypt.clone()), ..StoreOptions::default() })
            .await
            .expect("volume failed");

        let root_directory =
            Directory::open(&volume, root_dir_id).await.expect("open root dir failed");

        assert_eq!(
            root_directory.lookup("old_file").await.expect("lookup old_file failed"),
            Some((old_file_oid, ObjectDescriptor::File, false))
        );

        assert_eq!(
            root_directory.lookup("new_file").await.expect("lookup new_file failed"),
            Some((new_file_oid, ObjectDescriptor::File, false))
        );

        let old_file = ObjectStore::open_object(&volume, old_file_oid, HandleOptions::default())
            .await
            .expect("open old_file failed");
        assert_eq!(old_file.object_id(), old_file_oid);

        let new_file = ObjectStore::open_object(&volume, new_file_oid, HandleOptions::default())
            .await
            .expect("open new_file failed");
        assert_eq!(new_file.object_id(), new_file_oid);
    }

    // Tests mixing v68 single-key AES-256-XTS journal mutations with v69 two-key AES-256-XTS
    // journal mutations across a key roll.
    #[fuchsia::test]
    async fn test_encrypted_mutations_single_key_to_two_key_xts_migration() {
        let fs = test_filesystem().await;
        let crypt = Arc::new(new_insecure_crypt());

        let (store_object_id, root_dir_id, legacy_unwrapped_key) = {
            let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");
            let store = root_volume
                .new_volume(
                    "test",
                    NewChildStoreOptions {
                        options: StoreOptions {
                            crypt: Some(crypt.clone()),
                            ..StoreOptions::default()
                        },
                        ..Default::default()
                    },
                )
                .await
                .expect("new_volume failed");
            let store_object_id = store.store_object_id();
            let root_dir_id = store.root_directory_object_id();
            let store_info = store.store_info().unwrap();
            let key = store_info.mutations_key.as_ref().unwrap().clone();
            let legacy_unwrapped_key = crypt
                .unwrap_key(&WrappedKey::FxfsSingleKey(key.into()), store_object_id)
                .await
                .expect("unwrap_key failed");

            fs.object_manager()
                .flush(FlushReason::Journal(ForceMajor::False))
                .await
                .expect("flush failed");

            (store_object_id, root_dir_id, legacy_unwrapped_key)
        };

        let store = fs.object_manager().store(store_object_id).unwrap();
        let (old_file_oid, next_tweak) = {
            let (oid, v68_mutations) = legacy_create_file_mutations(&store, "v68_file").await;
            let enc_txn = EncryptedTransaction { 0: v68_mutations };
            let mut plain_buf = Vec::new();
            enc_txn.serialize_into(&mut plain_buf).expect("serialize failed");

            let mut legacy_cipher = JournalXtsCipher::new_single_key(&legacy_unwrapped_key, 0);
            let old_data = legacy_cipher.encrypt(&plain_buf);
            let next_tweak = legacy_cipher.current_tweak();

            let old_version = Version { major: 68, minor: 0 };
            attach_encrypted_mutations(
                &store,
                EncryptedMutations {
                    transactions: vec![(
                        JournalCheckpoint { file_offset: 0, checksum: 0, version: old_version },
                        old_data.len() as u64,
                    )],
                    data: old_data,
                    mutations_key_roll: Vec::new(),
                },
                0,
            )
            .await;

            (oid, next_tweak)
        };

        // Roll to a v69 two-key AES-256-XTS journal cipher and write a new file.
        let (new_wrapped_key, new_unwrapped_key) = crypt
            .create_key(store_object_id, KeyPurpose::Metadata)
            .await
            .expect("create_key failed");
        if let LockState::Unlocked { mutations_cipher, .. } = &mut *store.lock_state.lock() {
            *mutations_cipher = JournalCipher::new_aes256_xts(&new_unwrapped_key, next_tweak);
        } else {
            panic!("Unexpected lock state");
        }
        store.store_info.lock().as_mut().unwrap().mutations_key = Some(new_wrapped_key);

        let new_file_oid = {
            let mut transaction = store
                .new_transaction(
                    lock_keys![LockKey::object(store_object_id, root_dir_id)],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            let root_directory =
                Directory::open(&store, root_dir_id).await.expect("open root dir failed");
            let new_file = root_directory
                .create_child_file(&mut transaction, "v69_file")
                .await
                .expect("create_child_file failed");
            transaction.commit().await.expect("commit failed");
            new_file.object_id()
        };

        fs.close().await.expect("close failed");
        let device = fs.take_device().await;
        device.reopen(false);
        let fs = FxFilesystem::open(device).await.expect("FS open failed");

        let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");
        let volume = root_volume
            .volume("test", StoreOptions { crypt: Some(crypt.clone()), ..StoreOptions::default() })
            .await
            .expect("volume failed");

        let root_directory =
            Directory::open(&volume, root_dir_id).await.expect("open root dir failed");

        assert_eq!(
            root_directory.lookup("v68_file").await.expect("lookup v68_file failed"),
            Some((old_file_oid, ObjectDescriptor::File, false))
        );
        assert_eq!(
            root_directory.lookup("v69_file").await.expect("lookup v69_file failed"),
            Some((new_file_oid, ObjectDescriptor::File, false))
        );
    }

    // Converts a current-format file-creation mutation to the v56 wire format for testing
    // ChaCha20 (pre-v57) encrypted mutations replay.
    fn to_v56_mutation(mutation: &Mutation) -> MutationV56 {
        let Mutation::ObjectStore(osm) = mutation else {
            panic!("Unexpected mutation in test: {mutation:?}");
        };
        let key_v54 = ObjectKeyV54 {
            object_id: osm.item.key.object_id,
            data: match &osm.item.key.data {
                ObjectKeyData::Object => ObjectKeyDataV54::Object,
                ObjectKeyData::Keys => ObjectKeyDataV54::Keys,
                ObjectKeyData::Attribute(id, k) => ObjectKeyDataV54::Attribute(*id, k.clone()),
                ObjectKeyData::Child { name } => ObjectKeyDataV54::Child {
                    name: String::from_utf8(name.clone()).expect("UTF-8 test filename"),
                },
                other => panic!("Unexpected ObjectKeyData in test: {other:?}"),
            },
        };
        let value_v56 = match &osm.item.value {
            ObjectValue::Object { kind, attributes, legacy_allocated_size } => {
                let kind_v54 = match kind {
                    ObjectKind::File { refs } => ObjectKindV54::File { refs: *refs },
                    ObjectKind::Directory { sub_dirs, dir_type: super::DirType::Normal } => {
                        ObjectKindV54::Directory {
                            sub_dirs: *sub_dirs,
                            dir_type: DirTypeV54::Normal,
                        }
                    }
                    other => panic!("Unexpected ObjectKind in test: {other:?}"),
                };
                ObjectValueV56::Object {
                    kind: kind_v54,
                    attributes: ObjectAttributesV49 {
                        creation_time: attributes.creation_time,
                        modification_time: attributes.modification_time,
                        project_id: attributes.project_id,
                        posix_attributes: attributes.posix_attributes,
                        allocated_size: *legacy_allocated_size,
                        access_time: attributes.access_time,
                        change_time: attributes.change_time,
                    },
                }
            }
            ObjectValue::Keys(keys) => {
                let keys_v56 = keys
                    .iter()
                    .map(|(id, k)| match k {
                        EncryptionKey::Fxfs(fxfs_key) | EncryptionKey::FxfsSingleKey(fxfs_key) => {
                            (*id, EncryptionKeyV56::Fxfs(fxfs_key.clone()))
                        }
                        other => panic!("Unexpected EncryptionKey in test: {other:?}"),
                    })
                    .collect();
                ObjectValueV56::Keys(EncryptionKeysV56::new(keys_v56))
            }
            ObjectValue::Attribute { size, has_overwrite_extents } => ObjectValueV56::Attribute {
                size: *size,
                has_overwrite_extents: *has_overwrite_extents,
            },
            ObjectValue::Child(c) => ObjectValueV56::Child(c.clone()),
            other => panic!("Unexpected ObjectValue in test: {other:?}"),
        };
        MutationV56::ObjectStore(ObjectStoreMutationV56 {
            item: ObjectItemV56 { key: key_v54, value: value_v56 },
            op: osm.op.clone(),
        })
    }

    // Returns the ID of a new file `name` in the root directory of `store` along with the
    // mutations that create it, which are not committed.  File keys are rewritten to the key type
    // that pre-v69 builds wrote (variant 3, now `FxfsSingleKey`).
    async fn legacy_create_file_mutations(
        store: &Arc<ObjectStore>,
        name: &str,
    ) -> (u64, Vec<Mutation>) {
        let root_dir_id = store.root_directory_object_id();
        let mut transaction = store
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), root_dir_id)],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        let root_directory =
            Directory::open(store, root_dir_id).await.expect("open root dir failed");
        let file = root_directory
            .create_child_file(&mut transaction, name)
            .await
            .expect("create_child_file failed");
        let mutations = transaction
            .take_mutations()
            .into_iter()
            .map(|item| {
                let mut mutation = item.mutation;
                if let Mutation::ObjectStore(ObjectStoreMutation {
                    item: ObjectItem { value: ObjectValue::Keys(keys), .. },
                    ..
                }) = &mut mutation
                {
                    for (_, key) in &mut keys.0 {
                        if let EncryptionKey::Fxfs(k) = key {
                            *key = EncryptionKey::FxfsSingleKey(k.clone());
                        }
                    }
                }
                mutation
            })
            .collect();
        (file.object_id(), mutations)
    }

    // Writes `encrypted_mutations` to a new object and attaches it to `store` as its encrypted
    // mutations file, to be replayed from `cipher_offset` the next time the store is unlocked.
    async fn attach_encrypted_mutations(
        store: &Arc<ObjectStore>,
        encrypted_mutations: EncryptedMutations,
        cipher_offset: u64,
    ) {
        let parent_store = store.parent_store().unwrap();
        let mut transaction = parent_store
            .new_transaction(lock_keys![], Options::default())
            .await
            .expect("new_transaction failed");
        let handle = ObjectStore::create_object(
            &parent_store,
            &mut transaction,
            HandleOptions::default(),
            None,
        )
        .await
        .expect("create_object failed");
        transaction.commit().await.expect("commit failed");

        let mut writer = DirectWriter::new(&handle, Options::default()).await;
        let mut buffer = Vec::new();
        encrypted_mutations.serialize_with_version(&mut buffer).expect("serialize failed");
        writer.write_bytes(&buffer).await.expect("write_bytes failed");
        writer.complete().await.expect("writer complete failed");

        let mut store_info = store.load_store_info().await.unwrap();
        store_info.encrypted_mutations_object_id = handle.object_id();
        store_info.mutations_cipher_offset = cipher_offset;

        let mut transaction = parent_store
            .new_transaction(
                lock_keys![LockKey::object(
                    parent_store.store_object_id(),
                    store.store_info_handle_object_id().unwrap(),
                )],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        store
            .write_store_info(&mut transaction, &store_info)
            .await
            .expect("write_store_info failed");
        *store.store_info.lock() = Some(store_info);
        transaction.commit().await.expect("commit failed");
    }

    // Tests replaying pre-v69 single-key AES-256-XTS mutations that contain mutations key rolls.
    // A pre-v69 build leaves a volume like this if it wrote to it after unlocking it (which rolls
    // the key) and the volume was not flushed afterwards: the first roll is at the very start, so
    // none of the mutations use the key that is recorded in the store info.
    #[fuchsia::test]
    async fn test_encrypted_mutations_single_key_with_key_rolls() {
        const CIPHER_OFFSET: u64 = 7;

        let fs = test_filesystem().await;
        let crypt = Arc::new(new_insecure_crypt());

        let (store_object_id, root_dir_id) = {
            let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");
            let store = root_volume
                .new_volume(
                    "test",
                    NewChildStoreOptions {
                        options: StoreOptions {
                            crypt: Some(crypt.clone()),
                            ..StoreOptions::default()
                        },
                        ..Default::default()
                    },
                )
                .await
                .expect("new_volume failed");
            let ids = (store.store_object_id(), store.root_directory_object_id());

            fs.object_manager()
                .flush(FlushReason::Journal(ForceMajor::False))
                .await
                .expect("flush failed");

            ids
        };
        let store = fs.object_manager().store(store_object_id).unwrap();

        // The keys that a pre-v69 build rolled to.
        let mut wrapped_keys = Vec::new();
        let mut keys = Vec::new();
        for _ in 0..2 {
            let (wrapped_key, _) = crypt
                .create_key(store_object_id, KeyPurpose::Metadata)
                .await
                .expect("create_key failed");
            keys.push(
                crypt
                    .unwrap_key(
                        &WrappedKey::FxfsSingleKey(wrapped_key.clone().into()),
                        store_object_id,
                    )
                    .await
                    .expect("unwrap_key failed"),
            );
            wrapped_keys.push(wrapped_key);
        }

        let checkpoint = JournalCheckpoint {
            file_offset: 0,
            checksum: 0,
            version: Version { major: 68, minor: 0 },
        };

        let (first_oid, mutations) = legacy_create_file_mutations(&store, "first").await;
        let mut plaintext = Vec::new();
        EncryptedTransaction { 0: mutations }
            .serialize_into(&mut plaintext)
            .expect("serialize failed");
        let mut cipher = JournalXtsCipher::new_single_key(&keys[0], CIPHER_OFFSET);
        let mut data = cipher.encrypt(&plaintext);
        let first_len = data.len();

        let (second_oid, mutations) = legacy_create_file_mutations(&store, "second").await;
        assert_ne!(first_oid, second_oid);
        let mut plaintext = Vec::new();
        EncryptedTransaction { 0: mutations }
            .serialize_into(&mut plaintext)
            .expect("serialize failed");
        // A new key carries on from the tweak that the previous key reached.
        let mut cipher = JournalXtsCipher::new_single_key(&keys[1], cipher.current_tweak());
        data.extend_from_slice(&cipher.encrypt(&plaintext));
        let second_len = data.len() - first_len;

        attach_encrypted_mutations(
            &store,
            EncryptedMutations {
                transactions: vec![
                    (checkpoint.clone(), first_len as u64),
                    (checkpoint, second_len as u64),
                ],
                data,
                mutations_key_roll: vec![
                    (0, wrapped_keys[0].clone()),
                    (first_len, wrapped_keys[1].clone()),
                ],
            },
            CIPHER_OFFSET,
        )
        .await;

        fs.close().await.expect("close failed");
        let device = fs.take_device().await;
        device.reopen(false);
        let fs = FxFilesystem::open(device).await.expect("FS open failed");

        let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");
        let volume = root_volume
            .volume("test", StoreOptions { crypt: Some(crypt.clone()), ..StoreOptions::default() })
            .await
            .expect("volume failed");
        let root_directory =
            Directory::open(&volume, root_dir_id).await.expect("open root dir failed");
        assert_eq!(
            root_directory.lookup("first").await.expect("lookup failed"),
            Some((first_oid, ObjectDescriptor::File, false))
        );
        assert_eq!(
            root_directory.lookup("second").await.expect("lookup failed"),
            Some((second_oid, ObjectDescriptor::File, false))
        );
    }

    // Tests replaying ChaCha20 (pre-v57) mutations that contain a mutations key roll, followed by
    // single-key AES-256-XTS (pre-v69) mutations written with a third key.
    #[fuchsia::test]
    async fn test_encrypted_mutations_chacha20_with_key_roll_then_single_key() {
        let fs = test_filesystem().await;
        let crypt = Arc::new(new_insecure_crypt());

        let (store_object_id, root_dir_id, first_key) = {
            let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");
            let store = root_volume
                .new_volume(
                    "test",
                    NewChildStoreOptions {
                        options: StoreOptions {
                            crypt: Some(crypt.clone()),
                            ..StoreOptions::default()
                        },
                        ..Default::default()
                    },
                )
                .await
                .expect("new_volume failed");
            let store_object_id = store.store_object_id();
            let root_dir_id = store.root_directory_object_id();
            let key = store.store_info().unwrap().mutations_key.as_ref().unwrap().clone();
            let first_key = crypt
                .unwrap_key(&WrappedKey::FxfsSingleKey(key.into()), store_object_id)
                .await
                .expect("unwrap_key failed");

            fs.object_manager()
                .flush(FlushReason::Journal(ForceMajor::False))
                .await
                .expect("flush failed");

            (store_object_id, root_dir_id, first_key)
        };
        let store = fs.object_manager().store(store_object_id).unwrap();

        // The keys that older builds rolled to: one whilst still using ChaCha20 and one when
        // switching to AES-256-XTS.
        let mut wrapped_keys = Vec::new();
        let mut keys = Vec::new();
        for _ in 0..2 {
            let (wrapped_key, _) = crypt
                .create_key(store_object_id, KeyPurpose::Metadata)
                .await
                .expect("create_key failed");
            keys.push(
                crypt
                    .unwrap_key(
                        &WrappedKey::FxfsSingleKey(wrapped_key.clone().into()),
                        store_object_id,
                    )
                    .await
                    .expect("unwrap_key failed"),
            );
            wrapped_keys.push(wrapped_key);
        }

        let chacha_checkpoint = JournalCheckpoint {
            file_offset: 0,
            checksum: 0,
            version: Version { major: 56, minor: 0 },
        };
        let aes_checkpoint = JournalCheckpoint {
            file_offset: 0,
            checksum: 0,
            version: Version { major: 68, minor: 0 },
        };

        // With ChaCha20, mutations are serialized one after another and each key starts a new
        // stream.
        let (first_oid, mutations) = legacy_create_file_mutations(&store, "first").await;
        let first_count = mutations.len() as u64;
        let mut data = Vec::new();
        for mutation in &mutations {
            to_v56_mutation(mutation).serialize_into(&mut data).expect("serialize failed");
        }
        StreamCipher::new(&first_key, 0).encrypt(&mut data);
        let first_len = data.len();

        let (second_oid, mutations) = legacy_create_file_mutations(&store, "second").await;
        let second_count = mutations.len() as u64;
        let mut second_data = Vec::new();
        for mutation in &mutations {
            to_v56_mutation(mutation).serialize_into(&mut second_data).expect("serialize failed");
        }
        let mut stream_cipher = StreamCipher::new(&keys[0], 0);
        stream_cipher.encrypt(&mut second_data);
        data.extend_from_slice(&second_data);
        let chacha_len = data.len();

        // The AES-256-XTS tweak carries on from the offset that the ChaCha20 stream reached.
        let (third_oid, mutations) = legacy_create_file_mutations(&store, "third").await;
        let mut plaintext = Vec::new();
        EncryptedTransaction { 0: mutations }
            .serialize_into(&mut plaintext)
            .expect("serialize failed");
        let aes_data =
            JournalXtsCipher::new_single_key(&keys[1], stream_cipher.offset()).encrypt(&plaintext);
        data.extend_from_slice(&aes_data);

        attach_encrypted_mutations(
            &store,
            EncryptedMutations {
                transactions: vec![
                    (chacha_checkpoint.clone(), first_count),
                    (chacha_checkpoint, second_count),
                    (aes_checkpoint, aes_data.len() as u64),
                ],
                data,
                mutations_key_roll: vec![
                    (first_len, wrapped_keys[0].clone()),
                    (chacha_len, wrapped_keys[1].clone()),
                ],
            },
            0,
        )
        .await;

        fs.close().await.expect("close failed");
        let device = fs.take_device().await;
        device.reopen(false);
        let fs = FxFilesystem::open(device).await.expect("FS open failed");

        let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");
        let volume = root_volume
            .volume("test", StoreOptions { crypt: Some(crypt.clone()), ..StoreOptions::default() })
            .await
            .expect("volume failed");
        let root_directory =
            Directory::open(&volume, root_dir_id).await.expect("open root dir failed");
        for (name, oid) in [("first", first_oid), ("second", second_oid), ("third", third_oid)] {
            assert_eq!(
                root_directory.lookup(name).await.expect("lookup failed"),
                Some((oid, ObjectDescriptor::File, false))
            );
        }
    }

    // A pre-v69 store keeps using its object ID key as a single (legacy) key after migration.
    #[fuchsia::test]
    fn test_v68_store_info_last_object_id_migration() {
        let key = super::FxfsKeyV49 {
            wrapping_key_id: [1; 16],
            key: WrappedKeyBytes([2; FXFS_WRAPPED_KEY_SIZE]),
        };
        for (old, new) in [
            (
                super::LastObjectIdInfoV52::Unencrypted { id: 5 },
                super::LastObjectIdInfo::Unencrypted { id: 5 },
            ),
            (
                super::LastObjectIdInfoV52::Encrypted { id: 5, key: key.clone() },
                super::LastObjectIdInfo::LegacyEncrypted { id: 5, key: key.clone() },
            ),
            (super::LastObjectIdInfoV52::Low32Bit, super::LastObjectIdInfo::Low32Bit),
        ] {
            let mut buf = Vec::new();
            super::StoreInfoV52 {
                guid: [0; 16],
                last_object_id: old,
                layers: vec![],
                root_directory_object_id: 1,
                graveyard_directory_object_id: 2,
                object_count: 3,
                mutations_key: None,
                mutations_cipher_offset: 0,
                encrypted_mutations_object_id: 0,
                internal_directory_object_id: 0,
            }
            .serialize_into(&mut buf)
            .expect("serialize failed");
            let store_info = super::StoreInfo::deserialize_from_version(
                &mut std::io::Cursor::new(&buf),
                Version { major: 68, minor: 0 },
            )
            .expect("deserialize failed");
            assert_eq!(store_info.last_object_id, new);
        }
    }

    #[test_case(false; "unencrypted")]
    #[test_case(true; "encrypted")]
    #[fuchsia::test]
    async fn test_large_mutations_in_transaction(encrypted: bool) {
        let fs = test_filesystem().await;
        let crypt = Arc::new(new_insecure_crypt());

        let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");
        let store = root_volume
            .new_volume(
                "test",
                NewChildStoreOptions {
                    options: StoreOptions {
                        crypt: if encrypted { Some(crypt.clone()) } else { None },
                        ..StoreOptions::default()
                    },
                    ..Default::default()
                },
            )
            .await
            .expect("new_volume failed");
        let store_object_id = store.store_object_id();
        let root_dir_id = store.root_directory_object_id();

        let root_dir = Directory::open(&store, root_dir_id).await.expect("open root dir failed");
        let mut transaction = store
            .new_transaction(
                lock_keys![LockKey::object(store_object_id, root_dir_id)],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");

        let file = root_dir
            .create_child_file(&mut transaction, "test_file")
            .await
            .expect("create_child_file failed");

        // Add multiple inline extended attributes to the file, limiting each to
        // MAX_INLINE_XATTR_SIZE, until the total serialized size exceeds
        // DEFAULT_MAX_SERIALIZED_RECORD_SIZE.
        let mut total_size = 0;
        let mut i = 0;
        while total_size <= DEFAULT_MAX_SERIALIZED_RECORD_SIZE {
            let name = format!("attr{i}").into_bytes();
            let mutation = Mutation::replace_or_insert_object(
                ObjectKey::extended_attribute(file.object_id(), name),
                ObjectValue::inline_extended_attribute(vec![0u8; MAX_INLINE_XATTR_SIZE]),
            );
            let mut buf = Vec::new();
            mutation.serialize_into(&mut buf).unwrap();
            total_size += buf.len() as u64;
            transaction.add(store_object_id, mutation);
            i += 1;
        }

        transaction.commit().await.expect("commit should succeed");

        if encrypted {
            store.lock().await.expect("lock failed");
            store.unlock(crypt).await.expect("unlock failed");
        }

        for j in 0..i {
            let name = format!("attr{j}").into_bytes();
            let item = store
                .tree
                .find(&ObjectKey::extended_attribute(file.object_id(), name))
                .await
                .expect("find failed")
                .expect("attr not found");
            assert_eq!(
                item.value,
                ObjectValue::inline_extended_attribute(vec![0u8; MAX_INLINE_XATTR_SIZE])
            );
        }
    }

    #[fuchsia::test(threads = 10)]
    async fn test_unlock_concurrent_with_locked_flush() {
        let (mut hooks, fs_hooks) = Hooks::new();
        let fs = test_filesystem_with_hooks(fs_hooks).await;
        let crypt = Arc::new(new_insecure_crypt());
        let root_vol = root_volume(fs.clone()).await.expect("root_volume failed");

        // Advance the root store's last_object_id past 250 so that any newly allocated
        // encrypted_mutations_object_id uses a 3-byte varint encoding in bincode (instead of 1 byte
        // for INVALID_OBJECT_ID = 0), growing the serialized StoreInfo size during `flush_locked`.
        fs.root_store().update_last_object_id(256);

        let root_store_id = fs.root_store().store_object_id();
        let target_store_id = Arc::new(AtomicU64::new(0));
        let target_store_id_clone = target_store_id.clone();
        let is_end_flush = Arc::new(AtomicBool::new(false));
        let is_end_flush_clone = is_end_flush.clone();
        hooks.set_pre_commit(move |txn| {
            let store_id = target_store_id_clone.load(Ordering::SeqCst);
            if store_id != 0
                && txn
                    .get_object_mutation(
                        root_store_id,
                        ObjectKey::attribute(store_id, AttributeId::DATA, AttributeKey::Attribute),
                    )
                    .is_some()
            {
                is_end_flush_clone.store(true, Ordering::SeqCst);
            }
            Ok(())
        });

        let pause = testing::AsyncPausePoint::default();
        let pause_clone = pause.clone();
        let is_end_flush_clone = is_end_flush.clone();
        hooks.set_before_commit(move || {
            let pause_clone = pause_clone.clone();
            let is_end_flush_clone = is_end_flush_clone.clone();
            async move {
                if is_end_flush_clone.swap(false, Ordering::SeqCst) {
                    pause_clone.pause().await;
                }
            }
        });

        for i in 0..50 {
            let store = root_vol
                .new_volume(
                    &format!("vol_{i}"),
                    NewChildStoreOptions {
                        options: StoreOptions {
                            crypt: Some(crypt.clone()),
                            ..StoreOptions::default()
                        },
                        ..Default::default()
                    },
                )
                .await
                .expect("new_volume failed");
            let root_dir =
                Directory::open(&store, store.root_directory_object_id()).await.expect("open");
            let mut txn = store
                .new_transaction(
                    lock_keys![LockKey::object(store.store_object_id(), root_dir.object_id())],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            root_dir.create_child_file(&mut txn, "f").await.expect("create_child_file failed");
            txn.commit().await.expect("commit failed");

            store.lock().await.expect("lock failed");
            is_end_flush.store(false, Ordering::SeqCst);
            let (ready_rx, go_tx) = pause.arm();
            target_store_id.store(store.store_object_id(), Ordering::SeqCst);

            let store_clone = store.clone();
            let flush_task = fasync::Task::spawn(async move {
                store_clone.flush().await.expect("flush failed");
            });

            ready_rx.await.expect("flush did not reach before_commit");
            let _ = go_tx.send(());
            for _ in 0..(i * 100) {
                std::hint::spin_loop();
            }
            store.unlock_read_only(crypt.clone()).await.expect("unlock_read_only failed");
            store.lock_read_only();
            flush_task.await;
            target_store_id.store(0, Ordering::SeqCst);
        }
        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_object_store_trait() {
        let fs = test_filesystem().await;
        let root_store = fs.root_store();
        let store_trait: &dyn super::ObjectStoreTrait = &*root_store;

        // Test filesystem() and tree() accessors via trait
        let fs_from_trait = store_trait.filesystem();
        assert_eq!(fs_from_trait.block_size(), fs.block_size());

        // Create two objects to test purge and purge_async
        let mut transaction =
            root_store.new_transaction(lock_keys![], Options::default()).await.expect("new_txn");
        let obj1 = ObjectStore::create_object(
            &root_store,
            &mut transaction,
            HandleOptions::default(),
            None,
        )
        .await
        .expect("create_object 1 failed");
        let obj2 = ObjectStore::create_object(
            &root_store,
            &mut transaction,
            HandleOptions::default(),
            None,
        )
        .await
        .expect("create_object 2 failed");
        root_store.add_to_graveyard(&mut transaction, obj1.object_id());
        root_store.add_to_graveyard(&mut transaction, obj2.object_id());
        transaction.commit().await.expect("commit failed");

        let obj1_id = obj1.object_id();
        let obj2_id = obj2.object_id();
        std::mem::drop(obj1);
        std::mem::drop(obj2);

        // Verify objects exist in the tree via trait
        assert!(
            store_trait
                .tree()
                .find(&ObjectKey::object(obj1_id))
                .await
                .expect("find failed")
                .is_some()
        );

        // Test synchronous purge via trait
        store_trait.purge(obj1_id, None).await.expect("purge failed");
        assert!(
            store_trait
                .tree()
                .find(&ObjectKey::object(obj1_id))
                .await
                .expect("find failed")
                .is_none()
        );

        // Test asynchronous purge via trait
        store_trait.purge_async(obj2_id);
        fs.graveyard().wait_for_reap().await;
        assert!(
            store_trait
                .tree()
                .find(&ObjectKey::object(obj2_id))
                .await
                .expect("find failed")
                .is_none()
        );

        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_update_quota_usage() {
        let fs = test_filesystem().await;
        let store = fs.root_store();
        let store_id = store.store_object_id();
        let root_dir_id = store.root_directory_object_id();
        let p1 = ProjectId::new(10).unwrap();
        let p2 = ProjectId::new(20).unwrap();

        let base_attr = ObjectAttributes {
            project_id: None,
            creation_time: Timestamp::zero(),
            modification_time: Timestamp::zero(),
            access_time: Timestamp::zero(),
            change_time: Timestamp::zero(),
            posix_attributes: None,
        };

        // 1. No-op when unchanged (None, None), or same project and same bytes.
        {
            let mut transaction = store
                .new_transaction(lock_keys![], Options::default())
                .await
                .expect("new_transaction failed");
            store.update_quota_usage(&mut transaction, None, None).expect("update_quota_usage");
            let attr = ObjectAttributes { project_id: Some(p1), ..base_attr };
            store
                .update_quota_usage(&mut transaction, Some((&attr, 100)), Some((&attr, 100)))
                .expect("update_quota_usage");
            assert!(transaction.mutations().is_empty());
        }

        // 2. Add node: (None, Some) with p1 and 500 bytes.
        {
            let mut transaction = store
                .new_transaction(lock_keys![], Options::default())
                .await
                .expect("new_transaction failed");
            let new_attr = ObjectAttributes { project_id: Some(p1), ..base_attr };
            store
                .update_quota_usage(&mut transaction, None, Some((&new_attr, 500)))
                .expect("update_quota_usage");
            assert_eq!(
                transaction
                    .get_object_mutation(store_id, ObjectKey::project_usage(root_dir_id, p1))
                    .unwrap()
                    .item
                    .value,
                ObjectValue::BytesAndNodes(BytesAndNodes { bytes: 500, nodes: 1 })
            );
        }

        // 3. Remove node: (Some, None) with p1 and 500 bytes.
        {
            let mut transaction = store
                .new_transaction(lock_keys![], Options::default())
                .await
                .expect("new_transaction failed");
            let old_attr = ObjectAttributes { project_id: Some(p1), ..base_attr };
            store
                .update_quota_usage(&mut transaction, Some((&old_attr, 500)), None)
                .expect("update_quota_usage");
            assert_eq!(
                transaction
                    .get_object_mutation(store_id, ObjectKey::project_usage(root_dir_id, p1))
                    .unwrap()
                    .item
                    .value,
                ObjectValue::BytesAndNodes(BytesAndNodes { bytes: -500, nodes: -1 })
            );
        }

        // 4. Byte delta on same project: 500 -> 800 bytes.
        {
            let mut transaction = store
                .new_transaction(lock_keys![], Options::default())
                .await
                .expect("new_transaction failed");
            let old_attr = ObjectAttributes { project_id: Some(p1), ..base_attr };
            let new_attr = ObjectAttributes { project_id: Some(p1), ..base_attr };
            store
                .update_quota_usage(
                    &mut transaction,
                    Some((&old_attr, 500)),
                    Some((&new_attr, 800)),
                )
                .expect("update_quota_usage");
            assert_eq!(
                transaction
                    .get_object_mutation(store_id, ObjectKey::project_usage(root_dir_id, p1))
                    .unwrap()
                    .item
                    .value,
                ObjectValue::BytesAndNodes(BytesAndNodes { bytes: 300, nodes: 0 })
            );
        }

        // 5. Switching projects: p1 (500 bytes) -> p2 (500 bytes).
        {
            let mut transaction = store
                .new_transaction(lock_keys![], Options::default())
                .await
                .expect("new_transaction failed");
            let old_attr = ObjectAttributes { project_id: Some(p1), ..base_attr };
            let new_attr = ObjectAttributes { project_id: Some(p2), ..base_attr };
            store
                .update_quota_usage(
                    &mut transaction,
                    Some((&old_attr, 500)),
                    Some((&new_attr, 500)),
                )
                .expect("update_quota_usage");
            assert_eq!(
                transaction
                    .get_object_mutation(store_id, ObjectKey::project_usage(root_dir_id, p1))
                    .unwrap()
                    .item
                    .value,
                ObjectValue::BytesAndNodes(BytesAndNodes { bytes: -500, nodes: -1 })
            );
            assert_eq!(
                transaction
                    .get_object_mutation(store_id, ObjectKey::project_usage(root_dir_id, p2))
                    .unwrap()
                    .item
                    .value,
                ObjectValue::BytesAndNodes(BytesAndNodes { bytes: 500, nodes: 1 })
            );
        }

        // 6. FxfsError::TooBig when allocated_size > i64::MAX as u64.
        {
            let mut transaction = store
                .new_transaction(lock_keys![], Options::default())
                .await
                .expect("new_transaction failed");
            let too_big_attr = ObjectAttributes { project_id: Some(p1), ..base_attr };
            assert_matches!(
                store.update_quota_usage(
                    &mut transaction,
                    None,
                    Some((&too_big_attr, (i64::MAX as u64) + 1))
                ),
                Err(e) if e.root_cause().downcast_ref::<FxfsError>() == Some(&FxfsError::TooBig)
            );
        }

        let posix_attributes = |allocated_size: u64, uid, gid| {
            (
                ObjectAttributes {
                    posix_attributes: Some(PosixAttributes { uid, gid, ..Default::default() }),
                    ..base_attr
                },
                allocated_size,
            )
        };
        for (old_attributes, new_attributes, expected) in [
            // Adding a node records user and group usage.
            (
                None,
                Some(posix_attributes(400, 1000, 2000)),
                &[(PosixOwner::User(1000), (400, 1)), (PosixOwner::Group(2000), (400, 1))][..],
            ),
            // Removing a node decrements user and group usage.
            (
                Some(posix_attributes(400, 1000, 2000)),
                None,
                &[(PosixOwner::User(1000), (-400, -1)), (PosixOwner::Group(2000), (-400, -1))],
            ),
            // Byte delta with unchanged owner adjusts bytes only.
            (
                Some(posix_attributes(400, 1000, 2000)),
                Some(posix_attributes(650, 1000, 2000)),
                &[(PosixOwner::User(1000), (250, 0)), (PosixOwner::Group(2000), (250, 0))],
            ),
            // Changing uid while keeping gid unchanged transfers user usage without mutating group.
            (
                Some(posix_attributes(400, 1000, 2000)),
                Some(posix_attributes(400, 1001, 2000)),
                &[(PosixOwner::User(1000), (-400, -1)), (PosixOwner::User(1001), (400, 1))],
            ),
        ] {
            let mut transaction = store
                .new_transaction(lock_keys![], Options::default())
                .await
                .expect("new_transaction failed");
            store
                .update_quota_usage(
                    &mut transaction,
                    old_attributes.as_ref().map(|(a, s)| (a, *s)),
                    new_attributes.as_ref().map(|(a, s)| (a, *s)),
                )
                .expect("update_quota_usage");
            assert_eq!(transaction.mutations().len(), expected.len());
            for &(owner, (bytes, nodes)) in expected {
                assert_eq!(
                    transaction
                        .get_object_mutation(
                            store_id,
                            ObjectKey::posix_owner_usage(root_dir_id, owner),
                        )
                        .unwrap()
                        .item
                        .value,
                    ObjectValue::BytesAndNodes(BytesAndNodes { bytes, nodes }),
                );
            }
        }

        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_project_on_symlink() {
        let fs = test_filesystem().await;
        let store = fs.root_store();
        let store_id = store.store_object_id();
        let root_dir_id = store.root_directory_object_id();
        let p1 = ProjectId::new(10).unwrap();

        let root_dir = Directory::open(&store, root_dir_id).await.expect("open root dir failed");
        let mut transaction = store
            .new_transaction(lock_keys![LockKey::object(store_id, root_dir_id)], Options::default())
            .await
            .expect("new_transaction failed");
        let symlink_id = root_dir
            .create_symlink(&mut transaction, b"target", "symlink")
            .await
            .expect("create_symlink failed");
        transaction.commit().await.expect("commit failed");

        // Setting a project on a symlink must fail with NotSupported.
        let err = store
            .set_project_for_node(symlink_id, p1)
            .await
            .expect_err("setting project on symlink should fail");
        assert_eq!(err.root_cause().downcast_ref::<FxfsError>(), Some(&FxfsError::NotSupported));

        // Clearing an unprojected symlink should succeed.
        store
            .clear_project_for_node(symlink_id)
            .await
            .expect("clear_project_for_node on unprojected symlink should succeed");

        fs.close().await.expect("close failed");
    }
    /// Test wrapper around an existing `Layer` that forces `key_exists` to return a fixed
    /// `Existence` (e.g. simulating a near-saturated bloom filter or exhausted 32-bit ID space)
    /// while delegating `seek` to the underlying layer.
    struct FixedExistenceLayer {
        inner: Arc<dyn Layer<ObjectKey, ObjectValue>>,
        existence: Existence,
        key_exists_calls: AtomicUsize,
        seek_calls: AtomicUsize,
    }

    impl FixedExistenceLayer {
        fn new(inner: Arc<dyn Layer<ObjectKey, ObjectValue>>, existence: Existence) -> Self {
            Self {
                inner,
                existence,
                key_exists_calls: AtomicUsize::new(0),
                seek_calls: AtomicUsize::new(0),
            }
        }
    }

    #[async_trait]
    impl Layer<ObjectKey, ObjectValue> for FixedExistenceLayer {
        fn handle(&self) -> Option<&dyn LayerObject> {
            self.inner.handle()
        }

        async fn seek(
            &self,
            bound: Bound<&ObjectKey>,
        ) -> Result<BoxedLayerIterator<'_, ObjectKey, ObjectValue>, anyhow::Error> {
            self.seek_calls.fetch_add(1, Ordering::Relaxed);
            self.inner.seek(bound).await
        }

        fn len(&self) -> usize {
            self.inner.len()
        }

        fn maybe_contains_key(&self, key: &ObjectKey) -> MaybeContainsKey {
            self.inner.maybe_contains_key(key)
        }

        fn has_bloom_filter(&self) -> bool {
            self.inner.has_bloom_filter()
        }

        async fn key_exists(&self, _key: &ObjectKey) -> Result<Existence, anyhow::Error> {
            self.key_exists_calls.fetch_add(1, Ordering::Relaxed);
            Ok(self.existence)
        }

        fn lock(&self) -> Option<Arc<DropEvent>> {
            self.inner.lock()
        }

        async fn close(&self) {
            self.inner.close().await;
        }

        fn get_version(&self) -> Version {
            self.inner.get_version()
        }
    }

    #[fuchsia::test]
    async fn test_low_32_bit_object_id_exact_fallback_on_saturated_key_exists() {
        let fs = test_filesystem().await;
        let root_vol = root_volume(fs.clone()).await.expect("root_volume failed");
        let store = root_vol
            .new_volume(
                "low32",
                NewChildStoreOptions { low_32_bit_object_ids: true, ..Default::default() },
            )
            .await
            .expect("new_volume failed");

        let root_dir =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open failed");
        let mut txn = store
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), root_dir.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        let live_file = root_dir.create_child_file(&mut txn, "live").await.expect("create failed");
        let to_tombstone =
            root_dir.create_child_file(&mut txn, "tomb").await.expect("create failed");
        txn.commit().await.expect("commit failed");
        let live_id = live_file.object_id();
        let tomb_id = to_tombstone.object_id();

        // Unlink and purge `tomb` through the public graveyard path so its `ObjectValue::None`
        // tombstone lands alongside `live` in the sealed layer.
        {
            let mut context = root_dir
                .acquire_context_for_replace(None, "tomb", true, &[])
                .await
                .expect("acquire_context_for_replace failed");
            replace_child(&mut context.transaction, None, (&root_dir, "tomb"))
                .await
                .expect("replace_child failed");
            context.transaction.commit().await.expect("unlink commit failed");
        }
        store.tombstone_object(tomb_id, Options::default(), None).await.expect("tombstone failed");

        // Wrap the layer with `FixedExistenceLayer(MaybeExists)` as a deterministic proxy for
        // stacked or pre-existing high-FP bloom filters causing 32 consecutive false positives.
        store.tree().seal();
        let orig_layers: Vec<Arc<dyn Layer<ObjectKey, ObjectValue>>> =
            store.tree().immutable_layer_set().layers.iter().map(|l| (**l).clone()).collect();
        assert_eq!(orig_layers.len(), 1);
        let wrapped =
            Arc::new(FixedExistenceLayer::new(orig_layers[0].clone(), Existence::MaybeExists));
        store.tree().set_layers(vec![wrapped.clone() as Arc<dyn Layer<ObjectKey, ObjectValue>>]);

        // Deterministic proxy for a random low-32-bit candidate colliding with an existing live or
        // tombstoned object ID (~2 / 2^32 chance via `create_object`): both must be reported in use.
        let layer_set = store.tree().layer_set();
        assert!(ObjectStore::object_id_exists_exact(&layer_set, live_id).await.unwrap());
        assert!(ObjectStore::object_id_exists_exact(&layer_set, tomb_id).await.unwrap());
        drop(layer_set);

        let probes_before = wrapped.key_exists_calls.load(Ordering::Relaxed);
        let seeks_before = wrapped.seek_calls.load(Ordering::Relaxed);
        let mut txn = store.new_transaction(lock_keys![], Options::default()).await.unwrap();
        let created = ObjectStore::create_object(&store, &mut txn, HandleOptions::default(), None)
            .await
            .expect("create_object failed");
        assert_ne!(created.object_id(), INVALID_OBJECT_ID);
        assert!(created.object_id() <= u32::MAX as u64);
        assert!(
            wrapped.key_exists_calls.load(Ordering::Relaxed) - probes_before
                >= MAX_FAST_LOW_32_BIT_ID_ATTEMPTS + 1
        );
        assert!(
            wrapped.seek_calls.load(Ordering::Relaxed) > seeks_before,
            "expected fallback exact seek after fast probes hit MaybeExists"
        );
        drop(txn);

        // Two-layer check through `create_object`: after 32 fast probes hit `MaybeExists` on the
        // second layer, the exact fallback must skip seeking the healthy `Missing` layer.
        let missing_layer =
            Arc::new(FixedExistenceLayer::new(orig_layers[0].clone(), Existence::Missing));
        let maybe_layer =
            Arc::new(FixedExistenceLayer::new(orig_layers[0].clone(), Existence::MaybeExists));
        store.tree().set_layers(vec![
            missing_layer.clone() as Arc<dyn Layer<ObjectKey, ObjectValue>>,
            maybe_layer.clone() as Arc<dyn Layer<ObjectKey, ObjectValue>>,
        ]);
        let mut txn = store.new_transaction(lock_keys![], Options::default()).await.unwrap();
        ObjectStore::create_object(&store, &mut txn, HandleOptions::default(), None)
            .await
            .expect("create_object two-layer failed");
        assert_eq!(missing_layer.seek_calls.load(Ordering::Relaxed), 0);
        assert!(maybe_layer.seek_calls.load(Ordering::Relaxed) >= 1);
        drop(txn);

        store.tree().set_layers(orig_layers);
        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_low_32_bit_object_id_exhaustion_returns_no_space() {
        // Unreachable under realistic storage sizes (~4B objects); retained solely to verify the
        // bounded probe safeguard fails with `NoSpace` instead of hanging indefinitely.
        let fs = test_filesystem().await;
        let root_vol = root_volume(fs.clone()).await.expect("root_volume failed");
        let store = root_vol
            .new_volume(
                "low32_full",
                NewChildStoreOptions { low_32_bit_object_ids: true, ..Default::default() },
            )
            .await
            .expect("new_volume failed");
        store.flush().await.expect("flush failed");
        let orig_layers = store.tree().immutable_layer_set().layers;
        assert_eq!(orig_layers.len(), 1);
        let persistent_layer: Arc<dyn Layer<ObjectKey, ObjectValue>> = (*orig_layers[0]).clone();
        drop(orig_layers);

        let wrapped =
            Arc::new(FixedExistenceLayer::new(persistent_layer.clone(), Existence::Exists));
        store.tree().set_layers(vec![wrapped.clone() as Arc<dyn Layer<ObjectKey, ObjectValue>>]);

        let mut txn = store.new_transaction(lock_keys![], Options::default()).await.unwrap();
        let err = ObjectStore::create_object(&store, &mut txn, HandleOptions::default(), None)
            .await
            .err()
            .expect("expected exhaustion error instead of hanging");
        assert!(FxfsError::NoSpace.matches(&err), "expected NoSpace, got {err:?}");
        assert_eq!(
            wrapped.key_exists_calls.load(Ordering::Relaxed),
            MAX_FAST_LOW_32_BIT_ID_ATTEMPTS + MAX_EXACT_LOW_32_BIT_ID_ATTEMPTS
        );
        drop(txn);

        store.tree().set_layers(vec![persistent_layer]);
        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_allocate_object_ids() {
        let commit_file = async |store: &Arc<ObjectStore>, raw_oid: u64| {
            let root_dir = Directory::open(store, store.root_directory_object_id()).await.unwrap();
            let mut txn = store
                .new_transaction(
                    lock_keys![LockKey::object(store.store_object_id(), root_dir.object_id())],
                    Options::default(),
                )
                .await
                .unwrap();
            let oid = std::num::NonZero::new(raw_oid).unwrap();
            let enc_options = if let Some(crypt) = store.crypt() {
                let (fxfs_key, unwrapped_key) =
                    crypt.create_key(oid.get(), KeyPurpose::Data).await.unwrap();
                Some(ObjectEncryptionOptions {
                    key_id: VOLUME_DATA_KEY_ID,
                    key: EncryptionKey::Fxfs(fxfs_key),
                    unwrapped_key: Some(unwrapped_key),
                })
            } else {
                None
            };
            let handle = ObjectStore::create_object_with_id(
                store,
                &mut txn,
                super::ReservedId::new(store, oid),
                HandleOptions::default(),
                enc_options,
            )
            .unwrap();
            root_dir.add_child_file(&mut txn, &format!("f_{}", oid.get()), &handle).await.unwrap();
            txn.commit().await.unwrap();
        };

        let fs = test_filesystem().await;
        assert!(!fs.journal().is_terminated());
        let root_vol = root_volume(fs.clone()).await.unwrap();

        // 1. Unencrypted store: count == 0, sequential batch allocation, and out-of-order commits.
        let unenc_store =
            root_vol.new_volume("unenc", NewChildStoreOptions::default()).await.unwrap();
        assert!(unenc_store.allocate_object_ids(0).await.unwrap().is_empty());
        let base_id = unenc_store.last_object_id().unwrap();
        let batch = unenc_store.allocate_object_ids(3).await.unwrap();
        let raw = batch.release();
        assert_eq!(raw, vec![base_id + 1, base_id + 2, base_id + 3]);
        assert_eq!(unenc_store.last_object_id(), Some(base_id + 3));
        for &oid in raw.iter().rev() {
            commit_file(&unenc_store, oid).await;
        }
        for oid in &raw {
            assert!(unenc_store.tree().find(&ObjectKey::object(*oid)).await.unwrap().is_some());
        }

        // 2. Encrypted store: batch allocation spanning cipher roll (including partial batch if
        // rolling fails with NoSpace) + out-of-order replay + fsck, and `FxfsError::Unavailable`
        // when locked (`LastObjectId::Pending`).
        let crypt: Arc<dyn Crypt> = Arc::new(new_insecure_crypt());
        let enc_store = root_vol
            .new_volume(
                "enc",
                NewChildStoreOptions {
                    options: StoreOptions { crypt: Some(crypt.clone()) },
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let enc_store_id = enc_store.store_object_id();
        assert!(enc_store.allocate_object_ids(0).await.unwrap().is_empty());

        // Force `try_get_next` to allocate one last ID in epoch 0 (`0xffffffff`) before needing a
        // cipher roll.
        {
            let mut last_object_id = enc_store.last_object_id.lock();
            match &mut *last_object_id {
                LastObjectId::Encrypted { id, .. } => {
                    assert_eq!(*id & OBJECT_ID_HI_MASK, 0);
                    *id |= 0xffff_fffe;
                }
                _ => unreachable!(),
            }
        }

        // If rolling fails with `NoSpace` mid-batch, the already-allocated epoch-0 ID is returned;
        // a subsequent call when 0 IDs can be allocated fails with `NoSpace`.
        let mut enc_ids = Vec::new();
        let partial = {
            let _hold = fs.allocator().reserve_with(None, |limit| limit);
            let partial = enc_store.allocate_object_ids(5).await.unwrap();
            assert_eq!(partial.len(), 1);
            assert_eq!(partial.ids()[0] & OBJECT_ID_HI_MASK, 0);
            enc_ids.push(partial.ids()[0]);
            let err = enc_store.allocate_object_ids(4).await.unwrap_err();
            assert!(FxfsError::NoSpace.matches(&err), "expected NoSpace, got {err:?}");
            partial.release()
        };
        commit_file(&enc_store, partial[0]).await;

        let batch_e1 = enc_store.allocate_object_ids(4).await.unwrap().release();
        assert_eq!(batch_e1.len(), 4);
        for &oid in &batch_e1 {
            assert_eq!(oid & OBJECT_ID_HI_MASK, 1u64 << 32);
            enc_ids.push(oid);
        }
        assert_eq!(enc_store.last_object_id(), Some((1u64 << 32) | 3));

        // Second encrypted store: a single `allocate_object_ids(5)` call spans epoch 0 -> epoch 1,
        // and we commit epoch-1 IDs before the epoch-0 ID so replay exercises out-of-order epochs.
        let enc_span_store = root_vol
            .new_volume(
                "enc_span",
                NewChildStoreOptions {
                    options: StoreOptions { crypt: Some(crypt.clone()) },
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let enc_span_store_id = enc_span_store.store_object_id();
        {
            let mut last_object_id = enc_span_store.last_object_id.lock();
            match &mut *last_object_id {
                LastObjectId::Encrypted { id, .. } => {
                    assert_eq!(*id & OBJECT_ID_HI_MASK, 0);
                    *id |= 0xffff_fffe;
                }
                _ => unreachable!(),
            }
        }
        let span_batch = enc_span_store.allocate_object_ids(5).await.unwrap();
        assert_eq!(span_batch.len(), 5);
        assert_eq!(span_batch.ids()[0] & OBJECT_ID_HI_MASK, 0);
        for &oid in &span_batch.ids()[1..] {
            assert_eq!(oid & OBJECT_ID_HI_MASK, 1u64 << 32);
        }
        let span_ids = span_batch.release();
        for &oid in span_ids.iter().rev() {
            commit_file(&enc_span_store, oid).await;
        }
        for oid in batch_e1 {
            commit_file(&enc_store, oid).await;
        }

        // 3. Low32Bit store: batch reservation, dropping `ReservedIds` unreserves in bulk,
        // `unreserve_object_ids`, commit unreserve, abort unreserve, `drain_unreserved`, and
        // `NoSpace` behavior.
        let low32_store = root_vol
            .new_volume(
                "low32",
                NewChildStoreOptions { low_32_bit_object_ids: true, ..Default::default() },
            )
            .await
            .unwrap();
        let dropped_batch = low32_store.allocate_object_ids(3).await.unwrap();
        let dropped_raw = dropped_batch.ids().to_vec();
        assert_eq!(dropped_raw.len(), 3);
        for &oid in &dropped_raw {
            assert!(low32_store.last_object_id.lock().is_reserved(oid));
        }
        drop(dropped_batch);

        let batch = low32_store.allocate_object_ids(5).await.unwrap();
        assert_eq!(batch.len(), 5);
        let raw_low32 = batch.release();
        let unique_low32: std::collections::HashSet<u64> = raw_low32.iter().copied().collect();
        assert_eq!(unique_low32.len(), 5);
        for &oid in &raw_low32 {
            assert_ne!(oid, INVALID_OBJECT_ID);
            assert!(oid <= u32::MAX as u64);
            assert!(low32_store.last_object_id.lock().is_reserved(oid));
        }

        // Committing unreserves via `apply_mutation`; aborting unreserves via `drop_mutation`;
        // remaining unused IDs are returned via `unreserve_object_ids`.
        commit_file(&low32_store, raw_low32[0]).await;
        {
            let aborted_raw = raw_low32[1];
            let mut txn = low32_store
                .new_transaction(
                    lock_keys![LockKey::object(low32_store.store_object_id(), aborted_raw)],
                    Options::default(),
                )
                .await
                .unwrap();
            txn.add(
                low32_store.store_object_id(),
                Mutation::insert_object(
                    ObjectKey::object(aborted_raw),
                    ObjectValue::Object {
                        kind: ObjectKind::File { refs: 1 },
                        attributes: ObjectAttributes::default(),
                        legacy_allocated_size: 0,
                    },
                ),
            );
            drop(txn);
        }
        low32_store.unreserve_object_ids(raw_low32[2..].iter().copied());

        // `drain_unreserved` clears all unreserved IDs from the reserved map.
        low32_store.last_object_id.lock().drain_unreserved();
        for &oid in raw_low32.iter().chain(&dropped_raw) {
            assert!(!low32_store.last_object_id.lock().is_reserved(oid));
        }

        // Exhaustion (`NoSpace`) on `Low32Bit`: fails with `NoSpace` when 0 IDs are allocated.
        low32_store.flush().await.unwrap();
        let orig_layers: Vec<Arc<dyn Layer<ObjectKey, ObjectValue>>> =
            low32_store.tree().immutable_layer_set().layers.iter().map(|l| (**l).clone()).collect();
        let wrapped = Arc::new(FixedExistenceLayer::new(orig_layers[0].clone(), Existence::Exists));
        low32_store.tree().set_layers(vec![wrapped as Arc<dyn Layer<ObjectKey, ObjectValue>>]);
        let err = low32_store.allocate_object_ids(2).await.unwrap_err();
        assert!(FxfsError::NoSpace.matches(&err), "expected NoSpace, got {err:?}");
        low32_store.tree().set_layers(orig_layers);

        // Lock `enc` store and verify `allocate_object_ids` fails with `Unavailable`, then reopen
        // the filesystem to exercise journal replay of out-of-order epochs + `fsck`.
        enc_store.lock().await.unwrap();
        assert!(
            FxfsError::Unavailable.matches(&enc_store.allocate_object_ids(1).await.unwrap_err())
        );

        drop((unenc_store, low32_store, enc_store, enc_span_store, root_vol));
        fs.close().await.unwrap();
        assert!(fs.journal().is_terminated());

        let device = fs.take_device().await;
        device.reopen(false);
        let fs = FxFilesystem::open(device).await.unwrap();
        let root_vol = root_volume(fs.clone()).await.unwrap();
        for (name, store_id, expected_ids) in
            [("enc", enc_store_id, enc_ids), ("enc_span", enc_span_store_id, span_ids)]
        {
            let reopened = root_vol
                .volume(name, StoreOptions { crypt: Some(crypt.clone()), ..Default::default() })
                .await
                .unwrap();
            assert_eq!(reopened.last_object_id(), Some((1u64 << 32) | 3));
            for oid in expected_ids {
                assert!(reopened.tree().find(&ObjectKey::object(oid)).await.unwrap().is_some());
            }
            fsck_volume(&fs, store_id, None).await.expect("fsck_volume failed");
        }
        fsck(fs.clone()).await.expect("fsck failed");
        drop(root_vol);
        fs.close().await.unwrap();
    }

    #[test]
    fn test_legacy_object_migration_preserves_allocated_size() {
        let attrs_v49 = ObjectAttributesV49 {
            creation_time: Timestamp::from_nanos(100),
            modification_time: Timestamp::from_nanos(200),
            project_id: Some(ProjectId::new(7).unwrap()),
            posix_attributes: None,
            allocated_size: 16384,
            access_time: Timestamp::from_nanos(300),
            change_time: Timestamp::from_nanos(400),
        };
        let v65 = ObjectValueV65::Object {
            kind: ObjectKindV62::File { refs: 3 },
            attributes: attrs_v49.clone(),
        };
        let v66: ObjectValueV66 = v65.into();
        let v68: ObjectValueV68 = v66.into();
        let v69: ObjectValueV69 = v68.into();
        let v70: ObjectValue = v69.into();
        assert_eq!(
            v70,
            ObjectValue::Object {
                kind: ObjectKind::File { refs: 3 },
                attributes: ObjectAttributes {
                    creation_time: attrs_v49.creation_time,
                    modification_time: attrs_v49.modification_time,
                    project_id: attrs_v49.project_id,
                    posix_attributes: attrs_v49.posix_attributes,
                    access_time: attrs_v49.access_time,
                    change_time: attrs_v49.change_time,
                },
                legacy_allocated_size: 16384,
            }
        );
    }

    #[fuchsia::test]
    async fn test_allocated_size_split_across_layers_and_major_compaction() {
        let device = DeviceHolder::new(FakeDevice::new(8192, 4096));
        let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
        let root_vol = root_volume(fs.clone()).await.expect("root_volume failed");
        let store = root_vol
            .new_volume("test", NewChildStoreOptions::default())
            .await
            .expect("new_volume failed");
        let store_id = store.store_object_id();
        let root_dir_id = store.root_directory_object_id();
        let root_dir = Directory::open(&store, root_dir_id).await.unwrap();
        let p1 = ProjectId::new(11).unwrap();
        let p2 = ProjectId::new(12).unwrap();

        let (object_id, legacy_id) = {
            let mut txn = store
                .new_transaction(
                    lock_keys![LockKey::object(store_id, root_dir_id)],
                    Options::default(),
                )
                .await
                .unwrap();
            let file = root_dir.create_child_file(&mut txn, "f").await.unwrap();
            let legacy_file = root_dir.create_child_file(&mut txn, "legacy").await.unwrap();
            let mut legacy_mutation = txn
                .get_object_mutation(store_id, ObjectKey::object(legacy_file.object_id()))
                .unwrap()
                .clone();
            if let ObjectValue::Object { legacy_allocated_size, .. } =
                &mut legacy_mutation.item.value
            {
                *legacy_allocated_size = 4096;
            } else {
                panic!("Unexpected object value");
            }
            txn.add(store_id, Mutation::ObjectStore(legacy_mutation));
            txn.commit().await.unwrap();
            (file.object_id(), legacy_file.object_id())
        };
        assert_eq!(store.get_allocated_size(legacy_id, 4096).await.unwrap(), 4096);
        // Warm `TreeCache` with the pre-split `Object` record to verify major compaction clears
        // stale `legacy_allocated_size` entries from the cache.
        assert_matches!(
            store.tree().find_value(&ObjectKey::object(legacy_id)).await.unwrap().unwrap(),
            ObjectValue::Object { legacy_allocated_size: 4096, .. }
        );
        store.flush_with_reason(FlushReason::Journal(ForceMajor::True)).await.unwrap();
        // Major compaction splits `legacy_allocated_size` into an explicit `AllocatedSize` key.
        assert_matches!(
            store.tree().find_value(&ObjectKey::object(legacy_id)).await.unwrap().unwrap(),
            ObjectValue::Object { legacy_allocated_size: 0, .. }
        );
        assert_eq!(
            store.tree().find_value(&ObjectKey::allocated_size(legacy_id)).await.unwrap(),
            Some(ObjectValue::AllocatedSize(4096))
        );
        // Set `legacy_id` back to 0 allocated size (0 extents) so fsck passes below.
        {
            let mut txn = store
                .new_transaction(
                    lock_keys![LockKey::object(store_id, legacy_id)],
                    Options::default(),
                )
                .await
                .unwrap();
            store.update_allocated_size(&mut txn, legacy_id, 0, 4096).await.unwrap();
            txn.commit().await.unwrap();
        }
        assert_eq!(
            store.tree().find_value(&ObjectKey::allocated_size(legacy_id)).await.unwrap(),
            Some(ObjectValue::AllocatedSize(0))
        );
        assert_eq!(store.get_allocated_size(legacy_id, 9999).await.unwrap(), 0);

        // Write 8192 bytes: creates `ObjectKey::allocated_size` without rewriting `Object`.
        let handle =
            ObjectStore::open_object(&store, object_id, HandleOptions::default()).await.unwrap();
        {
            let mut buf = handle.allocate_buffer(8192).await;
            buf.as_mut_ptr_slice().fill(0xab);
            handle.write_or_append(Some(0), buf.as_ref()).await.unwrap();
        }
        assert_eq!(store.get_allocated_size(object_id, 0).await.unwrap(), 8192);
        assert_eq!(handle.get_properties().await.unwrap().allocated_size, 8192);

        // Assign `p1`, update `mtime`, truncate to 4096, and reassign `p1 -> p2`.
        let new_mtime = Timestamp::from_nanos(999_999);
        {
            let mut txn = store
                .new_transaction(
                    lock_keys![
                        LockKey::object(store_id, object_id),
                        LockKey::ProjectId { store_object_id: store_id, project_id: p1 },
                    ],
                    Options::default(),
                )
                .await
                .unwrap();
            let attrs = fidl_fuchsia_io::MutableNodeAttributes {
                modification_time: Some(new_mtime.as_nanos()),
                ..Default::default()
            };
            store
                .update_attributes_internal(&mut txn, object_id, Some(&attrs), None, Some(Some(p1)))
                .await
                .unwrap();
            txn.commit().await.unwrap();
        }
        handle.truncate(4096).await.unwrap();
        {
            let mut txn = store
                .new_transaction(
                    lock_keys![
                        LockKey::object(store_id, object_id),
                        LockKey::ProjectId { store_object_id: store_id, project_id: p1 },
                        LockKey::ProjectId { store_object_id: store_id, project_id: p2 },
                    ],
                    Options::default(),
                )
                .await
                .unwrap();
            store
                .update_attributes_internal(&mut txn, object_id, None, None, Some(Some(p2)))
                .await
                .unwrap();
            txn.commit().await.unwrap();
        }

        // `ObjectKey::allocated_size` (4096 after `truncate(4096)`) overrides any non-zero
        // `legacy_allocated_size` passed from `ObjectValue::Object`.
        assert_eq!(handle.get_properties().await.unwrap().allocated_size, 4096);
        assert_eq!(store.get_allocated_size(object_id, 9999).await.unwrap(), 4096);
        assert_eq!(
            store.tree().find_value(&ObjectKey::project_usage(root_dir_id, p1)).await.unwrap(),
            None
        );
        assert_eq!(
            store.tree().find_value(&ObjectKey::project_usage(root_dir_id, p2)).await.unwrap(),
            Some(ObjectValue::BytesAndNodes(BytesAndNodes { bytes: 4096, nodes: 1 }))
        );

        // Journal replay preserves both `Object` attributes and separate `AllocatedSize`.
        drop(handle);
        drop(root_dir);
        fs.sync(SyncOptions { flush_device: true, ..Default::default() }).await.unwrap();
        let snapshot = fs.device().snapshot().unwrap();
        drop(store);
        drop(root_vol);
        fs.close().await.unwrap();

        let replayed = FxFilesystem::open(snapshot).await.expect("replay open failed");
        let replayed_vol = root_volume(replayed.clone()).await.unwrap();
        let replayed_store = replayed_vol.volume("test", StoreOptions::default()).await.unwrap();
        assert_matches!(
            replayed_store.tree().find_value(&ObjectKey::object(object_id)).await.unwrap().unwrap(),
            ObjectValue::Object {
                attributes: ObjectAttributes { modification_time, project_id, .. },
                legacy_allocated_size: 0,
                ..
            } if modification_time == new_mtime && project_id == Some(p2)
        );
        assert_eq!(
            replayed_store.tree().find_value(&ObjectKey::allocated_size(object_id)).await.unwrap(),
            Some(ObjectValue::AllocatedSize(4096))
        );
        assert_eq!(replayed_store.get_allocated_size(object_id, 9999).await.unwrap(), 4096);
        fsck_volume(&replayed, store_id, None).await.unwrap();
        fsck(replayed.clone()).await.unwrap();
        drop(replayed_store);
        drop(replayed_vol);
        replayed.close().await.unwrap();
    }

    async fn insert_raw_files(
        root_dir: &Directory<ObjectStore>,
        crypt: &dyn Crypt,
        raw_ids: &[u64],
    ) {
        let store = root_dir.store();
        let store_id = store.store_object_id();
        let root_id = root_dir.object_id();
        let now = Timestamp::now();
        for (idx, &raw_id) in raw_ids.iter().enumerate() {
            let mut transaction = store
                .new_transaction(
                    lock_keys![
                        LockKey::object(store_id, root_id),
                        LockKey::object(store_id, raw_id),
                    ],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            let (key, _) = crypt.create_key(raw_id, KeyPurpose::Data).await.unwrap();
            transaction.add(
                store_id,
                Mutation::replace_or_insert_object(
                    ObjectKey::keys(raw_id),
                    ObjectValue::keys(vec![(VOLUME_DATA_KEY_ID, EncryptionKey::Fxfs(key))].into()),
                ),
            );
            transaction.add(
                store_id,
                Mutation::insert_object(
                    ObjectKey::object(raw_id),
                    ObjectValue::file(1, now, now, now, now, None, None),
                ),
            );
            transaction.add(
                store_id,
                Mutation::insert_object(
                    ObjectKey::attribute(raw_id, AttributeId::DATA, AttributeKey::Attribute),
                    ObjectValue::attribute(0, false),
                ),
            );
            transaction.add(
                store_id,
                Mutation::replace_or_insert_object(
                    ObjectKey::child(root_id, &format!("raw_{idx}"), root_dir.dir_type()),
                    ObjectValue::child(raw_id, ObjectDescriptor::File),
                ),
            );
            transaction.commit().await.expect("commit raw object failed");
        }
    }

    #[fuchsia::test]
    async fn test_new_volume_explicit_root_and_graveyard_low_32_bit() {
        let fs = test_filesystem().await;
        let crypt: Arc<dyn Crypt> = Arc::new(new_insecure_crypt());
        let root_vol = root_volume(fs.clone()).await.unwrap();
        const EXPLICIT_ROOT_ID: u64 = 3;
        const EXPLICIT_GRAVEYARD_ID: u64 = 5000;
        let store = root_vol
            .new_volume(
                "vol",
                NewChildStoreOptions {
                    options: StoreOptions { crypt: Some(crypt.clone()), ..StoreOptions::default() },
                    low_32_bit_object_ids: true,
                    root_directory_object_id: NonZero::new(EXPLICIT_ROOT_ID),
                    graveyard_directory_object_id: NonZero::new(EXPLICIT_GRAVEYARD_ID),
                    ..NewChildStoreOptions::default()
                },
            )
            .await
            .expect("new_volume failed");
        let store_id = store.store_object_id();
        assert_eq!(store.root_directory_object_id(), EXPLICIT_ROOT_ID);
        assert_eq!(store.graveyard_directory_object_id(), EXPLICIT_GRAVEYARD_ID);

        // Also verify specifying only one explicit ID leaves the other auto-allocated cleanly.
        let root_only = root_vol
            .new_volume(
                "root_only",
                NewChildStoreOptions {
                    options: StoreOptions { crypt: Some(crypt.clone()), ..StoreOptions::default() },
                    low_32_bit_object_ids: true,
                    root_directory_object_id: NonZero::new(EXPLICIT_ROOT_ID),
                    ..NewChildStoreOptions::default()
                },
            )
            .await
            .expect("new_volume root_only failed");
        assert_eq!(root_only.root_directory_object_id(), EXPLICIT_ROOT_ID);
        assert_ne!(root_only.graveyard_directory_object_id(), INVALID_OBJECT_ID);
        assert_ne!(root_only.graveyard_directory_object_id(), EXPLICIT_ROOT_ID);
        assert!(u32::try_from(root_only.graveyard_directory_object_id()).is_ok());

        let graveyard_only = root_vol
            .new_volume(
                "graveyard_only",
                NewChildStoreOptions {
                    options: StoreOptions { crypt: Some(crypt.clone()), ..StoreOptions::default() },
                    low_32_bit_object_ids: true,
                    graveyard_directory_object_id: NonZero::new(EXPLICIT_GRAVEYARD_ID),
                    ..NewChildStoreOptions::default()
                },
            )
            .await
            .expect("new_volume graveyard_only failed");
        assert_eq!(graveyard_only.graveyard_directory_object_id(), EXPLICIT_GRAVEYARD_ID);
        assert_ne!(graveyard_only.root_directory_object_id(), INVALID_OBJECT_ID);
        assert_ne!(graveyard_only.root_directory_object_id(), EXPLICIT_GRAVEYARD_ID);
        assert!(u32::try_from(graveyard_only.root_directory_object_id()).is_ok());
        drop(root_only);
        drop(graveyard_only);

        // Simulate migration inserting raw 32-bit object IDs directly into the store without
        // reserving them through `LastObjectId::Low32Bit`.
        let root_dir = Directory::open(&store, EXPLICIT_ROOT_ID).await.expect("open root");
        let raw_ids = [1u64, 2, 4, 5, 100, u32::MAX as u64];
        insert_raw_files(&root_dir, crypt.as_ref(), &raw_ids).await;

        // Creating a new child file after migration must allocate a free low-32-bit ID.
        let new_file_id = {
            let mut transaction = store
                .new_transaction(
                    lock_keys![LockKey::object(store_id, EXPLICIT_ROOT_ID)],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            let handle =
                root_dir.create_child_file(&mut transaction, "post_migration").await.unwrap();
            transaction.commit().await.expect("commit failed");
            handle.object_id()
        };
        assert!(u32::try_from(new_file_id).is_ok());
        assert_ne!(new_file_id, EXPLICIT_ROOT_ID);
        assert_ne!(new_file_id, EXPLICIT_GRAVEYARD_ID);
        assert!(!raw_ids.contains(&new_file_id));

        // Verify journal replay (without flushing the volume first) preserves root & graveyard.
        drop(root_dir);
        fs.sync(SyncOptions { flush_device: true, ..Default::default() }).await.unwrap();
        let snapshot = fs.device().snapshot().unwrap();
        drop(store);
        drop(root_vol);
        fs.close().await.unwrap();

        let replayed = FxFilesystem::open(snapshot).await.expect("replay open failed");
        let replayed_vol = root_volume(replayed.clone()).await.unwrap();
        let replayed_store = replayed_vol
            .volume("vol", StoreOptions { crypt: Some(crypt.clone()), ..StoreOptions::default() })
            .await
            .expect("open volume after replay failed");
        assert_eq!(replayed_store.root_directory_object_id(), EXPLICIT_ROOT_ID);
        assert_eq!(replayed_store.graveyard_directory_object_id(), EXPLICIT_GRAVEYARD_ID);
        fsck_volume_with_options(
            &replayed,
            &FsckOptions { fail_on_warning: true, ..Default::default() },
            store_id,
            Some(crypt.clone()),
        )
        .await
        .expect("fsck after replay failed");

        // Flush, remount, and re-verify fsck after compaction.
        replayed_store.flush().await.expect("flush failed");
        drop(replayed_store);
        drop(replayed_vol);
        replayed.close().await.unwrap();
        let device = replayed.take_device().await;
        device.reopen(false);
        let reopened = FxFilesystem::open(device).await.expect("reopen failed");
        let reopened_vol = root_volume(reopened.clone()).await.unwrap();
        let reopened_store = reopened_vol
            .volume("vol", StoreOptions { crypt: Some(crypt.clone()), ..StoreOptions::default() })
            .await
            .expect("open volume after flush failed");
        assert_eq!(reopened_store.root_directory_object_id(), EXPLICIT_ROOT_ID);
        assert_eq!(reopened_store.graveyard_directory_object_id(), EXPLICIT_GRAVEYARD_ID);
        fsck_volume_with_options(
            &reopened,
            &FsckOptions { fail_on_warning: true, ..Default::default() },
            store_id,
            Some(crypt),
        )
        .await
        .expect("fsck after flush failed");
        drop(reopened_store);
        drop(reopened_vol);
        reopened.close().await.unwrap();
    }

    #[fuchsia::test]
    async fn test_new_volume_explicit_directory_id_validation() {
        let fs = test_filesystem().await;
        let crypt: Arc<dyn Crypt> = Arc::new(new_insecure_crypt());
        let root_vol = root_volume(fs.clone()).await.unwrap();

        let invalid_cases = [
            // Low32Bit rejects 64-bit explicit root directory ID.
            NewChildStoreOptions {
                options: StoreOptions { crypt: Some(crypt.clone()), ..StoreOptions::default() },
                low_32_bit_object_ids: true,
                root_directory_object_id: NonZero::new(0x1_0000_0000),
                ..NewChildStoreOptions::default()
            },
            // Low32Bit rejects 64-bit explicit graveyard directory ID.
            NewChildStoreOptions {
                options: StoreOptions { crypt: Some(crypt.clone()), ..StoreOptions::default() },
                low_32_bit_object_ids: true,
                graveyard_directory_object_id: NonZero::new(0x1_0000_0000),
                ..NewChildStoreOptions::default()
            },
            // Equal explicit root and graveyard IDs are rejected.
            NewChildStoreOptions {
                options: StoreOptions { crypt: Some(crypt.clone()), ..StoreOptions::default() },
                low_32_bit_object_ids: true,
                root_directory_object_id: NonZero::new(42),
                graveyard_directory_object_id: NonZero::new(42),
                ..NewChildStoreOptions::default()
            },
            // Unencrypted store without low_32_bit_object_ids rejects explicit root ID.
            NewChildStoreOptions {
                root_directory_object_id: NonZero::new(3),
                ..NewChildStoreOptions::default()
            },
            // Unencrypted store without low_32_bit_object_ids rejects explicit graveyard ID.
            NewChildStoreOptions {
                graveyard_directory_object_id: NonZero::new(4),
                ..NewChildStoreOptions::default()
            },
            // Encrypted 64-bit store without low_32_bit_object_ids rejects explicit root ID.
            NewChildStoreOptions {
                options: StoreOptions { crypt: Some(crypt.clone()), ..StoreOptions::default() },
                root_directory_object_id: NonZero::new(3),
                ..NewChildStoreOptions::default()
            },
            // reserve_32bit_object_ids rejects explicit directory IDs.
            NewChildStoreOptions {
                options: StoreOptions { crypt: Some(crypt), ..StoreOptions::default() },
                reserve_32bit_object_ids: true,
                root_directory_object_id: NonZero::new(3),
                graveyard_directory_object_id: NonZero::new(4),
                ..NewChildStoreOptions::default()
            },
        ];

        for (idx, options) in invalid_cases.into_iter().enumerate() {
            let err = root_vol
                .new_volume(&format!("bad_{idx}"), options)
                .await
                .err()
                .unwrap_or_else(|| panic!("case {idx}: expected InvalidArgs"));
            assert!(FxfsError::InvalidArgs.matches(&err), "case {idx}: unexpected error: {err:?}");
        }

        drop(root_vol);
        fs.close().await.unwrap();
    }

    #[fuchsia::test]
    async fn test_new_volume_explicit_root_and_graveyard_image_builder_mode() {
        const EXPLICIT_ROOT_ID: u64 = 3;
        const EXPLICIT_GRAVEYARD_ID: u64 = 5000;
        let crypt: Arc<dyn Crypt> = Arc::new(new_insecure_crypt());
        let device = DeviceHolder::new(FakeDevice::new(4096, 4096));

        let (device, store_id) = {
            let fs = FxFilesystemBuilder::new()
                .trim_config(None)
                .image_builder_mode(Some(SuperBlockInstance::A))
                .format(device)
                .await
                .expect("format failed");
            let root_vol = root_volume(fs.clone()).await.unwrap();
            let store = root_vol
                .new_volume(
                    "vol",
                    NewChildStoreOptions {
                        options: StoreOptions {
                            crypt: Some(crypt.clone()),
                            ..StoreOptions::default()
                        },
                        low_32_bit_object_ids: true,
                        root_directory_object_id: NonZero::new(EXPLICIT_ROOT_ID),
                        graveyard_directory_object_id: NonZero::new(EXPLICIT_GRAVEYARD_ID),
                        ..NewChildStoreOptions::default()
                    },
                )
                .await
                .expect("new_volume failed");
            let store_id = store.store_object_id();
            assert_eq!(store.root_directory_object_id(), EXPLICIT_ROOT_ID);
            assert_eq!(store.graveyard_directory_object_id(), EXPLICIT_GRAVEYARD_ID);

            let root_dir = Directory::open(&store, EXPLICIT_ROOT_ID).await.expect("open root");
            insert_raw_files(&root_dir, crypt.as_ref(), &[4, 4999]).await;

            fs.enable_allocations();
            let mut transaction = store
                .new_transaction(
                    lock_keys![LockKey::object(store_id, EXPLICIT_ROOT_ID)],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            let handle = root_dir.create_child_file(&mut transaction, "post_alloc").await.unwrap();
            transaction.commit().await.expect("commit failed");
            let oid = handle.object_id();
            assert!(u32::try_from(oid).is_ok());
            assert_ne!(oid, EXPLICIT_ROOT_ID);
            assert_ne!(oid, EXPLICIT_GRAVEYARD_ID);
            assert_ne!(oid, 4);
            assert_ne!(oid, 4999);

            drop(handle);
            drop(root_dir);
            drop(store);
            drop(root_vol);
            fs.close().await.expect("close failed");
            (fs.take_device().await, store_id)
        };

        device.reopen(false);
        let reopened = FxFilesystem::open(device).await.expect("open failed");
        let reopened_vol = root_volume(reopened.clone()).await.unwrap();
        let reopened_store = reopened_vol
            .volume("vol", StoreOptions { crypt: Some(crypt.clone()), ..StoreOptions::default() })
            .await
            .expect("open volume failed");
        assert_eq!(reopened_store.root_directory_object_id(), EXPLICIT_ROOT_ID);
        assert_eq!(reopened_store.graveyard_directory_object_id(), EXPLICIT_GRAVEYARD_ID);
        fsck_volume_with_options(
            &reopened,
            &FsckOptions { fail_on_warning: true, ..Default::default() },
            store_id,
            Some(crypt),
        )
        .await
        .expect("fsck volume failed");
        fsck(reopened.clone()).await.expect("fsck failed");
        drop(reopened_store);
        drop(reopened_vol);
        reopened.close().await.unwrap();
    }

    #[fuchsia::test]
    async fn test_paged_write_stats_inspect() {
        let fs = test_filesystem().await;
        let store = fs.root_store();
        let block_size = store.block_size();
        let bs = block_size.get();

        // When no paged writes have been recorded, `paged_writes` child is omitted.
        let inspector = Inspector::default();
        store.record_data(inspector.root());
        let hierarchy = read_inspect(&inspector).await.expect("read_inspect");
        assert!(hierarchy.get_child("paged_writes").is_none());

        let stats = store.paged_write_stats();
        stats.record_cow_run(
            PagedWriteKind::SmallFileCreate,
            bs,
            block_size,
            PagedFlushTrigger::Sync,
        );
        stats.record_cow_run(
            PagedWriteKind::SmallFileOverwrite,
            bs,
            block_size,
            PagedFlushTrigger::Periodic,
        );
        stats.record_cow_run(PagedWriteKind::Initial, bs, block_size, PagedFlushTrigger::Sync);
        stats.record_cow_run(PagedWriteKind::Initial, 4 * bs, block_size, PagedFlushTrigger::Sync);
        stats.record_cow_run(
            PagedWriteKind::Initial,
            SMALL_WRITE_THRESHOLD_BYTES,
            block_size,
            PagedFlushTrigger::Sync,
        );
        stats.record_cow_run(PagedWriteKind::EofAppend, bs, block_size, PagedFlushTrigger::Sync);
        stats.record_cow_run(
            PagedWriteKind::EofAppend,
            4 * bs,
            block_size,
            PagedFlushTrigger::Periodic,
        );
        stats.record_cow_run(
            PagedWriteKind::EofAppend,
            SMALL_WRITE_THRESHOLD_BYTES,
            block_size,
            PagedFlushTrigger::Sync,
        );
        stats.record_cow_run(
            PagedWriteKind::TailAppend,
            bs,
            block_size,
            PagedFlushTrigger::Pressure,
        );
        stats.record_cow_run(
            PagedWriteKind::TailAppend,
            2 * bs,
            block_size,
            PagedFlushTrigger::LastChance,
        );
        stats.record_cow_run(
            PagedWriteKind::TailAppend,
            SMALL_WRITE_THRESHOLD_BYTES,
            block_size,
            PagedFlushTrigger::Periodic,
        );
        stats.record_cow_run(PagedWriteKind::Overwrite, bs, block_size, PagedFlushTrigger::Sync);
        stats.record_cow_run(
            PagedWriteKind::Overwrite,
            3 * bs,
            block_size,
            PagedFlushTrigger::Periodic,
        );
        stats.record_cow_run(
            PagedWriteKind::Overwrite,
            bs,
            block_size,
            PagedFlushTrigger::Pressure,
        );
        stats.record_cow_run(
            PagedWriteKind::Overwrite,
            SMALL_WRITE_THRESHOLD_BYTES,
            block_size,
            PagedFlushTrigger::Sync,
        );
        stats.record_overwrite_mode_run();

        let inspector = Inspector::default();
        store.record_data(inspector.root());
        let hierarchy = read_inspect(&inspector).await.expect("read_inspect");
        let pw = hierarchy.get_child("paged_writes").expect("missing paged_writes child");
        let get = |name: &str| match pw.get_property(name) {
            Some(Property::Uint(_, v)) => *v,
            other => panic!("unexpected {name}: {other:?}"),
        };
        assert_eq!(get("small_file_creates"), 1);
        assert_eq!(get("small_file_overwrites"), 1);
        assert_eq!(get("initial_4k"), 1);
        assert_eq!(get("initial_small"), 1);
        assert_eq!(get("initial_large"), 1);
        assert_eq!(get("eof_append_4k"), 1);
        assert_eq!(get("eof_append_small"), 1);
        assert_eq!(get("eof_append_large"), 1);
        assert_eq!(get("tail_append_4k"), 1);
        assert_eq!(get("tail_append_small"), 1);
        assert_eq!(get("tail_append_large"), 1);
        assert_eq!(get("overwrite_4k"), 2);
        assert_eq!(get("overwrite_small"), 1);
        assert_eq!(get("overwrite_large"), 1);
        // Trigger counters cover only small (< 128 KiB) multi-block appends/overwrites, excluding
        // small files, initial writes, >= 128 KiB writes, and LastChance.
        assert_eq!(get("sync_small_appends"), 1);
        assert_eq!(get("periodic_small_appends"), 1);
        assert_eq!(get("pressure_small_appends"), 1);
        assert_eq!(get("sync_small_overwrites"), 1);
        assert_eq!(get("periodic_small_overwrites"), 1);
        assert_eq!(get("pressure_small_overwrites"), 1);
        assert_eq!(get("overwrite_mode_runs"), 1);

        fs.close().await.unwrap();
    }
}
