// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::errors::FxfsError;
use crate::log::*;
use crate::lsm_tree::Query;
use crate::lsm_tree::types::{ItemRef, LayerIterator};
use crate::object_handle::{
    LayerObject, ObjectHandle, ObjectProperties, ReadObjectHandle, WriteBytes, WriteObjectHandle,
};
use crate::object_store::extent_record::{ExtentMode, ExtentValue};
use crate::object_store::object_manager::ObjectManager;
use crate::object_store::object_record::{
    AttributeKey, DirType, FsverityMetadata, ObjectAttributes, ObjectItem, ObjectKey,
    ObjectKeyData, ObjectKind, ObjectValue, Timestamp,
};
use crate::object_store::store_object_handle::{MaybeChecksums, NeedsTrim};
use crate::object_store::transaction::{
    self, AssocObj, AssociatedObject, LockKey, Mutation, ObjectStoreMutation, Operation, Options,
    ReadGuard, ReservationOptions, Transaction, lock_keys,
};
use crate::object_store::{
    AttributeId, Extent, HandleOptions, LocalHandleOwner, RootDigest, StoreObjectHandle,
    TRANSACTION_MUTATION_THRESHOLD, TrimMode, TrimResult,
};
use crate::range::RangeExt;
use anyhow::{Context, Error, anyhow, bail, ensure};
use fidl_fuchsia_io as fio;
use fsverity_merkle::{
    FsVerityDescriptor, FsVerityDescriptorRaw, FsVerityHash, FsVerityHasher, FsVerityHasherOptions,
    MerkleTree, MerkleTreeBuilder, Sha256Hash, Sha512Hash,
};
use fuchsia_sync::Mutex;
use futures::TryStreamExt;
use futures::stream::FuturesOrdered;
use fxfs_crypto::Cipher;
use fxfs_trace::trace;
use std::cmp::min;
use std::future::Future;
use std::ops::{Deref, Range};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{self, AtomicU64, Ordering};
use storage_device::WriteFlags;
use storage_device::buffer::{Buffer, BufferFuture, BufferRef, MutableBufferRef};
use storage_ptr_slice::PtrByteSlice;
use storage_units::BlockSize;
use zerocopy::FromBytes;

mod allocated_ranges;
pub use allocated_ranges::{AllocatedRanges, RangeType};

/// How much data each transaction will cover when writing an attribute across batches. Pulled from
/// `FLUSH_BATCH_SIZE` in paged_object_handle.rs.
pub const WRITE_ATTR_BATCH_SIZE: usize = 524_288;

/// DataObjectHandle is a typed handle for file-like objects that store data in the default data
/// attribute. In addition to traditional files, this means things like the journal, superblocks,
/// and layer files.
///
/// It caches the content size of the data attribute it was configured for, and has helpers for
/// complex extent manipulation, as well as implementations of ReadObjectHandle and
/// WriteObjectHandle.
pub struct DataObjectHandle<S: LocalHandleOwner> {
    handle: StoreObjectHandle<S>,
    attribute_id: AttributeId,
    content_size: AtomicU64,
    state: Mutex<DataObjectState>,
}

/// Represents the mapping of a file's contents to the physical storage backing it.
#[derive(Debug, Clone)]
pub struct FileExtent {
    logical_offset: u64,
    device_range: Range<u64>,
}

impl FileExtent {
    pub fn new(logical_offset: u64, device_range: Range<u64>) -> Result<Self, Error> {
        // Ensure `device_range` is valid.
        let length = device_range.length()?;
        // Ensure no overflow when we calculate the end of the logical range.
        let _ = logical_offset.checked_add(length).ok_or(FxfsError::OutOfRange)?;
        Ok(Self { logical_offset, device_range })
    }
}

impl FileExtent {
    pub fn length(&self) -> u64 {
        // SAFETY: We verified that the device_range's length is valid in Self::new.
        unsafe { self.device_range.unchecked_length() }
    }

    pub fn logical_offset(&self) -> u64 {
        self.logical_offset
    }

    pub fn logical_range(&self) -> Range<u64> {
        // SAFETY: We verified logical_offset plus device_range length won't overflow in Self::new.
        unsafe { self.logical_offset..self.logical_offset.unchecked_add(self.length()) }
    }

    pub fn device_range(&self) -> &Range<u64> {
        &self.device_range
    }
}

#[derive(Debug)]
pub enum DataObjectState {
    Standard(AllocatedRanges),
    VerityStarted(AllocatedRanges),
    VerityPending(AllocatedRanges, FsverityStateInner),
    Verity(FsverityStateInner),
}

#[derive(Debug)]
pub struct FsverityStateInner {
    root_digest: RootDigest,
    salt: Vec<u8>,
    // TODO(b/309656632): This should store the entire merkle tree and not just the leaf nodes.
    // Potentially store a pager-backed vmo instead of passing around a boxed array.
    merkle_tree: Box<[u8]>,
}

#[derive(Debug, Default)]
pub struct OverwriteOptions {
    // If false, then all the extents for the overwrite range must have been preallocated using
    // preallocate_range or from existing writes.
    pub allow_allocations: bool,
    pub barrier_on_first_write: bool,
}

impl FsverityStateInner {
    pub fn new(root_digest: RootDigest, salt: Vec<u8>, merkle_tree: Box<[u8]>) -> Self {
        FsverityStateInner { root_digest, salt, merkle_tree }
    }

    fn get_hasher_for_block_size(&self, block_size: BlockSize) -> FsVerityHasher {
        match self.root_digest {
            RootDigest::Sha256(_) => FsVerityHasher::Sha256(FsVerityHasherOptions::new(
                self.salt.clone(),
                block_size.get() as usize,
            )),
            RootDigest::Sha512(_) => FsVerityHasher::Sha512(FsVerityHasherOptions::new(
                self.salt.clone(),
                block_size.get() as usize,
            )),
        }
    }

    fn from_ptr_slice(
        data: PtrByteSlice<'_>,
        block_size: BlockSize,
    ) -> Result<(Self, FsVerityHasher), Error> {
        let descriptor = FsVerityDescriptor::new(data, block_size.get() as usize)
            .map_err(|e| anyhow!(FxfsError::IntegrityError).context(e))?;

        let root_digest = match descriptor.digest_algorithm() {
            fio::HashAlgorithm::Sha256 => {
                RootDigest::Sha256(descriptor.root_digest().try_into().unwrap())
            }
            fio::HashAlgorithm::Sha512 => RootDigest::Sha512(descriptor.root_digest().to_vec()),
            _ => return Err(anyhow!(FxfsError::NotSupported).context("Unsupported hash algorithm")),
        };
        let hasher = descriptor.hasher();
        let leaves =
            descriptor.leaf_digests().map_err(|e| anyhow!(FxfsError::IntegrityError).context(e))?;

        Ok((Self::new(root_digest, descriptor.salt().to_vec(), leaves.into_boxed_slice()), hasher))
    }
}

impl<S: LocalHandleOwner> Deref for DataObjectHandle<S> {
    type Target = StoreObjectHandle<S>;
    fn deref(&self) -> &Self::Target {
        &self.handle
    }
}

impl<S: LocalHandleOwner> DataObjectHandle<S> {
    pub fn new(
        owner: Arc<S>,
        object_id: u64,
        attribute_id: AttributeId,
        size: u64,
        options: HandleOptions,
        trace: bool,
        overwrite_ranges: &[Range<u64>],
    ) -> Self {
        Self {
            handle: StoreObjectHandle::new(owner, object_id, options, trace),
            attribute_id,
            content_size: AtomicU64::new(size),
            state: Mutex::new(DataObjectState::Standard(AllocatedRanges::new(overwrite_ranges))),
        }
    }

    pub fn attribute_id(&self) -> AttributeId {
        self.attribute_id
    }

    /// Consumes the `DataObjectHandle` and returns the `StoreObjectHandle` that it contained.
    pub fn into_store_object_handle(self) -> StoreObjectHandle<S> {
        self.handle
    }

    pub fn overwrite_ranges_is_empty(&self) -> bool {
        match &*self.state.lock() {
            DataObjectState::Standard(ranges) => ranges.is_empty(),
            _ => true,
        }
    }

    pub fn with_overwrite_ranges<R>(&self, f: impl FnOnce(Option<&AllocatedRanges>) -> R) -> R {
        let state = self.state.lock();
        match &*state {
            DataObjectState::Standard(ranges) => f(Some(ranges)),
            _ => f(None),
        }
    }

    pub fn with_overwrite_ranges_mut<R>(
        &self,
        f: impl FnOnce(Option<&mut AllocatedRanges>) -> R,
    ) -> R {
        let mut state = self.state.lock();
        match &mut *state {
            DataObjectState::Standard(ranges) | DataObjectState::VerityStarted(ranges) => {
                f(Some(ranges))
            }
            _ => f(None),
        }
    }

    pub fn is_verified_file(&self) -> bool {
        matches!(*self.state.lock(), DataObjectState::Verity(_))
    }

    /// Sets `self.state` to DataObjectState::VerityStarted. Called at the top of `enable_verity`.
    /// If another caller has already started but not completed `enable_verity`, returns
    /// FxfsError::Unavailable. If another caller has already completed `enable_verity`, returns
    /// FxfsError::AlreadyExists.
    ///
    /// Note: This is called before `enable_verity` acquires its object transaction lock. Any
    /// ongoing transaction holding the object lock (such as `allocate`) will proceed to commit
    /// its mutations to disk while `enable_verity` waits for the lock, and `will_apply_mutation`
    /// will continue to update the preserved `AllocatedRanges` in case `enable_verity` fails.
    pub fn set_fsverity_state_started(&self) -> Result<(), Error> {
        let mut state = self.state.lock();
        match std::mem::replace(&mut *state, DataObjectState::Standard(AllocatedRanges::empty())) {
            DataObjectState::Standard(ranges) => {
                *state = DataObjectState::VerityStarted(ranges);
                Ok(())
            }
            other @ (DataObjectState::VerityStarted(_) | DataObjectState::VerityPending(..)) => {
                *state = other;
                Err(anyhow!(FxfsError::Unavailable))
            }
            other @ DataObjectState::Verity(_) => {
                *state = other;
                Err(anyhow!(FxfsError::AlreadyExists))
            }
        }
    }

    /// Sets `self.state` to VerityPending. Must be called before `finalize_fsverity_state()`.
    ///
    /// # Panics
    ///
    /// Panics if the prior state was not `DataObjectState::VerityStarted(_)`.
    pub fn set_fsverity_state_pending(&self, descriptor: FsverityStateInner) {
        let mut state = self.state.lock();
        let old_state =
            std::mem::replace(&mut *state, DataObjectState::Standard(AllocatedRanges::empty()));
        match old_state {
            DataObjectState::VerityStarted(ranges) => {
                *state = DataObjectState::VerityPending(ranges, descriptor);
            }
            _ => panic!("Cannot set verity pending state from {old_state:?}"),
        }
    }

    /// Sets `self.state` to Verity.
    ///
    /// # Panics
    ///
    /// Panics if the prior state was not `DataObjectState::VerityPending(..)`.
    pub fn finalize_fsverity_state(&self) {
        let mut state = self.state.lock();
        let old_state =
            std::mem::replace(&mut *state, DataObjectState::Standard(AllocatedRanges::empty()));
        match old_state {
            DataObjectState::VerityPending(_, inner) => *state = DataObjectState::Verity(inner),
            _ => panic!("Cannot finalize verity state from {old_state:?}"),
        }
    }

    /// Reverts `self.state` from `VerityStarted` or `VerityPending` back to `Standard` if
    /// `enable_verity` fails or is cancelled before committing.
    fn reset_fsverity_state(&self) {
        let mut state = self.state.lock();
        let old_state =
            std::mem::replace(&mut *state, DataObjectState::Standard(AllocatedRanges::empty()));
        match old_state {
            DataObjectState::VerityStarted(ranges) | DataObjectState::VerityPending(ranges, _) => {
                *state = DataObjectState::Standard(ranges);
            }
            other => *state = other,
        }
    }

    /// Sets `self.state` directly to Verity without going through the entire state machine.
    /// Used to set `self.state` on open of a verified file. The merkle tree data is
    /// verified against the root digest here, and will return an error if the tree is not correct.
    ///
    /// # Panics
    ///
    /// Panics if the prior state was not `DataObjectState::Standard(_)`.
    pub async fn set_fsverity_state_some(&self, descriptor: FsverityMetadata) -> Result<(), Error> {
        let (metadata, hasher) = match descriptor {
            FsverityMetadata::Internal(root_digest, salt) => {
                let merkle_tree = self
                    .read_attr(AttributeId::FSVERITY_MERKLE)
                    .await?
                    .ok_or_else(|| anyhow!(FxfsError::Inconsistent))?;
                let metadata = FsverityStateInner { root_digest, salt, merkle_tree };
                let hasher = metadata.get_hasher_for_block_size(self.block_size());
                (metadata, hasher)
            }
            FsverityMetadata::F2fs(verity_range) => {
                let expected_length = verity_range.length()? as usize;
                let mut buffer = self
                    .allocate_buffer(
                        self.block_size().align_up(expected_length as u64).unwrap() as usize
                    )
                    .await;
                let read = self
                    .handle
                    .read_aligned(AttributeId::FSVERITY_MERKLE, verity_range.start, buffer.as_mut())
                    .await?;
                ensure!(expected_length == read, FxfsError::Inconsistent);
                let data = buffer.as_ptr_slice().subslice(0..expected_length);
                FsverityStateInner::from_ptr_slice(data, self.block_size())?
            }
        };
        // Validate the merkle tree data against the root before applying it.
        ensure!(metadata.merkle_tree.len() % hasher.hash_size() == 0, FxfsError::Inconsistent);
        let leaf_chunks = metadata.merkle_tree.chunks_exact(hasher.hash_size());

        let root_hash = match &metadata.root_digest {
            RootDigest::Sha256(root_hash) => root_hash.as_slice(),
            RootDigest::Sha512(root_hash) => root_hash.as_slice(),
        };

        let tree = match hasher {
            FsVerityHasher::Sha256(_) => {
                let mut builder = MerkleTreeBuilder::<Sha256Hash>::new(hasher);
                for leaf in leaf_chunks {
                    let hash = Sha256Hash::read_from_bytes(leaf).unwrap();
                    builder.push_data_hash(hash);
                }
                builder.finish()
            }
            FsVerityHasher::Sha512(_) => {
                let mut builder = MerkleTreeBuilder::<Sha512Hash>::new(hasher);
                for leaf in leaf_chunks {
                    let hash = Sha512Hash::read_from_bytes(leaf).unwrap();
                    builder.push_data_hash(hash);
                }
                builder.finish()
            }
        };

        ensure!(root_hash == tree.root(), FxfsError::IntegrityError);

        let mut state = self.state.lock();
        assert!(matches!(*state, DataObjectState::Standard(_)));
        *state = DataObjectState::Verity(metadata);

        Ok(())
    }

    /// Verifies contents of `buffer` against the corresponding hashes in the stored merkle tree.
    /// `offset` is the logical offset in the file that `buffer` starts at. Fails on non
    /// fsverity-enabled files.
    ///
    /// # Panics
    ///
    /// Panics if `offset` is not block-aligned.
    fn verify_data(&self, mut offset: usize, buffer: PtrByteSlice<'_>) -> Result<(), Error> {
        let block_size = self.block_size();
        assert!(block_size.is_aligned(offset as u64));
        let state = self.state.lock();
        match &*state {
            DataObjectState::Standard(_) => {
                Err(anyhow!("Tried to verify read on a non verity-enabled file"))
            }
            DataObjectState::VerityStarted(_) | DataObjectState::VerityPending(..) => {
                Err(anyhow!("Enable verity has not yet completed, state: {state:?}"))
            }
            DataObjectState::Verity(metadata) => {
                let hasher = metadata.get_hasher_for_block_size(block_size);
                let leaf_nodes: Vec<&[u8]> =
                    metadata.merkle_tree.chunks(hasher.hash_size()).collect();
                fxfs_trace::duration!("fsverity-verify", "len" => buffer.len());
                // TODO(b/318880297): Consider parallelizing computation.
                for chunk in buffer.chunks(block_size.get() as usize) {
                    // SAFETY: Ideally we wouldn't be creating references here as technically this is
                    // Rust undefined behaviour, but it's difficult for us to fix and mitigated
                    // because these pointers end up being passed directly to non-Rust code (Mundane).
                    let b = unsafe { &*chunk.as_raw_slice_ptr() };

                    ensure!(
                        hasher.hash_block(b) == leaf_nodes[((offset as u64) / block_size) as usize],
                        anyhow!(FxfsError::Inconsistent).context("Hash mismatch")
                    );
                    offset += block_size.get() as usize;
                }
                Ok(())
            }
        }
    }

    /// Extend the file with the given extent.  The only use case for this right now is for files
    /// that must exist at certain offsets on the device, such as super-blocks.
    pub async fn extend<'a>(
        &'a self,
        transaction: &mut Transaction<'a>,
        device_range: Range<u64>,
    ) -> Result<(), Error> {
        let old_end =
            self.block_size().align_up(self.txn_get_size(transaction)).ok_or(FxfsError::TooBig)?;
        let new_size = old_end + device_range.end - device_range.start;
        self.store().allocator().mark_allocated(
            transaction,
            self.store().store_object_id(),
            device_range.clone(),
        )?;
        self.txn_update_size(transaction, new_size).await?;
        let key_id = self.get_key(None).await?.0;
        transaction.add(
            self.store().store_object_id,
            Mutation::merge_object(
                ObjectKey::extent(self.object_id(), self.attribute_id(), old_end..new_size),
                ObjectValue::Extent(ExtentValue::new_raw(device_range.start, key_id)),
            ),
        );
        self.update_allocated_size(transaction, device_range.end - device_range.start, 0).await
    }

    // Writes potentially unaligned data at `device_offset` and returns checksums if requested. The
    // data will be encrypted if necessary.
    // `buf` is mutable as an optimization, since the write may require encryption, we can encrypt
    // the buffer in-place rather than copying to another buffer if the write is already aligned.
    // `flags` are forwarded to the underlying device write.
    async fn write_at(
        &self,
        offset: u64,
        buf: MutableBufferRef<'_>,
        device_offset: u64,
        flags: WriteFlags,
    ) -> Result<MaybeChecksums, Error> {
        self.handle
            .write_at_with_flags(self.attribute_id(), offset, buf, None, device_offset, flags)
            .await
    }

    /// Verifies that the entire range in the file is zeroes, as either uninitialized overwrite
    /// range, or no extent at all. If a single allocated and written extent is found, this returns
    /// false.
    pub async fn check_unwritten_zero(&self, range: Range<u64>) -> Result<bool, Error> {
        if range.is_empty() {
            return Ok(true);
        }
        let tree = &self.store().tree();
        let layer_set = tree.layer_set();
        let key = Extent(range);
        let query_key = ObjectKey::attribute(
            self.object_id(),
            self.attribute_id,
            AttributeKey::Extent(key.clone()),
        );
        let mut merger = layer_set.merger();
        let mut iter = merger.query(Query::LimitedRange(&query_key)).await?;
        while let Some(ItemRef {
            key:
                ObjectKey {
                    object_id,
                    data: ObjectKeyData::Attribute(attr_id, AttributeKey::Extent(extent_key)),
                },
            value: ObjectValue::Extent(value),
            ..
        }) = iter.get()
            && *object_id == self.object_id()
            && *attr_id == self.attribute_id
        {
            let Some(overlap) = key.overlap(extent_key) else {
                break;
            };
            if let ExtentValue::Some { mode, .. } = value {
                if let ExtentMode::OverwritePartial(bits) = mode {
                    let start = ((overlap.start - extent_key.start) / self.block_size()) as usize;
                    let count = (overlap.length().unwrap() / self.block_size()) as usize;
                    if bits.any_in_range(start..start + count) {
                        return Ok(false);
                    }
                } else {
                    return Ok(false);
                }
            }
            iter.advance().await?;
        }
        Ok(true)
    }

    /// Zeroes the given range.  The range must be aligned.  Returns the amount of data deallocated.
    pub async fn zero(
        &self,
        transaction: &mut Transaction<'_>,
        range: Range<u64>,
    ) -> Result<(), Error> {
        self.handle.zero(transaction, self.attribute_id(), range).await
    }

    /// The cached value for `self.fsverity_state` is set either in `open_object` or on
    /// `enable_verity`. If set, translates `self.fsverity_state.descriptor` into an
    /// fio::VerificationOptions instance and a root hash. Otherwise, returns None.
    pub fn get_descriptor(&self) -> Option<(fio::VerificationOptions, Vec<u8>)> {
        let state = self.state.lock();
        match &*state {
            DataObjectState::Verity(metadata) => {
                let (options, root_hash) = match &metadata.root_digest {
                    RootDigest::Sha256(root_hash) => (
                        fio::VerificationOptions {
                            hash_algorithm: Some(fio::HashAlgorithm::Sha256),
                            salt: Some(metadata.salt.clone()),
                            ..Default::default()
                        },
                        root_hash.to_vec(),
                    ),
                    RootDigest::Sha512(root_hash) => (
                        fio::VerificationOptions {
                            hash_algorithm: Some(fio::HashAlgorithm::Sha512),
                            salt: Some(metadata.salt.clone()),
                            ..Default::default()
                        },
                        root_hash.clone(),
                    ),
                };
                Some((options, root_hash))
            }
            _ => None,
        }
    }

    async fn build_verity_tree(
        &self,
        hasher: FsVerityHasher,
        hash_alg: fio::HashAlgorithm,
        salt: &[u8],
    ) -> Result<(MerkleTree, Vec<u8>), Error> {
        match hasher {
            FsVerityHasher::Sha256(_) => {
                self.build_verity_tree_impl::<Sha256Hash>(hasher, hash_alg, salt).await
            }
            FsVerityHasher::Sha512(_) => {
                self.build_verity_tree_impl::<Sha512Hash>(hasher, hash_alg, salt).await
            }
        }
    }

    async fn build_verity_tree_impl<D: FsVerityHash>(
        &self,
        hasher: FsVerityHasher,
        hash_alg: fio::HashAlgorithm,
        salt: &[u8],
    ) -> Result<(MerkleTree, Vec<u8>), Error> {
        let hash_len = hasher.hash_size();
        let mut builder = MerkleTreeBuilder::<D>::new(hasher);
        let mut offset = 0;
        let size = self.get_size();
        // TODO(b/314836822): Consider further tuning the buffer size to optimize
        // performance. Experimentally, most verity-enabled files are <256K.
        let mut buf = self.allocate_buffer(64 * self.block_size().get() as usize).await;
        while offset < size {
            // TODO(b/314842875): Consider optimizations for sparse files.
            let read = self.read_aligned(offset, buf.as_mut()).await? as u64;
            assert!(offset + read <= size);
            let slice = buf.as_ptr_slice().subslice(0..read as usize);

            // SAFETY: Ideally we wouldn't be creating references here as technically this is
            // Rust undefined behaviour, but it's difficult for us to fix and mitigated
            // because these pointers end up being passed directly to non-Rust code (Mundane).
            let chunk = unsafe { &*slice.as_raw_slice_ptr() };

            builder.write(chunk);
            offset += read;
        }
        let tree = builder.finish();
        // This will include a block for the root layer, which will be used to house the descriptor.
        let tree_data_len = tree
            .levels()
            .iter()
            .map(|layer| self.block_size().align_up(layer.len() as u64).unwrap() as usize)
            .sum();
        let mut merkle_tree_data = Vec::<u8>::with_capacity(tree_data_len);
        // Iterating from the top layers down to the leaves.
        for layer in tree.levels().iter().rev() {
            // Skip the root layer.
            if layer.len() <= hash_len {
                continue;
            }
            merkle_tree_data.extend_from_slice(layer);
            // Pad to the end of the block.
            let padded_size =
                self.block_size().align_up(merkle_tree_data.len() as u64).unwrap() as usize;
            merkle_tree_data.resize(padded_size, 0);
        }

        // Zero the last block, then write the descriptor to the start of it.
        let descriptor_offset = merkle_tree_data.len();
        merkle_tree_data.resize(descriptor_offset + self.block_size().get() as usize, 0);
        let descriptor = FsVerityDescriptorRaw::new(
            hash_alg,
            self.block_size().get(),
            self.get_size(),
            tree.root(),
            salt,
        )?;
        descriptor.write_to_slice(&mut merkle_tree_data[descriptor_offset..])?;

        Ok((tree, merkle_tree_data))
    }

    /// Reads the data attribute and computes a merkle tree from the data. The values of the
    /// parameters required to build the merkle tree are supplied by `descriptor` (i.e. salt,
    /// hash_algorithm, etc.) Writes the leaf nodes of the merkle tree to an attribute with id
    /// `AttributeId::FSVERITY_MERKLE`. Updates the root_hash of the `descriptor` according to the
    /// computed merkle tree and then replaces the ObjectValue of the data attribute with
    /// ObjectValue::VerifiedAttribute, which stores the `descriptor` inline.
    #[trace]
    pub async fn enable_verity(&self, options: fio::VerificationOptions) -> Result<(), Error> {
        self.set_fsverity_state_started()?;
        let state_guard = scopeguard::guard((), |()| {
            self.reset_fsverity_state();
        });
        // If the merkle attribute was tombstoned in the last attempt of `enable_verity`, flushing
        // the graveyard should process the tombstone before we start rewriting the attribute.
        if self
            .store()
            .tree()
            .exists(&ObjectKey::graveyard_attribute_entry(
                self.store().graveyard_directory_object_id(),
                self.object_id(),
                AttributeId::FSVERITY_MERKLE,
            ))
            .await?
        {
            self.store().filesystem().ensure_local().graveyard().flush().await;
        }
        let mut transaction = self.new_transaction().await?;
        let hash_alg =
            options.hash_algorithm.ok_or_else(|| anyhow!("No hash algorithm provided"))?;
        let salt = options.salt.ok_or_else(|| anyhow!("No salt provided"))?;
        let (root_digest, merkle_tree) = match hash_alg {
            fio::HashAlgorithm::Sha256 => {
                let hasher = FsVerityHasher::Sha256(FsVerityHasherOptions::new(
                    salt.clone(),
                    self.block_size().get() as usize,
                ));
                let (tree, merkle_tree_data) =
                    self.build_verity_tree(hasher, hash_alg, &salt).await?;
                let root: [u8; 32] = tree.root().try_into().unwrap();
                (RootDigest::Sha256(root), merkle_tree_data)
            }
            fio::HashAlgorithm::Sha512 => {
                let hasher = FsVerityHasher::Sha512(FsVerityHasherOptions::new(
                    salt.clone(),
                    self.block_size().get() as usize,
                ));
                let (tree, merkle_tree_data) =
                    self.build_verity_tree(hasher, hash_alg, &salt).await?;
                (RootDigest::Sha512(tree.root().to_vec()), merkle_tree_data)
            }
            _ => {
                bail!(
                    anyhow!(FxfsError::NotSupported)
                        .context(format!("hash algorithm not supported"))
                );
            }
        };
        // TODO(b/314194485): Eventually want streaming writes.
        // The merkle tree attribute should not require trimming because it should not
        // exist.
        transaction = self
            .handle
            .write_new_attr(transaction, AttributeId::FSVERITY_MERKLE, &merkle_tree)
            .await?;
        let descriptor_decoded =
            FsVerityDescriptor::new(&merkle_tree[..], self.block_size().get() as usize)?;
        let descriptor = FsverityStateInner {
            root_digest,
            salt,
            merkle_tree: descriptor_decoded.leaf_digests()?.into(),
        };
        self.set_fsverity_state_pending(descriptor);
        transaction.add_with_object(
            self.store().store_object_id(),
            Mutation::replace_or_insert_object(
                ObjectKey::attribute(self.object_id(), AttributeId::DATA, AttributeKey::Attribute),
                ObjectValue::verified_attribute(
                    self.get_size(),
                    FsverityMetadata::F2fs(0..merkle_tree.len() as u64),
                ),
            ),
            AssocObj::Borrowed(self),
        );
        transaction.commit().await?;
        scopeguard::ScopeGuard::into_inner(state_guard);
        Ok(())
    }

    /// Pre-allocate disk space for the given logical file range. If any part of the allocation
    /// range is beyond the end of the file, the file size is updated.
    ///
    /// # Multi-batch partial commits
    ///
    /// Large allocations or mode switches exceeding `TRANSACTION_MUTATION_THRESHOLD` are split
    /// across multiple transactions via `CommittedTransaction::continue_transaction`. If a later
    /// batch fails (for example with `FxfsError::NoSpace`) or the future is dropped after earlier
    /// batches have committed, those earlier batches are **not** rolled back:
    /// - Extents switched to `ExtentMode::Overwrite` or newly allocated as
    ///   `ExtentMode::OverwritePartial` in committed batches remain allocated (and accounted in
    ///   `allocated_size` and in-memory `overwrite_ranges`).
    /// - The file size may have been advanced partway toward `range.end` (up to the end of the
    ///   last committed extent, clamped to `range.end`) so that committed overwrite extents never
    ///   exceed the file size on disk.
    ///
    /// This matches POSIX `posix_fallocate` semantics, which do not guarantee atomicity or
    /// rollback on `ENOSPC`.
    pub async fn allocate(&self, range: Range<u64>) -> Result<(), Error> {
        debug_assert!(range.start < range.end);

        // It's not required that callers of allocate use block aligned ranges, but we need to make
        // the extents block aligned. Luckily, fallocate in posix is allowed to allocate more than
        // what was asked for for block alignment purposes. We just need to make sure that the size
        // NB: FxfsError::TooBig turns into EFBIG when passed through starnix, which is the
        // required error code when the requested range is larger than the file size.
        let mut new_range =
            self.block_size().align_range_outwards(&range).ok_or(FxfsError::TooBig)?;

        let mut transaction = self.new_transaction().await?;
        // It's safe to check state after acquiring the transaction lock. Note that `enable_verity`
        // calls `set_fsverity_state_started` before creating its own transaction, which could
        // transition `self.state` to `VerityStarted` concurrently while this transaction is held.
        // If that happens, `enable_verity`'s subsequent `new_transaction` call will block until
        // this allocation transaction finishes, and `will_apply_mutation` will continue to update
        // the preserved in-memory allocated ranges in case `enable_verity` fails.
        {
            let state = self.state.lock();
            match &*state {
                DataObjectState::Standard(_) => {}
                _ => bail!(
                    anyhow!(FxfsError::AccessDenied).context("Cannot allocate on verity file")
                ),
            }
        }
        let old_size = self.get_size();
        if range.end > old_size {
            transaction =
                self.trim_before_grow(transaction, self.attribute_id(), Some(old_size)).await?;
        }
        let mut to_allocate = Vec::new();
        let mut to_switch = Vec::new();
        let key_id = self.get_key(None).await?.0;

        {
            let tree = &self.store().tree;
            let layer_set = tree.layer_set();
            let offset_key =
                ObjectKey::extent(self.object_id(), self.attribute_id(), new_range.clone());
            let mut merger = layer_set.merger();
            let mut iter = merger.query(Query::LimitedRange(&offset_key)).await?;

            loop {
                match iter.get() {
                    Some(ItemRef {
                        key:
                            ObjectKey {
                                object_id,
                                data:
                                    ObjectKeyData::Attribute(
                                        attribute_id,
                                        AttributeKey::Extent(extent_key),
                                    ),
                            },
                        value: ObjectValue::Extent(extent_value),
                        ..
                    }) if *object_id == self.object_id()
                        && *attribute_id == self.attribute_id() =>
                    {
                        // If the start of this extent is beyond the end of the range we are
                        // allocating, we don't have any more work to do.
                        if new_range.end <= extent_key.start {
                            break;
                        }
                        // Add any prefix we might need to allocate.
                        if new_range.start < extent_key.start {
                            to_allocate.push(new_range.start..extent_key.start);
                            new_range.start = extent_key.start;
                        }
                        let device_offset = match extent_value {
                            ExtentValue::None => {
                                // If the extent value is None, it indicates a deleted extent. In
                                // that case, we just skip it entirely. By keeping the new_range
                                // where it is, this section will get included in the new
                                // allocations.
                                iter.advance().await?;
                                continue;
                            }
                            ExtentValue::Some { mode: ExtentMode::OverwritePartial(_), .. }
                            | ExtentValue::Some { mode: ExtentMode::Overwrite, .. } => {
                                // If this extent is already in overwrite mode, we can skip it.
                                if extent_key.end < new_range.end {
                                    new_range.start = extent_key.end;
                                    iter.advance().await?;
                                    continue;
                                } else {
                                    new_range.start = new_range.end;
                                    break;
                                }
                            }
                            ExtentValue::Some { device_offset, .. } => *device_offset,
                        };

                        // Figure out how we have to break up the ranges.
                        let device_offset = device_offset + (new_range.start - extent_key.start);
                        if extent_key.end < new_range.end {
                            to_switch.push((new_range.start..extent_key.end, device_offset));
                            new_range.start = extent_key.end;
                        } else {
                            to_switch.push((new_range.start..new_range.end, device_offset));
                            new_range.start = new_range.end;
                            break;
                        }
                    }
                    // The records are sorted so if we find something that isn't an extent or
                    // doesn't match the object id then there are no more extent records for this
                    // object.
                    _ => break,
                }
                iter.advance().await?;
            }
        }

        if new_range.start < new_range.end {
            to_allocate.push(new_range.clone());
        }

        // We update the size as we go so that overwrite extents are never written past the end of
        // the file (which is an fsck error), while avoiding expanding the file to the full
        // requested size if an earlier batch fails with NoSpace.
        //
        // The potential new size needs to be the non-block-aligned range end - we round up to the
        // nearest block size for the actual allocation, but shouldn't do that for the file size.
        let mut current_max_size = self.get_size();

        for (switch_range, device_offset) in to_switch {
            // We flush before we reach the transaction mutation threshold. We need space for this
            // extent (1 mutation) and a trailing attribute size update (1 mutation). Note that the
            // exact threshold does not need to be precise, as `TRANSACTION_MUTATION_THRESHOLD` is
            // a significant under-estimate for maximum size.
            if transaction.mutations().len() + 2 >= TRANSACTION_MUTATION_THRESHOLD {
                transaction.add_with_object(
                    self.store().store_object_id(),
                    Mutation::replace_or_insert_object(
                        ObjectKey::attribute(
                            self.object_id(),
                            self.attribute_id(),
                            AttributeKey::Attribute,
                        ),
                        ObjectValue::Attribute {
                            size: current_max_size,
                            has_overwrite_extents: true,
                        },
                    ),
                    AssocObj::Borrowed(self),
                );
                transaction = transaction.commit().await?.continue_transaction().await?;
            }

            current_max_size =
                std::cmp::max(current_max_size, std::cmp::min(range.end, switch_range.end));
            transaction.add_with_object(
                self.store().store_object_id(),
                Mutation::merge_object(
                    ObjectKey::extent(self.object_id(), self.attribute_id(), switch_range),
                    ObjectValue::Extent(ExtentValue::initialized_overwrite_extent(
                        device_offset,
                        key_id,
                    )),
                ),
                AssocObj::Borrowed(self),
            );
        }

        let mut allocated = 0;
        let allocator = self.store().allocator();
        for mut allocate_range in to_allocate {
            while allocate_range.start < allocate_range.end {
                // We flush before we reach the transaction mutation threshold. We need space for
                // this extent (2 mutations, including the allocation) and trailing attribute and
                // allocated_size updates (2 mutations). Note that the exact threshold does not
                // need to be precise, as `TRANSACTION_MUTATION_THRESHOLD` is a significant
                // under-estimate for maximum size.
                if transaction.mutations().len() + 4 >= TRANSACTION_MUTATION_THRESHOLD {
                    transaction.add_with_object(
                        self.store().store_object_id(),
                        Mutation::replace_or_insert_object(
                            ObjectKey::attribute(
                                self.object_id(),
                                self.attribute_id(),
                                AttributeKey::Attribute,
                            ),
                            ObjectValue::Attribute {
                                size: current_max_size,
                                has_overwrite_extents: true,
                            },
                        ),
                        AssocObj::Borrowed(self),
                    );
                    self.update_allocated_size(&mut transaction, allocated, 0).await?;
                    transaction = transaction.commit().await?.continue_transaction().await?;
                    allocated = 0;
                }

                let device_range = allocator
                    .allocate(
                        &mut transaction,
                        self.store().store_object_id(),
                        allocate_range.end - allocate_range.start,
                    )
                    .await
                    .context("allocation failed")?;
                let device_range_len = device_range.end - device_range.start;

                transaction.add_with_object(
                    self.store().store_object_id(),
                    Mutation::merge_object(
                        ObjectKey::extent(
                            self.object_id(),
                            self.attribute_id(),
                            allocate_range.start..allocate_range.start + device_range_len,
                        ),
                        ObjectValue::Extent(ExtentValue::blank_overwrite_extent(
                            device_range.start,
                            (device_range_len / self.block_size()) as usize,
                            key_id,
                        )),
                    ),
                    AssocObj::Borrowed(self),
                );

                allocate_range.start += device_range_len;
                allocated += device_range_len;
                current_max_size =
                    std::cmp::max(current_max_size, std::cmp::min(range.end, allocate_range.start));
            }
        }

        current_max_size = std::cmp::max(current_max_size, range.end);
        transaction.add_with_object(
            self.store().store_object_id(),
            Mutation::replace_or_insert_object(
                ObjectKey::attribute(
                    self.object_id(),
                    self.attribute_id(),
                    AttributeKey::Attribute,
                ),
                ObjectValue::Attribute { size: current_max_size, has_overwrite_extents: true },
            ),
            AssocObj::Borrowed(self),
        );
        self.update_allocated_size(&mut transaction, allocated, 0).await?;
        transaction.commit().await?;

        Ok(())
    }

    /// Return information on a contiguous set of extents that has the same allocation status,
    /// starting from `start_offset`. The information returned is if this set of extents are marked
    /// allocated/not allocated and also the size of this set (in bytes). This is used when
    /// querying slices for volumes.
    /// This function expects `start_offset` to be aligned to block size
    pub async fn is_allocated(&self, start_offset: u64) -> Result<(bool, u64), Error> {
        let block_size = self.block_size();
        assert_eq!(start_offset % block_size, 0);

        if start_offset > self.get_size() {
            bail!(FxfsError::OutOfRange)
        }

        if start_offset == self.get_size() {
            return Ok((false, 0));
        }

        let tree = &self.store().tree;
        let layer_set = tree.layer_set();
        let offset_key = ObjectKey::attribute(
            self.object_id(),
            self.attribute_id(),
            AttributeKey::Extent(Extent::search_key_from_offset(start_offset)),
        );
        let mut merger = layer_set.merger();
        let mut iter = merger.query(Query::FullRange(&offset_key)).await?;

        let mut allocated = None;
        let mut end = start_offset;

        loop {
            // Iterate through the extents, each time setting `end` as the end of the previous
            // extent
            match iter.get() {
                Some(ItemRef {
                    key:
                        ObjectKey {
                            object_id,
                            data:
                                ObjectKeyData::Attribute(attribute_id, AttributeKey::Extent(extent_key)),
                        },
                    value: ObjectValue::Extent(extent_value),
                    ..
                }) => {
                    // Equivalent of getting no extents back
                    if *object_id != self.object_id() || *attribute_id != self.attribute_id() {
                        if allocated == Some(false) || allocated.is_none() {
                            end = self.get_size();
                            allocated = Some(false);
                        }
                        break;
                    }
                    ensure!(block_size.is_aligned(extent_key), FxfsError::Inconsistent);
                    if extent_key.start > end {
                        // If a previous extent has already been visited and we are tracking an
                        // allocated set, we are only interested in an extent where the range of the
                        // current extent follows immediately after the previous one.
                        if allocated == Some(true) {
                            break;
                        } else {
                            // The gap between the previous `end` and this extent is not allocated
                            end = extent_key.start;
                            allocated = Some(false);
                            // Continue this iteration, except now the `end` is set to the end of
                            // the "previous" extent which is this gap between the start_offset
                            // and the current extent
                        }
                    }

                    // We can assume that from here, the `end` points to the end of a previous
                    // extent.
                    match extent_value {
                        // The current extent has been allocated
                        ExtentValue::Some { .. } => {
                            // Stop searching if previous extent was marked deleted
                            if allocated == Some(false) {
                                break;
                            }
                            allocated = Some(true);
                        }
                        // This extent has been marked deleted
                        ExtentValue::None => {
                            // Stop searching if previous extent was marked allocated
                            if allocated == Some(true) {
                                break;
                            }
                            allocated = Some(false);
                        }
                    }
                    end = extent_key.end;
                }
                // This occurs when there are no extents left
                None => {
                    if allocated == Some(false) || allocated.is_none() {
                        end = self.get_size();
                        allocated = Some(false);
                    }
                    // Otherwise, we were monitoring extents that were allocated, so just exit.
                    break;
                }
                // Non-extent records (Object, Child, GraveyardEntry) are ignored.
                Some(_) => {}
            }
            iter.advance().await?;
        }

        Ok((allocated.unwrap(), end - start_offset))
    }

    pub async fn txn_write<'a>(
        &'a self,
        transaction: &mut Transaction<'a>,
        offset: u64,
        buf: BufferRef<'_>,
    ) -> Result<(), Error> {
        self.txn_write_with_cipher(transaction, offset, buf, None).await
    }

    pub async fn txn_write_with_cipher<'a>(
        &'a self,
        transaction: &mut Transaction<'a>,
        offset: u64,
        buf: BufferRef<'_>,
        cipher: Option<&dyn Cipher>,
    ) -> Result<(), Error> {
        if buf.is_empty() {
            return Ok(());
        }
        let (aligned, mut transfer_buf) =
            self.handle.align_buffer_with_cipher(self.attribute_id(), offset, buf, cipher).await?;
        self.handle
            .multi_write_with_cipher(
                transaction,
                self.attribute_id(),
                None,
                cipher,
                std::slice::from_ref(&aligned),
                transfer_buf.as_mut(),
            )
            .await?;
        if offset + buf.len() as u64 > self.txn_get_size(transaction) {
            self.txn_update_size(transaction, offset + buf.len() as u64).await?;
        }
        Ok(())
    }

    // Writes to multiple ranges with data provided in `buf`.  The buffer can be modified in place
    // if encryption takes place.  The ranges must all be aligned and no change to content size is
    // applied; the caller is responsible for updating size if required.
    pub async fn multi_write<'a>(
        &'a self,
        transaction: &mut Transaction<'a>,
        attribute_id: AttributeId,
        ranges: &[Range<u64>],
        buf: MutableBufferRef<'_>,
    ) -> Result<(), Error> {
        self.handle.multi_write(transaction, attribute_id, None, ranges, buf).await
    }

    /// Like [`Self::multi_write`], but first consumes space from `preallocation` (if
    /// present and non-empty) before falling back to regular allocation.
    pub async fn multi_write_with_preallocation<'a>(
        &'a self,
        transaction: &mut Transaction<'a>,
        attribute_id: AttributeId,
        preallocation: Option<&mut crate::object_store::allocator::Preallocation>,
        ranges: &[Range<u64>],
        buf: MutableBufferRef<'_>,
    ) -> Result<(), Error> {
        self.handle
            .multi_write_with_preallocation(
                transaction,
                attribute_id,
                None,
                preallocation,
                ranges,
                buf,
            )
            .await
    }

    // `buf` is mutable as an optimization, since the write may require encryption, we can
    // encrypt the buffer in-place rather than copying to another buffer if the write is
    // already aligned.
    //
    // Note: in the event of power failure during an overwrite() call, it is possible that
    // old data (which hasn't been overwritten with new bytes yet) may be exposed to the user.
    // Since the old data should be encrypted, it is probably safe to expose, although not ideal.
    pub async fn overwrite(
        &self,
        mut offset: u64,
        mut buf: MutableBufferRef<'_>,
        options: OverwriteOptions,
    ) -> Result<(), Error> {
        if buf.is_empty() {
            return Ok(());
        }
        ensure!((buf.len() as u32) % self.store().device.block_size() == 0, FxfsError::InvalidArgs);
        let start_offset = offset;
        let end = offset + buf.len() as u64;

        let key_id = self.get_key(None).await?.0;

        // The transaction only ends up being used if allow_allocations is true
        let mut transaction =
            if options.allow_allocations { Some(self.new_transaction().await?) } else { None };
        let old_size = self.get_size();
        if end > old_size {
            if let Some(txn) = transaction.take() {
                // Trim any leftover extents beyond `old_size` before scanning or writing extents so
                // multi-batch trimming never commits new extents past `old_size`.
                transaction =
                    Some(self.trim_before_grow(txn, self.attribute_id(), Some(old_size)).await?);
            }
        }

        // We build up a list of writes to perform later
        let mut writes = FuturesOrdered::new();
        let mut first_write = options.barrier_on_first_write;

        // We create a new scope here, so that the merger iterator will get dropped before we try to
        // commit our transaction. Otherwise the transaction commit would block.
        {
            let store = self.store();
            let store_object_id = store.store_object_id;
            let allocator = store.allocator();
            let tree = &store.tree;
            let layer_set = tree.layer_set();
            let mut merger = layer_set.merger();
            let mut iter = merger
                .query(Query::LimitedRange(&ObjectKey::extent(
                    self.object_id(),
                    self.attribute_id(),
                    offset..end,
                )))
                .await?;
            let block_size = self.block_size();

            loop {
                let (device_offset, bytes_to_write, should_advance) = match iter.get() {
                    Some(ItemRef {
                        key:
                            ObjectKey {
                                object_id,
                                data:
                                    ObjectKeyData::Attribute(attribute_id, AttributeKey::Extent(extent)),
                            },
                        value: ObjectValue::Extent(ExtentValue::Some { .. }),
                        ..
                    }) if *object_id == self.object_id()
                        && *attribute_id == self.attribute_id()
                        && extent.end == offset =>
                    {
                        iter.advance().await?;
                        continue;
                    }
                    Some(ItemRef {
                        key:
                            ObjectKey {
                                object_id,
                                data:
                                    ObjectKeyData::Attribute(attribute_id, AttributeKey::Extent(_)),
                            },
                        value: ObjectValue::Extent(ExtentValue::None),
                        ..
                    }) if *object_id == self.object_id()
                        && *attribute_id == self.attribute_id() =>
                    {
                        iter.advance().await?;
                        continue;
                    }
                    Some(ItemRef {
                        key:
                            ObjectKey {
                                object_id,
                                data:
                                    ObjectKeyData::Attribute(attribute_id, AttributeKey::Extent(extent)),
                            },
                        value,
                        ..
                    }) if *object_id == self.object_id()
                        && *attribute_id == self.attribute_id()
                        && extent.start <= offset =>
                    {
                        match value {
                            ObjectValue::Extent(ExtentValue::Some {
                                device_offset,
                                mode: ExtentMode::Raw,
                                ..
                            }) => {
                                ensure!(
                                    block_size.is_aligned(extent)
                                        && block_size.is_aligned(device_offset),
                                    FxfsError::Inconsistent
                                );
                                let offset_within_extent = offset - extent.start;
                                let remaining_length_of_extent = (extent
                                    .end
                                    .checked_sub(offset)
                                    .ok_or(FxfsError::Inconsistent)?)
                                    as usize;
                                // Yields (device_offset, bytes_to_write, should_advance)
                                (
                                    device_offset + offset_within_extent,
                                    min(buf.len(), remaining_length_of_extent),
                                    true,
                                )
                            }
                            ObjectValue::Extent(ExtentValue::Some { .. }) => {
                                // TODO(https://fxbug.dev/42066056): Maybe we should create
                                // a new extent without checksums?
                                bail!(
                                    "extent from ({},{}) which overlaps offset \
                                        {} has the wrong extent mode",
                                    extent.start,
                                    extent.end,
                                    offset
                                )
                            }
                            _ => {
                                bail!(
                                    "overwrite failed: extent overlapping offset {} has \
                                      unexpected ObjectValue",
                                    offset
                                )
                            }
                        }
                    }
                    maybe_item_ref => {
                        if let Some(transaction) = transaction.as_mut() {
                            assert_eq!(options.allow_allocations, true);
                            assert_eq!(offset % self.block_size(), 0);

                            // We are going to make a new extent, but let's check if there is an
                            // extent after us. If there is an extent after us, then we don't want
                            // our new extent to bump into it...
                            let mut bytes_to_allocate = self
                                .block_size()
                                .align_up(buf.len() as u64)
                                .ok_or(FxfsError::TooBig)?;
                            if let Some(ItemRef {
                                key:
                                    ObjectKey {
                                        object_id,
                                        data:
                                            ObjectKeyData::Attribute(
                                                attribute_id,
                                                AttributeKey::Extent(extent),
                                            ),
                                    },
                                ..
                            }) = maybe_item_ref
                            {
                                if *object_id == self.object_id()
                                    && *attribute_id == self.attribute_id()
                                    && offset < extent.start
                                {
                                    let bytes_until_next_extent = extent.start - offset;
                                    bytes_to_allocate =
                                        min(bytes_to_allocate, bytes_until_next_extent);
                                }
                            }

                            let device_range = allocator
                                .allocate(transaction, store_object_id, bytes_to_allocate)
                                .await?;
                            let device_range_len = device_range.end - device_range.start;
                            transaction.add(
                                store_object_id,
                                Mutation::merge_object(
                                    ObjectKey::extent(
                                        self.object_id(),
                                        self.attribute_id(),
                                        offset..offset + device_range_len,
                                    ),
                                    ObjectValue::Extent(ExtentValue::new_raw(
                                        device_range.start,
                                        key_id,
                                    )),
                                ),
                            );

                            self.update_allocated_size(transaction, device_range_len, 0).await?;

                            // Yields (device_offset, bytes_to_write, should_advance)
                            (device_range.start, min(buf.len(), device_range_len as usize), false)
                        } else {
                            bail!(
                                "no extent overlapping offset {}, \
                                and new allocations are not allowed",
                                offset
                            )
                        }
                    }
                };
                let (current_buf, remaining_buf) = buf.split_at_mut(bytes_to_write);
                let flags = if first_write {
                    first_write = false;
                    WriteFlags::PRE_BARRIER
                } else {
                    WriteFlags::empty()
                };
                writes.push_back(self.write_at(offset, current_buf, device_offset, flags));
                if remaining_buf.len() == 0 {
                    break;
                } else {
                    buf = remaining_buf;
                    offset += bytes_to_write as u64;
                    if should_advance {
                        iter.advance().await?;
                    }
                }
            }
        }

        self.store().logical_write_ops.fetch_add(1, Ordering::Relaxed);
        // The checksums are being ignored here, but we don't need to know them
        writes.try_collect::<Vec<MaybeChecksums>>().await?;

        if let Some(mut transaction) = transaction {
            assert_eq!(options.allow_allocations, true);
            if end > old_size {
                self.zero_tail_and_update_size(&mut transaction, old_size, start_offset, end)
                    .await?;
            }
            if !transaction.is_empty() {
                transaction.commit().await?;
            }
        }

        Ok(())
    }

    // Within a transaction, the size of the object might have changed, so get the size from there
    // if it exists, otherwise, fall back on the cached size.
    fn txn_get_size(&self, transaction: &Transaction<'_>) -> u64 {
        transaction
            .get_object_mutation(
                self.store().store_object_id,
                ObjectKey::attribute(
                    self.object_id(),
                    self.attribute_id(),
                    AttributeKey::Attribute,
                ),
            )
            .and_then(|m| {
                if let ObjectItem { value: ObjectValue::Attribute { size, .. }, .. } = m.item {
                    Some(size)
                } else {
                    None
                }
            })
            .unwrap_or_else(|| self.get_size())
    }

    pub async fn txn_update_size<'a>(
        &'a self,
        transaction: &mut Transaction<'a>,
        new_size: u64,
    ) -> Result<(), Error> {
        let key =
            ObjectKey::attribute(self.object_id(), self.attribute_id(), AttributeKey::Attribute);
        let mut mutation = if let Some(mutation) =
            transaction.get_object_mutation(self.store().store_object_id(), key.clone())
        {
            mutation.clone()
        } else {
            ObjectStoreMutation {
                item: self.store().tree().find(&key).await?.ok_or(FxfsError::NotFound)?,
                op: Operation::ReplaceOrInsert,
            }
        };
        if let ObjectValue::Attribute { size, .. } = &mut mutation.item.value {
            *size = new_size;
        } else {
            bail!(anyhow!(FxfsError::Inconsistent).context("Unexpected object value"));
        }
        transaction.add_with_object(
            self.store().store_object_id(),
            Mutation::ObjectStore(mutation),
            AssocObj::Borrowed(self),
        );
        Ok(())
    }

    async fn update_allocated_size(
        &self,
        transaction: &mut Transaction<'_>,
        allocated: u64,
        deallocated: u64,
    ) -> Result<(), Error> {
        self.handle.update_allocated_size(transaction, allocated, deallocated).await
    }

    pub fn truncate_overwrite_ranges(&self, size: u64) -> Result<(), Error> {
        let cutoff = self.block_size().align_up(size).ok_or(FxfsError::TooBig)?;
        self.with_overwrite_ranges_mut(|ranges| {
            if let Some(ranges) = ranges {
                ranges.truncate(cutoff);
            }
        });
        Ok(())
    }

    pub async fn shrink<'a>(
        &'a self,
        transaction: &mut Transaction<'a>,
        size: u64,
    ) -> Result<NeedsTrim, Error> {
        let needs_trim = self.handle.shrink(transaction, self.attribute_id(), size).await?;
        self.txn_update_size(transaction, size).await?;
        Ok(needs_trim)
    }

    /// Finishes trimming any leftover extents for `attribute_id` from a prior shrink before growing
    /// or overwriting, committing the final trim batch (along with any `ObjectValue::Trim` removal)
    /// and starting a fresh transaction so `store.tree` reflects the trimmed state.
    ///
    /// If `from_offset` is `Some(offset)`, trims extents beyond `offset`; otherwise uses the
    /// attribute's stored size (`TrimMode::UseSize`).
    ///
    /// `transaction` must be empty on entry so intermediate trim commits cannot flush unrelated
    /// mutations.
    async fn trim_before_grow<'a>(
        &'a self,
        transaction: Transaction<'a>,
        attribute_id: AttributeId,
        from_offset: Option<u64>,
    ) -> Result<Transaction<'a>, Error> {
        debug_assert!(transaction.is_empty());
        let store = self.store();
        let object_id = self.object_id();
        let Some(graveyard_entry) = store.graveyard_entry(object_id).await? else {
            return Ok(transaction);
        };
        // Declare `abort_guard` before `transaction` so that if this future is dropped or returns
        // an error, `transaction` drops (releasing locks) before the guard queues a graveyard trim.
        let mut abort_guard = None;
        let mut transaction = transaction;
        loop {
            let mode = match from_offset {
                Some(offset) => TrimMode::FromOffset(offset),
                None => TrimMode::UseSize,
            };
            match store.trim_some(&mut transaction, object_id, attribute_id, mode).await? {
                TrimResult::Incomplete => {
                    let committed = transaction.commit().await?;
                    abort_guard.get_or_insert_with(|| {
                        let on_abort = self.handle.queue_trim_on_abort();
                        scopeguard::guard((), |()| on_abort())
                    });
                    transaction = committed.continue_transaction().await?;
                }
                TrimResult::Done(_) => break,
            }
        }
        if matches!(graveyard_entry, ObjectValue::Trim) {
            store
                .remove_trim_from_graveyard_if_done(&mut transaction, object_id, attribute_id)
                .await?;
        }
        if !transaction.is_empty() {
            let committed = transaction.commit().await?;
            if let Some(guard) = abort_guard.take() {
                scopeguard::ScopeGuard::into_inner(guard);
            }
            transaction = committed.continue_transaction().await?;
        } else if let Some(guard) = abort_guard.take() {
            scopeguard::ScopeGuard::into_inner(guard);
        }
        Ok(transaction)
    }

    /// Zeroes any unwritten tail bytes in `[old_size..min(zero_end, align_up(old_size)))` of the
    /// block containing `old_size` (if `old_size` is not block-aligned and `zero_end > old_size`)
    /// and updates the attribute size to `size`.
    async fn zero_tail_and_update_size<'a>(
        &'a self,
        transaction: &mut Transaction<'a>,
        old_size: u64,
        zero_end: u64,
        size: u64,
    ) -> Result<(), Error> {
        let store = self.store();
        // We might need to zero out the tail of the old last block.
        let block_size = self.block_size();
        if zero_end > old_size && !block_size.is_aligned(old_size) {
            enum TailBlockMode {
                Cow,
                Overwrite,
                Raw,
            }
            let aligned_old_size = block_size.align_down(old_size);
            let tail_block = {
                let layer_set = store.tree.layer_set();
                let mut merger = layer_set.merger();
                let iter = merger
                    .query(Query::LimitedRange(&ObjectKey::extent(
                        self.object_id(),
                        self.attribute_id(),
                        aligned_old_size..aligned_old_size + block_size,
                    )))
                    .await?;
                match iter.get() {
                    Some(ItemRef {
                        key:
                            ObjectKey {
                                object_id,
                                data:
                                    ObjectKeyData::Attribute(
                                        attribute_id,
                                        AttributeKey::Extent(extent_key),
                                    ),
                            },
                        value:
                            ObjectValue::Extent(ExtentValue::Some { device_offset, key_id, mode }),
                        ..
                    }) if *object_id == self.object_id()
                        && *attribute_id == self.attribute_id()
                        && extent_key.start <= aligned_old_size =>
                    {
                        let tail_mode = match mode {
                            ExtentMode::OverwritePartial(bitmap) => {
                                ensure!(
                                    block_size.is_aligned(extent_key.start),
                                    FxfsError::Inconsistent
                                );
                                let block_index =
                                    ((aligned_old_size - extent_key.start) / block_size) as usize;
                                bitmap
                                    .get(block_index)
                                    .ok_or(FxfsError::Inconsistent)?
                                    .then_some(TailBlockMode::Overwrite)
                            }
                            ExtentMode::Overwrite => Some(TailBlockMode::Overwrite),
                            ExtentMode::Raw => Some(TailBlockMode::Raw),
                            ExtentMode::Cow(_) => Some(TailBlockMode::Cow),
                        };
                        if let Some(tail_mode) = tail_mode {
                            let device_offset = device_offset
                                .checked_add(aligned_old_size - extent_key.start)
                                .ok_or(FxfsError::Inconsistent)?;
                            ensure!(block_size.is_aligned(device_offset), FxfsError::Inconsistent);
                            Some((*attribute_id, device_offset, *key_id, tail_mode))
                        } else {
                            None
                        }
                    }
                    _ => None,
                }
            };
            if let Some((attribute_id, device_offset, key_id, tail_mode)) = tail_block {
                let mut buf = self.allocate_buffer(block_size.get() as usize).await;
                self.read_and_decrypt(device_offset, aligned_old_size, buf.as_mut(), key_id)
                    .await?;
                let zero_end_in_block =
                    min(block_size.get(), zero_end.saturating_sub(aligned_old_size)) as usize;
                buf.subslice_mut((old_size % block_size) as usize..zero_end_in_block).fill(0);
                match tail_mode {
                    TailBlockMode::Overwrite => {
                        self.multi_overwrite(
                            transaction,
                            attribute_id,
                            &[aligned_old_size..aligned_old_size + block_size],
                            buf.as_mut(),
                        )
                        .await?;
                    }
                    TailBlockMode::Raw => {
                        // Write back in-place so the extent stays `ExtentMode::Raw` rather than
                        // being converted into `ExtentMode::Cow` by `multi_write`.
                        let maybe_checksums = self
                            .handle
                            .write_at(
                                attribute_id,
                                aligned_old_size,
                                buf.as_mut(),
                                Some(key_id),
                                device_offset,
                            )
                            .await?;
                        if !store.filesystem().options().barriers_enabled {
                            if let MaybeChecksums::Fletcher(checksums) = maybe_checksums {
                                transaction.add_checksum(
                                    store.store_object_id(),
                                    device_offset..device_offset + block_size,
                                    checksums,
                                    /* first_write: */ false,
                                );
                            }
                        }
                    }
                    TailBlockMode::Cow => {
                        self.multi_write(
                            transaction,
                            attribute_id,
                            &[aligned_old_size..aligned_old_size + block_size],
                            buf.as_mut(),
                        )
                        .await?;
                    }
                }
            }
        }
        self.txn_update_size(transaction, size).await?;
        Ok(())
    }

    /// Extends the file from `old_size` to `size` in `transaction`, returning the transaction for
    /// the caller to commit.
    ///
    /// Before updating the file size, finishes trimming any leftover extents beyond `old_size`
    /// from a prior shrink (which may commit intermediate batches) and zeroes the tail of any
    /// partial block at `old_size` so the extended region reads as zeroes.
    ///
    /// `transaction` must be empty on entry so intermediate trim commits cannot flush unrelated
    /// mutations.
    pub async fn grow<'a>(
        &'a self,
        mut transaction: Transaction<'a>,
        old_size: u64,
        size: u64,
    ) -> Result<Transaction<'a>, Error> {
        transaction =
            self.trim_before_grow(transaction, self.attribute_id(), Some(old_size)).await?;
        self.zero_tail_and_update_size(&mut transaction, old_size, u64::MAX, size).await?;
        Ok(transaction)
    }

    /// Attempts to pre-allocate a `file_range` of bytes for this object.
    /// Returns a set of device ranges (i.e. potentially multiple extents).
    ///
    /// It may not be possible to preallocate the entire requested range in one request
    /// due to limitations on transaction size. In such cases, we will preallocate as much as
    /// we can up to some (arbitrary, internal) limit on transaction size.
    ///
    /// `file_range.start` is modified to point at the end of the logical range
    /// that was preallocated such that repeated calls to `preallocate_range` with new
    /// transactions can be used to preallocate ranges of any size.
    ///
    /// Requested range must be a multiple of block size.
    pub async fn preallocate_range<'a>(
        &'a self,
        transaction: &mut Transaction<'a>,
        file_range: &mut Range<u64>,
    ) -> Result<Vec<Range<u64>>, Error> {
        let block_size = self.block_size();
        ensure!(block_size.is_aligned(&*file_range), FxfsError::InvalidArgs);
        ensure!(!self.handle.is_encrypted(), FxfsError::NotSupported);
        if file_range.is_empty() {
            return Ok(Vec::new());
        }
        let mut ranges = Vec::new();
        let tree = &self.store().tree;
        let layer_set = tree.layer_set();
        let mut merger = layer_set.merger();
        let mut iter = merger
            .query(Query::LimitedRange(&ObjectKey::extent(
                self.object_id(),
                self.attribute_id(),
                file_range.clone(),
            )))
            .await?;
        let mut allocated = 0;
        let key_id = self.get_key(None).await?.0;
        'outer: while file_range.start < file_range.end {
            let allocate_end = loop {
                match iter.get() {
                    // Case for allocated extents for the same object that overlap with file_range.
                    Some(ItemRef {
                        key:
                            ObjectKey {
                                object_id,
                                data:
                                    ObjectKeyData::Attribute(attribute_id, AttributeKey::Extent(extent)),
                            },
                        value: ObjectValue::Extent(ExtentValue::Some { device_offset, .. }),
                        ..
                    }) if *object_id == self.object_id()
                        && *attribute_id == self.attribute_id()
                        && extent.start < file_range.end =>
                    {
                        ensure!(
                            extent.is_valid()
                                && block_size.is_aligned(extent)
                                && block_size.is_aligned(device_offset),
                            FxfsError::Inconsistent
                        );
                        // If the start of the requested file_range overlaps with an existing extent...
                        if extent.start <= file_range.start {
                            // Record the existing extent and move on.
                            let device_range = device_offset
                                .checked_add(file_range.start - extent.start)
                                .ok_or(FxfsError::Inconsistent)?
                                ..device_offset
                                    .checked_add(min(extent.end, file_range.end) - extent.start)
                                    .ok_or(FxfsError::Inconsistent)?;
                            file_range.start += device_range.end - device_range.start;
                            ranges.push(device_range);
                            if file_range.start >= file_range.end {
                                break 'outer;
                            }
                            iter.advance().await?;
                            continue;
                        } else {
                            // There's nothing allocated between file_range.start and the beginning
                            // of this extent.
                            break extent.start;
                        }
                    }
                    // Case for deleted extents eclipsed by file_range.
                    Some(ItemRef {
                        key:
                            ObjectKey {
                                object_id,
                                data:
                                    ObjectKeyData::Attribute(attribute_id, AttributeKey::Extent(extent)),
                            },
                        value: ObjectValue::Extent(ExtentValue::None),
                        ..
                    }) if *object_id == self.object_id()
                        && *attribute_id == self.attribute_id()
                        && extent.end < file_range.end =>
                    {
                        iter.advance().await?;
                    }
                    _ => {
                        // We can just preallocate the rest.
                        break file_range.end;
                    }
                }
            };
            let device_range = self
                .store()
                .allocator()
                .allocate(
                    transaction,
                    self.store().store_object_id(),
                    allocate_end - file_range.start,
                )
                .await
                .context("Allocation failed")?;
            allocated += device_range.end - device_range.start;
            let this_file_range =
                file_range.start..file_range.start + device_range.end - device_range.start;
            file_range.start = this_file_range.end;
            transaction.add(
                self.store().store_object_id,
                Mutation::merge_object(
                    ObjectKey::extent(self.object_id(), self.attribute_id(), this_file_range),
                    ObjectValue::Extent(ExtentValue::new_raw(device_range.start, key_id)),
                ),
            );
            ranges.push(device_range);
            // If we didn't allocate all that we requested, we'll loop around and try again.
            // ... unless we have filled the transaction. The caller should check file_range.
            if transaction.mutations().len() > TRANSACTION_MUTATION_THRESHOLD {
                break;
            }
        }
        // Update the file size if it changed.
        if file_range.start > block_size.align_up(self.txn_get_size(transaction)).unwrap() {
            self.txn_update_size(transaction, file_range.start).await?;
        }
        self.update_allocated_size(transaction, allocated, 0).await?;
        Ok(ranges)
    }

    pub async fn update_attributes<'a>(
        &self,
        transaction: &mut Transaction<'a>,
        node_attributes: Option<&fio::MutableNodeAttributes>,
        change_time: Option<Timestamp>,
    ) -> Result<(), Error> {
        // This codepath is only called by files, whose wrapping key id users cannot directly set
        // as per fscrypt.
        ensure!(
            !matches!(
                node_attributes,
                Some(fio::MutableNodeAttributes { encryption_policy: Some(_), .. })
            ),
            FxfsError::BadPath
        );
        self.handle.update_attributes(transaction, node_attributes, change_time).await
    }

    /// Get the default set of transaction options for this object. This is mostly the overall
    /// default, modified by any [`HandleOptions`] held by this handle.
    pub fn default_transaction_options<'b>(&self) -> Options<'b> {
        self.handle.default_transaction_options()
    }

    pub async fn new_transaction<'b>(&self) -> Result<Transaction<'b>, Error> {
        self.new_transaction_with_options(self.default_transaction_options()).await
    }

    pub async fn new_transaction_with_options<'b>(
        &self,
        options: Options<'b>,
    ) -> Result<Transaction<'b>, Error> {
        self.handle.new_transaction_with_options(self.attribute_id(), options).await
    }

    /// Flushes the underlying device.  This is expensive and should be used sparingly.
    pub async fn flush_device(&self) -> Result<(), Error> {
        self.handle.flush_device().await
    }

    /// Reads an entire attribute.
    pub async fn read_attr(&self, attribute_id: AttributeId) -> Result<Option<Box<[u8]>>, Error> {
        self.handle.read_attr(attribute_id).await
    }

    /// Writes an entire attribute.  This *always* uses the volume data key.
    pub async fn write_attr(&self, attribute_id: AttributeId, data: &[u8]) -> Result<(), Error> {
        // Must be different attribute otherwise cached size gets out of date.
        assert_ne!(attribute_id, self.attribute_id());
        let mut transaction = self.handle.new_transaction(attribute_id).await?;
        transaction = self.trim_before_grow(transaction, attribute_id, None).await?;
        if self.handle.write_attr(&mut transaction, attribute_id, data).await?.0 {
            return self
                .commit_and_trim(transaction, attribute_id, data.len() as u64, "write_attr")
                .await;
        }
        transaction.commit().await?;
        Ok(())
    }

    /// Commits `transaction` (which has just shrunk `attribute_id` to `size` and ensured a
    /// graveyard entry exists) and trims remaining extents beyond `size` across subsequent
    /// transaction batches.
    async fn commit_and_trim(
        &self,
        transaction: Transaction<'_>,
        attribute_id: AttributeId,
        size: u64,
        op_name: &str,
    ) -> Result<(), Error> {
        let store = self.store();
        let mut committed = transaction.commit().await?;
        committed.on_abort(self.handle.queue_trim_on_abort());
        let result: Result<(), Error> = async {
            let mut transaction = committed.continue_transaction().await?;
            while matches!(
                store
                    .trim_some(
                        &mut transaction,
                        self.object_id(),
                        attribute_id,
                        TrimMode::FromOffset(size),
                    )
                    .await?,
                TrimResult::Incomplete
            ) {
                transaction = transaction.commit().await?.continue_transaction().await?;
            }
            store
                .remove_trim_from_graveyard_if_done(
                    &mut transaction,
                    self.object_id(),
                    attribute_id,
                )
                .await?;
            transaction.commit().await?;
            Ok(())
        }
        .await;
        if let Err(error) = result {
            warn!(
                error:?,
                store_id = store.store_object_id(),
                oid = self.object_id(),
                attribute_id;
                "Failed to trim after {op_name}"
            );
        }
        Ok(())
    }

    async fn read_and_decrypt(
        &self,
        device_offset: u64,
        file_offset: u64,
        buffer: MutableBufferRef<'_>,
        key_id: u64,
    ) -> Result<(), Error> {
        self.handle
            .read_and_decrypt(self.attribute_id, device_offset, file_offset, buffer, key_id)
            .await
    }

    /// Truncates a file to a given size (growing/shrinking as required).
    ///
    /// Nb: Most code will want to call truncate() instead. This method is used
    /// to update the super block -- a case where we must borrow metadata space.
    pub async fn truncate_with_options(
        &self,
        mut options: Options<'_>,
        size: u64,
    ) -> Result<(), Error> {
        let borrowed_for_shrink =
            size < self.get_size() && matches!(options.reservation, ReservationOptions::New);
        if borrowed_for_shrink {
            options.reservation = ReservationOptions::Borrowed;
        }
        let mut transaction = self.new_transaction_with_options(options).await?;
        let mut old_size = self.get_size();
        if size > old_size && borrowed_for_shrink {
            // The file shrank while we were waiting for the lock and we now need to grow it,
            // which might require allocating space.
            drop(transaction);
            options.reservation = ReservationOptions::New;
            transaction = self.new_transaction_with_options(options).await?;
            old_size = self.get_size();
        }
        {
            let state = self.state.lock();
            match &*state {
                DataObjectState::Standard(_) => {}
                _ => bail!(anyhow!(FxfsError::AccessDenied).context("Cannot truncate verity file")),
            }
        }
        if size == old_size {
            return Ok(());
        }
        if size < old_size {
            if self.shrink(&mut transaction, size).await?.0 {
                return self
                    .commit_and_trim(transaction, self.attribute_id(), size, "truncate")
                    .await;
            }
        } else {
            transaction = self.grow(transaction, old_size, size).await?;
        }
        transaction.commit().await?;
        Ok(())
    }

    pub async fn get_properties(&self) -> Result<ObjectProperties, Error> {
        // We don't take a read guard here since the object properties are contained in a single
        // object, which cannot be inconsistent with itself. The LSM tree does not return
        // intermediate states for a single object.
        let value = self
            .store()
            .tree
            .find_value(&ObjectKey::object(self.object_id()))
            .await?
            .expect("Unable to find object record");
        match value {
            ObjectValue::Object {
                kind: ObjectKind::File { refs, .. },
                attributes:
                    ObjectAttributes {
                        creation_time,
                        modification_time,
                        posix_attributes,
                        allocated_size,
                        access_time,
                        change_time,
                        ..
                    },
            } => Ok(ObjectProperties {
                refs,
                allocated_size,
                data_attribute_size: self.get_size(),
                creation_time,
                modification_time,
                access_time,
                change_time,
                sub_dirs: 0,
                posix_attributes,
                dir_type: DirType::Normal,
            }),
            _ => bail!(FxfsError::NotFile),
        }
    }

    /// Returns the set of file_offset->extent mappings for this file. The extents will be sorted by
    /// their logical offset within the file.
    ///
    /// *NOTE*: This operation is potentially expensive and should generally be avoided.
    pub async fn device_extents(&self) -> Result<Vec<FileExtent>, Error> {
        let tree = &self.store().tree;
        let layer_set = tree.layer_set();
        let mut merger = layer_set.merger();
        let stream = self.handle.extent_stream(&mut merger, self.attribute_id()).await?;
        let extents: Vec<FileExtent> = stream.try_collect().await?;
        Ok(extents)
    }

    /// Returns the contents of this object. This object must be < |limit| bytes in size.
    pub async fn contents(&self, limit: usize) -> Result<Box<[u8]>, Error> {
        let size = self.get_size();
        if size > limit as u64 {
            bail!("Object too big ({} > {})", size, limit);
        }
        self.read_bytes(0..size).await
    }

    /// Reads the contents of this object within `range`. `range` does not need to be block aligned.
    ///
    /// This method should be avoided in high-performance contexts. Use `read_aligned` instead.
    pub async fn read_bytes(&self, range: Range<u64>) -> Result<Box<[u8]>, Error> {
        const MAX_READ_BYTES_CHUNK_SIZE: usize = 2 * 1024 * 1024; // 2 MiB

        ensure!(range.start <= range.end, FxfsError::InvalidArgs);
        if range.is_empty() {
            return Ok(Box::default());
        }
        let fs = self.store().filesystem();
        let guard = fs
            .lock_manager()
            .read_lock(lock_keys![LockKey::object_attribute(
                self.store().store_object_id,
                self.object_id(),
                self.attribute_id(),
            )])
            .await;

        let size = self.get_size();
        if range.start >= size {
            return Ok(Box::default());
        }
        let end = std::cmp::min(range.end, size);
        let total_to_read = (end - range.start) as usize;
        let block_size = self.block_size();
        let aligned_start = block_size.align_down(range.start);
        let aligned_end = block_size.align_up(end).ok_or(FxfsError::TooBig)?;
        let total_aligned_len = aligned_end - aligned_start;

        let buf_size = std::cmp::min(total_aligned_len, MAX_READ_BYTES_CHUNK_SIZE as u64) as usize;
        let mut buf = self.allocate_buffer(buf_size).await;
        let mut out = Vec::with_capacity(total_to_read);
        let mut current_block_offset = aligned_start;

        while current_block_offset < end {
            let bytes_read =
                self.read_aligned_locked(current_block_offset, buf.as_mut(), &guard).await?;
            let chunk_start = current_block_offset;
            let chunk_end = current_block_offset + bytes_read as u64;
            let slice_start = std::cmp::max(range.start, chunk_start);
            let slice_end = std::cmp::min(end, chunk_end);
            let buf_offset = (slice_start - chunk_start) as usize;
            let to_copy = (slice_end - slice_start) as usize;
            buf.subslice(buf_offset..buf_offset + to_copy).append_to(&mut out);
            current_block_offset = current_block_offset.saturating_add(buf_size as u64);
        }
        Ok(out.into_boxed_slice())
    }

    /// Reads up to `buf.len()` bytes from `offset` while holding `guard`.
    ///
    /// Both `offset` and `buf.len()` must be aligned to the object's `block_size()`.
    ///
    /// `guard` must be an active read lock for this object's attribute.
    ///
    /// Returns the number of bytes read up to the object's size (or 0 if `offset >= size`). Holes/
    /// sparse extents within the read range are zero-filled. Callers should not make any
    /// assumptions about the contents of the buffer past the returned read amount. If this is a
    /// verified file (fs-verity), the data is validated against the Merkle tree before returning.
    async fn read_aligned_locked(
        &self,
        offset: u64,
        buf: MutableBufferRef<'_>,
        guard: &ReadGuard<'_>,
    ) -> Result<usize, Error> {
        self.read_aligned_locked_with_cipher(offset, buf, None, guard).await
    }

    async fn read_aligned_locked_with_cipher(
        &self,
        offset: u64,
        mut buf: MutableBufferRef<'_>,
        cipher: Option<&dyn Cipher>,
        guard: &ReadGuard<'_>,
    ) -> Result<usize, Error> {
        let block_size = self.block_size();
        debug_assert!(block_size.is_aligned(offset));
        debug_assert!(block_size.is_aligned(buf.len() as u64));

        let size = self.get_size();
        if offset >= size {
            return Ok(0);
        }
        let length = min(buf.len() as u64, size - offset) as usize;
        let aligned_length =
            block_size.align_up(length as u64).ok_or(FxfsError::Inconsistent)? as usize;
        buf = buf.subslice_mut(0..aligned_length);

        self.handle
            .read_aligned_unchecked_with_cipher(
                self.attribute_id(),
                offset,
                buf.reborrow(),
                cipher,
                guard,
            )
            .await?;
        if self.is_verified_file() {
            self.verify_data(offset as usize, buf.subslice(0..length).as_ptr_slice())?;
        }
        Ok(length)
    }

    /// Fills `buf` with bytes read from `offset` on the underlying device.
    ///
    /// Both `offset` and `buf.len()` must be aligned to the object's `block_size()`.
    ///
    /// Returns the number of bytes read. If `offset >= size`, returns 0. Holes/sparse extents
    /// within the read range are zero-filled. Callers should not make any assumptions about the
    /// contents of the buffer past the returned read amount.
    ///
    /// If the object is a verified file (fs-verity), the read data is validated against the Merkle
    /// tree before returning.
    ///
    /// This is an inherent version of the `ReadObjectHandle::read_aligned` trait method which
    /// avoids boxing the returned `Future`.
    pub async fn read_aligned(
        &self,
        offset: u64,
        buf: MutableBufferRef<'_>,
    ) -> Result<usize, Error> {
        self.read_aligned_with_optional_cipher(offset, buf, None).await
    }

    /// Like [`Self::read_aligned`], but decrypts using the explicitly provided `cipher` instead of
    /// looking up keys in `KeyManager`.
    pub async fn read_aligned_with_cipher(
        &self,
        offset: u64,
        buf: MutableBufferRef<'_>,
        cipher: &dyn Cipher,
    ) -> Result<usize, Error> {
        self.read_aligned_with_optional_cipher(offset, buf, Some(cipher)).await
    }

    async fn read_aligned_with_optional_cipher(
        &self,
        offset: u64,
        buf: MutableBufferRef<'_>,
        cipher: Option<&dyn Cipher>,
    ) -> Result<usize, Error> {
        let block_size = self.block_size();
        ensure!(block_size.is_aligned(offset), FxfsError::InvalidArgs);
        ensure!(block_size.is_aligned(buf.len() as u64), FxfsError::InvalidArgs);
        let fs = self.store().filesystem();
        let guard = fs
            .lock_manager()
            .read_lock(lock_keys![LockKey::object_attribute(
                self.store().store_object_id,
                self.object_id(),
                self.attribute_id(),
            )])
            .await;
        self.read_aligned_locked_with_cipher(offset, buf, cipher, &guard).await
    }
}

impl<S: LocalHandleOwner> AssociatedObject for DataObjectHandle<S> {
    fn will_apply_mutation(&self, mutation: &Mutation, _object_id: u64, _manager: &ObjectManager) {
        match mutation {
            Mutation::ObjectStore(ObjectStoreMutation {
                item:
                    ObjectItem {
                        key:
                            ObjectKey {
                                object_id,
                                data: ObjectKeyData::Attribute(attr_id, AttributeKey::Attribute),
                            },
                        value: ObjectValue::Attribute { size, .. },
                        ..
                    },
                ..
            }) if self.object_id() == *object_id && self.attribute_id() == *attr_id => {
                let old_size = self.content_size.swap(*size, atomic::Ordering::Relaxed);
                if *size < old_size {
                    let res = self.truncate_overwrite_ranges(*size);
                    debug_assert!(res.is_ok(), "align_up failed on shrunk size {size}: {res:?}");
                }
            }
            Mutation::ObjectStore(ObjectStoreMutation {
                item: ObjectItem { value: ObjectValue::VerifiedAttribute { size, .. }, .. },
                ..
            }) => {
                debug_assert_eq!(
                    self.get_size(),
                    *size,
                    "size should be set when verity is enabled and must not change"
                );
                self.finalize_fsverity_state()
            }
            Mutation::ObjectStore(ObjectStoreMutation {
                item:
                    ObjectItem {
                        key:
                            ObjectKey {
                                object_id,
                                data:
                                    ObjectKeyData::Attribute(attr_id, AttributeKey::Extent(extent)),
                            },
                        value: ObjectValue::Extent(ExtentValue::Some { mode, .. }),
                        ..
                    },
                ..
            }) if self.object_id() == *object_id && self.attribute_id() == *attr_id => match mode {
                ExtentMode::Overwrite | ExtentMode::OverwritePartial(_) => {
                    // If `enable_verity` transitioned state to `VerityStarted` concurrently while a
                    // transaction was in progress, `with_overwrite_ranges_mut` will still update
                    // the preserved ranges in case `enable_verity` fails and reverts to `Standard`.
                    self.with_overwrite_ranges_mut(|ranges| {
                        if let Some(ranges) = ranges {
                            ranges.apply_range(extent.clone().into());
                        }
                    });
                }
                ExtentMode::Raw | ExtentMode::Cow(_) => (),
            },
            _ => {}
        }
    }
}

impl<S: LocalHandleOwner> ObjectHandle for DataObjectHandle<S> {
    fn set_trace(&self, v: bool) {
        self.handle.set_trace(v)
    }

    fn object_id(&self) -> u64 {
        self.handle.object_id()
    }

    fn allocate_buffer(&self, size: usize) -> BufferFuture<'_> {
        self.handle.allocate_buffer(size)
    }

    fn block_size(&self) -> BlockSize {
        self.handle.block_size()
    }
}

impl<S: LocalHandleOwner> ReadObjectHandle for DataObjectHandle<S> {
    fn read_aligned<'a, 'b, 'c>(
        &'a self,
        offset: u64,
        buf: MutableBufferRef<'b>,
    ) -> Pin<Box<dyn Future<Output = Result<usize, Error>> + Send + 'c>>
    where
        'a: 'c,
        'b: 'c,
        Self: 'c,
    {
        Box::pin(DataObjectHandle::read_aligned(self, offset, buf))
    }

    fn get_size(&self) -> u64 {
        self.content_size.load(atomic::Ordering::Relaxed)
    }
}

impl<S: LocalHandleOwner> LayerObject for DataObjectHandle<S> {}

impl<S: LocalHandleOwner> WriteObjectHandle for DataObjectHandle<S> {
    async fn write_or_append(&self, offset: Option<u64>, buf: BufferRef<'_>) -> Result<u64, Error> {
        let mut transaction = self.new_transaction().await?;
        let old_size = self.get_size();
        let offset = offset.unwrap_or(old_size);
        if !buf.is_empty() && offset.saturating_add(buf.len() as u64) > old_size {
            transaction =
                self.trim_before_grow(transaction, self.attribute_id(), Some(old_size)).await?;
        }
        self.txn_write(&mut transaction, offset, buf).await?;
        let new_size = self.txn_get_size(&transaction);
        transaction.commit().await?;
        Ok(new_size)
    }

    async fn truncate(&self, size: u64) -> Result<(), Error> {
        self.truncate_with_options(self.default_transaction_options(), size).await
    }

    async fn flush(&self) -> Result<(), Error> {
        Ok(())
    }
}

/// Like object_handle::Writer, but allows custom transaction options to be set, and makes every
/// write go directly to the handle in a transaction.
pub struct DirectWriter<'a, S: LocalHandleOwner> {
    handle: &'a DataObjectHandle<S>,
    options: transaction::Options<'a>,
    cipher: Option<&'a dyn Cipher>,
    buffer: Buffer<'a>,
    offset: u64,
    buf_offset: usize,
}

const BUFFER_SIZE: usize = 1_048_576;

impl<S: LocalHandleOwner> Drop for DirectWriter<'_, S> {
    fn drop(&mut self) {
        if self.buf_offset != 0 {
            warn!("DirectWriter: dropping data, did you forget to call complete?");
        }
    }
}

impl<'a, S: LocalHandleOwner> DirectWriter<'a, S> {
    pub async fn new(
        handle: &'a DataObjectHandle<S>,
        options: transaction::Options<'a>,
    ) -> DirectWriter<'a, S> {
        Self::new_with_cipher(handle, options, None).await
    }

    pub async fn new_with_cipher(
        handle: &'a DataObjectHandle<S>,
        options: transaction::Options<'a>,
        cipher: Option<&'a dyn Cipher>,
    ) -> DirectWriter<'a, S> {
        Self {
            handle,
            options,
            cipher,
            buffer: handle.allocate_buffer(BUFFER_SIZE).await,
            offset: 0,
            buf_offset: 0,
        }
    }

    async fn flush(&mut self) -> Result<(), Error> {
        let mut transaction = self.handle.new_transaction_with_options(self.options).await?;
        self.handle
            .txn_write_with_cipher(
                &mut transaction,
                self.offset,
                self.buffer.subslice(0..self.buf_offset),
                self.cipher,
            )
            .await?;
        transaction.commit().await?;
        self.offset += self.buf_offset as u64;
        self.buf_offset = 0;
        Ok(())
    }
}

impl<'a, S: LocalHandleOwner> WriteBytes for DirectWriter<'a, S> {
    fn block_size(&self) -> BlockSize {
        self.handle.block_size()
    }

    async fn write_bytes(&mut self, mut buf: &[u8]) -> Result<(), Error> {
        while buf.len() > 0 {
            let to_do = std::cmp::min(buf.len(), BUFFER_SIZE - self.buf_offset);
            self.buffer
                .subslice_mut(self.buf_offset..self.buf_offset + to_do)
                .copy_from_slice(&buf[..to_do]);
            self.buf_offset += to_do;
            if self.buf_offset == BUFFER_SIZE {
                self.flush().await?;
            }
            buf = &buf[to_do..];
        }
        Ok(())
    }

    async fn complete(mut self) -> Result<u64, Error> {
        self.flush().await?;
        Ok(self.offset + self.buf_offset as u64)
    }

    async fn skip(&mut self, amount: u64) -> Result<(), Error> {
        if (BUFFER_SIZE - self.buf_offset) as u64 > amount {
            self.buffer.subslice_mut(self.buf_offset..self.buf_offset + amount as usize).fill(0);
            self.buf_offset += amount as usize;
        } else {
            self.flush().await?;
            self.offset += amount;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::bitmap::Bitmap;
    use crate::errors::FxfsError;
    use crate::filesystem::{FxFilesystem, FxFilesystemBuilder, OpenFxFilesystem, SyncOptions};
    use crate::fsck::{
        FsckOptions, fsck, fsck_volume, fsck_volume_with_options, fsck_with_options,
    };
    use crate::lsm_tree::Query;
    use crate::lsm_tree::types::{ItemRef, LayerIterator, MaybeContainsKey};
    use crate::object_handle::{
        ObjectHandle, ObjectProperties, ReadObjectHandle, WriteObjectHandle,
    };
    use crate::object_store::data_object_handle::{OverwriteOptions, WRITE_ATTR_BATCH_SIZE};
    use crate::object_store::directory::{ReplacedChild, replace_child, replace_child_with_purge};
    use crate::object_store::object_record::{FsverityMetadata, ObjectKey, ObjectValue, Timestamp};
    use crate::object_store::store_object_handle::{
        MAX_INLINE_XATTR_SIZE, SetExtendedAttributeMode,
    };
    use crate::object_store::transaction::{Mutation, Options, ReservationOptions, lock_keys};
    use crate::object_store::volume::root_volume;
    use crate::object_store::{
        AttributeId, AttributeKey, DataObjectHandle, DirType, Directory, Extent, ExtentMode,
        ExtentValue, HandleOptions, LockKey, NewChildStoreOptions, ObjectKeyData, ObjectStore,
        PosixAttributes, StoreOptions, TRANSACTION_MUTATION_THRESHOLD,
    };
    use crate::range::RangeExt;
    use crate::round::{round_down, round_up};
    use assert_matches::assert_matches;
    use fidl_fuchsia_io as fio;
    use fsverity_merkle::{FsVerityDescriptor, FsVerityDescriptorRaw};
    use fuchsia_async as fasync;
    use fuchsia_sync::Mutex;
    use futures::FutureExt;
    use futures::channel::oneshot::channel;
    use futures::stream::{FuturesUnordered, StreamExt};
    use fxfs_crypto::Crypt;
    use fxfs_insecure_crypto::new_insecure_crypt;
    use std::ops::Range;
    use std::sync::{Arc, Weak};
    use std::time::Duration;
    use storage_device::DeviceHolder;
    use storage_device::fake_device::FakeDevice;
    use test_case::test_case;

    const TEST_DEVICE_BLOCK_SIZE: u32 = 512;

    // Some tests (the preallocate_range ones) currently assume that the data only occupies a single
    // device block.
    const TEST_DATA_OFFSET: u64 = 5000;
    const TEST_DATA: &[u8] = b"hello";
    const TEST_OBJECT_SIZE: u64 = 5678;
    const TEST_OBJECT_ALLOCATED_SIZE: u64 = 4096;
    const TEST_OBJECT_NAME: &str = "foo";

    async fn test_filesystem() -> OpenFxFilesystem {
        let device = DeviceHolder::new(FakeDevice::new(8192, TEST_DEVICE_BLOCK_SIZE));
        FxFilesystem::new_empty(device).await.expect("new_empty failed")
    }

    async fn create_object_in_store(
        store: &Arc<ObjectStore>,
        write_object_test_data: bool,
    ) -> DataObjectHandle<ObjectStore> {
        let object;
        {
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

            object =
                ObjectStore::create_object(store, &mut transaction, HandleOptions::default(), None)
                    .await
                    .expect("create_object failed");

            let root_directory = Directory::open(store, store.root_directory_object_id())
                .await
                .expect("open failed");
            root_directory
                .add_child_file(&mut transaction, TEST_OBJECT_NAME, &object)
                .await
                .expect("add_child_file failed");

            if write_object_test_data {
                let align = TEST_DATA_OFFSET as usize % TEST_DEVICE_BLOCK_SIZE as usize;
                let mut buf = object.allocate_buffer(align + TEST_DATA.len()).await;
                buf.subslice_mut(align..buf.len()).copy_from_slice(TEST_DATA);
                object
                    .txn_write(&mut transaction, TEST_DATA_OFFSET, buf.subslice(align..buf.len()))
                    .await
                    .expect("write failed");
            }
            transaction.commit().await.expect("commit failed");
        }
        object.truncate(TEST_OBJECT_SIZE).await.expect("truncate failed");
        object
    }

    async fn create_object_with_key(
        fs: Arc<FxFilesystem>,
        crypt: Option<Arc<dyn Crypt>>,
        write_object_test_data: bool,
    ) -> DataObjectHandle<ObjectStore> {
        let store = if let Some(crypt) = crypt {
            let root_vol = root_volume(fs).await.expect("root_volume failed");
            root_vol
                .new_volume(
                    "test",
                    NewChildStoreOptions {
                        options: StoreOptions { crypt: Some(crypt), ..StoreOptions::default() },
                        ..Default::default()
                    },
                )
                .await
                .expect("new_volume failed")
        } else {
            fs.root_store()
        };
        create_object_in_store(&store, write_object_test_data).await
    }

    async fn test_filesystem_and_object_with_key(
        crypt: Option<Arc<dyn Crypt>>,
        write_object_test_data: bool,
    ) -> (OpenFxFilesystem, DataObjectHandle<ObjectStore>) {
        let fs = test_filesystem().await;
        let object = create_object_with_key(fs.clone(), crypt, write_object_test_data).await;
        (fs, object)
    }

    async fn test_filesystem_and_object() -> (OpenFxFilesystem, DataObjectHandle<ObjectStore>) {
        test_filesystem_and_object_with_key(Some(Arc::new(new_insecure_crypt())), true).await
    }

    async fn test_filesystem_and_empty_object() -> (OpenFxFilesystem, DataObjectHandle<ObjectStore>)
    {
        test_filesystem_and_object_with_key(Some(Arc::new(new_insecure_crypt())), false).await
    }

    #[fuchsia::test]
    async fn test_zero_buf_len_read() {
        let (fs, object) = test_filesystem_and_object().await;
        let mut buf = object.allocate_buffer(0).await;
        assert_eq!(object.read_aligned(0u64, buf.as_mut()).await.expect("read failed"), 0);
        fs.close().await.expect("Close failed");
    }

    #[fuchsia::test]
    async fn test_beyond_eof_read() {
        let (fs, object) = test_filesystem_and_object().await;
        let offset = TEST_OBJECT_SIZE as usize - 2;
        let align = (offset as u64 % fs.block_size()) as usize;
        let len: usize = 2;
        let block_size = fs.block_size().get() as usize;

        // Unaligned buffer should fail.
        let mut unaligned_buf = object.allocate_buffer(align + len + 1).await;
        assert_matches!(
            object.read_aligned((offset - align) as u64, unaligned_buf.as_mut()).await,
            Err(e) if FxfsError::InvalidArgs.matches(&e)
        );

        let mut buf = object.allocate_buffer(block_size).await;
        buf.fill(123u8);
        assert_eq!(
            object.read_aligned((offset - align) as u64, buf.as_mut()).await.expect("read failed"),
            align + len
        );
        assert_eq!(&buf.as_ptr_slice().subslice(align..align + len).to_vec()[..], &vec![0u8; len]);

        // Unaligned offset should fail.
        assert_matches!(
            object.read_aligned((offset - align + 1) as u64, buf.as_mut()).await,
            Err(e) if FxfsError::InvalidArgs.matches(&e)
        );

        // Reading starting at or after EOF should return 0.
        let aligned_eof = fs.block_size().align_up(TEST_OBJECT_SIZE).unwrap();
        assert_eq!(object.read_aligned(aligned_eof, buf.as_mut()).await.expect("read failed"), 0);

        // Also test read_bytes past EOF.
        let data = object
            .read_bytes(offset as u64..offset as u64 + len as u64 + 1)
            .await
            .expect("read_bytes failed");
        assert_eq!(&data[..], &vec![0u8; len]);

        fs.close().await.expect("Close failed");
    }

    #[fuchsia::test]
    async fn test_beyond_eof_read_from() {
        let (fs, object) = test_filesystem_and_object().await;
        let handle = &*object;
        let offset = TEST_OBJECT_SIZE as usize - 2;
        let align = (offset as u64 % fs.block_size()) as usize;
        let len: usize = 2;
        let block_size = fs.block_size().get() as usize;

        // Unaligned buffer should fail.
        let mut unaligned_buf = object.allocate_buffer(align + len + 1).await;
        assert_matches!(
            handle
                .read_aligned(AttributeId::DATA, (offset - align) as u64, unaligned_buf.as_mut())
                .await,
            Err(e) if FxfsError::InvalidArgs.matches(&e)
        );

        let mut buf = object.allocate_buffer(block_size).await;
        buf.fill(123u8);
        assert_eq!(
            handle
                .read_aligned(AttributeId::DATA, (offset - align) as u64, buf.as_mut())
                .await
                .expect("read failed"),
            align + len
        );
        assert_eq!(&buf.as_ptr_slice().subslice(align..align + len).to_vec()[..], &vec![0u8; len]);

        // Unaligned offset should fail.
        assert_matches!(
            handle
                .read_aligned(AttributeId::DATA, (offset - align + 1) as u64, buf.as_mut())
                .await,
            Err(e) if FxfsError::InvalidArgs.matches(&e)
        );

        // Reading starting at or after EOF should return 0.
        let aligned_eof = fs.block_size().align_up(TEST_OBJECT_SIZE).unwrap();
        assert_eq!(
            handle
                .read_aligned(AttributeId::DATA, aligned_eof, buf.as_mut())
                .await
                .expect("read failed"),
            0
        );

        fs.close().await.expect("Close failed");
    }

    #[fuchsia::test]
    async fn test_beyond_eof_read_aligned_unchecked() {
        let (fs, object) = test_filesystem_and_object().await;
        let offset = TEST_OBJECT_SIZE as usize - 2;
        let align = (offset as u64 % fs.block_size()) as usize;
        let block_size = fs.block_size().get() as usize;
        let mut buf = object.allocate_buffer(block_size).await;
        buf.fill(123u8);
        let guard = fs
            .lock_manager()
            .read_lock(lock_keys![LockKey::object_attribute(
                object.store().store_object_id,
                object.object_id(),
                AttributeId::DATA,
            )])
            .await;
        object
            .read_aligned_unchecked(
                AttributeId::DATA,
                (offset - align) as u64,
                buf.as_mut(),
                &guard,
            )
            .await
            .expect("read failed");
        assert_eq!(
            &buf.as_ptr_slice().subslice(align..block_size).to_vec()[..],
            &vec![0u8; block_size - align]
        );

        // Reading entirely past EOF with read_aligned_unchecked fills with zeros.
        let aligned_eof = fs.block_size().align_up(TEST_OBJECT_SIZE).unwrap();
        buf.fill(123u8);
        object
            .read_aligned_unchecked(AttributeId::DATA, aligned_eof, buf.as_mut(), &guard)
            .await
            .expect("read failed");
        assert_eq!(buf.to_vec(), vec![0u8; block_size]);
        fs.close().await.expect("Close failed");
    }

    #[fuchsia::test]
    async fn test_read_sparse() {
        let (fs, object) = test_filesystem_and_object().await;
        // Deliberately read not right to eof.
        let len = TEST_OBJECT_SIZE as usize - 1;
        let data = object.read_bytes(0..len as u64).await.expect("read failed");
        let mut expected = vec![0; len];
        let offset = TEST_DATA_OFFSET as usize;
        expected[offset..offset + TEST_DATA.len()].copy_from_slice(TEST_DATA);
        assert_eq!(&data[..], &expected[..]);

        let aligned_len = fs.block_size().align_up(TEST_OBJECT_SIZE).unwrap() as usize;
        let mut buf = object.allocate_buffer(aligned_len).await;
        buf.fill(123u8);
        assert_eq!(
            object.read_aligned(0, buf.as_mut()).await.expect("read failed"),
            TEST_OBJECT_SIZE as usize
        );
        let mut expected_aligned = vec![0; TEST_OBJECT_SIZE as usize];
        expected_aligned[offset..offset + TEST_DATA.len()].copy_from_slice(TEST_DATA);
        assert_eq!(
            &buf.as_ptr_slice().subslice(0..TEST_OBJECT_SIZE as usize).to_vec()[..],
            &expected_aligned[..]
        );
        fs.close().await.expect("Close failed");
    }

    #[fuchsia::test]
    async fn test_read_after_writes_interspersed_with_flush() {
        let (fs, object) = test_filesystem_and_object().await;

        object.owner().flush().await.expect("flush failed");

        // Write more test data to the first block fo the file.
        let mut buf = object.allocate_buffer(TEST_DATA.len()).await;
        buf.copy_from_slice(TEST_DATA);
        object.write_or_append(Some(0u64), buf.as_ref()).await.expect("write failed");

        let len = TEST_OBJECT_SIZE as usize - 1;
        let data = object.read_bytes(0..len as u64).await.expect("read failed");

        let mut expected = vec![0u8; len];
        let offset = TEST_DATA_OFFSET as usize;
        expected[offset..offset + TEST_DATA.len()].copy_from_slice(TEST_DATA);
        expected[..TEST_DATA.len()].copy_from_slice(TEST_DATA);
        assert_eq!(&data[..], &expected);
        fs.close().await.expect("Close failed");
    }

    #[fuchsia::test]
    async fn test_read_after_truncate_and_extend() {
        let (fs, object) = test_filesystem_and_object().await;

        // Arrange for there to be <extent><deleted-extent><extent>.
        let mut buf = object.allocate_buffer(TEST_DATA.len()).await;
        buf.copy_from_slice(TEST_DATA);
        // This adds an extent at 0..512.
        object.write_or_append(Some(0), buf.as_ref()).await.expect("write failed");
        // This deletes 512..1024.
        object.truncate(3).await.expect("truncate failed");
        let data = b"foo";
        let offset = 1500u64;
        let align = (offset % fs.block_size()) as usize;
        let mut buf = object.allocate_buffer(align + data.len()).await;
        buf.subslice_mut(align..buf.len()).copy_from_slice(data);
        // This adds 1024..1536.
        object
            .write_or_append(Some(1500), buf.subslice(align..buf.len()))
            .await
            .expect("write failed");

        const LEN1: usize = 1503;
        let data1 = object.read_bytes(0..LEN1 as u64).await.expect("read failed");
        let mut expected = [0; LEN1];
        expected[..3].copy_from_slice(&TEST_DATA[..3]);
        expected[1500..].copy_from_slice(b"foo");
        assert_eq!(&data1[..], &expected);

        // Also test a read that ends midway through the deleted extent.
        const LEN2: usize = 601;
        let data2 = object.read_bytes(0..LEN2 as u64).await.expect("read failed");
        assert_eq!(&data2[..], &expected[..LEN2]);
        fs.close().await.expect("Close failed");
    }

    #[fuchsia::test]
    async fn test_read_whole_blocks_with_multiple_objects() {
        let (fs, object) = test_filesystem_and_object().await;
        let block_size = object.block_size().get() as usize;
        let mut buffer = object.allocate_buffer(block_size).await;
        buffer.fill(0xaf);
        object.write_or_append(Some(0), buffer.as_ref()).await.expect("write failed");

        let store = object.owner();
        let mut transaction = fs
            .root_store()
            .new_transaction(lock_keys![], Options::default())
            .await
            .expect("new_transaction failed");
        let object2 =
            ObjectStore::create_object(&store, &mut transaction, HandleOptions::default(), None)
                .await
                .expect("create_object failed");
        transaction.commit().await.expect("commit failed");
        let mut ef_buffer = object.allocate_buffer(block_size).await;
        ef_buffer.fill(0xef);
        object2.write_or_append(Some(0), ef_buffer.as_ref()).await.expect("write failed");

        let mut buffer = object.allocate_buffer(block_size).await;
        buffer.fill(0xaf);
        object
            .write_or_append(Some(block_size as u64), buffer.as_ref())
            .await
            .expect("write failed");
        object.truncate(3 * block_size as u64).await.expect("truncate failed");
        object2
            .write_or_append(Some(block_size as u64), ef_buffer.as_ref())
            .await
            .expect("write failed");

        let mut buffer = object.allocate_buffer(4 * block_size).await;
        buffer.fill(123);
        assert_eq!(
            object.read_aligned(0, buffer.as_mut()).await.expect("read failed"),
            3 * block_size
        );
        assert_eq!(
            &buffer.as_ptr_slice().subslice(0..2 * block_size).to_vec()[..],
            &vec![0xaf; 2 * block_size]
        );
        assert_eq!(
            &buffer.as_ptr_slice().subslice(2 * block_size..3 * block_size).to_vec()[..],
            &vec![0; block_size]
        );
        assert_eq!(
            object2.read_aligned(0, buffer.as_mut()).await.expect("read failed"),
            2 * block_size
        );
        assert_eq!(
            &buffer.as_ptr_slice().subslice(0..2 * block_size).to_vec()[..],
            &vec![0xef; 2 * block_size]
        );
        fs.close().await.expect("Close failed");
    }

    #[fuchsia::test]
    async fn test_alignment() {
        let (fs, object) = test_filesystem_and_object().await;

        struct AlignTest {
            fill: u8,
            object: DataObjectHandle<ObjectStore>,
            mirror: Vec<u8>,
        }

        impl AlignTest {
            async fn new(object: DataObjectHandle<ObjectStore>) -> Self {
                let mirror =
                    object.read_bytes(0..object.get_size()).await.expect("read failed").into_vec();
                Self { fill: 0, object, mirror }
            }

            // Fills |range| of self.object with a byte value (self.fill) and mirrors the same
            // operation to an in-memory copy of the object.
            // Each subsequent call bumps the value of fill.
            // It is expected that the object and its mirror maintain identical content.
            async fn test(&mut self, range: Range<u64>) {
                let mut buf = self.object.allocate_buffer((range.end - range.start) as usize).await;
                self.fill += 1;
                buf.fill(self.fill);
                self.object
                    .write_or_append(Some(range.start), buf.as_ref())
                    .await
                    .expect("write_or_append failed");
                if range.end > self.mirror.len() as u64 {
                    self.mirror.resize(range.end as usize, 0);
                }
                self.mirror[range.start as usize..range.end as usize].fill(self.fill);
                let data = self
                    .object
                    .read_bytes(0..self.mirror.len() as u64 + 1)
                    .await
                    .expect("read failed");
                assert_eq!(&data[..], self.mirror.as_slice());
            }
        }

        let block_size = object.block_size().get();
        let mut align = AlignTest::new(object).await;

        // Fill the object to start with (with 1).
        align.test(0..2 * block_size + 1).await;

        // Unaligned head (fills with 2, overwrites that with 3).
        align.test(1..block_size).await;
        align.test(1..2 * block_size).await;

        // Unaligned tail (fills with 4 and 5).
        align.test(0..block_size - 1).await;
        align.test(0..2 * block_size - 1).await;

        // Both unaligned (fills with 6 and 7).
        align.test(1..block_size - 1).await;
        align.test(1..2 * block_size - 1).await;

        fs.close().await.expect("Close failed");
    }

    #[fuchsia::test]
    async fn test_read_bytes_chunked() {
        // 16MiB device size.
        let device = DeviceHolder::new(FakeDevice::new(32768, TEST_DEVICE_BLOCK_SIZE));
        let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
        let object =
            create_object_with_key(fs.clone(), Some(Arc::new(new_insecure_crypt())), false).await;

        const FILE_SIZE: usize = 5 * 1024 * 1024;
        let mut data = vec![0u8; FILE_SIZE];
        for (i, byte) in data.iter_mut().enumerate() {
            *byte = (i % 251) as u8;
        }

        const WRITE_CHUNK_SIZE: usize = 1024 * 1024;
        let mut buf = object.allocate_buffer(WRITE_CHUNK_SIZE).await;
        for chunk in (0..FILE_SIZE).step_by(WRITE_CHUNK_SIZE) {
            let end = std::cmp::min(chunk + WRITE_CHUNK_SIZE, FILE_SIZE);
            buf.subslice_mut(..end - chunk).copy_from_slice(&data[chunk..end]);
            object
                .write_or_append(Some(chunk as u64), buf.subslice(..end - chunk))
                .await
                .expect("write failed");
        }

        // Read full file (> 2 MiB, requires multiple 2 MiB chunks).
        let read_data = object.read_bytes(0..FILE_SIZE as u64).await.expect("read_bytes failed");
        assert_eq!(&read_data[..], &data[..]);

        // Read an unaligned range that spans multiple 2 MiB chunks.
        let range = 123_456..4_718_592;
        let read_data = object.read_bytes(range.clone()).await.expect("read_bytes failed");
        assert_eq!(&read_data[..], &data[range.start as usize..range.end as usize]);

        // Read an unaligned range that straddles the 2 MiB boundary.
        let range = (2 * 1024 * 1024 - 500)..(2 * 1024 * 1024 + 500);
        let read_data = object.read_bytes(range.clone()).await.expect("read_bytes failed");
        assert_eq!(&read_data[..], &data[range.start as usize..range.end as usize]);

        // Read past EOF.
        let range = (FILE_SIZE as u64 - 100)..(FILE_SIZE as u64 + 1000);
        let read_data = object.read_bytes(range).await.expect("read_bytes failed");
        assert_eq!(&read_data[..], &data[(FILE_SIZE - 100)..]);

        // Read entirely past EOF.
        let range = (FILE_SIZE as u64 + 10)..(FILE_SIZE as u64 + 100);
        let read_data = object.read_bytes(range).await.expect("read_bytes failed");
        assert!(read_data.is_empty());

        // Test contents() method.
        assert!(object.contents(FILE_SIZE - 1).await.is_err());
        let contents = object.contents(usize::MAX).await.expect("contents failed");
        assert_eq!(&contents[..], &data[..]);

        // Test read_bytes with empty ranges.
        let empty = object.read_bytes(0..0).await.expect("read_bytes failed");
        assert!(empty.is_empty());
        let empty = object.read_bytes(100..100).await.expect("read_bytes failed");
        assert!(empty.is_empty());

        fs.close().await.expect("Close failed");
    }

    async fn test_preallocate_common(fs: &FxFilesystem, object: DataObjectHandle<ObjectStore>) {
        let allocator = fs.allocator();
        let allocated_before = allocator.get_allocated_bytes();
        let mut transaction = object.new_transaction().await.expect("new_transaction failed");
        object
            .preallocate_range(&mut transaction, &mut (0..fs.block_size().get()))
            .await
            .expect("preallocate_range failed");
        transaction.commit().await.expect("commit failed");
        assert!(object.get_size() < 1048576);
        let mut transaction = object.new_transaction().await.expect("new_transaction failed");
        object
            .preallocate_range(&mut transaction, &mut (0..1048576))
            .await
            .expect("preallocate_range failed");
        transaction.commit().await.expect("commit failed");
        assert_eq!(object.get_size(), 1048576);
        // Check that it didn't reallocate the space for the existing extent
        let allocated_after = allocator.get_allocated_bytes();
        assert_eq!(allocated_after - allocated_before, 1048576 - fs.block_size());

        let mut buf = object
            .allocate_buffer(fs.block_size().align_up(TEST_DATA_OFFSET).unwrap() as usize)
            .await;
        buf.fill(47);
        object
            .write_or_append(Some(0), buf.subslice(0..TEST_DATA_OFFSET as usize))
            .await
            .expect("write failed");
        buf.fill(95);
        let offset = fs.block_size().align_up(TEST_OBJECT_SIZE).unwrap();
        object
            .overwrite(offset, buf.as_mut(), OverwriteOptions::default())
            .await
            .expect("write failed");

        // Make sure there were no more allocations.
        assert_eq!(allocator.get_allocated_bytes(), allocated_after);

        // Read back the data and make sure it is what we expect.
        let mut buf = object.allocate_buffer(1048576).await;
        assert_eq!(object.read_aligned(0, buf.as_mut()).await.expect("read failed"), buf.len());
        assert_eq!(
            &buf.as_ptr_slice().subslice(0..TEST_DATA_OFFSET as usize).to_vec()[..],
            &[47; TEST_DATA_OFFSET as usize]
        );
        assert_eq!(
            &buf.as_ptr_slice()
                .subslice(TEST_DATA_OFFSET as usize..TEST_DATA_OFFSET as usize + TEST_DATA.len())
                .to_vec()[..],
            TEST_DATA
        );
        assert_eq!(
            &buf.as_ptr_slice().subslice(offset as usize..offset as usize + 2048).to_vec()[..],
            &[95; 2048]
        );
    }

    #[fuchsia::test]
    async fn test_unaligned_overwrite_returns_error() {
        let (fs, object) = test_filesystem_and_object().await;
        let mut buf = object.allocate_buffer(100).await;
        let res = object.overwrite(0, buf.as_mut(), OverwriteOptions::default()).await;
        assert!(matches!(res, Err(e) if FxfsError::InvalidArgs.matches(&e)));
        fs.close().await.expect("Close failed");
    }

    #[fuchsia::test]
    async fn test_unaligned_preallocate_returns_error() {
        let (fs, object) = test_filesystem_and_object().await;
        let mut transaction = fs
            .root_store()
            .new_transaction(lock_keys![], Options::default())
            .await
            .expect("new failed");
        let res = object.preallocate_range(&mut transaction, &mut (0..100)).await;
        assert!(matches!(res, Err(e) if FxfsError::InvalidArgs.matches(&e)));
        fs.close().await.expect("Close failed");
    }

    #[fuchsia::test]
    async fn test_encrypted_preallocate_returns_error() {
        let (fs, object) = test_filesystem_and_object().await;
        let mut transaction = fs
            .root_store()
            .new_transaction(lock_keys![], Options::default())
            .await
            .expect("new failed");
        let bs = fs.block_size();
        let res = object.preallocate_range(&mut transaction, &mut (0..bs.get())).await;
        assert!(matches!(res, Err(e) if FxfsError::NotSupported.matches(&e)));
        fs.close().await.expect("Close failed");
    }

    #[fuchsia::test]
    async fn test_preallocate_range() {
        let (fs, object) = test_filesystem_and_object_with_key(None, true).await;
        test_preallocate_common(&fs, object).await;
        fs.close().await.expect("Close failed");
    }

    // This is identical to the previous test except that we flush so that extents end up in
    // different layers.
    #[fuchsia::test]
    async fn test_preallocate_succeeds_when_extents_are_in_different_layers() {
        let (fs, object) = test_filesystem_and_object_with_key(None, true).await;
        object.owner().flush().await.expect("flush failed");
        test_preallocate_common(&fs, object).await;
        fs.close().await.expect("Close failed");
    }

    #[fuchsia::test]
    async fn test_already_preallocated() {
        let (fs, object) = test_filesystem_and_object_with_key(None, true).await;
        let allocator = fs.allocator();
        let allocated_before = allocator.get_allocated_bytes();
        let mut transaction = object.new_transaction().await.expect("new_transaction failed");
        let offset = fs.block_size().align_down(TEST_DATA_OFFSET);
        object
            .preallocate_range(&mut transaction, &mut (offset..offset + fs.block_size()))
            .await
            .expect("preallocate_range failed");
        transaction.commit().await.expect("commit failed");
        // Check that it didn't reallocate any new space.
        assert_eq!(allocator.get_allocated_bytes(), allocated_before);
        fs.close().await.expect("Close failed");
    }

    #[fuchsia::test]
    async fn test_overwrite_when_preallocated_at_start_of_file() {
        // The standard test data we put in the test object would cause an extent with checksums
        // to be created, which overwrite() doesn't support, and preallocate_range() requires an
        // unencrypted object.
        let (fs, object) = test_filesystem_and_object_with_key(None, false).await;

        let object =
            ObjectStore::open_object(object.owner(), object.object_id(), HandleOptions::default())
                .await
                .expect("open_object failed");

        assert_eq!(fs.block_size(), 4096);

        let mut write_buf = object.allocate_buffer(4096).await;
        write_buf.fill(95);

        // First try to overwrite without allowing allocations
        // We expect this to fail, since nothing is allocated yet
        object
            .overwrite(0, write_buf.as_mut(), OverwriteOptions::default())
            .await
            .expect_err("overwrite succeeded");

        // Now preallocate some space (exactly one block)
        let mut transaction = object.new_transaction().await.expect("new_transaction failed");
        object
            .preallocate_range(&mut transaction, &mut (0..4096 as u64))
            .await
            .expect("preallocate_range failed");
        transaction.commit().await.expect("commit failed");

        // Now try the same overwrite command as before, it should work this time,
        // even with allocations disabled...
        {
            let mut read_buf = object.allocate_buffer(4096).await;
            object.read_aligned(0, read_buf.as_mut()).await.expect("read failed");
            assert_eq!(&read_buf.to_vec()[..], &[0; 4096]);
        }
        object
            .overwrite(0, write_buf.as_mut(), OverwriteOptions::default())
            .await
            .expect("overwrite failed");
        {
            let mut read_buf = object.allocate_buffer(4096).await;
            object.read_aligned(0, read_buf.as_mut()).await.expect("read failed");
            assert_eq!(&read_buf.to_vec()[..], &[95; 4096]);
        }

        // Now try to overwrite at offset 4096. We expect this to fail, since we only preallocated
        // one block earlier at offset 0
        write_buf.fill(95);
        object
            .overwrite(4096, write_buf.as_mut(), OverwriteOptions::default())
            .await
            .expect_err("overwrite succeeded");

        // We can't assert anything about the existing bytes, because they haven't been allocated
        // yet and they could contain any values
        object
            .overwrite(
                4096,
                write_buf.as_mut(),
                OverwriteOptions { allow_allocations: true, ..Default::default() },
            )
            .await
            .expect("overwrite failed");
        {
            let mut read_buf = object.allocate_buffer(4096).await;
            object.read_aligned(4096, read_buf.as_mut()).await.expect("read failed");
            assert_eq!(&read_buf.to_vec()[..], &[95; 4096]);
        }

        // Check that the overwrites haven't messed up the filesystem state
        let fsck_options = FsckOptions {
            fail_on_warning: true,
            no_lock: true,
            on_error: Box::new(|err| println!("fsck error: {:?}", err)),
            ..Default::default()
        };
        fsck_with_options(fs.clone(), &fsck_options).await.expect("fsck failed");

        fs.close().await.expect("Close failed");
    }

    #[fuchsia::test]
    async fn test_overwrite_large_buffer_and_file_with_many_holes() {
        // The standard test data we put in the test object would cause an extent with checksums
        // to be created, which overwrite() doesn't support, and preallocate_range() requires an
        // unencrypted object.
        let (fs, object) = test_filesystem_and_object_with_key(None, false).await;

        let object =
            ObjectStore::open_object(object.owner(), object.object_id(), HandleOptions::default())
                .await
                .expect("open_object failed");

        assert_eq!(fs.block_size(), 4096);
        assert_eq!(object.get_size(), TEST_OBJECT_SIZE);

        // Let's create some non-holes
        let mut transaction = object.new_transaction().await.expect("new_transaction failed");
        object
            .preallocate_range(&mut transaction, &mut (4096..8192 as u64))
            .await
            .expect("preallocate_range failed");
        object
            .preallocate_range(&mut transaction, &mut (16384..32768 as u64))
            .await
            .expect("preallocate_range failed");
        object
            .preallocate_range(&mut transaction, &mut (65536..131072 as u64))
            .await
            .expect("preallocate_range failed");
        object
            .preallocate_range(&mut transaction, &mut (262144..524288 as u64))
            .await
            .expect("preallocate_range failed");
        transaction.commit().await.expect("commit failed");

        assert_eq!(object.get_size(), 524288);

        let mut write_buf = object.allocate_buffer(4096).await;
        write_buf.fill(95);

        // We shouldn't be able to overwrite in the holes if new allocations aren't enabled
        object
            .overwrite(0, write_buf.as_mut(), OverwriteOptions::default())
            .await
            .expect_err("overwrite succeeded");
        object
            .overwrite(8192, write_buf.as_mut(), OverwriteOptions::default())
            .await
            .expect_err("overwrite succeeded");
        object
            .overwrite(32768, write_buf.as_mut(), OverwriteOptions::default())
            .await
            .expect_err("overwrite succeeded");
        object
            .overwrite(131072, write_buf.as_mut(), OverwriteOptions::default())
            .await
            .expect_err("overwrite succeeded");

        // But we should be able to overwrite in the prealloc'd areas without needing allocations
        {
            let mut read_buf = object.allocate_buffer(4096).await;
            object.read_aligned(4096, read_buf.as_mut()).await.expect("read failed");
            assert_eq!(&read_buf.to_vec()[..], &[0; 4096]);
        }
        object
            .overwrite(4096, write_buf.as_mut(), OverwriteOptions::default())
            .await
            .expect("overwrite failed");
        {
            let mut read_buf = object.allocate_buffer(4096).await;
            object.read_aligned(4096, read_buf.as_mut()).await.expect("read failed");
            assert_eq!(&read_buf.to_vec()[..], &[95; 4096]);
        }
        {
            let mut read_buf = object.allocate_buffer(4096).await;
            object.read_aligned(16384, read_buf.as_mut()).await.expect("read failed");
            assert_eq!(&read_buf.to_vec()[..], &[0; 4096]);
        }
        write_buf.fill(95);
        object
            .overwrite(16384, write_buf.as_mut(), OverwriteOptions::default())
            .await
            .expect("overwrite failed");
        {
            let mut read_buf = object.allocate_buffer(4096).await;
            object.read_aligned(16384, read_buf.as_mut()).await.expect("read failed");
            assert_eq!(&read_buf.to_vec()[..], &[95; 4096]);
        }
        {
            let mut read_buf = object.allocate_buffer(4096).await;
            object.read_aligned(65536, read_buf.as_mut()).await.expect("read failed");
            assert_eq!(&read_buf.to_vec()[..], &[0; 4096]);
        }
        write_buf.fill(95);
        object
            .overwrite(65536, write_buf.as_mut(), OverwriteOptions::default())
            .await
            .expect("overwrite failed");
        {
            let mut read_buf = object.allocate_buffer(4096).await;
            object.read_aligned(65536, read_buf.as_mut()).await.expect("read failed");
            assert_eq!(&read_buf.to_vec()[..], &[95; 4096]);
        }
        {
            let mut read_buf = object.allocate_buffer(4096).await;
            object.read_aligned(262144, read_buf.as_mut()).await.expect("read failed");
            assert_eq!(&read_buf.to_vec()[..], &[0; 4096]);
        }
        write_buf.fill(95);
        object
            .overwrite(262144, write_buf.as_mut(), OverwriteOptions::default())
            .await
            .expect("overwrite failed");
        {
            let mut read_buf = object.allocate_buffer(4096).await;
            object.read_aligned(262144, read_buf.as_mut()).await.expect("read failed");
            assert_eq!(&read_buf.to_vec()[..], &[95; 4096]);
        }

        // Now let's try to do a huge overwrite, that spans over many holes and non-holes
        let mut huge_write_buf = object.allocate_buffer(524288).await;
        huge_write_buf.fill(96);

        // With allocations disabled, the big overwrite should fail...
        object
            .overwrite(0, huge_write_buf.as_mut(), OverwriteOptions::default())
            .await
            .expect_err("overwrite succeeded");
        // ... but it should work when allocations are enabled
        object
            .overwrite(
                0,
                huge_write_buf.as_mut(),
                OverwriteOptions { allow_allocations: true, ..Default::default() },
            )
            .await
            .expect("overwrite failed");
        {
            let mut read_buf = object.allocate_buffer(524288).await;
            object.read_aligned(0, read_buf.as_mut()).await.expect("read failed");
            assert_eq!(&read_buf.to_vec()[..], &[96; 524288]);
        }

        // Check that the overwrites haven't messed up the filesystem state
        let fsck_options = FsckOptions {
            fail_on_warning: true,
            no_lock: true,
            on_error: Box::new(|err| println!("fsck error: {:?}", err)),
            ..Default::default()
        };
        fsck_with_options(fs.clone(), &fsck_options).await.expect("fsck failed");

        fs.close().await.expect("Close failed");
    }

    #[fuchsia::test]
    async fn test_overwrite_when_unallocated_at_start_of_file() {
        // The standard test data we put in the test object would cause an extent with checksums
        // to be created, which overwrite() doesn't support. So we create an empty object instead.
        let (fs, object) = test_filesystem_and_empty_object().await;

        let object =
            ObjectStore::open_object(object.owner(), object.object_id(), HandleOptions::default())
                .await
                .expect("open_object failed");

        assert_eq!(fs.block_size(), 4096);

        let mut write_buf = object.allocate_buffer(4096).await;
        write_buf.fill(95);

        // First try to overwrite without allowing allocations
        // We expect this to fail, since nothing is allocated yet
        object
            .overwrite(0, write_buf.as_mut(), OverwriteOptions::default())
            .await
            .expect_err("overwrite succeeded");

        // Now try the same overwrite command as before, but allow allocations
        object
            .overwrite(
                0,
                write_buf.as_mut(),
                OverwriteOptions { allow_allocations: true, ..Default::default() },
            )
            .await
            .expect("overwrite failed");
        {
            let mut read_buf = object.allocate_buffer(4096).await;
            object.read_aligned(0, read_buf.as_mut()).await.expect("read failed");
            assert_eq!(&read_buf.to_vec()[..], &[95; 4096]);
        }

        // Now try to overwrite at the next block. This should fail if allocations are disabled
        write_buf.fill(95);
        object
            .overwrite(4096, write_buf.as_mut(), OverwriteOptions::default())
            .await
            .expect_err("overwrite succeeded");

        // ... but it should work if allocations are enabled
        object
            .overwrite(
                4096,
                write_buf.as_mut(),
                OverwriteOptions { allow_allocations: true, ..Default::default() },
            )
            .await
            .expect("overwrite failed");
        {
            let mut read_buf = object.allocate_buffer(4096).await;
            object.read_aligned(4096, read_buf.as_mut()).await.expect("read failed");
            assert_eq!(&read_buf.to_vec()[..], &[95; 4096]);
        }

        // Check that the overwrites haven't messed up the filesystem state
        let fsck_options = FsckOptions {
            fail_on_warning: true,
            no_lock: true,
            on_error: Box::new(|err| println!("fsck error: {:?}", err)),
            ..Default::default()
        };
        fsck_with_options(fs.clone(), &fsck_options).await.expect("fsck failed");
        fsck_volume_with_options(
            &fs,
            &fsck_options,
            object.store().store_object_id(),
            object.store().crypt(),
        )
        .await
        .expect("fsck_volume failed");

        fs.close().await.expect("Close failed");
    }

    #[fuchsia::test]
    async fn test_overwrite_can_extend_a_file() {
        // The standard test data we put in the test object would cause an extent with checksums
        // to be created, which overwrite() doesn't support. So we create an empty object instead.
        let (fs, object) = test_filesystem_and_empty_object().await;

        let object =
            ObjectStore::open_object(object.owner(), object.object_id(), HandleOptions::default())
                .await
                .expect("open_object failed");

        assert_eq!(fs.block_size(), 4096);
        assert_eq!(object.get_size(), TEST_OBJECT_SIZE);

        let mut write_buf = object.allocate_buffer(4096).await;
        write_buf.fill(95);

        // Let's try to fill up the last block, and increase the file size in doing so
        let last_block_offset = round_down(TEST_OBJECT_SIZE, 4096 as u32);

        // Expected to fail with allocations disabled
        object
            .overwrite(last_block_offset, write_buf.as_mut(), OverwriteOptions::default())
            .await
            .expect_err("overwrite succeeded");
        // ... but expected to succeed with allocations enabled
        object
            .overwrite(
                last_block_offset,
                write_buf.as_mut(),
                OverwriteOptions { allow_allocations: true, ..Default::default() },
            )
            .await
            .expect("overwrite failed");
        {
            let mut read_buf = object.allocate_buffer(4096).await;
            object.read_aligned(last_block_offset, read_buf.as_mut()).await.expect("read failed");
            assert_eq!(&read_buf.to_vec()[..], &[95; 4096]);
        }

        assert_eq!(object.get_size(), 8192);

        // Let's try to write at the next block, too
        let next_block_offset = round_up(TEST_OBJECT_SIZE, 4096 as u32).unwrap();
        write_buf.fill(95);

        // Expected to fail with allocations disabled
        object
            .overwrite(next_block_offset, write_buf.as_mut(), OverwriteOptions::default())
            .await
            .expect_err("overwrite succeeded");
        // ... but expected to succeed with allocations enabled
        object
            .overwrite(
                next_block_offset,
                write_buf.as_mut(),
                OverwriteOptions { allow_allocations: true, ..Default::default() },
            )
            .await
            .expect("overwrite failed");
        {
            let mut read_buf = object.allocate_buffer(4096).await;
            object.read_aligned(next_block_offset, read_buf.as_mut()).await.expect("read failed");
            assert_eq!(&read_buf.to_vec()[..], &[95; 4096]);
        }

        assert_eq!(object.get_size(), 12288);

        // Check that the overwrites haven't messed up the filesystem state
        let fsck_options = FsckOptions {
            fail_on_warning: true,
            no_lock: true,
            on_error: Box::new(|err| println!("fsck error: {:?}", err)),
            ..Default::default()
        };
        fsck_with_options(fs.clone(), &fsck_options).await.expect("fsck failed");
        fsck_volume_with_options(
            &fs,
            &fsck_options,
            object.store().store_object_id(),
            object.store().crypt(),
        )
        .await
        .expect("fsck_volume failed");

        fs.close().await.expect("Close failed");
    }

    #[fuchsia::test]
    async fn test_enable_verity() {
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

        object
            .enable_verity(fio::VerificationOptions {
                hash_algorithm: Some(fio::HashAlgorithm::Sha256),
                salt: Some(vec![]),
                ..Default::default()
            })
            .await
            .expect("set verified file metadata failed");

        let handle = ObjectStore::open_object(&store, object.object_id(), HandleOptions::default())
            .await
            .expect("open_object failed");

        assert!(handle.is_verified_file());

        fs.close().await.expect("Close failed");
    }

    #[fuchsia::test]
    async fn test_enable_verity_failure_does_not_wedge_file() {
        let fs: OpenFxFilesystem = test_filesystem().await;
        let store = fs.root_store();
        let mut transaction = store
            .new_transaction(lock_keys![], Options::default())
            .await
            .expect("new_transaction failed");
        let object = Arc::new(
            ObjectStore::create_object(&store, &mut transaction, HandleOptions::default(), None)
                .await
                .expect("create_object failed"),
        );
        transaction.commit().await.expect("commit failed");

        object.allocate(0..4096).await.expect("allocate failed");

        // Failing enable_verity (e.g. missing hash algorithm or salt > 32 bytes) should not leave
        // the file wedged.
        object
            .enable_verity(fio::VerificationOptions {
                hash_algorithm: None,
                salt: Some(vec![]),
                ..Default::default()
            })
            .await
            .expect_err("enable_verity with missing hash_algorithm should fail");

        object
            .enable_verity(fio::VerificationOptions {
                hash_algorithm: Some(fio::HashAlgorithm::Sha256),
                salt: Some(vec![0xaa; 64]),
                ..Default::default()
            })
            .await
            .expect_err("enable_verity with oversized salt should fail");

        assert!(!object.is_verified_file());
        assert!(!object.overwrite_ranges_is_empty());

        // The file should still support normal mutations (allocate, truncate, write) and a
        // subsequent valid enable_verity call.
        object.allocate(4096..8192).await.expect("allocate after failed enable_verity failed");
        object.truncate(4096).await.expect("truncate after failed enable_verity failed");

        object
            .enable_verity(fio::VerificationOptions {
                hash_algorithm: Some(fio::HashAlgorithm::Sha256),
                salt: Some(vec![]),
                ..Default::default()
            })
            .await
            .expect("enable_verity after prior failure should succeed");

        assert!(object.is_verified_file());

        fs.close().await.expect("Close failed");
    }

    #[fuchsia::test]
    async fn test_enable_verity_large_file() {
        // Need to make a large FakeDevice to create space for a 67 MB file.
        let device = DeviceHolder::new(FakeDevice::new(262144, TEST_DEVICE_BLOCK_SIZE));
        let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
        let root_store = fs.root_store();
        let mut transaction = fs
            .root_store()
            .new_transaction(lock_keys![], Options::default())
            .await
            .expect("new_transaction failed");

        let handle = ObjectStore::create_object(
            &root_store,
            &mut transaction,
            HandleOptions::default(),
            None,
        )
        .await
        .expect("failed to create object");
        transaction.commit().await.expect("commit failed");
        let mut offset = 0;

        // Write a file big enough to trigger multiple transactions on enable_verity().
        let mut buf = handle.allocate_buffer(WRITE_ATTR_BATCH_SIZE).await;
        buf.fill(1);
        for _ in 0..130 {
            handle.write_or_append(Some(offset), buf.as_ref()).await.expect("write failed");
            offset += WRITE_ATTR_BATCH_SIZE as u64;
        }

        // Reserve all remaining allocator space except `WRITE_ATTR_BATCH_SIZE` so the first batch
        // of `write_new_attr` succeeds and the second batch fails with `NoSpace`.
        let reservation = fs
            .allocator()
            .reserve_with(None, |limit| limit.saturating_sub(WRITE_ATTR_BATCH_SIZE as u64));

        handle
            .enable_verity(fio::VerificationOptions {
                hash_algorithm: Some(fio::HashAlgorithm::Sha256),
                salt: Some(vec![]),
                ..Default::default()
            })
            .await
            .expect_err("enable_verity should fail when second merkle batch runs out of space");

        assert!(!handle.is_verified_file());

        // Release the reservation and verify that retrying `enable_verity` without a reboot reaps
        // the partial merkle attribute and succeeds cleanly.
        drop(reservation);

        handle
            .enable_verity(fio::VerificationOptions {
                hash_algorithm: Some(fio::HashAlgorithm::Sha256),
                salt: Some(vec![]),
                ..Default::default()
            })
            .await
            .expect("set verified file metadata failed");

        let mut buf = handle.allocate_buffer(WRITE_ATTR_BATCH_SIZE).await;
        offset = 0;
        for _ in 0..130 {
            handle
                .read_aligned(offset, buf.as_mut())
                .await
                .expect("verification during read should fail");
            assert_eq!(buf.to_vec(), &[1; WRITE_ATTR_BATCH_SIZE]);
            offset += WRITE_ATTR_BATCH_SIZE as u64;
        }

        fsck(fs.clone()).await.expect("fsck failed");
        fs.close().await.expect("Close failed");
    }

    #[fuchsia::test]
    async fn test_retry_enable_verity_on_reboot() {
        let device = DeviceHolder::new(FakeDevice::new(8192, TEST_DEVICE_BLOCK_SIZE));
        let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
        let root_store = fs.root_store();
        let mut transaction = fs
            .root_store()
            .new_transaction(lock_keys![], Options::default())
            .await
            .expect("new_transaction failed");

        let handle = ObjectStore::create_object(
            &root_store,
            &mut transaction,
            HandleOptions::default(),
            None,
        )
        .await
        .expect("failed to create object");
        transaction.commit().await.expect("commit failed");

        let object_id = {
            let mut transaction = handle.new_transaction().await.expect("new_transaction failed");
            transaction.add(
                root_store.store_object_id(),
                Mutation::replace_or_insert_object(
                    ObjectKey::graveyard_attribute_entry(
                        root_store.graveyard_directory_object_id(),
                        handle.object_id(),
                        AttributeId::FSVERITY_MERKLE,
                    ),
                    ObjectValue::Some,
                ),
            );

            // Stop the background graveyard reaper before writing so the abort tombstone queued
            // when `transaction` is dropped below is not processed before `fs.close()`. This write
            // spans three transactions and mimics the last transaction being interrupted by an
            // unclean shutdown.
            fs.graveyard().wait_for_reap().await;
            let _transaction = handle
                .write_new_attr(
                    transaction,
                    AttributeId::FSVERITY_MERKLE,
                    &vec![0; 2 * WRITE_ATTR_BATCH_SIZE],
                )
                .await
                .expect("failed to write merkle attribute");

            handle.object_id()
            // Drop the transaction to simulate interrupting the merkle tree creation as well as to
            // release the transaction locks.
        };

        fs.close().await.expect("failed to close filesystem");
        let device = fs.take_device().await;
        device.reopen(false);

        let fs =
            FxFilesystemBuilder::new().read_only(true).open(device).await.expect("open failed");
        fsck(fs.clone()).await.expect("fsck failed");
        fs.close().await.expect("failed to close filesystem");
        let device = fs.take_device().await;
        device.reopen(false);

        // On open, the filesystem will call initial_reap which will call queue_tombstone().
        let fs = FxFilesystem::open(device).await.expect("open failed");
        let root_store = fs.root_store();
        let handle = ObjectStore::open_object(&root_store, object_id, HandleOptions::default())
            .await
            .expect("open_object failed");
        handle
            .enable_verity(fio::VerificationOptions {
                hash_algorithm: Some(fio::HashAlgorithm::Sha256),
                salt: Some(vec![]),
                ..Default::default()
            })
            .await
            .expect("set verified file metadata failed");

        // `flush` will ensure that initial reap fully processes all the graveyard entries. This
        // isn't strictly necessary for the test to pass (the graveyard marker was already
        // processed during `enable_verity`), but it does help catch bugs, such as the attribute
        // graveyard entry not being removed upon processing.
        fs.graveyard().flush().await;
        let merkle_data = handle
            .read_attr(AttributeId::FSVERITY_MERKLE)
            .await
            .expect("read_attr failed")
            .expect("No attr found");
        assert!(
            FsVerityDescriptor::new(&merkle_data[..], handle.block_size().get() as usize).is_ok()
        );
        fsck(fs.clone()).await.expect("fsck failed");
        fs.close().await.expect("Close failed");
    }

    #[fuchsia::test]
    async fn test_verify_data_corrupt_file() {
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

        let mut buf = object.allocate_buffer(5 * fs.block_size().get() as usize).await;
        buf.fill(123);
        object.write_or_append(Some(0), buf.as_ref()).await.expect("write failed");

        object
            .enable_verity(fio::VerificationOptions {
                hash_algorithm: Some(fio::HashAlgorithm::Sha256),
                salt: Some(vec![]),
                ..Default::default()
            })
            .await
            .expect("set verified file metadata failed");

        // Change file contents and ensure verification fails
        buf.fill(234);
        object.write_or_append(Some(0), buf.as_ref()).await.expect("write failed");
        object
            .read_aligned(0, buf.as_mut())
            .await
            .expect_err("verification during read should fail");
        object
            .read_bytes(0..buf.len() as u64)
            .await
            .expect_err("verification during read_bytes should fail");

        fs.close().await.expect("Close failed");
    }

    // TODO(https://fxbug.dev/450398331): More tests to be added when this can support writing the
    // f2fs format natively. For now, relying on tests inside of the f2fs_reader to exercise more
    // paths.
    #[fuchsia::test]
    async fn test_parse_f2fs_verity() {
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
        let file_size = fs.block_size() * 2;
        // Write over one block to make there be leaf hashes.
        {
            let mut buf = object.allocate_buffer(file_size as usize).await;
            buf.fill(64);
            assert_eq!(
                object.write_or_append(None, buf.as_ref()).await.expect("Writing to file."),
                file_size
            );
        }

        // Enable verity normally, then shift the type.
        object
            .enable_verity(fio::VerificationOptions {
                hash_algorithm: Some(fio::HashAlgorithm::Sha256),
                salt: Some(vec![]),
                ..Default::default()
            })
            .await
            .expect("set verified file metadata failed");
        let (verity_info, root_hash) = object.get_descriptor().unwrap();

        let mut transaction = fs
            .root_store()
            .new_transaction(
                lock_keys![LockKey::Object {
                    store_object_id: store.store_object_id(),
                    object_id: object.object_id()
                }],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        transaction.add(
            store.store_object_id(),
            Mutation::replace_or_insert_object(
                ObjectKey::attribute(
                    object.object_id(),
                    AttributeId::DATA,
                    AttributeKey::Attribute,
                ),
                ObjectValue::verified_attribute(
                    file_size,
                    FsverityMetadata::F2fs(0..(fs.block_size() * 2)),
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
                ObjectValue::attribute(fs.block_size() * 2, false),
            ),
        );
        {
            let descriptor = FsVerityDescriptorRaw::new(
                fio::HashAlgorithm::Sha256,
                fs.block_size().get(),
                file_size,
                root_hash.as_slice(),
                match &verity_info.salt {
                    Some(salt) => salt.as_slice(),
                    None => [0u8; 0].as_slice(),
                },
            )
            .expect("Creating descriptor");
            let mut buf = object.allocate_buffer(fs.block_size().get() as usize).await;
            let mut temp = vec![0u8; fs.block_size().get() as usize];
            descriptor.write_to_slice(&mut temp).expect("Writing descriptor to buf");
            buf.copy_from_slice(&temp);
            object
                .multi_write(
                    &mut transaction,
                    AttributeId::FSVERITY_MERKLE,
                    &[fs.block_size().get()..(fs.block_size() * 2)],
                    buf.as_mut(),
                )
                .await
                .expect("Writing descriptor");
        }
        transaction.commit().await.unwrap();

        let handle = ObjectStore::open_object(&store, object.object_id(), HandleOptions::default())
            .await
            .expect("open_object failed");

        assert!(handle.is_verified_file());

        let mut buf = object.allocate_buffer(file_size as usize).await;
        assert_eq!(
            handle.read_aligned(0, buf.as_mut()).await.expect("Read whole file."),
            file_size as usize
        );

        fs.close().await.expect("Close failed");
    }

    #[fuchsia::test]
    async fn test_verify_data_corrupt_tree() {
        let fs: OpenFxFilesystem = test_filesystem().await;
        let object_id = {
            let store = fs.root_store();
            let mut transaction = fs
                .root_store()
                .new_transaction(lock_keys![], Options::default())
                .await
                .expect("new_transaction failed");
            let object = Arc::new(
                ObjectStore::create_object(
                    &store,
                    &mut transaction,
                    HandleOptions::default(),
                    None,
                )
                .await
                .expect("create_object failed"),
            );
            let object_id = object.object_id();

            transaction.commit().await.unwrap();

            let mut buf = object.allocate_buffer(5 * fs.block_size().get() as usize).await;
            buf.fill(123);
            object.write_or_append(Some(0), buf.as_ref()).await.expect("write failed");

            object
                .enable_verity(fio::VerificationOptions {
                    hash_algorithm: Some(fio::HashAlgorithm::Sha256),
                    salt: Some(vec![]),
                    ..Default::default()
                })
                .await
                .expect("set verified file metadata failed");
            object.read_aligned(0, buf.as_mut()).await.expect("verified read");

            // Corrupt the merkle tree before closing.
            let mut merkle = object
                .read_attr(AttributeId::FSVERITY_MERKLE)
                .await
                .unwrap()
                .expect("Reading merkle tree");
            merkle[0] = merkle[0].wrapping_add(1);
            object
                .write_attr(AttributeId::FSVERITY_MERKLE, &*merkle)
                .await
                .expect("Overwriting merkle");

            object_id
        }; // Close object.

        // Reopening the object should complain about the corrupted merkle tree.
        assert!(
            ObjectStore::open_object(&fs.root_store(), object_id, HandleOptions::default())
                .await
                .is_err()
        );
        fs.close().await.expect("Close failed");
    }

    #[fuchsia::test]
    async fn test_allocate_verity_file() {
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

        let mut buf = object.allocate_buffer(8192).await;
        buf.fill(0xAA);
        object.write_or_append(Some(0), buf.as_ref()).await.expect("write failed");

        object
            .enable_verity(fio::VerificationOptions {
                hash_algorithm: Some(fio::HashAlgorithm::Sha256),
                salt: Some(vec![]),
                ..Default::default()
            })
            .await
            .expect("enable_verity failed");

        assert!(object.is_verified_file());

        // Calling allocate on a verity-enabled file should return an error.
        assert!(object.allocate(0..8192).await.is_err());

        // Even after opening the object again (simulating cache eviction), it must remain verified.
        let reopened =
            ObjectStore::open_object(&store, object.object_id(), HandleOptions::default())
                .await
                .expect("open_object failed");
        assert!(reopened.is_verified_file());

        fs.close().await.expect("Close failed");
    }

    #[fuchsia::test]
    async fn test_extend() {
        let fs = test_filesystem().await;
        let handle;
        let mut transaction = fs
            .root_store()
            .new_transaction(lock_keys![], Options::default())
            .await
            .expect("new_transaction failed");
        let store = fs.root_store();
        handle =
            ObjectStore::create_object(&store, &mut transaction, HandleOptions::default(), None)
                .await
                .expect("create_object failed");

        // As of writing, an empty filesystem has two 512kiB superblock extents and a little over
        // 256kiB of additional allocations (journal, etc) so we start use a 'magic' starting point
        // of 2MiB here.
        const START_OFFSET: u64 = 2048 * 1024;
        handle
            .extend(&mut transaction, START_OFFSET..START_OFFSET + 5 * fs.block_size())
            .await
            .expect("extend failed");
        transaction.commit().await.expect("commit failed");
        let mut buf = handle.allocate_buffer(5 * fs.block_size().get() as usize).await;
        buf.fill(123);
        handle.write_or_append(Some(0), buf.as_ref()).await.expect("write failed");
        buf.fill(67);
        handle.read_aligned(0, buf.as_mut()).await.expect("read failed");
        assert_eq!(buf.to_vec(), vec![123; 5 * fs.block_size().get() as usize]);
        fs.close().await.expect("Close failed");
    }

    #[fuchsia::test]
    async fn test_truncate_deallocates_old_extents() {
        let (fs, object) = test_filesystem_and_object().await;
        let mut buf = object.allocate_buffer(5 * fs.block_size().get() as usize).await;
        buf.fill(0xaa);
        object.write_or_append(Some(0), buf.as_ref()).await.expect("write failed");

        let allocator = fs.allocator();
        let allocated_before = allocator.get_allocated_bytes();
        object.truncate(fs.block_size().get()).await.expect("truncate failed");
        let allocated_after = allocator.get_allocated_bytes();
        assert!(
            allocated_after < allocated_before,
            "before = {} after = {}",
            allocated_before,
            allocated_after
        );
        fs.close().await.expect("Close failed");
    }

    #[fuchsia::test]
    async fn test_truncate_zeroes_tail_block() {
        let (fs, object) = test_filesystem_and_object().await;

        WriteObjectHandle::truncate(&object, TEST_DATA_OFFSET + 3).await.expect("truncate failed");
        WriteObjectHandle::truncate(&object, TEST_DATA_OFFSET + TEST_DATA.len() as u64)
            .await
            .expect("truncate failed");

        let mut buf = object.allocate_buffer(fs.block_size().get() as usize).await;
        let offset = (TEST_DATA_OFFSET % fs.block_size()) as usize;
        object
            .read_aligned(TEST_DATA_OFFSET - offset as u64, buf.as_mut())
            .await
            .expect("read failed");

        let mut expected = TEST_DATA.to_vec();
        expected[3..].fill(0);
        assert_eq!(
            &buf.as_ptr_slice().subslice(offset..offset + expected.len()).to_vec()[..],
            &expected
        );
    }

    #[fuchsia::test]
    async fn test_trim() {
        // Format a new filesystem.
        let device = DeviceHolder::new(FakeDevice::new(8192, TEST_DEVICE_BLOCK_SIZE));
        let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
        let block_size = fs.block_size();
        root_volume(fs.clone())
            .await
            .expect("root_volume failed")
            .new_volume("test", NewChildStoreOptions::default())
            .await
            .expect("volume failed");
        fs.close().await.expect("close failed");
        let device = fs.take_device().await;
        device.reopen(false);

        // To test trim, we open the filesystem and set up a post commit hook that runs after every
        // transaction.  When the hook triggers, we can fsck the volume, take a snapshot of the
        // device and check that it gets replayed correctly on the snapshot.  We can check that the
        // graveyard trims the file as expected.
        #[derive(Default)]
        struct Context {
            fs: Option<Weak<FxFilesystem>>,
            store: Option<Arc<ObjectStore>>,
            object_id: Option<u64>,
        }
        let shared_context = Arc::new(Mutex::new(Context::default()));

        let object_size = (TRANSACTION_MUTATION_THRESHOLD as u64 + 10) * 2 * block_size;

        // Wait for an object to get tombstoned by the graveyard.
        async fn expect_tombstoned(store: &Arc<ObjectStore>, object_id: u64) {
            loop {
                if let Err(e) =
                    ObjectStore::open_object(store, object_id, HandleOptions::default()).await
                {
                    assert!(
                        FxfsError::NotFound.matches(&e),
                        "open_object didn't fail with NotFound: {:?}",
                        e
                    );
                    break;
                }
                // The graveyard should eventually tombstone the object.
                fasync::Timer::new(std::time::Duration::from_millis(100)).await;
            }
        }

        // Checks to see if the object needs to be trimmed.
        async fn needs_trim(store: &Arc<ObjectStore>) -> Option<DataObjectHandle<ObjectStore>> {
            let root_directory = Directory::open(store, store.root_directory_object_id())
                .await
                .expect("open failed");
            let oid = root_directory.lookup("foo").await.expect("lookup failed");
            if let Some((oid, _, _)) = oid {
                let object = ObjectStore::open_object(store, oid, HandleOptions::default())
                    .await
                    .expect("open_object failed");
                let props = object.get_properties().await.expect("get_properties failed");
                if props.allocated_size > 0 && props.data_attribute_size == 0 {
                    Some(object)
                } else {
                    None
                }
            } else {
                None
            }
        }

        let shared_context_clone = shared_context.clone();
        let post_commit = move || {
            let (fs, store) = {
                let context = shared_context_clone.lock();
                (
                    context.fs.as_ref().unwrap().upgrade().unwrap(),
                    context.store.as_ref().cloned().unwrap(),
                )
            };
            let shared_context = shared_context_clone.clone();
            async move {
                // First run fsck on the current filesystem.
                let options = FsckOptions {
                    fail_on_warning: true,
                    no_lock: true,
                    on_error: Box::new(|err| println!("fsck error: {:?}", err)),
                    ..Default::default()
                };

                fsck_with_options(fs.clone(), &options).await.expect("fsck_with_options failed");
                fsck_volume_with_options(fs.as_ref(), &options, store.store_object_id(), None)
                    .await
                    .expect("fsck_volume_with_options failed");

                // Now check that we can replay this correctly.
                fs.sync(SyncOptions { flush_device: true, ..Default::default() })
                    .await
                    .expect("sync failed");
                let device = fs.device().snapshot().expect("snapshot failed");

                let object_id = shared_context.lock().object_id.clone();

                let fs2 = FxFilesystemBuilder::new()
                    .skip_initial_reap(object_id.is_none())
                    .open(device)
                    .await
                    .expect("open failed");

                // If the "foo" file exists check that allocated size matches content size.
                let root_vol = root_volume(fs2.clone()).await.expect("root_volume failed");
                let store =
                    root_vol.volume("test", StoreOptions::default()).await.expect("volume failed");

                if let Some(oid) = object_id {
                    // For the second pass, the object should get tombstoned.
                    expect_tombstoned(&store, oid).await;
                } else if let Some(object) = needs_trim(&store).await {
                    // Extend the file and make sure that it is correctly trimmed.
                    object.truncate(object_size).await.expect("truncate failed");
                    let mut buf = object.allocate_buffer(block_size.get() as usize).await;
                    object
                        .read_aligned(object_size - block_size * 2, buf.as_mut())
                        .await
                        .expect("read failed");
                    assert_eq!(buf.to_vec(), vec![0; block_size.get() as usize]);

                    // Remount, this time with the graveyard performing an initial reap and the
                    // object should get trimmed.
                    let fs = FxFilesystem::open(fs.device().snapshot().expect("snapshot failed"))
                        .await
                        .expect("open failed");
                    let root_vol = root_volume(fs.clone()).await.expect("root_volume failed");
                    let store = root_vol
                        .volume("test", StoreOptions::default())
                        .await
                        .expect("volume failed");
                    while needs_trim(&store).await.is_some() {
                        // The object has been truncated, but still has some data allocated to
                        // it.  The graveyard should trim the object eventually.
                        fasync::Timer::new(std::time::Duration::from_millis(100)).await;
                    }

                    // Run fsck.
                    fsck_with_options(fs.clone(), &options)
                        .await
                        .expect("fsck_with_options failed");
                    fsck_volume_with_options(fs.as_ref(), &options, store.store_object_id(), None)
                        .await
                        .expect("fsck_volume_with_options failed");
                    fs.close().await.expect("close failed");
                }

                // Run fsck on fs2.
                fsck_with_options(fs2.clone(), &options).await.expect("fsck_with_options failed");
                fsck_volume_with_options(fs2.as_ref(), &options, store.store_object_id(), None)
                    .await
                    .expect("fsck_volume_with_options failed");
                fs2.close().await.expect("close failed");
            }
            .boxed()
        };

        let fs = FxFilesystemBuilder::new()
            .post_commit_hook(post_commit)
            .open(device)
            .await
            .expect("open failed");

        let root_vol = root_volume(fs.clone()).await.expect("root_volume failed");
        let store = root_vol.volume("test", StoreOptions::default()).await.expect("volume failed");

        {
            let mut context = shared_context.lock();
            context.fs = Some(Arc::downgrade(&fs));
            context.store = Some(store.clone());
        }

        let root_directory =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open failed");

        let object;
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
        object = root_directory
            .create_child_file(&mut transaction, "foo")
            .await
            .expect("create_object failed");
        transaction.commit().await.expect("commit failed");

        let mut transaction = fs
            .root_store()
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), object.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");

        // Two passes: first with a regular object, and then with that object moved into the
        // graveyard.
        let mut pass = 0;
        loop {
            // Create enough extents in it such that when we truncate the object it will require
            // more than one transaction.
            let mut buf = object.allocate_buffer(5).await;
            buf.fill(1);
            // Write every other block.
            for offset in (0..object_size).into_iter().step_by((2 * block_size) as usize) {
                object
                    .txn_write(&mut transaction, offset, buf.as_ref())
                    .await
                    .expect("write failed");
            }
            transaction.commit().await.expect("commit failed");
            // This should take up more than one transaction.
            WriteObjectHandle::truncate(&object, 0).await.expect("truncate failed");

            if pass == 1 {
                break;
            }

            // Store the object ID so that we can make sure the object is always tombstoned
            // after remount (see above).
            shared_context.lock().object_id = Some(object.object_id());

            transaction = fs
                .root_store()
                .new_transaction(
                    lock_keys![
                        LockKey::object(store.store_object_id(), store.root_directory_object_id()),
                        LockKey::object(store.store_object_id(), object.object_id()),
                    ],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");

            // Move the object into the graveyard.
            replace_child(&mut transaction, None, (&root_directory, "foo"))
                .await
                .expect("replace_child failed");
            store.add_to_graveyard(&mut transaction, object.object_id());

            pass += 1;
        }

        fs.close().await.expect("Close failed");
    }

    #[fuchsia::test]
    async fn test_adjust_refs() {
        let (fs, object) = test_filesystem_and_object().await;
        let store = object.owner();
        let mut transaction = fs
            .root_store()
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), object.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        assert_eq!(
            store
                .adjust_refs(&mut transaction, object.object_id(), 1)
                .await
                .expect("adjust_refs failed"),
            false
        );
        transaction.commit().await.expect("commit failed");

        let allocator = fs.allocator();
        let allocated_before = allocator.get_allocated_bytes();
        let mut transaction = fs
            .root_store()
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), object.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        assert_eq!(
            store
                .adjust_refs(&mut transaction, object.object_id(), -2)
                .await
                .expect("adjust_refs failed"),
            true
        );
        transaction.commit().await.expect("commit failed");

        assert_eq!(allocator.get_allocated_bytes(), allocated_before);

        store
            .tombstone_object(object.object_id(), Options::default(), None)
            .await
            .expect("purge failed");

        assert_eq!(allocated_before - allocator.get_allocated_bytes(), fs.block_size());

        // We need to remove the directory entry, too, otherwise fsck will complain
        {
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
            let root_directory = Directory::open(&store, store.root_directory_object_id())
                .await
                .expect("open failed");
            transaction.add(
                store.store_object_id(),
                Mutation::replace_or_insert_object(
                    ObjectKey::child(root_directory.object_id(), TEST_OBJECT_NAME, DirType::Normal),
                    ObjectValue::None,
                ),
            );
            transaction.commit().await.expect("commit failed");
        }

        let fsck_options = FsckOptions {
            fail_on_warning: true,
            on_error: Box::new(|err| println!("fsck error: {:?}", err)),
            ..Default::default()
        };
        fsck_with_options(fs.clone(), &fsck_options).await.expect("fsck_with_options failed");
        fsck_volume_with_options(&fs, &fsck_options, store.store_object_id(), store.crypt())
            .await
            .expect("fsck_volume_with_options failed");

        fs.close().await.expect("Close failed");
    }

    #[fuchsia::test]
    async fn test_locks() {
        let (fs, object) = test_filesystem_and_object().await;
        let (send1, recv1) = channel();
        let (send2, recv2) = channel();
        let (send3, recv3) = channel();
        let done = Mutex::new(false);
        let mut futures = FuturesUnordered::new();
        futures.push(
            async {
                let mut t = object.new_transaction().await.expect("new_transaction failed");
                send1.send(()).unwrap(); // Tell the next future to continue.
                send3.send(()).unwrap(); // Tell the last future to continue.
                recv2.await.unwrap();
                let mut buf = object.allocate_buffer(5).await;
                buf.copy_from_slice(b"hello");
                object.txn_write(&mut t, 0, buf.as_ref()).await.expect("write failed");
                // This is a halting problem so all we can do is sleep.
                fasync::Timer::new(Duration::from_millis(100)).await;
                assert!(!*done.lock());
                t.commit().await.expect("commit failed");
            }
            .boxed(),
        );
        futures.push(
            async {
                recv1.await.unwrap();
                // Reads should not block.
                let data = object
                    .read_bytes(TEST_DATA_OFFSET..(TEST_DATA_OFFSET + TEST_DATA.len() as u64))
                    .await
                    .expect("read failed");
                assert_eq!(&*data, TEST_DATA);
                // Tell the first future to continue.
                send2.send(()).unwrap();
            }
            .boxed(),
        );
        futures.push(
            async {
                // This should block until the first future has completed.
                recv3.await.unwrap();
                let _t = object.new_transaction().await.expect("new_transaction failed");
                let data = object.read_bytes(0..5).await.expect("read failed");
                assert_eq!(&*data, b"hello");
            }
            .boxed(),
        );
        while let Some(()) = futures.next().await {}
        fs.close().await.expect("Close failed");
    }

    #[fuchsia::test(threads = 10)]
    async fn test_racy_reads() {
        let fs = test_filesystem().await;
        let object;
        let mut transaction = fs
            .root_store()
            .new_transaction(lock_keys![], Options::default())
            .await
            .expect("new_transaction failed");
        let store = fs.root_store();
        object = Arc::new(
            ObjectStore::create_object(&store, &mut transaction, HandleOptions::default(), None)
                .await
                .expect("create_object failed"),
        );
        transaction.commit().await.expect("commit failed");
        for _ in 0..100 {
            let cloned_object = object.clone();
            let writer = fasync::Task::spawn(async move {
                let mut buf = cloned_object.allocate_buffer(10).await;
                buf.fill(123);
                cloned_object.write_or_append(Some(0), buf.as_ref()).await.expect("write failed");
            });
            let cloned_object = object.clone();
            let reader = fasync::Task::spawn(async move {
                let wait_time = rand::random_range(0..5);
                fasync::Timer::new(Duration::from_millis(wait_time)).await;
                let mut buf =
                    cloned_object.allocate_buffer(cloned_object.block_size().get() as usize).await;
                buf.fill(23);
                let amount =
                    cloned_object.read_aligned(0, buf.as_mut()).await.expect("read failed");
                // If we succeed in reading data, it must include the write; i.e. if we see the size
                // change, we should see the data too.  For this to succeed it requires locking on
                // the read size to ensure that when we read the size, we get the extents changed in
                // that same transaction.
                if amount != 0 {
                    assert_eq!(amount, 10);
                    assert_eq!(&buf.as_ptr_slice().subslice(0..10).to_vec()[..], &[123; 10]);
                }
            });
            writer.await;
            reader.await;
            object.truncate(0).await.expect("truncate failed");
        }
        fs.close().await.expect("Close failed");
    }

    #[fuchsia::test]
    async fn test_allocated_size() {
        let (fs, object) = test_filesystem_and_object_with_key(None, true).await;

        let before = object.get_properties().await.expect("get_properties failed").allocated_size;
        let mut buf = object.allocate_buffer(5).await;
        buf.copy_from_slice(b"hello");
        object.write_or_append(Some(0), buf.as_ref()).await.expect("write failed");
        let after = object.get_properties().await.expect("get_properties failed").allocated_size;
        assert_eq!(after, before + fs.block_size());

        // Do the same write again and there should be no change.
        object.write_or_append(Some(0), buf.as_ref()).await.expect("write failed");
        assert_eq!(
            object.get_properties().await.expect("get_properties failed").allocated_size,
            after
        );

        // extend...
        let mut transaction = object.new_transaction().await.expect("new_transaction failed");
        let offset = 1000 * fs.block_size();
        let before = after;
        object
            .extend(&mut transaction, offset..offset + fs.block_size())
            .await
            .expect("extend failed");
        transaction.commit().await.expect("commit failed");
        let after = object.get_properties().await.expect("get_properties failed").allocated_size;
        assert_eq!(after, before + fs.block_size());

        // truncate...
        let before = after;
        let size = object.get_size();
        object.truncate(size - fs.block_size()).await.expect("extend failed");
        let after = object.get_properties().await.expect("get_properties failed").allocated_size;
        assert_eq!(after, before - fs.block_size());

        // preallocate_range...
        let mut transaction = object.new_transaction().await.expect("new_transaction failed");
        let before = after;
        let mut file_range = offset..offset + fs.block_size();
        object.preallocate_range(&mut transaction, &mut file_range).await.expect("extend failed");
        transaction.commit().await.expect("commit failed");
        let after = object.get_properties().await.expect("get_properties failed").allocated_size;
        assert_eq!(after, before + fs.block_size());
        fs.close().await.expect("Close failed");
    }

    #[fuchsia::test(threads = 10)]
    async fn test_zero() {
        let (fs, object) = test_filesystem_and_object().await;
        let expected_size = object.get_size();
        let mut transaction = object.new_transaction().await.expect("new_transaction failed");
        object.zero(&mut transaction, 0..fs.block_size() * 10).await.expect("zero failed");
        transaction.commit().await.expect("commit failed");
        assert_eq!(object.get_size(), expected_size);
        let mut buf = object.allocate_buffer((fs.block_size() * 10) as usize).await;
        assert_eq!(
            object.read_aligned(0, buf.as_mut()).await.expect("read failed") as u64,
            expected_size
        );
        assert_eq!(
            &buf.as_ptr_slice().subslice(0..expected_size as usize).to_vec()[..],
            vec![0u8; expected_size as usize].as_slice()
        );
        fs.close().await.expect("Close failed");
    }

    #[fuchsia::test]
    async fn test_properties() {
        let (fs, object) = test_filesystem_and_object().await;
        const CRTIME: Timestamp = Timestamp::from_nanos(1234);
        const MTIME: Timestamp = Timestamp::from_nanos(5678);
        const CTIME: Timestamp = Timestamp::from_nanos(8765);

        // ObjectProperties can be updated through `update_attributes`.
        // `get_properties` should reflect the latest changes.
        let mut transaction = object.new_transaction().await.expect("new_transaction failed");
        object
            .update_attributes(
                &mut transaction,
                Some(&fio::MutableNodeAttributes {
                    creation_time: Some(CRTIME.as_nanos()),
                    modification_time: Some(MTIME.as_nanos()),
                    mode: Some(111),
                    gid: Some(222),
                    ..Default::default()
                }),
                None,
            )
            .await
            .expect("update_attributes failed");
        const MTIME_NEW: Timestamp = Timestamp::from_nanos(12345678);
        object
            .update_attributes(
                &mut transaction,
                Some(&fio::MutableNodeAttributes {
                    modification_time: Some(MTIME_NEW.as_nanos()),
                    gid: Some(333),
                    rdev: Some(444),
                    ..Default::default()
                }),
                Some(CTIME),
            )
            .await
            .expect("update_timestamps failed");
        transaction.commit().await.expect("commit failed");

        let properties = object.get_properties().await.expect("get_properties failed");
        assert_matches!(
            properties,
            ObjectProperties {
                refs: 1u64,
                allocated_size: TEST_OBJECT_ALLOCATED_SIZE,
                data_attribute_size: TEST_OBJECT_SIZE,
                creation_time: CRTIME,
                modification_time: MTIME_NEW,
                posix_attributes: Some(PosixAttributes { mode: 111, gid: 333, rdev: 444, .. }),
                change_time: CTIME,
                ..
            }
        );
        fs.close().await.expect("Close failed");
    }

    #[fuchsia::test]
    async fn test_is_allocated() {
        let (fs, object) = test_filesystem_and_object().await;

        // `test_filesystem_and_object()` wrote the buffer `TEST_DATA` to the device at offset
        // `TEST_DATA_OFFSET` where the length and offset are aligned to the block size.
        let aligned_offset = fs.block_size().align_down(TEST_DATA_OFFSET);
        let aligned_length = fs.block_size().align_up(TEST_DATA.len() as u64).unwrap();

        // Check for the case where where we have the following extent layout
        //       [ unallocated ][ `TEST_DATA` ]
        // The extents before `aligned_offset` should not be allocated
        let (allocated, count) = object.is_allocated(0).await.expect("is_allocated failed");
        assert_eq!(count, aligned_offset);
        assert_eq!(allocated, false);

        let (allocated, count) =
            object.is_allocated(aligned_offset).await.expect("is_allocated failed");
        assert_eq!(count, aligned_length);
        assert_eq!(allocated, true);

        // Check for the case where where we query out of range
        let end = aligned_offset + aligned_length;
        object
            .is_allocated(end)
            .await
            .expect_err("is_allocated should have returned ERR_OUT_OF_RANGE");

        // Check for the case where where we start querying for allocation starting from
        // an allocated range to the end of the device
        let size = 50 * fs.block_size();
        object.truncate(size).await.expect("extend failed");

        let (allocated, count) = object.is_allocated(end).await.expect("is_allocated failed");
        assert_eq!(count, size - end);
        assert_eq!(allocated, false);

        // Check for the case where where we have the following extent layout
        //      [ unallocated ][ `buf` ][ `buf` ]
        let buf_length = 5 * fs.block_size();
        let mut buf = object.allocate_buffer(buf_length as usize).await;
        buf.fill(123);
        let new_offset = end + 20 * fs.block_size();
        object.write_or_append(Some(new_offset), buf.as_ref()).await.expect("write failed");
        object
            .write_or_append(Some(new_offset + buf_length), buf.as_ref())
            .await
            .expect("write failed");

        let (allocated, count) = object.is_allocated(end).await.expect("is_allocated failed");
        assert_eq!(count, new_offset - end);
        assert_eq!(allocated, false);

        let (allocated, count) =
            object.is_allocated(new_offset).await.expect("is_allocated failed");
        assert_eq!(count, 2 * buf_length);
        assert_eq!(allocated, true);

        // Check the case where we query from the middle of an extent
        let (allocated, count) = object
            .is_allocated(new_offset + 4 * fs.block_size())
            .await
            .expect("is_allocated failed");
        assert_eq!(count, 2 * buf_length - 4 * fs.block_size());
        assert_eq!(allocated, true);

        // Now, write buffer to a location already written to.
        // Check for the case when we the following extent layout
        //      [ unallocated ][ `other_buf` ][ (part of) `buf` ][ `buf` ]
        let other_buf_length = 3 * fs.block_size();
        let mut other_buf = object.allocate_buffer(other_buf_length as usize).await;
        other_buf.fill(231);
        object.write_or_append(Some(new_offset), other_buf.as_ref()).await.expect("write failed");

        // We still expect that `is_allocated(..)` will return that  there are 2*`buf_length bytes`
        // allocated from `new_offset`
        let (allocated, count) =
            object.is_allocated(new_offset).await.expect("is_allocated failed");
        assert_eq!(count, 2 * buf_length);
        assert_eq!(allocated, true);

        // Check for the case when we the following extent layout
        //   [ unallocated ][ deleted ][ unallocated ][ deleted ][ allocated ]
        // Mark TEST_DATA as deleted
        let mut transaction = object.new_transaction().await.expect("new_transaction failed");
        object
            .zero(&mut transaction, aligned_offset..aligned_offset + aligned_length)
            .await
            .expect("zero failed");
        // Mark `other_buf` as deleted
        object
            .zero(&mut transaction, new_offset..new_offset + buf_length)
            .await
            .expect("zero failed");
        transaction.commit().await.expect("commit transaction failed");

        let (allocated, count) = object.is_allocated(0).await.expect("is_allocated failed");
        assert_eq!(count, new_offset + buf_length);
        assert_eq!(allocated, false);

        let (allocated, count) =
            object.is_allocated(new_offset + buf_length).await.expect("is_allocated failed");
        assert_eq!(count, buf_length);
        assert_eq!(allocated, true);

        let new_end = new_offset + buf_length + count;

        // Check for the case where there are objects with different keys.
        // Case that we're checking for:
        //      [ unallocated ][ extent (object with different key) ][ unallocated ]
        let store = object.owner();
        let mut transaction = fs
            .root_store()
            .new_transaction(lock_keys![], Options::default())
            .await
            .expect("new_transaction failed");
        let object2 =
            ObjectStore::create_object(&store, &mut transaction, HandleOptions::default(), None)
                .await
                .expect("create_object failed");
        transaction.commit().await.expect("commit failed");

        object2
            .write_or_append(Some(new_end + fs.block_size()), buf.as_ref())
            .await
            .expect("write failed");

        // Expecting that the extent with a different key is treated like unallocated extent
        let (allocated, count) = object.is_allocated(new_end).await.expect("is_allocated failed");
        assert_eq!(count, size - new_end);
        assert_eq!(allocated, false);

        fs.close().await.expect("close failed");
    }

    #[fuchsia::test(threads = 10)]
    async fn test_read_write_attr() {
        let (_fs, object) = test_filesystem_and_object().await;
        let data = [0xffu8; 16_384];
        object.write_attr(AttributeId(20), &data).await.expect("write_attr failed");
        let rdata = object
            .read_attr(AttributeId(20))
            .await
            .expect("read_attr failed")
            .expect("no attribute data found");
        assert_eq!(&data[..], &rdata[..]);

        assert_eq!(object.read_attr(AttributeId(21)).await.expect("read_attr failed"), None);
    }

    #[fuchsia::test(threads = 10)]
    async fn test_read_write_attr_unaligned() {
        let (_fs, object) = test_filesystem_and_object().await;
        let data_unaligned = [0x55u8; 5000];
        object.write_attr(AttributeId(22), &data_unaligned).await.expect("write_attr failed");
        let rdata = object
            .read_attr(AttributeId(22))
            .await
            .expect("read_attr failed")
            .expect("no attribute data found");
        assert_eq!(&data_unaligned[..], &rdata[..]);
    }

    #[fuchsia::test(threads = 10)]
    async fn test_read_write_attr_empty() {
        let (_fs, object) = test_filesystem_and_object().await;
        object.write_attr(AttributeId(23), &[]).await.expect("write_attr failed");
        let rdata = object
            .read_attr(AttributeId(23))
            .await
            .expect("read_attr failed")
            .expect("no attribute data found");
        assert!(rdata.is_empty());
    }

    #[fuchsia::test(threads = 10)]
    async fn test_allocate_basic() {
        let (fs, object) = test_filesystem_and_empty_object().await;
        let block_size = fs.block_size();
        let file_size = block_size * 10;
        object.truncate(file_size).await.unwrap();

        let small_buf_size = block_size.get() as usize;
        let medium_buf_size = (block_size * 2) as usize;
        let large_buf_size = (block_size * 3) as usize;

        let mut small_buf = object.allocate_buffer(small_buf_size).await;
        let mut medium_buf = object.allocate_buffer(medium_buf_size).await;
        let mut large_buf = object.allocate_buffer(large_buf_size).await;

        assert_eq!(object.read_aligned(0, small_buf.as_mut()).await.unwrap(), small_buf_size);
        assert_eq!(small_buf.to_vec(), vec![0; small_buf_size]);
        assert_eq!(object.read_aligned(0, large_buf.as_mut()).await.unwrap(), large_buf_size);
        assert_eq!(large_buf.to_vec(), vec![0; large_buf_size]);
        assert_eq!(object.read_aligned(0, medium_buf.as_mut()).await.unwrap(), medium_buf_size);
        assert_eq!(medium_buf.to_vec(), vec![0; medium_buf_size]);

        // Allocation succeeds, and without any writes to the location it shows up as zero.
        object.allocate(block_size.get()..block_size * 3).await.unwrap();

        // Test starting before, inside, and after the allocated section with every sized buffer.
        for (buf_index, buf) in [small_buf, large_buf, medium_buf].iter_mut().enumerate() {
            for offset in 0..4 {
                assert_eq!(
                    object.read_aligned(block_size * offset, buf.as_mut()).await.unwrap(),
                    buf.len(),
                    "buf_index: {}, read offset: {}",
                    buf_index,
                    offset,
                );
                assert_eq!(
                    &buf.to_vec(),
                    &vec![0; buf.len()],
                    "buf_index: {}, read offset: {}",
                    buf_index,
                    offset,
                );
            }
        }

        fs.close().await.expect("close failed");
    }

    #[fuchsia::test(threads = 10)]
    async fn test_allocate_extends_file() {
        let (fs, object) = test_filesystem_and_empty_object().await;
        let block_size = fs.block_size();
        let buf_size = block_size.get() as usize;
        let mut buf = object.allocate_buffer(buf_size).await;

        assert_eq!(object.read_aligned(0, buf.as_mut()).await.unwrap(), buf.len());
        assert_eq!(buf.to_vec(), vec![0; buf_size]);

        assert!(TEST_OBJECT_SIZE < block_size * 4);
        // Allocation succeeds, and without any writes to the location it shows up as zero.
        object.allocate(0..block_size * 4).await.unwrap();
        assert_eq!(object.read_aligned(0, buf.as_mut()).await.unwrap(), buf.len());
        assert_eq!(buf.to_vec(), vec![0; buf_size]);
        assert_eq!(object.read_aligned(block_size.get(), buf.as_mut()).await.unwrap(), buf.len());
        assert_eq!(buf.to_vec(), vec![0; buf_size]);
        assert_eq!(object.read_aligned(block_size * 3, buf.as_mut()).await.unwrap(), buf.len());
        assert_eq!(buf.to_vec(), vec![0; buf_size]);

        fs.close().await.expect("close failed");
    }

    #[fuchsia::test(threads = 10)]
    async fn test_allocate_past_end() {
        let (fs, object) = test_filesystem_and_empty_object().await;
        let block_size = fs.block_size();
        let buf_size = block_size.get() as usize;
        let mut buf = object.allocate_buffer(buf_size).await;

        assert_eq!(object.read_aligned(0, buf.as_mut()).await.unwrap(), buf.len());
        assert_eq!(buf.to_vec(), vec![0; buf_size]);

        assert!(TEST_OBJECT_SIZE < block_size * 4);
        // Allocation succeeds, and without any writes to the location it shows up as zero.
        object.allocate(block_size * 4..block_size * 6).await.unwrap();
        assert_eq!(object.read_aligned(0, buf.as_mut()).await.unwrap(), buf.len());
        assert_eq!(buf.to_vec(), vec![0; buf_size]);
        assert_eq!(object.read_aligned(block_size * 4, buf.as_mut()).await.unwrap(), buf.len());
        assert_eq!(buf.to_vec(), vec![0; buf_size]);
        assert_eq!(object.read_aligned(block_size * 5, buf.as_mut()).await.unwrap(), buf.len());
        assert_eq!(buf.to_vec(), vec![0; buf_size]);

        fs.close().await.expect("close failed");
    }

    #[fuchsia::test(threads = 10)]
    async fn test_allocate_read_attr() {
        let (fs, object) = test_filesystem_and_empty_object().await;
        let block_size = fs.block_size();
        let file_size = block_size * 4;
        object.truncate(file_size).await.unwrap();

        let content = object
            .read_attr(object.attribute_id())
            .await
            .expect("failed to read attr")
            .expect("attr returned none");
        assert_eq!(content.as_ref(), &vec![0; file_size as usize]);

        object.allocate(block_size.get()..block_size * 3).await.unwrap();

        let content = object
            .read_attr(object.attribute_id())
            .await
            .expect("failed to read attr")
            .expect("attr returned none");
        assert_eq!(content.as_ref(), &vec![0; file_size as usize]);

        fs.close().await.expect("close failed");
    }

    #[fuchsia::test(threads = 10)]
    async fn test_allocate_existing_data() {
        struct Case {
            written_ranges: Vec<Range<usize>>,
            allocate_range: Range<u64>,
        }
        let cases = [
            Case { written_ranges: vec![4..7], allocate_range: 4..7 },
            Case { written_ranges: vec![4..7], allocate_range: 3..8 },
            Case { written_ranges: vec![4..7], allocate_range: 5..6 },
            Case { written_ranges: vec![4..7], allocate_range: 5..8 },
            Case { written_ranges: vec![4..7], allocate_range: 3..5 },
            Case { written_ranges: vec![0..1, 2..3, 4..5, 6..7, 8..9], allocate_range: 0..10 },
            Case { written_ranges: vec![0..2, 4..6, 7..10], allocate_range: 1..8 },
        ];

        for case in cases {
            let (fs, object) = test_filesystem_and_empty_object().await;
            let block_size = fs.block_size();
            let file_size = block_size * 10;
            object.truncate(file_size).await.unwrap();

            for write in &case.written_ranges {
                let write_len = (write.end - write.start) * block_size.get() as usize;
                let mut write_buf = object.allocate_buffer(write_len).await;
                write_buf.fill(0xff);
                assert_eq!(
                    object
                        .write_or_append(Some(block_size * write.start as u64), write_buf.as_ref())
                        .await
                        .unwrap(),
                    file_size
                );
            }

            let mut expected_buf = object.allocate_buffer(file_size as usize).await;
            assert_eq!(
                object.read_aligned(0, expected_buf.as_mut()).await.unwrap(),
                expected_buf.len()
            );

            object
                .allocate(
                    case.allocate_range.start * block_size..case.allocate_range.end * block_size,
                )
                .await
                .unwrap();

            let mut read_buf = object.allocate_buffer(file_size as usize).await;
            assert_eq!(object.read_aligned(0, read_buf.as_mut()).await.unwrap(), read_buf.len());
            assert_eq!(read_buf.to_vec(), expected_buf.to_vec());

            fs.close().await.expect("close failed");
        }
    }

    async fn get_modes(
        obj: &DataObjectHandle<ObjectStore>,
        mut search_range: Range<u64>,
    ) -> Vec<(Range<u64>, ExtentMode)> {
        let mut modes = Vec::new();
        let store = obj.store();
        let tree = store.tree();
        let layer_set = tree.layer_set();
        let mut merger = layer_set.merger();
        let mut iter = merger
            .query(Query::FullRange(&ObjectKey::attribute(
                obj.object_id(),
                AttributeId::DATA,
                AttributeKey::Extent(Extent::search_key_from_offset(search_range.start)),
            )))
            .await
            .unwrap();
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
                    value: ObjectValue::Extent(ExtentValue::Some { mode, .. }),
                    ..
                }) if *object_id == obj.object_id() => {
                    if search_range.end <= extent.start {
                        break;
                    }
                    let found_range = std::cmp::max(search_range.start, extent.start)
                        ..std::cmp::min(search_range.end, extent.end);
                    search_range.start = found_range.end;
                    modes.push((found_range, mode.clone()));
                    if search_range.start == search_range.end {
                        break;
                    }
                    iter.advance().await.unwrap();
                }
                x => panic!("looking for extent record, found this {:?}", x),
            }
        }
        modes
    }

    async fn assert_all_overwrite(
        obj: &DataObjectHandle<ObjectStore>,
        mut search_range: Range<u64>,
    ) {
        let modes = get_modes(obj, search_range.clone()).await;
        for mode in modes {
            assert_eq!(
                mode.0.start, search_range.start,
                "missing mode in range {}..{}",
                search_range.start, mode.0.start
            );
            match mode.1 {
                ExtentMode::Overwrite | ExtentMode::OverwritePartial(_) => (),
                m => panic!("mode at range {:?} was not overwrite, instead found {:?}", mode.0, m),
            }
            assert!(
                mode.0.end <= search_range.end,
                "mode ends beyond search range (bug in test) - search_range: {:?}, mode: {:?}",
                search_range,
                mode,
            );
            search_range.start = mode.0.end;
        }
        assert_eq!(
            search_range.start, search_range.end,
            "missing mode in range {:?}",
            search_range
        );
    }

    #[fuchsia::test(threads = 10)]
    async fn test_multi_overwrite() {
        #[derive(Debug)]
        struct Case {
            pre_writes: Vec<Range<usize>>,
            allocate_ranges: Vec<Range<u64>>,
            overwrites: Vec<Vec<Range<u64>>>,
        }
        let cases = [
            Case {
                pre_writes: Vec::new(),
                allocate_ranges: vec![1..3],
                overwrites: vec![vec![1..3]],
            },
            Case {
                pre_writes: Vec::new(),
                allocate_ranges: vec![0..1, 1..2, 2..3, 3..4],
                overwrites: vec![vec![0..4]],
            },
            Case {
                pre_writes: Vec::new(),
                allocate_ranges: vec![0..4],
                overwrites: vec![vec![0..1], vec![1..2], vec![3..4]],
            },
            Case {
                pre_writes: Vec::new(),
                allocate_ranges: vec![0..4],
                overwrites: vec![vec![3..4]],
            },
            Case {
                pre_writes: Vec::new(),
                allocate_ranges: vec![0..4],
                overwrites: vec![vec![3..4], vec![2..3], vec![1..2]],
            },
            Case {
                pre_writes: Vec::new(),
                allocate_ranges: vec![1..2, 5..6, 7..8],
                overwrites: vec![vec![5..6]],
            },
            Case {
                pre_writes: Vec::new(),
                allocate_ranges: vec![1..3],
                overwrites: vec![
                    vec![1..3],
                    vec![1..3],
                    vec![1..3],
                    vec![1..3],
                    vec![1..3],
                    vec![1..3],
                    vec![1..3],
                    vec![1..3],
                ],
            },
            Case {
                pre_writes: Vec::new(),
                allocate_ranges: vec![0..5],
                overwrites: vec![
                    vec![1..3],
                    vec![1..3],
                    vec![1..3],
                    vec![1..3],
                    vec![1..3],
                    vec![1..3],
                    vec![1..3],
                    vec![1..3],
                ],
            },
            Case {
                pre_writes: Vec::new(),
                allocate_ranges: vec![0..5],
                overwrites: vec![vec![0..2, 2..4, 4..5]],
            },
            Case {
                pre_writes: Vec::new(),
                allocate_ranges: vec![0..5, 5..10],
                overwrites: vec![vec![1..2, 2..3, 4..7, 7..8]],
            },
            Case {
                pre_writes: Vec::new(),
                allocate_ranges: vec![0..4, 6..10],
                overwrites: vec![vec![2..3, 7..9]],
            },
            Case {
                pre_writes: Vec::new(),
                allocate_ranges: vec![0..10],
                overwrites: vec![vec![1..2, 5..10], vec![0..1, 5..10], vec![0..5, 5..10]],
            },
            Case {
                pre_writes: Vec::new(),
                allocate_ranges: vec![0..10],
                overwrites: vec![vec![0..2, 2..4, 4..6, 6..8, 8..10], vec![0..5, 5..10]],
            },
            Case {
                pre_writes: vec![1..3],
                allocate_ranges: vec![1..3],
                overwrites: vec![vec![1..3]],
            },
            Case {
                pre_writes: vec![1..3],
                allocate_ranges: vec![4..6],
                overwrites: vec![vec![5..6]],
            },
            Case {
                pre_writes: vec![1..3],
                allocate_ranges: vec![0..4],
                overwrites: vec![vec![0..4]],
            },
            Case {
                pre_writes: vec![1..3],
                allocate_ranges: vec![2..4],
                overwrites: vec![vec![2..4]],
            },
            Case {
                pre_writes: vec![3..5],
                allocate_ranges: vec![1..3, 6..7],
                overwrites: vec![vec![1..3, 6..7]],
            },
            Case {
                pre_writes: vec![1..3, 5..7, 8..9],
                allocate_ranges: vec![0..5],
                overwrites: vec![vec![0..2, 2..5], vec![0..5]],
            },
            Case {
                pre_writes: Vec::new(),
                allocate_ranges: vec![0..10, 4..6],
                overwrites: Vec::new(),
            },
            Case {
                pre_writes: Vec::new(),
                allocate_ranges: vec![3..8, 5..10],
                overwrites: Vec::new(),
            },
            Case {
                pre_writes: Vec::new(),
                allocate_ranges: vec![5..10, 3..8],
                overwrites: Vec::new(),
            },
        ];

        for (i, case) in cases.into_iter().enumerate() {
            log::info!("running case {} - {:?}", i, case);
            let (fs, object) = test_filesystem_and_empty_object().await;
            let block_size = fs.block_size();
            let file_size = block_size * 10;
            object.truncate(file_size).await.unwrap();

            for write in case.pre_writes {
                let write_len = (write.end - write.start) * block_size.get() as usize;
                let mut write_buf = object.allocate_buffer(write_len).await;
                write_buf.fill(0xff);
                assert_eq!(
                    object
                        .write_or_append(Some(block_size * write.start as u64), write_buf.as_ref())
                        .await
                        .unwrap(),
                    file_size
                );
            }

            for allocate_range in &case.allocate_ranges {
                object
                    .allocate(allocate_range.start * block_size..allocate_range.end * block_size)
                    .await
                    .unwrap();
            }

            for allocate_range in case.allocate_ranges {
                assert_all_overwrite(
                    &object,
                    allocate_range.start * block_size..allocate_range.end * block_size,
                )
                .await;
            }

            for overwrite in case.overwrites {
                let mut write_len = 0;
                let overwrite = overwrite
                    .into_iter()
                    .map(|r| {
                        write_len += (r.end - r.start) * block_size;
                        r.start * block_size..r.end * block_size
                    })
                    .collect::<Vec<_>>();
                let mut write_buf = object.allocate_buffer(write_len as usize).await;
                let data = (0..20).cycle().take(write_len as usize).collect::<Vec<_>>();
                write_buf.copy_from_slice(&data);

                let mut expected_buf = object.allocate_buffer(file_size as usize).await;
                assert_eq!(
                    object.read_aligned(0, expected_buf.as_mut()).await.unwrap(),
                    expected_buf.len()
                );
                let mut expected_buf_slice = expected_buf.as_mut_ptr_slice();
                let mut data_slice = data.as_slice();
                for r in &overwrite {
                    let len = r.length().unwrap() as usize;
                    let (copy_from, rest) = data_slice.split_at(len);
                    expected_buf_slice
                        .subslice_mut(r.start as usize..r.end as usize)
                        .copy_from_slice(&copy_from);
                    data_slice = rest;
                }

                let mut transaction = object.new_transaction().await.unwrap();
                object
                    .multi_overwrite(
                        &mut transaction,
                        AttributeId::DATA,
                        &overwrite,
                        write_buf.as_mut(),
                    )
                    .await
                    .unwrap_or_else(|_| panic!("multi_overwrite error on case {}", i));
                // Double check the emitted checksums. We should have one u64 checksum for every
                // block we wrote to disk.
                let mut checksummed_range_length = 0;
                let mut num_checksums = 0;
                for (_, device_range, checksums, _) in transaction.checksums() {
                    let range_len = device_range.end - device_range.start;
                    let checksums_len = checksums.len() as u64;
                    assert_eq!(range_len / checksums_len, block_size);
                    checksummed_range_length += range_len;
                    num_checksums += checksums_len;
                }
                assert_eq!(checksummed_range_length, write_len);
                assert_eq!(num_checksums, write_len / block_size);
                transaction.commit().await.unwrap();

                let mut buf = object.allocate_buffer(file_size as usize).await;
                assert_eq!(
                    object.read_aligned(0, buf.as_mut()).await.unwrap(),
                    buf.len(),
                    "failed length check on case {}",
                    i,
                );
                assert_eq!(buf.to_vec(), expected_buf.to_vec(), "failed on case {}", i);
            }

            fsck_volume(&fs, object.store().store_object_id(), None).await.expect("fsck failed");
            fs.close().await.expect("close failed");
        }
    }

    #[fuchsia::test(threads = 10)]
    async fn test_multi_overwrite_mode_updates() {
        let (fs, object) = test_filesystem_and_empty_object().await;
        let block_size = fs.block_size();
        let file_size = block_size * 10;
        object.truncate(file_size).await.unwrap();

        let mut expected_bitmap = Bitmap::from_elem(10, false);

        object.allocate(0..10 * block_size).await.unwrap();
        assert_eq!(
            get_modes(&object, 0..10 * block_size).await,
            vec![(0..10 * block_size, ExtentMode::OverwritePartial(expected_bitmap.clone()))]
        );

        let mut write_buf = object.allocate_buffer((2 * block_size) as usize).await;
        let data = (0..20).cycle().take(write_buf.len()).collect::<Vec<_>>();
        write_buf.copy_from_slice(&data);
        let mut transaction = object.new_transaction().await.unwrap();
        object
            .multi_overwrite(
                &mut transaction,
                AttributeId::DATA,
                &[2 * block_size..4 * block_size],
                write_buf.as_mut(),
            )
            .await
            .unwrap();
        transaction.commit().await.unwrap();

        expected_bitmap.set(2, true);
        expected_bitmap.set(3, true);
        assert_eq!(
            get_modes(&object, 0..10 * block_size).await,
            vec![(0..10 * block_size, ExtentMode::OverwritePartial(expected_bitmap.clone()))]
        );

        let mut write_buf = object.allocate_buffer((3 * block_size) as usize).await;
        let data = (0..20).cycle().take(write_buf.len()).collect::<Vec<_>>();
        write_buf.copy_from_slice(&data);
        let mut transaction = object.new_transaction().await.unwrap();
        object
            .multi_overwrite(
                &mut transaction,
                AttributeId::DATA,
                &[3 * block_size..5 * block_size, 6 * block_size..7 * block_size],
                write_buf.as_mut(),
            )
            .await
            .unwrap();
        transaction.commit().await.unwrap();

        expected_bitmap.set(4, true);
        expected_bitmap.set(6, true);
        assert_eq!(
            get_modes(&object, 0..10 * block_size).await,
            vec![(0..10 * block_size, ExtentMode::OverwritePartial(expected_bitmap.clone()))]
        );

        let mut write_buf = object.allocate_buffer((6 * block_size) as usize).await;
        let data = (0..20).cycle().take(write_buf.len()).collect::<Vec<_>>();
        write_buf.copy_from_slice(&data);
        let mut transaction = object.new_transaction().await.unwrap();
        object
            .multi_overwrite(
                &mut transaction,
                AttributeId::DATA,
                &[
                    0..2 * block_size,
                    5 * block_size..6 * block_size,
                    7 * block_size..10 * block_size,
                ],
                write_buf.as_mut(),
            )
            .await
            .unwrap();
        transaction.commit().await.unwrap();

        assert_eq!(
            get_modes(&object, 0..10 * block_size).await,
            vec![(0..10 * block_size, ExtentMode::Overwrite)]
        );

        fs.close().await.expect("close failed");
    }

    #[fuchsia::test(threads = 10)]
    async fn test_check_unwritten_zero() {
        let device = DeviceHolder::new(FakeDevice::new(256 * 1024, TEST_DEVICE_BLOCK_SIZE));
        let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
        let object =
            create_object_with_key(fs.clone(), Some(Arc::new(new_insecure_crypt())), false).await;
        let block_size = fs.block_size();

        // Set up a file with eight blocks to look like this:
        // | None | COW | COW | None | Overwrite(unwritten) | Overwrite(written) | None |
        let file_size = block_size * 7;
        object.truncate(file_size).await.unwrap();
        assert!(object.check_unwritten_zero(0..file_size).await.unwrap());

        let mut buffer = object.allocate_buffer(block_size.get() as usize).await;
        buffer.fill(1);
        object
            .write_or_append(Some(block_size.get()), buffer.as_ref())
            .await
            .expect("write failed");
        object.write_or_append(Some(block_size * 2), buffer.as_ref()).await.expect("write failed");

        object.allocate((block_size * 4)..(block_size * 6)).await.expect("Allocate failed");
        let mut transaction = fs
            .root_store()
            .new_transaction(
                lock_keys![LockKey::object(object.store().store_object_id(), object.object_id(),)],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        object
            .multi_overwrite(
                &mut transaction,
                AttributeId::DATA,
                &vec![(block_size * 5)..(block_size * 6)],
                buffer.as_mut(),
            )
            .await
            .expect("Multi overwrite");
        transaction.commit().await.expect("Committing overwrite");

        // Anything touching the COW ranges should fail.
        assert!(!object.check_unwritten_zero(0..(block_size * 2)).await.unwrap());
        assert!(!object.check_unwritten_zero(block_size.get()..(block_size * 3)).await.unwrap());
        assert!(!object.check_unwritten_zero((block_size * 2)..(block_size * 4)).await.unwrap());

        // This should be fine, as the OverwritePartial should only touch the unwritten block.
        assert!(object.check_unwritten_zero((block_size * 3)..(block_size * 5)).await.unwrap());

        // These should touch the written overwrite block and fail.
        assert!(!object.check_unwritten_zero((block_size * 4)..(block_size * 6)).await.unwrap());
        assert!(!object.check_unwritten_zero((block_size * 5)..(block_size * 7)).await.unwrap());

        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_allocate_large_file() {
        let device = DeviceHolder::new(FakeDevice::new(8192, 4096));
        let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
        let object =
            create_object_with_key(fs.clone(), Some(Arc::new(new_insecure_crypt())), false).await;
        let block_size = fs.block_size().get();

        for i in (0..1600).step_by(2) {
            object.allocate(i * block_size..(i + 1) * block_size).await.expect("allocate failed");
        }
        object.allocate(0..1600 * block_size).await.expect("allocate failed");

        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_bounded_extent_queries_skip_layers() {
        let device = DeviceHolder::new(FakeDevice::new(8192, TEST_DEVICE_BLOCK_SIZE));
        let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
        let root_vol = root_volume(fs.clone()).await.expect("root_volume failed");
        let store = root_vol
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
        let block_size = fs.block_size().get();

        // Populate enough objects and flush so the base persistent layer has a bloom filter.
        for _ in 0..200 {
            let _ = create_object_in_store(&store, false).await;
        }
        store.flush().await.expect("flush failed");

        // Find an object whose first extent bucket does not trigger a Bloom filter false positive
        // in the flushed base layer.
        let object = loop {
            let candidate = create_object_in_store(&store, true).await;
            let key =
                ObjectKey::extent(candidate.object_id(), AttributeId::DATA, 0..block_size * 2);
            let layer_set = store.tree().layer_set();
            if layer_set
                .layers
                .iter()
                .any(|l| l.maybe_contains_key(&key) == MaybeContainsKey::False)
            {
                break candidate;
            }
        };
        let mut buf = object.allocate_buffer(block_size as usize).await;
        buf.fill(0xab);

        let skipped = || {
            store.tree().counters().layer_files_skipped.load(std::sync::atomic::Ordering::Relaxed)
        };

        // 1. write_or_append calls deallocate_old_extents (LimitedRange).
        let before = skipped();
        object.write_or_append(Some(0), buf.as_ref()).await.expect("write failed");
        assert!(skipped() > before);

        // 2. check_unwritten_zero (LimitedRange) and stopping at a deleted extent past range.end.
        object.write_or_append(Some(block_size * 2), buf.as_ref()).await.expect("write failed");
        // Insert an extent tombstone at block 1 (block_size..block_size * 2) while block 2 remains
        // allocated. Checking unwritten zero on block 0..block 1 must stop at block 1's tombstone
        // rather than advancing into block 2.
        let mut transaction = object.new_transaction().await.expect("new_transaction failed");
        transaction.add(
            store.store_object_id(),
            Mutation::merge_object(
                ObjectKey::extent(
                    object.object_id(),
                    AttributeId::DATA,
                    block_size..block_size * 2,
                ),
                ObjectValue::deleted_extent(),
            ),
        );
        transaction.commit().await.expect("commit failed");

        let before = skipped();
        assert!(!object.check_unwritten_zero(0..block_size).await.expect("check failed"));
        assert!(
            object.check_unwritten_zero(block_size..block_size * 2).await.expect("check failed")
        );
        assert!(skipped() >= before + 2);

        // 3. allocate and multi_overwrite (LimitedRange).
        let before = skipped();
        object.allocate(0..block_size * 2).await.expect("allocate failed");
        assert!(skipped() > before);

        let mut transaction = object.new_transaction().await.expect("new_transaction failed");
        let before = skipped();
        object
            .multi_overwrite(&mut transaction, AttributeId::DATA, &[0..block_size], buf.as_mut())
            .await
            .expect("multi_overwrite failed");
        transaction.commit().await.expect("commit failed");
        assert!(skipped() > before);

        // 4. unaligned grow (LimitedRange).
        object.truncate(block_size / 2).await.expect("truncate failed");
        let before = skipped();
        object.truncate(block_size * 2).await.expect("grow failed");
        assert!(skipped() > before);

        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_truncate_shrink_when_disk_full() {
        let device = DeviceHolder::new(FakeDevice::new(16384, TEST_DEVICE_BLOCK_SIZE));
        let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
        let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");
        let store = root_volume
            .new_volume("test", NewChildStoreOptions::default())
            .await
            .expect("new_volume failed");
        let root_dir =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open failed");

        let (victim, filler) = {
            let mut transaction = store
                .new_transaction(
                    lock_keys![LockKey::object(store.store_object_id(), root_dir.object_id())],
                    Options::default(),
                )
                .await
                .expect("new_txn");
            let v = root_dir.create_child_file(&mut transaction, "victim").await.expect("create");
            let f = root_dir.create_child_file(&mut transaction, "filler").await.expect("create");
            transaction.commit().await.expect("commit");
            (v, f)
        };
        {
            let mut buf = victim.allocate_buffer(1_048_576).await;
            buf.fill(0x55);
            victim.write_or_append(Some(0), buf.as_ref()).await.expect("write victim");
        }

        fs.journal().force_compact().await.expect("compact");

        let mut offset = 0;
        for chunk_size in [65536usize, 4096, 512] {
            let mut buf = filler.allocate_buffer(chunk_size).await;
            buf.fill(0xAA);
            while filler.write_or_append(Some(offset), buf.as_ref()).await.is_ok() {
                offset += chunk_size as u64;
            }
        }
        while let Ok(mut transaction) = store
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), root_dir.object_id())],
                Options::default(),
            )
            .await
        {
            root_dir
                .create_child_file(&mut transaction, &format!("pad_{offset}"))
                .await
                .expect("pad");
            transaction.commit().await.expect("commit pad");
            offset += 1;
        }

        let free_when_full = fs.allocator().get_disk_bytes() - fs.allocator().get_used_bytes().0;
        assert!(
            free_when_full < crate::object_store::transaction::TRANSACTION_METADATA_MAX_AMOUNT,
            "Remaining unallocated space ({free_when_full}) is less than \
             TRANSACTION_METADATA_MAX_AMOUNT"
        );

        let sys_object = {
            let root_store = fs.root_store();
            let mut transaction = root_store
                .new_transaction(
                    lock_keys![],
                    Options { reservation: ReservationOptions::Borrowed, ..Default::default() },
                )
                .await
                .expect("new_txn borrowed");
            let obj = ObjectStore::create_object(
                &root_store,
                &mut transaction,
                HandleOptions::default(),
                None,
            )
            .await
            .expect("create system store object");
            root_store.add_to_graveyard(&mut transaction, obj.object_id());
            transaction.commit().await.expect("commit system store object");
            obj
        };
        // Growing a system store object with `ReservationOptions::Borrowed` must not overwrite the
        // reservation to `ReservationOptions::New` and fail with `NoSpace` when the disk is full.
        sys_object
            .truncate_with_options(
                Options { reservation: ReservationOptions::Borrowed, ..Default::default() },
                4096,
            )
            .await
            .expect("Growing a system store object with Borrowed reservation should succeed");
        assert_eq!(sys_object.get_size(), 4096);

        // Shrinking `victim` via `DataObjectHandle::truncate(0)` must succeed even when the disk is
        // 100% full because shrinking borrows metadata space.
        victim.truncate(0).await.expect("DataObjectHandle::truncate(0) should succeed when full");
        assert_eq!(victim.get_size(), 0);
        let free_after_truncate =
            fs.allocator().get_disk_bytes() - fs.allocator().get_used_bytes().0;
        assert!(free_after_truncate >= free_when_full + 1_048_576);

        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_allocate_partial_commit_does_not_expand_size() {
        use crate::object_store::transaction::TRANSACTION_METADATA_MAX_AMOUNT;

        let device = DeviceHolder::new(FakeDevice::new(32768, TEST_DEVICE_BLOCK_SIZE));
        let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
        let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");
        let store = root_volume
            .new_volume("test", NewChildStoreOptions::default())
            .await
            .expect("new_volume failed");
        let root_dir =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open failed");

        let mut buf = store.device().allocate_buffer(4096).await;
        buf.as_mut_ptr_slice().fill(0xCC);

        let file = {
            let mut transaction = store
                .new_transaction(
                    lock_keys![LockKey::object(store.store_object_id(), root_dir.object_id())],
                    Options::default(),
                )
                .await
                .expect("new_txn");
            let file = root_dir.create_child_file(&mut transaction, "alloc_c").await.expect("file");
            transaction.commit().await.expect("commit");
            file
        };
        for i in 0..260u64 {
            file.write_or_append(Some(i * 8192), buf.as_ref()).await.expect("write extent");
        }

        // `DataObjectHandle::allocate` updates file size incrementally per batch rather than
        // committing `new_size` in Batch 0 before later batches allocate beyond `old_size`.
        let old_size = file.get_size();
        let new_size = old_size + 4096;
        let held = fs
            .allocator()
            .reserve_with(None, |limit| limit.saturating_sub(TRANSACTION_METADATA_MAX_AMOUNT));
        let err = file
            .allocate(0..new_size)
            .await
            .expect_err("file.allocate should fail with NoSpace on Batch 1");
        assert!(FxfsError::NoSpace.matches(&err), "Expected NoSpace, got: {err:?}");
        assert_eq!(
            file.get_size(),
            old_size,
            "file.allocate should not commit new_size before the batch that \
             allocates past old_size"
        );
        drop(held);

        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_enable_verity_drop_safety() {
        use crate::hooks::Hooks;

        let fs;
        let (mut hooks, fs_hooks) = Hooks::new();
        let device = DeviceHolder::new(FakeDevice::new(32768, TEST_DEVICE_BLOCK_SIZE));
        fs =
            FxFilesystemBuilder::new().hooks(fs_hooks).format(device).await.expect("format failed");
        let root_store = fs.root_store();
        let handle = {
            let mut transaction =
                root_store.new_transaction(lock_keys![], Options::default()).await.expect("txn");
            let handle = ObjectStore::create_object(
                &root_store,
                &mut transaction,
                HandleOptions::default(),
                None,
            )
            .await
            .expect("create_object failed");
            transaction.commit().await.expect("commit failed");
            handle
        };

        // Allocate one block so `overwrite_ranges` is non-empty, then sparse-truncate to 33 MiB so
        // that a SHA-512 Merkle tree exceeds `WRITE_ATTR_BATCH_SIZE` (512 KiB) and spans two
        // commits: Commit 1 in `write_new_attr` Batch 0, and Commit 2 in `enable_verity`'s final
        // `commit`.
        handle.allocate(0..4096).await.expect("allocate failed");
        handle.truncate(33 * 1024 * 1024).await.expect("truncate failed");
        assert!(!handle.overwrite_ranges_is_empty());

        let verity_options = || fio::VerificationOptions {
            hash_algorithm: Some(fio::HashAlgorithm::Sha512),
            salt: Some(vec![]),
            ..Default::default()
        };

        // 1. Cancelled before Commit 1 (`write_new_attr` Batch 0) commits: `state_guard` resets
        //    `VerityStarted` to `Standard`, and no tombstone is queued.
        {
            let commit_guard = fs.lock_commits().await;
            {
                let mut fut = std::pin::pin!(handle.enable_verity(verity_options()));
                assert!(futures::poll!(fut.as_mut()).is_pending());
            }
            drop(commit_guard);
            assert!(!handle.is_verified_file());
            assert!(!handle.overwrite_ranges_is_empty());
            fs.graveyard().flush().await;
            assert!(handle.read_attr(AttributeId::FSVERITY_MERKLE).await.unwrap().is_none());
            assert_eq!(root_store.graveyard_count(), 0);
        }

        // 2. Cancelled after `write_new_attr` commits Batch 0 and returns (while the transaction's
        //    abort callback is armed and state is `VerityPending`), before Commit 2 commits:
        //    dropping the transaction queues a tombstone and `state_guard` resets `VerityPending`
        //    to `Standard`.
        {
            {
                let _guard = crate::testing::block_nth_commit(&mut hooks, &fs, 2);
                let mut fut = std::pin::pin!(handle.enable_verity(verity_options()));
                assert!(futures::poll!(fut.as_mut()).is_pending());
            }
            assert!(!handle.is_verified_file());
            assert!(!handle.overwrite_ranges_is_empty());
            assert!(handle.read_attr(AttributeId::FSVERITY_MERKLE).await.unwrap().is_some());
            fs.graveyard().flush().await;
            assert!(handle.read_attr(AttributeId::FSVERITY_MERKLE).await.unwrap().is_none());
            assert_eq!(root_store.graveyard_count(), 0);
        }

        // 3. `enable_verity` runs to completion: the final `commit` drops `CommittedTransaction`
        //    without running `on_abort` and `state_guard` is defused, so the file remains verified
        //    and the Merkle tree is not tombstoned.
        handle.enable_verity(verity_options()).await.expect("enable_verity failed");
        assert!(handle.is_verified_file());
        fs.graveyard().flush().await;
        let merkle_attr = handle
            .read_attr(AttributeId::FSVERITY_MERKLE)
            .await
            .unwrap()
            .expect("merkle attr missing");
        assert!(merkle_attr.len() > WRITE_ATTR_BATCH_SIZE);
        assert!(merkle_attr.len() <= 2 * WRITE_ATTR_BATCH_SIZE);
        assert_eq!(root_store.graveyard_count(), 0);

        drop(hooks);
        fsck(fs.clone()).await.expect("fsck failed");
        fs.close().await.expect("close failed");
    }

    async fn trim_test_setup(
        hooks: Option<Arc<crate::hooks::HooksHandle>>,
    ) -> (OpenFxFilesystem, Arc<ObjectStore>, DataObjectHandle<ObjectStore>) {
        let device = DeviceHolder::new(FakeDevice::new(32768, TEST_DEVICE_BLOCK_SIZE));
        let mut builder = FxFilesystemBuilder::new();
        if let Some(hooks) = hooks {
            builder = builder.hooks(hooks);
        }
        let fs = builder.format(device).await.expect("format failed");
        let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");
        let store = root_volume
            .new_volume("test", NewChildStoreOptions::default())
            .await
            .expect("new_volume failed");
        let root_dir =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open failed");
        let file = {
            let mut transaction = store
                .new_transaction(
                    lock_keys![LockKey::object(store.store_object_id(), root_dir.object_id())],
                    Options::default(),
                )
                .await
                .expect("new_txn");
            let file = root_dir.create_child_file(&mut transaction, "trim_test").await.expect("f");
            transaction.commit().await.expect("commit");
            file
        };
        (fs, store, file)
    }

    async fn trim_test_setup_with_hooks<'a>()
    -> (OpenFxFilesystem, Arc<ObjectStore>, DataObjectHandle<ObjectStore>, crate::hooks::Hooks<'a>)
    {
        let (hooks, fs_hooks) = crate::hooks::Hooks::new();
        let (fs, store, file) = trim_test_setup(Some(fs_hooks)).await;
        (fs, store, file, hooks)
    }

    async fn drop_at_nth_commit<'a, F: std::future::Future>(
        hooks: &mut crate::hooks::Hooks<'a>,
        fs: &'a OpenFxFilesystem,
        n: usize,
        fut: F,
    ) {
        let _guard = crate::testing::block_nth_commit(hooks, fs, n);
        let mut fut = std::pin::pin!(fut);
        assert!(futures::poll!(fut.as_mut()).is_pending());
    }

    async fn populate_sparse_extents(file: &DataObjectHandle<ObjectStore>, indices: Range<u64>) {
        const BATCH: usize = 50;
        let all_ranges: Vec<Range<u64>> = indices.map(|i| (i * 8192)..(i * 8192 + 4096)).collect();
        let mut buf = file.allocate_buffer(BATCH * 4096).await;
        buf.as_mut_ptr_slice().fill(0xAA);
        let mut max_end = file.get_size();
        for chunk in all_ranges.chunks(BATCH) {
            let mut transaction = file.new_transaction().await.expect("new_txn");
            file.multi_write(
                &mut transaction,
                file.attribute_id(),
                chunk,
                buf.subslice_mut(0..chunk.len() * 4096),
            )
            .await
            .expect("multi_write");
            let chunk_end = chunk.last().unwrap().end;
            if chunk_end > max_end {
                max_end = chunk_end;
                file.txn_update_size(&mut transaction, max_end).await.expect("txn_update_size");
            }
            transaction.commit().await.expect("commit");
        }
    }

    async fn has_overwrite_extents_flag(store: &ObjectStore, object_id: u64) -> bool {
        let item = store
            .tree()
            .find(&ObjectKey::attribute(object_id, AttributeId::DATA, AttributeKey::Attribute))
            .await
            .expect("find attribute")
            .expect("attribute missing");
        match item.value {
            ObjectValue::Attribute { has_overwrite_extents, .. } => has_overwrite_extents,
            other => panic!("expected ObjectValue::Attribute, got {other:?}"),
        }
    }

    #[fuchsia::test]
    async fn test_truncate_dropped_before_commit_preserves_overwrite_ranges() {
        let (fs, store, file) = trim_test_setup(None).await;
        file.allocate(0..8192).await.expect("allocate");
        populate_sparse_extents(&file, 1..220).await;
        assert!(!file.overwrite_ranges_is_empty());
        assert!(has_overwrite_extents_flag(&store, file.object_id()).await);

        {
            let commit_guard = fs.lock_commits().await;
            {
                let mut trunc_fut = std::pin::pin!(file.truncate(0));
                assert!(futures::poll!(trunc_fut.as_mut()).is_pending());
            }
            drop(commit_guard);
        }
        assert!(!file.overwrite_ranges_is_empty());
        assert!(has_overwrite_extents_flag(&store, file.object_id()).await);
        assert_eq!(file.get_size(), 219 * 8192 + 4096);
        assert_eq!(store.graveyard_count(), 0);

        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_truncate_overwrite_extents_clears_flag_when_last_trimmed() {
        let (fs, store, file, mut hooks) = trim_test_setup_with_hooks().await;

        // 1. Overwrite extents spanning multiple trim batches: `has_overwrite_extents` must stay
        //    true while untrimmed overwrite extents remain on disk, and clear once the final batch
        //    deletes the last overwrite extent.
        for i in 0..225u64 {
            file.allocate((i * 8192)..(i * 8192 + 4096)).await.expect("allocate");
        }
        assert!(!file.overwrite_ranges_is_empty());
        assert!(has_overwrite_extents_flag(&store, file.object_id()).await);

        let truncate_guard = fs.truncate_guard(store.store_object_id(), file.object_id()).await;
        drop_at_nth_commit(&mut hooks, &fs, 2, file.truncate(0)).await;
        assert!(file.overwrite_ranges_is_empty());
        assert_eq!(file.get_size(), 0);
        assert!(file.get_properties().await.unwrap().allocated_size > 0);
        assert_eq!(store.graveyard_count(), 1);
        assert!(has_overwrite_extents_flag(&store, file.object_id()).await);
        fsck_volume(&fs, store.store_object_id(), None).await.expect("fsck before trim");

        // Reopening before trimming finishes must not load untrimmed overwrite extents beyond
        // `align_up(size)`.
        let reopened = ObjectStore::open_object(&store, file.object_id(), HandleOptions::default())
            .await
            .expect("open_object");
        assert!(reopened.overwrite_ranges_is_empty());
        drop(reopened);

        store.trim(file.object_id(), &truncate_guard).await.expect("trim");
        assert_eq!(file.get_properties().await.unwrap().allocated_size, 0);
        assert_eq!(store.graveyard_count(), 0);
        assert!(!has_overwrite_extents_flag(&store, file.object_id()).await);
        fsck_volume(&fs, store.store_object_id(), None).await.expect("fsck after trim");

        // 2. Single overwrite extent deleted in Batch 0 while CoW extents remain untrimmed:
        //    `has_overwrite_extents` must be cleared immediately in Batch 0.
        file.allocate(0..8192).await.expect("allocate");
        populate_sparse_extents(&file, 1..220).await;
        assert!(!file.overwrite_ranges_is_empty());
        assert!(has_overwrite_extents_flag(&store, file.object_id()).await);

        drop_at_nth_commit(&mut hooks, &fs, 2, file.truncate(0)).await;
        assert!(file.overwrite_ranges_is_empty());
        assert_eq!(file.get_size(), 0);
        assert!(file.get_properties().await.unwrap().allocated_size > 0);
        assert_eq!(store.graveyard_count(), 1);
        assert!(!has_overwrite_extents_flag(&store, file.object_id()).await);
        fsck_volume(&fs, store.store_object_id(), None).await.expect("fsck before cow trim");

        store.trim(file.object_id(), &truncate_guard).await.expect("trim cow");
        assert_eq!(file.get_properties().await.unwrap().allocated_size, 0);
        assert_eq!(store.graveyard_count(), 0);
        assert!(!has_overwrite_extents_flag(&store, file.object_id()).await);
        fsck_volume(&fs, store.store_object_id(), None).await.expect("fsck after cow trim");

        // 3. CoW extents preceding a trailing overwrite extent: Batch 0 trims only CoW extents and
        //    must keep `has_overwrite_extents` true until `store.trim` deletes the trailing
        //    overwrite extent.
        populate_sparse_extents(&file, 0..220).await;
        file.allocate((220 * 8192)..(220 * 8192 + 4096))
            .await
            .expect("allocate trailing overwrite");
        assert!(!file.overwrite_ranges_is_empty());
        assert!(has_overwrite_extents_flag(&store, file.object_id()).await);

        drop_at_nth_commit(&mut hooks, &fs, 2, file.truncate(0)).await;
        assert!(file.overwrite_ranges_is_empty());
        assert_eq!(file.get_size(), 0);
        assert!(file.get_properties().await.unwrap().allocated_size > 0);
        assert_eq!(store.graveyard_count(), 1);
        assert!(has_overwrite_extents_flag(&store, file.object_id()).await);
        fsck_volume(&fs, store.store_object_id(), None)
            .await
            .expect("fsck before trailing overwrite trim");

        store.trim(file.object_id(), &truncate_guard).await.expect("trim trailing overwrite");
        drop(truncate_guard);
        fs.graveyard().flush().await;
        assert_eq!(file.get_properties().await.unwrap().allocated_size, 0);
        assert_eq!(store.graveyard_count(), 0);
        assert!(!has_overwrite_extents_flag(&store, file.object_id()).await);
        fsck_volume(&fs, store.store_object_id(), None)
            .await
            .expect("fsck after trailing overwrite trim");

        drop(hooks);
        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_grow_after_interrupted_truncate_clears_overwrite_flag() {
        let (fs, store, file, mut hooks) = trim_test_setup_with_hooks().await;

        // Allocate >2x `TRANSACTION_MUTATION_THRESHOLD` extents so both `truncate(0)` Batch 0 and
        // `grow`'s `trim_some` loop span multiple transactions.
        let last_offset = 424 * 8192;
        for i in 0..425u64 {
            file.allocate((i * 8192)..(i * 8192 + 4096)).await.expect("allocate");
        }
        {
            let mut buf = file.allocate_buffer(4096).await;
            buf.as_mut_ptr_slice().fill(0x55);
            let mut transaction = file.new_transaction().await.expect("new_txn");
            file.multi_overwrite(
                &mut transaction,
                AttributeId::DATA,
                &[last_offset..last_offset + 4096],
                buf.as_mut(),
            )
            .await
            .expect("multi_overwrite");
            transaction.commit().await.expect("commit");
        }
        assert!(!file.overwrite_ranges_is_empty());
        assert!(has_overwrite_extents_flag(&store, file.object_id()).await);

        let truncate_guard = fs.truncate_guard(store.store_object_id(), file.object_id()).await;
        drop_at_nth_commit(&mut hooks, &fs, 2, file.truncate(0)).await;
        assert!(file.overwrite_ranges_is_empty());
        assert_eq!(file.get_size(), 0);
        assert!(file.get_properties().await.unwrap().allocated_size > 0);
        assert_eq!(store.graveyard_count(), 1);
        assert!(has_overwrite_extents_flag(&store, file.object_id()).await);

        // Growing past the untrimmed overwrite extents invokes `DataObjectHandle::grow`, which
        // loops `trim_some(..., TrimMode::FromOffset(0))` across multiple batches before updating
        // size. The final trim batch must clear `has_overwrite_extents` and `txn_update_size`
        // must preserve that cleared flag.
        let grown_size = last_offset + 4096;
        file.truncate(grown_size).await.expect("grow after interrupted truncate");
        assert_eq!(file.get_size(), grown_size);
        assert_eq!(file.get_properties().await.unwrap().allocated_size, 0);
        assert!(file.overwrite_ranges_is_empty());
        assert!(!has_overwrite_extents_flag(&store, file.object_id()).await);

        let mut read_buf = file.allocate_buffer(4096).await;
        read_buf.as_mut_ptr_slice().fill(0xFF);
        assert_eq!(file.read_aligned(last_offset, read_buf.as_mut()).await.expect("read"), 4096);
        assert_eq!(read_buf.to_vec(), vec![0u8; 4096]);
        fsck_volume(&fs, store.store_object_id(), None).await.expect("fsck after grow");

        drop(truncate_guard);
        drop(hooks);
        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_truncate_partial_overwrite_extents_flag_transitions() {
        let (fs, store, file, mut hooks) = trim_test_setup_with_hooks().await;

        // 1. Single `OverwritePartial` extent straddling the cutoff keeps `has_overwrite_extents`
        //    true. Run before fragmenting the allocator so `allocate(0..8192)` produces one extent.
        file.allocate(0..8192).await.expect("allocate straddling");
        let extents = file.device_extents().await.expect("device_extents");
        assert_eq!(extents.len(), 1);
        assert_eq!(extents[0].logical_offset, 0);
        assert_eq!(extents[0].length(), 8192);
        file.truncate(4096).await.expect("truncate straddling");
        assert_eq!(file.get_properties().await.unwrap().allocated_size, 4096);
        assert_eq!(
            file.with_overwrite_ranges(|r| r.unwrap().overlap(0..8192).collect::<Vec<_>>()),
            vec![super::RangeType::Overwrite(0..4096), super::RangeType::Cow(4096..8192)]
        );
        assert!(has_overwrite_extents_flag(&store, file.object_id()).await);
        fsck_volume(&fs, store.store_object_id(), None).await.expect("fsck after straddling");

        // 2. Single fully-written `ExtentMode::Overwrite` extent straddling an unaligned cutoff
        //    keeps `has_overwrite_extents` true and clears it on full truncate.
        file.truncate(0).await.expect("truncate before written overwrite");
        assert!(!has_overwrite_extents_flag(&store, file.object_id()).await);
        file.allocate(0..8192).await.expect("allocate written overwrite");
        {
            let mut buf = file.allocate_buffer(8192).await;
            buf.as_mut_ptr_slice().fill(0x55);
            let mut transaction = file.new_transaction().await.expect("new_txn");
            file.multi_overwrite(&mut transaction, AttributeId::DATA, &[0..8192], buf.as_mut())
                .await
                .expect("multi_overwrite");
            transaction.commit().await.expect("commit");
        }
        assert_eq!(get_modes(&file, 0..8192).await, vec![(0..8192, ExtentMode::Overwrite)]);
        let extents = file.device_extents().await.expect("device_extents");
        assert_eq!(extents.len(), 1);
        assert_eq!(extents[0].length(), 8192);

        file.truncate(100).await.expect("truncate written overwrite unaligned");
        assert_eq!(file.get_properties().await.unwrap().allocated_size, 4096);
        assert_eq!(
            file.with_overwrite_ranges(|r| r.unwrap().overlap(0..8192).collect::<Vec<_>>()),
            vec![super::RangeType::Overwrite(0..4096), super::RangeType::Cow(4096..8192)]
        );
        assert!(has_overwrite_extents_flag(&store, file.object_id()).await);
        fsck_volume(&fs, store.store_object_id(), None)
            .await
            .expect("fsck after written overwrite straddling");

        let reopened = ObjectStore::open_object(&store, file.object_id(), HandleOptions::default())
            .await
            .expect("open_object");
        let ranges: Vec<_> =
            reopened.with_overwrite_ranges(|r| r.unwrap().overlap(0..8192).collect());
        assert_eq!(
            ranges,
            vec![super::RangeType::Overwrite(0..4096), super::RangeType::Cow(4096..8192)]
        );
        drop(reopened);

        file.truncate(0).await.expect("truncate written overwrite to 0");
        assert!(file.overwrite_ranges_is_empty());
        assert!(!has_overwrite_extents_flag(&store, file.object_id()).await);
        fsck_volume(&fs, store.store_object_id(), None)
            .await
            .expect("fsck after clearing written overwrite");

        // 3. Trimming the only overwrite extent above a CoW prefix clears `has_overwrite_extents`.
        let buf = file.allocate_buffer(4096).await;
        file.write_or_append(Some(0), buf.as_ref()).await.expect("write cow prefix");
        file.allocate(4096..8192).await.expect("allocate above cow");
        assert!(has_overwrite_extents_flag(&store, file.object_id()).await);
        file.truncate(4096).await.expect("truncate back to cow");
        assert!(file.overwrite_ranges_is_empty());
        assert!(!has_overwrite_extents_flag(&store, file.object_id()).await);
        fsck_volume(&fs, store.store_object_id(), None)
            .await
            .expect("fsck after trimming overwrite above cow");

        // 4. Partial truncate to an unaligned size with overwrite extents both below and spanning
        //    multiple trim batches above the cutoff: `has_overwrite_extents` remains true
        //    throughout, and `open_object` clamps loaded overwrite ranges to `align_up(size)`.
        file.truncate(0).await.expect("truncate before multi-batch partial");
        for i in 0..226u64 {
            file.allocate((i * 8192)..(i * 8192 + 4096)).await.expect("allocate");
        }

        let truncate_guard = fs.truncate_guard(store.store_object_id(), file.object_id()).await;
        drop_at_nth_commit(&mut hooks, &fs, 2, file.truncate(100)).await;
        assert_eq!(file.get_size(), 100);
        assert!(file.get_properties().await.unwrap().allocated_size > 4096);
        assert_eq!(
            file.with_overwrite_ranges(|r| r.unwrap().overlap(0..226 * 8192).collect::<Vec<_>>()),
            vec![super::RangeType::Overwrite(0..4096), super::RangeType::Cow(4096..226 * 8192)]
        );
        assert!(has_overwrite_extents_flag(&store, file.object_id()).await);
        fsck_volume(&fs, store.store_object_id(), None).await.expect("fsck before trim");

        let reopened = ObjectStore::open_object(&store, file.object_id(), HandleOptions::default())
            .await
            .expect("open_object");
        let ranges: Vec<_> =
            reopened.with_overwrite_ranges(|r| r.unwrap().overlap(0..226 * 8192).collect());
        assert_eq!(
            ranges,
            vec![super::RangeType::Overwrite(0..4096), super::RangeType::Cow(4096..226 * 8192)]
        );
        drop(reopened);

        store.trim(file.object_id(), &truncate_guard).await.expect("trim");
        drop(truncate_guard);
        fs.graveyard().flush().await;
        assert_eq!(file.get_properties().await.unwrap().allocated_size, 4096);
        assert_eq!(store.graveyard_count(), 0);
        assert!(has_overwrite_extents_flag(&store, file.object_id()).await);
        fsck_volume(&fs, store.store_object_id(), None).await.expect("fsck after trim");

        drop(hooks);
        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_tombstone_overwrite_extents_clears_flag_for_fsck() {
        async fn create_file(
            store: &Arc<ObjectStore>,
            root_dir: &Directory<ObjectStore>,
            name: &str,
        ) -> DataObjectHandle<ObjectStore> {
            let mut transaction = store
                .new_transaction(
                    lock_keys![LockKey::object(store.store_object_id(), root_dir.object_id())],
                    Options::default(),
                )
                .await
                .expect("new_txn");
            let file = root_dir.create_child_file(&mut transaction, name).await.expect("create");
            transaction.commit().await.expect("commit");
            file
        }

        async fn verify_purge_and_tombstone(
            fs: &OpenFxFilesystem,
            store: &Arc<ObjectStore>,
            root_dir: &Directory<ObjectStore>,
            name: &str,
            oid: u64,
            expected_flag_after_purge: bool,
        ) {
            assert!(has_overwrite_extents_flag(store, oid).await);
            {
                let mut transaction = store
                    .new_transaction(
                        lock_keys![
                            LockKey::object(store.store_object_id(), root_dir.object_id()),
                            LockKey::object(store.store_object_id(), oid),
                        ],
                        Options::default(),
                    )
                    .await
                    .expect("new_txn");
                assert_matches!(
                    replace_child_with_purge(&mut transaction, None, (root_dir, name), true)
                        .await
                        .expect("replace_child_with_purge"),
                    ReplacedChild::Object(id) if id == oid
                );
                transaction.commit().await.expect("commit");
            }
            assert!(
                store
                    .tree()
                    .find(&ObjectKey::graveyard_entry(store.graveyard_directory_object_id(), oid))
                    .await
                    .expect("find graveyard entry")
                    .is_some()
            );
            assert_eq!(has_overwrite_extents_flag(store, oid).await, expected_flag_after_purge);
            fsck_volume(fs, store.store_object_id(), None)
                .await
                .expect("fsck before graveyard purge");

            store.tombstone_object(oid, Options::default(), None).await.expect("tombstone");
            assert!(
                store.tree().find(&ObjectKey::object(oid)).await.expect("find object").is_none()
            );
            assert!(
                store
                    .tree()
                    .find(&ObjectKey::graveyard_entry(store.graveyard_directory_object_id(), oid))
                    .await
                    .expect("find graveyard entry")
                    .is_none()
            );
            fsck_volume(fs, store.store_object_id(), None)
                .await
                .expect("fsck after graveyard purge");
        }

        let (fs, store, _unused_file) = trim_test_setup(None).await;
        let root_dir =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open root");

        // 1. File with 1 overwrite extent and an out-of-line extended attribute: unlinking with
        //    `replace_child_with_purge(..., true)` deletes the DATA overwrite extent in Batch 0,
        //    stops at the xattr attribute (`Done(Some(xattr_attr))`), and falls back to the
        //    graveyard. `has_overwrite_extents` must be cleared so fsck succeeds before the
        //    graveyard purge runs.
        let file1 = create_file(&store, &root_dir, "xattr_file").await;
        file1.allocate(0..4096).await.expect("allocate");
        file1
            .handle
            .set_extended_attribute(
                b"big_xattr".to_vec(),
                vec![0xAB; MAX_INLINE_XATTR_SIZE + 1],
                SetExtendedAttributeMode::Set,
            )
            .await
            .expect("set_extended_attribute");
        let oid1 = file1.object_id();
        drop(file1);
        verify_purge_and_tombstone(&fs, &store, &root_dir, "xattr_file", oid1, false).await;

        // 2. File with 1 overwrite extent followed by >200 sparse CoW extents: unlinking with
        //    `replace_child_with_purge(..., true)` deletes the overwrite extent in Batch 0, hits
        //    the mutation threshold (`Incomplete`), and falls back to the graveyard.
        //    `has_overwrite_extents` must be cleared in Batch 0 so fsck succeeds before graveyard
        //    purge runs.
        let file2 = create_file(&store, &root_dir, "multi_batch_file").await;
        file2.allocate(0..4096).await.expect("allocate");
        populate_sparse_extents(&file2, 1..221).await;
        let oid2 = file2.object_id();
        drop(file2);
        verify_purge_and_tombstone(&fs, &store, &root_dir, "multi_batch_file", oid2, false).await;

        // 3. File with >225 overwrite extents: Batch 0 deletes a prefix of overwrite extents, hits
        //    the mutation threshold (`Incomplete`), and falls back to the graveyard with overwrite
        //    extents still remaining. `has_overwrite_extents` must stay true until
        //    `tombstone_object` finishes purging the remaining extents.
        let file3 = create_file(&store, &root_dir, "remaining_overwrite_file").await;
        for i in 0..230u64 {
            file3.allocate((i * 8192)..(i * 8192 + 4096)).await.expect("allocate");
        }
        let oid3 = file3.object_id();
        drop(file3);
        verify_purge_and_tombstone(&fs, &store, &root_dir, "remaining_overwrite_file", oid3, true)
            .await;

        // 4. File with >200 sparse CoW extents preceding a trailing overwrite extent: Batch 0 trims
        //    only CoW extents, hits `Incomplete`, and falls back to the graveyard with
        //    `has_overwrite_extents` still true until `tombstone_object` deletes the trailing
        //    overwrite extent.
        let file4 = create_file(&store, &root_dir, "trailing_overwrite_file").await;
        populate_sparse_extents(&file4, 0..220).await;
        file4.allocate((220 * 8192)..(220 * 8192 + 4096)).await.expect("allocate trailing");
        let oid4 = file4.object_id();
        drop(file4);
        verify_purge_and_tombstone(&fs, &store, &root_dir, "trailing_overwrite_file", oid4, true)
            .await;

        fs.close().await.expect("close failed");
    }

    // Populates `attr_id` with enough extents to require multiple trim batches when overwritten
    // with a small value.
    async fn populate_large_attr(
        file: &DataObjectHandle<ObjectStore>,
        attr_id: AttributeId,
        fill: u8,
    ) {
        const BATCH: usize = 50;
        let store = file.store();
        file.write_attr(attr_id, &[fill; 100]).await.expect("initial write_attr");
        let all_ranges: Vec<Range<u64>> =
            (1..=220u64).map(|i| (i * 8192)..(i * 8192 + 4096)).collect();
        let mut buf = store.device().allocate_buffer(BATCH * 4096).await;
        buf.as_mut_ptr_slice().fill(fill);
        for (idx, chunk) in all_ranges.chunks(BATCH).enumerate() {
            let mut transaction = file.handle.new_transaction(attr_id).await.expect("new_txn");
            file.handle
                .multi_write(
                    &mut transaction,
                    attr_id,
                    Some(crate::object_store::VOLUME_DATA_KEY_ID),
                    chunk,
                    buf.subslice_mut(0..chunk.len() * 4096),
                )
                .await
                .expect("multi_write");
            if (idx + 1) * BATCH >= all_ranges.len() {
                transaction.add(
                    store.store_object_id(),
                    Mutation::replace_or_insert_object(
                        ObjectKey::attribute(file.object_id(), attr_id, AttributeKey::Attribute),
                        ObjectValue::attribute(221 * 8192, false),
                    ),
                );
            }
            transaction.commit().await.expect("commit attr extent");
        }
    }

    #[fuchsia::test]
    async fn test_truncate_multi_batch_trim_clears_graveyard() {
        let (fs, store, file) = trim_test_setup(None).await;

        // 420 extents spans 3 trim batches (Batch 0 + Batch 1 in `commit_and_trim`'s loop + final
        // Batch 2) and must clear the graveyard entry inline without needing the reaper.
        populate_sparse_extents(&file, 0..420).await;
        assert_eq!(store.graveyard_entry(file.object_id()).await.unwrap(), None);

        let truncate_guard = fs.truncate_guard(store.store_object_id(), file.object_id()).await;
        file.truncate(0).await.expect("truncate(0)");
        assert_eq!(file.get_size(), 0);
        assert_eq!(file.get_properties().await.unwrap().allocated_size, 0);
        assert_eq!(store.graveyard_entry(file.object_id()).await.unwrap(), None);
        assert_eq!(store.graveyard_count(), 0);
        fsck_volume(&fs, store.store_object_id(), None).await.expect("fsck after truncate");

        // Multi-batch `write_attr` must also clear the graveyard entry inline.
        let attr_id = AttributeId(10);
        populate_large_attr(&file, attr_id, 0xAA).await;
        file.write_attr(attr_id, &[0xBBu8; 100]).await.expect("write_attr");
        assert_eq!(file.read_attr(attr_id).await.unwrap().unwrap().as_ref(), &[0xBBu8; 100]);
        assert_eq!(file.get_properties().await.unwrap().allocated_size, 4096);
        assert_eq!(store.graveyard_entry(file.object_id()).await.unwrap(), None);
        assert_eq!(store.graveyard_count(), 0);
        drop(truncate_guard);
        fsck_volume(&fs, store.store_object_id(), None).await.expect("fsck after write_attr");

        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_truncate_dropped_after_shrink_queues_graveyard_trim() {
        let (fs, store, file, mut hooks) = trim_test_setup_with_hooks().await;

        // 1. Dropped right after Batch 0 commits (before Batch 1).
        populate_sparse_extents(&file, 0..220).await;

        let truncate_guard = fs.truncate_guard(store.store_object_id(), file.object_id()).await;
        drop_at_nth_commit(&mut hooks, &fs, 2, file.truncate(0)).await;
        assert_eq!(file.get_size(), 0);
        assert!(file.get_properties().await.unwrap().allocated_size > 0);
        assert_eq!(store.graveyard_entry(file.object_id()).await.unwrap(), Some(ObjectValue::Trim));
        assert_eq!(store.graveyard_count(), 1);
        drop(truncate_guard);

        fs.graveyard().flush().await;
        assert_eq!(file.get_properties().await.unwrap().allocated_size, 0);
        assert_eq!(store.graveyard_entry(file.object_id()).await.unwrap(), None);
        assert_eq!(store.graveyard_count(), 0);
        fsck_volume(&fs, store.store_object_id(), None).await.expect("fsck after commit-2 drop");

        // 2. Dropped after Batch 0 and Batch 1 commit (before Batch 2), proving `on_abort`
        //    propagates across chained `continue_transaction` calls in `commit_and_trim`'s loop.
        populate_sparse_extents(&file, 0..420).await;

        let truncate_guard = fs.truncate_guard(store.store_object_id(), file.object_id()).await;
        drop_at_nth_commit(&mut hooks, &fs, 3, file.truncate(0)).await;
        assert_eq!(file.get_size(), 0);
        assert!(file.get_properties().await.unwrap().allocated_size > 0);
        assert_eq!(store.graveyard_entry(file.object_id()).await.unwrap(), Some(ObjectValue::Trim));
        assert_eq!(store.graveyard_count(), 1);
        drop(truncate_guard);

        fs.graveyard().flush().await;
        assert_eq!(file.get_properties().await.unwrap().allocated_size, 0);
        assert_eq!(store.graveyard_entry(file.object_id()).await.unwrap(), None);
        assert_eq!(store.graveyard_count(), 0);
        fsck_volume(&fs, store.store_object_id(), None).await.expect("fsck after commit-3 drop");

        drop(hooks);
        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_write_attr_trim_preserves_graveyard_entry_for_other_untrimmed_attr() {
        let (fs, store, file, mut hooks) = trim_test_setup_with_hooks().await;

        populate_sparse_extents(&file, 0..220).await;
        let attr_id = AttributeId(10);
        populate_large_attr(&file, attr_id, 0xAA).await;

        // Pause the graveyard reaper so `DATA` stays partially untrimmed with `ObjectValue::Trim`.
        let truncate_guard = fs.truncate_guard(store.store_object_id(), file.object_id()).await;
        drop_at_nth_commit(&mut hooks, &fs, 2, file.truncate(0)).await;
        assert_eq!(store.graveyard_entry(file.object_id()).await.unwrap(), Some(ObjectValue::Trim));
        let allocated_before_write_attr = file.get_properties().await.unwrap().allocated_size;
        assert!(allocated_before_write_attr > 221 * 4096);

        // Shrinking and completing the trim of a different attribute must not remove the shared
        // `ObjectValue::Trim` graveyard entry while `DATA` still has extents past its size.
        file.write_attr(attr_id, &[0xBBu8; 100]).await.expect("write_attr");
        assert_eq!(store.graveyard_entry(file.object_id()).await.unwrap(), Some(ObjectValue::Trim));
        assert!(file.get_properties().await.unwrap().allocated_size > 4096);
        fsck_volume(&fs, store.store_object_id(), None).await.expect("fsck before flush");
        drop(truncate_guard);

        fs.graveyard().flush().await;
        assert_eq!(file.read_attr(attr_id).await.unwrap().unwrap().as_ref(), &[0xBBu8; 100]);
        assert_eq!(file.get_properties().await.unwrap().allocated_size, 4096);
        assert_eq!(store.graveyard_entry(file.object_id()).await.unwrap(), None);
        fsck_volume(&fs, store.store_object_id(), None).await.expect("fsck after flush");

        drop(hooks);
        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_write_attr_dropped_before_commit_preserves_attr() {
        let (fs, store, file) = trim_test_setup(None).await;
        let attr_id = AttributeId(10);
        populate_large_attr(&file, attr_id, 0xAA).await;

        {
            let commit_guard = fs.lock_commits().await;
            {
                let mut write_fut = std::pin::pin!(file.write_attr(attr_id, &[0xBBu8; 100]));
                assert!(futures::poll!(write_fut.as_mut()).is_pending());
            }
            drop(commit_guard);
        }
        fs.graveyard().flush().await;
        assert_eq!(store.graveyard_entry(file.object_id()).await.unwrap(), None);
        assert_eq!(store.graveyard_count(), 0);
        assert_eq!(file.get_properties().await.unwrap().allocated_size, 221 * 4096);
        let data = file.read_attr(attr_id).await.unwrap().unwrap();
        assert_eq!(data.len(), 221 * 8192);
        assert_eq!(&data[..100], &[0xAAu8; 100]);
        fsck_volume(&fs, store.store_object_id(), None).await.expect("fsck");

        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_write_attr_dropped_after_shrink_queues_graveyard_trim() {
        let (fs, store, file, mut hooks) = trim_test_setup_with_hooks().await;

        let attr_id = AttributeId(10);
        populate_large_attr(&file, attr_id, 0xAA).await;

        let truncate_guard = fs.truncate_guard(store.store_object_id(), file.object_id()).await;
        drop_at_nth_commit(&mut hooks, &fs, 2, file.write_attr(attr_id, &[0xBBu8; 100])).await;
        assert!(file.get_properties().await.unwrap().allocated_size > 4096);
        assert_eq!(store.graveyard_entry(file.object_id()).await.unwrap(), Some(ObjectValue::Trim));
        assert_eq!(store.graveyard_count(), 1);
        drop(truncate_guard);

        fs.graveyard().flush().await;
        assert_eq!(file.read_attr(attr_id).await.unwrap().unwrap().as_ref(), &[0xBBu8; 100]);
        assert_eq!(file.get_properties().await.unwrap().allocated_size, 4096);
        assert_eq!(store.graveyard_entry(file.object_id()).await.unwrap(), None);
        assert_eq!(store.graveyard_count(), 0);
        fsck_volume(&fs, store.store_object_id(), None).await.expect("fsck after flush");

        drop(hooks);
        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_write_attr_no_space_after_shrink_queues_graveyard_trim() {
        let (fs, store, file, mut hooks) = trim_test_setup_with_hooks().await;
        let attr_id = AttributeId(10);
        populate_large_attr(&file, attr_id, 0xAA).await;

        // Immediately after Batch 0 commits (including its ~200 extent deallocations), reserve all
        // remaining free space so `continue_transaction` for Batch 1 fails with `NoSpace`.
        let held = Arc::new(Mutex::new(None));
        let held_clone = held.clone();
        let allocator = fs.allocator();
        hooks.set_post_commit(move || {
            let mut slot = held_clone.lock();
            if slot.is_none() {
                *slot = Some(allocator.clone().reserve_with(None, |limit| limit));
            }
        });
        let truncate_guard = fs.truncate_guard(store.store_object_id(), file.object_id()).await;
        file.write_attr(attr_id, &[0xCCu8; 100])
            .await
            .expect("write_attr should succeed and defer remaining trim to graveyard");
        assert!(held.lock().is_some());
        assert!(file.get_properties().await.unwrap().allocated_size > 4096);
        assert_eq!(store.graveyard_entry(file.object_id()).await.unwrap(), Some(ObjectValue::Trim));
        assert_eq!(store.graveyard_count(), 1);
        drop(truncate_guard);

        // Flush the graveyard while `held` is still reserved to verify `Graveyard::trim`'s
        // `ReservationOptions::Borrowed` succeeds even on a full filesystem.
        fs.graveyard().flush().await;
        assert_eq!(file.read_attr(attr_id).await.unwrap().unwrap().as_ref(), &[0xCCu8; 100]);
        assert_eq!(file.get_properties().await.unwrap().allocated_size, 4096);
        assert_eq!(store.graveyard_entry(file.object_id()).await.unwrap(), None);
        assert_eq!(store.graveyard_count(), 0);
        fsck_volume(&fs, store.store_object_id(), None).await.expect("fsck after flush");

        drop(hooks);
        drop(held);
        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_trim_or_tombstone_preserves_graveyard_on_concurrent_shrink() {
        let (fs, store, file, mut hooks) = trim_test_setup_with_hooks().await;

        populate_sparse_extents(&file, 0..220).await;
        let attr_id = AttributeId(10);
        populate_large_attr(&file, attr_id, 0xAA).await;

        // Hold `truncate_guard` so the background graveyard worker does not race with our manual
        // `store.trim` call below.
        let truncate_guard = fs.truncate_guard(store.store_object_id(), file.object_id()).await;
        drop_at_nth_commit(&mut hooks, &fs, 2, file.write_attr(attr_id, &[0xBBu8; 100])).await;
        assert_eq!(store.graveyard_entry(file.object_id()).await.unwrap(), Some(ObjectValue::Trim));

        // Park `store.trim` after it finishes scanning `DATA` and blocks waiting for `attr_id`.
        {
            let attr_lock = fs
                .lock_manager()
                .write_lock(lock_keys![LockKey::object_attribute(
                    store.store_object_id(),
                    file.object_id(),
                    attr_id,
                )])
                .await;
            let mut trim_fut = std::pin::pin!(store.trim(file.object_id(), &truncate_guard));
            assert!(futures::poll!(trim_fut.as_mut()).is_pending());

            // Concurrently shrink `DATA` (leaving untrimmed extents) after `store.trim` has
            // already moved past `DATA`.
            drop_at_nth_commit(&mut hooks, &fs, 2, file.truncate(0)).await;

            // Resuming `store.trim` finishes `attr_id`, but must preserve `ObjectValue::Trim`
            // because `DATA` now has extents past its size.
            drop(attr_lock);
            trim_fut.await.expect("store.trim failed");
        }
        assert_eq!(store.graveyard_entry(file.object_id()).await.unwrap(), Some(ObjectValue::Trim));
        assert!(file.get_properties().await.unwrap().allocated_size > 4096);
        fsck_volume(&fs, store.store_object_id(), None).await.expect("fsck before flush");
        drop(truncate_guard);

        fs.graveyard().flush().await;
        assert_eq!(file.get_properties().await.unwrap().allocated_size, 4096);
        assert_eq!(store.graveyard_entry(file.object_id()).await.unwrap(), None);
        fsck_volume(&fs, store.store_object_id(), None).await.expect("fsck after flush");

        drop(hooks);
        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_second_shrink_single_batch_clears_graveyard() {
        let (fs, store, file, mut hooks) = trim_test_setup_with_hooks().await;

        populate_sparse_extents(&file, 0..220).await;
        let truncate_guard = fs.truncate_guard(store.store_object_id(), file.object_id()).await;

        // First shrink leaves ~20 untrimmed extents + `ObjectValue::Trim`.
        drop_at_nth_commit(&mut hooks, &fs, 2, file.truncate(4096)).await;
        assert_eq!(store.graveyard_entry(file.object_id()).await.unwrap(), Some(ObjectValue::Trim));

        // Second shrink completes in a single batch (`NeedsTrim(false)`) and must remove the
        // graveyard `Trim` entry immediately without needing the graveyard worker.
        file.truncate(0).await.expect("second truncate");
        assert_eq!(file.get_properties().await.unwrap().allocated_size, 0);
        assert_eq!(store.graveyard_entry(file.object_id()).await.unwrap(), None);

        // Repeat for `write_attr`.
        let attr_id = AttributeId(10);
        populate_large_attr(&file, attr_id, 0xAA).await;
        drop_at_nth_commit(&mut hooks, &fs, 2, file.write_attr(attr_id, &[0xBBu8; 200])).await;
        assert_eq!(store.graveyard_entry(file.object_id()).await.unwrap(), Some(ObjectValue::Trim));

        file.write_attr(attr_id, &[0xCCu8; 100]).await.expect("second write_attr");
        assert_eq!(file.read_attr(attr_id).await.unwrap().unwrap().as_ref(), &[0xCCu8; 100]);
        assert_eq!(file.get_properties().await.unwrap().allocated_size, 4096);
        assert_eq!(store.graveyard_entry(file.object_id()).await.unwrap(), None);

        drop(truncate_guard);
        fsck_volume(&fs, store.store_object_id(), None).await.expect("fsck");
        drop(hooks);
        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_trim_verified_file_after_dropped_truncate() {
        let (fs, store, file, mut hooks) = trim_test_setup_with_hooks().await;

        populate_sparse_extents(&file, 0..220).await;
        let truncate_guard = fs.truncate_guard(store.store_object_id(), file.object_id()).await;
        drop_at_nth_commit(&mut hooks, &fs, 2, file.truncate(4096)).await;
        assert_eq!(store.graveyard_entry(file.object_id()).await.unwrap(), Some(ObjectValue::Trim));

        file.enable_verity(fio::VerificationOptions {
            hash_algorithm: Some(fio::HashAlgorithm::Sha256),
            salt: Some(vec![]),
            ..Default::default()
        })
        .await
        .expect("enable_verity");
        drop(truncate_guard);

        fs.graveyard().flush().await;
        assert_eq!(store.graveyard_entry(file.object_id()).await.unwrap(), None);
        let extents = file.device_extents().await.expect("device_extents");
        assert!(extents.iter().all(|e| e.logical_range().end <= 4096));
        fsck_volume(&fs, store.store_object_id(), None).await.expect("fsck");

        drop(hooks);
        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_write_attr_locks_target_attribute() {
        let (fs, store, file) = trim_test_setup(None).await;
        let attr_id = AttributeId(10);

        // `write_attr(attr_id, ...)` must acquire `LockKey::object_attribute(..., attr_id)`.
        let attr_read_lock = fs
            .lock_manager()
            .read_lock(lock_keys![LockKey::object_attribute(
                store.store_object_id(),
                file.object_id(),
                attr_id,
            )])
            .await;
        let mut fut = std::pin::pin!(file.write_attr(attr_id, &[0xAAu8; 100]));
        assert!(matches!(
            futures::future::select(
                fut.as_mut(),
                std::pin::pin!(fasync::Timer::new(Duration::from_millis(50))),
            )
            .await,
            futures::future::Either::Right(_)
        ));
        assert_eq!(file.read_attr(attr_id).await.unwrap(), None);
        drop(attr_read_lock);
        fut.await.expect("write_attr failed");
        assert_eq!(file.read_attr(attr_id).await.unwrap().unwrap().as_ref(), &[0xAAu8; 100]);

        // Holding a read lock on `AttributeId::DATA` must not block `write_attr(attr_id, ...)`.
        let data_read_lock = fs
            .lock_manager()
            .read_lock(lock_keys![LockKey::object_attribute(
                store.store_object_id(),
                file.object_id(),
                AttributeId::DATA,
            )])
            .await;
        file.write_attr(attr_id, &[0xBBu8; 100]).await.expect("write_attr while DATA locked");
        drop(data_read_lock);
        assert_eq!(file.read_attr(attr_id).await.unwrap().unwrap().as_ref(), &[0xBBu8; 100]);

        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_queued_trim_racing_with_tombstone_and_inline_purge() {
        let (fs, store, file, mut hooks) = trim_test_setup_with_hooks().await;
        let root_dir =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open root");

        // 1. Queued `Message::Trim` racing with store flush and `tombstone_object`: the mutable
        //    layer tombstone (`ObjectKey::object(oid) -> None`) leaves stale `Attribute` and
        //    `ExtentValue::Some` records in persistent Layer 1. Neither direct `store.trim` nor
        //    the queued `Message::Trim` may resurrect or double-deallocate them.
        populate_sparse_extents(&file, 0..220).await;
        let oid1 = file.object_id();
        let truncate_guard = fs.truncate_guard(store.store_object_id(), oid1).await;
        drop_at_nth_commit(&mut hooks, &fs, 2, file.truncate(0)).await;
        assert_eq!(store.graveyard_entry(oid1).await.unwrap(), Some(ObjectValue::Trim));
        assert_eq!(store.graveyard_count(), 1);
        store.flush().await.expect("flush store");
        drop(file);

        {
            let mut transaction = store
                .new_transaction(
                    lock_keys![
                        LockKey::object(store.store_object_id(), root_dir.object_id()),
                        LockKey::object(store.store_object_id(), oid1),
                    ],
                    Options::default(),
                )
                .await
                .expect("new_txn");
            assert_matches!(
                replace_child(&mut transaction, None, (&root_dir, "trim_test"))
                    .await
                    .expect("replace_child"),
                ReplacedChild::Object(id) if id == oid1
            );
            transaction.commit().await.expect("commit");
        }
        store
            .tombstone_object(oid1, Options::default(), Some(&truncate_guard))
            .await
            .expect("tombstone_object");
        assert!(store.tree().find(&ObjectKey::object(oid1)).await.unwrap().is_none());
        // Direct `store.trim` must bail out on the tombstoned object rather than scanning Layer 1.
        store.trim(oid1, &truncate_guard).await.expect("trim tombstoned object");
        drop(truncate_guard);

        // Drain the queued `Message::Trim` that was enqueued when `truncate(0)` was dropped.
        fs.graveyard().flush().await;
        fsck_volume(&fs, store.store_object_id(), None).await.expect("fsck after tombstone race");

        // 2. Inline purge (`replace_child_with_purge(..., true)`) on a file with pending
        //    `ObjectValue::Trim` and <=200 remaining extents must remove the graveyard entry in
        //    the same transaction so fsck does not report `UnexpectedObjectInGraveyard`, and the
        //    already-queued `Message::Trim` must be a clean no-op.
        let file2 = {
            let mut transaction = store
                .new_transaction(
                    lock_keys![LockKey::object(store.store_object_id(), root_dir.object_id())],
                    Options::default(),
                )
                .await
                .expect("new_txn");
            let file =
                root_dir.create_child_file(&mut transaction, "inline_purge").await.expect("create");
            transaction.commit().await.expect("commit");
            file
        };
        populate_sparse_extents(&file2, 0..220).await;
        let oid2 = file2.object_id();
        let truncate_guard = fs.truncate_guard(store.store_object_id(), oid2).await;
        drop_at_nth_commit(&mut hooks, &fs, 2, file2.truncate(0)).await;
        assert_eq!(store.graveyard_entry(oid2).await.unwrap(), Some(ObjectValue::Trim));
        store.flush().await.expect("flush store");
        drop(file2);

        {
            let mut transaction = store
                .new_transaction(
                    lock_keys![
                        LockKey::object(store.store_object_id(), root_dir.object_id()),
                        LockKey::object(store.store_object_id(), oid2),
                    ],
                    Options::default(),
                )
                .await
                .expect("new_txn");
            assert_matches!(
                replace_child_with_purge(&mut transaction, None, (&root_dir, "inline_purge"), true)
                    .await
                    .expect("replace_child_with_purge"),
                ReplacedChild::Purged(id) if id == oid2
            );
            transaction.commit().await.expect("commit");
        }
        assert_eq!(store.graveyard_entry(oid2).await.unwrap(), None);
        fsck_volume(&fs, store.store_object_id(), None).await.expect("fsck after inline purge");
        drop(truncate_guard);

        fs.graveyard().flush().await;
        fsck_volume(&fs, store.store_object_id(), None)
            .await
            .expect("fsck after queued trim flush");

        drop(hooks);
        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_unlinked_open_file_shrink_preserves_graveyard_some() {
        let (fs, store, file, mut hooks) = trim_test_setup_with_hooks().await;
        let root_dir =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open root");
        let oid = file.object_id();

        populate_sparse_extents(&file, 0..220).await;
        {
            let mut transaction = store
                .new_transaction(
                    lock_keys![
                        LockKey::object(store.store_object_id(), root_dir.object_id()),
                        LockKey::object(store.store_object_id(), oid),
                    ],
                    Options::default(),
                )
                .await
                .expect("new_txn");
            assert_matches!(
                replace_child(&mut transaction, None, (&root_dir, "trim_test"))
                    .await
                    .expect("replace_child"),
                ReplacedChild::Object(id) if id == oid
            );
            transaction.commit().await.expect("commit");
        }
        assert_eq!(store.graveyard_entry(oid).await.unwrap(), Some(ObjectValue::Some));
        assert_eq!(store.graveyard_count(), 1);

        // 1. Interrupted multi-batch shrink + queued `Message::Trim` on an unlinked open file
        //    must trim extents while preserving `ObjectValue::Some`.
        let truncate_guard = fs.truncate_guard(store.store_object_id(), oid).await;
        drop_at_nth_commit(&mut hooks, &fs, 2, file.truncate(4096)).await;
        assert_eq!(store.graveyard_entry(oid).await.unwrap(), Some(ObjectValue::Some));
        assert_eq!(store.graveyard_count(), 1);
        drop(truncate_guard);

        fs.graveyard().flush().await;
        assert_eq!(file.get_properties().await.unwrap().allocated_size, 4096);
        assert_eq!(store.graveyard_entry(oid).await.unwrap(), Some(ObjectValue::Some));
        assert_eq!(store.graveyard_count(), 1);
        fsck_volume(&fs, store.store_object_id(), None).await.expect("fsck after dropped shrink");

        // 2. Single-batch shrink must also preserve `ObjectValue::Some`.
        file.truncate(0).await.expect("single-batch truncate(0)");
        assert_eq!(file.get_properties().await.unwrap().allocated_size, 0);
        assert_eq!(store.graveyard_entry(oid).await.unwrap(), Some(ObjectValue::Some));
        assert_eq!(store.graveyard_count(), 1);
        fsck_volume(&fs, store.store_object_id(), None).await.expect("fsck after single shrink");

        // 3. Inline multi-batch `commit_and_trim` must also preserve `ObjectValue::Some`.
        populate_sparse_extents(&file, 0..220).await;
        file.truncate(0).await.expect("multi-batch truncate(0)");
        assert_eq!(file.get_properties().await.unwrap().allocated_size, 0);
        assert_eq!(store.graveyard_entry(oid).await.unwrap(), Some(ObjectValue::Some));
        assert_eq!(store.graveyard_count(), 1);
        fsck_volume(&fs, store.store_object_id(), None).await.expect("fsck after multi shrink");

        drop(file);
        store.tombstone_object(oid, Options::default(), None).await.expect("tombstone_object");
        assert_eq!(store.graveyard_entry(oid).await.unwrap(), None);
        assert_eq!(store.graveyard_count(), 0);
        fsck_volume(&fs, store.store_object_id(), None).await.expect("fsck after tombstone");

        drop(hooks);
        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_trim_with_inline_and_removed_xattr_terminates() {
        let (fs, store, file, mut hooks) = trim_test_setup_with_hooks().await;
        populate_sparse_extents(&file, 0..220).await;

        // Add an inline xattr (creates an `ObjectKeyData::ExtendedAttribute` key after all
        // `ObjectKeyData::Attribute` keys), an out-of-line xattr that is then removed (leaves
        // a tombstoned `Attribute` record), and an attribute at `AttributeId(u64::MAX)` to
        // verify `AttributeId::checked_next` does not overflow.
        file.handle
            .set_extended_attribute(
                b"inline".to_vec(),
                b"val".to_vec(),
                SetExtendedAttributeMode::Set,
            )
            .await
            .expect("inline xattr");
        file.handle
            .set_extended_attribute(
                b"large".to_vec(),
                vec![0x55; MAX_INLINE_XATTR_SIZE + 100],
                SetExtendedAttributeMode::Set,
            )
            .await
            .expect("large xattr");
        file.handle.remove_extended_attribute(b"large".to_vec()).await.expect("remove large xattr");
        fs.graveyard().flush().await;
        let max_attr = AttributeId(u64::MAX);
        file.write_attr(max_attr, &[0x77; 100]).await.expect("write max attr");

        let truncate_guard = fs.truncate_guard(store.store_object_id(), file.object_id()).await;
        drop_at_nth_commit(&mut hooks, &fs, 2, file.truncate(0)).await;
        assert_eq!(store.graveyard_entry(file.object_id()).await.unwrap(), Some(ObjectValue::Trim));
        drop(truncate_guard);

        fs.graveyard().flush().await;
        assert_eq!(file.get_properties().await.unwrap().allocated_size, 4096);
        assert_eq!(store.graveyard_entry(file.object_id()).await.unwrap(), None);
        assert_eq!(store.graveyard_count(), 0);
        assert_eq!(file.read_attr(max_attr).await.unwrap().unwrap().as_ref(), &[0x77; 100]);
        assert_eq!(
            file.handle.get_extended_attribute(b"inline".to_vec()).await.unwrap(),
            b"val".to_vec()
        );
        fsck_volume(&fs, store.store_object_id(), None).await.expect("fsck with live max attr");

        // Tombstone `AttributeId(u64::MAX)` (after clearing its extents) and trim again to verify
        // `TrimMode::UseSize` handles a tombstoned `AttributeId(u64::MAX)` without overflow.
        file.write_attr(max_attr, &[]).await.expect("clear max attr");
        {
            let mut transaction = file.handle.new_transaction(max_attr).await.expect("new_txn");
            transaction.add(
                store.store_object_id(),
                Mutation::merge_object(
                    ObjectKey::attribute(file.object_id(), max_attr, AttributeKey::Attribute),
                    ObjectValue::None,
                ),
            );
            transaction.commit().await.expect("tombstone max attr");
        }
        populate_sparse_extents(&file, 0..220).await;
        let truncate_guard = fs.truncate_guard(store.store_object_id(), file.object_id()).await;
        drop_at_nth_commit(&mut hooks, &fs, 2, file.truncate(0)).await;
        assert_eq!(store.graveyard_entry(file.object_id()).await.unwrap(), Some(ObjectValue::Trim));
        drop(truncate_guard);

        fs.graveyard().flush().await;
        assert_eq!(file.get_properties().await.unwrap().allocated_size, 0);
        assert_eq!(store.graveyard_entry(file.object_id()).await.unwrap(), None);
        assert_eq!(store.graveyard_count(), 0);
        fsck_volume(&fs, store.store_object_id(), None).await.expect("fsck");

        drop(hooks);
        fs.close().await.expect("close failed");
    }

    #[test_case(false; "unencrypted")]
    #[test_case(true; "encrypted")]
    #[fuchsia::test]
    async fn test_grow_uninitialized_overwrite_partial_block_stays_zero(use_encryption: bool) {
        let device = DeviceHolder::new(FakeDevice::new(8192, TEST_DEVICE_BLOCK_SIZE));
        let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
        let crypt: Option<Arc<dyn Crypt>> =
            use_encryption.then(|| Arc::new(new_insecure_crypt()) as Arc<dyn Crypt>);
        let object = create_object_with_key(fs.clone(), crypt.clone(), false).await;
        let block_size = fs.block_size().get();

        // `create_object_with_key` initializes the file to `TEST_OBJECT_SIZE`; truncate to 0
        // first so `allocate(0..partial_size)` leaves file size at `partial_size` with block 0
        // as an uninitialized `OverwritePartial` block.
        let partial_size = 100;
        object.truncate(0).await.expect("truncate to 0 failed");
        object.allocate(0..partial_size).await.expect("allocate failed");
        assert_eq!(object.get_size(), partial_size);
        let expected_modes =
            vec![(0..block_size, ExtentMode::OverwritePartial(Bitmap::from_elem(1, false)))];
        assert_eq!(get_modes(&object, 0..block_size).await, expected_modes);

        // Pollute the raw on-disk block backing offset 0 to simulate stale freed data.
        let device_offset = {
            let layer_set = object.store().tree.layer_set();
            let mut merger = layer_set.merger();
            let iter = merger
                .query(Query::LimitedRange(&ObjectKey::extent(
                    object.object_id(),
                    object.attribute_id(),
                    0..block_size,
                )))
                .await
                .expect("query failed");
            match iter.get() {
                Some(ItemRef {
                    value: ObjectValue::Extent(ExtentValue::Some { device_offset, .. }),
                    ..
                }) => *device_offset,
                other => panic!("expected allocated extent, got {other:?}"),
            }
        };
        let raw_device = fs.device();
        let mut junk = raw_device.allocate_buffer(block_size as usize).await;
        junk.fill(0xab);
        raw_device.write(device_offset, junk.as_ref()).await.expect("raw device write failed");

        // Growing past the uninitialized tail block must keep it uninitialized rather than
        // reading and promoting raw on-disk bytes into initialized file data.
        let grown_size = 2 * block_size;
        object.truncate(grown_size).await.expect("truncate grow failed");
        assert_eq!(get_modes(&object, 0..block_size).await, expected_modes);
        assert_eq!(
            object.is_allocated(block_size).await.expect("is_allocated"),
            (false, block_size)
        );

        let mut read_buf = object.allocate_buffer(grown_size as usize).await;
        read_buf.fill(0xff);
        let bytes_read =
            object.read_aligned(0, read_buf.as_mut()).await.expect("read_aligned failed");
        assert_eq!(bytes_read as u64, grown_size);
        assert_eq!(
            read_buf.to_vec(),
            vec![0u8; grown_size as usize],
            "expected all zeros after growing uninitialized OverwritePartial block"
        );

        let options = FsckOptions { fail_on_warning: true, ..Default::default() };
        fsck_with_options(fs.clone(), &options).await.expect("fsck_with_options failed");
        if let Some(crypt) = crypt {
            fsck_volume_with_options(&fs, &options, object.store().store_object_id(), Some(crypt))
                .await
                .expect("fsck_volume_with_options failed");
        }
        fs.close().await.expect("close failed");
    }

    #[test_case(false; "unencrypted")]
    #[test_case(true; "encrypted")]
    #[fuchsia::test]
    async fn test_grow_uninitialized_overwrite_partial_nonzero_block_index(use_encryption: bool) {
        let device = DeviceHolder::new(FakeDevice::new(8192, TEST_DEVICE_BLOCK_SIZE));
        let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
        let crypt: Option<Arc<dyn Crypt>> =
            use_encryption.then(|| Arc::new(new_insecure_crypt()) as Arc<dyn Crypt>);
        let object = create_object_with_key(fs.clone(), crypt.clone(), false).await;
        let block_size = fs.block_size().get();
        let partial_size = 100;

        object.truncate(0).await.expect("truncate to 0 failed");
        object.allocate(0..2 * block_size).await.expect("allocate failed");
        let mut write_buf = object.allocate_buffer(block_size as usize).await;
        write_buf.fill(0xcd);
        let mut transaction = object.new_transaction().await.expect("new_transaction failed");
        object
            .multi_overwrite(
                &mut transaction,
                AttributeId::DATA,
                &[0..block_size],
                write_buf.as_mut(),
            )
            .await
            .expect("multi_overwrite failed");
        transaction.commit().await.expect("commit failed");

        let mut expected_bitmap = Bitmap::from_elem(2, false);
        expected_bitmap.set(0, true);
        let expected_modes =
            vec![(0..2 * block_size, ExtentMode::OverwritePartial(expected_bitmap))];
        assert_eq!(get_modes(&object, 0..2 * block_size).await, expected_modes);

        // Pollute the raw on-disk block backing block 1 (still uninitialized).
        let block1_device_offset = {
            let layer_set = object.store().tree.layer_set();
            let mut merger = layer_set.merger();
            let iter = merger
                .query(Query::LimitedRange(&ObjectKey::extent(
                    object.object_id(),
                    object.attribute_id(),
                    0..2 * block_size,
                )))
                .await
                .expect("query failed");
            match iter.get() {
                Some(ItemRef {
                    value: ObjectValue::Extent(ExtentValue::Some { device_offset, .. }),
                    ..
                }) => *device_offset + block_size,
                other => panic!("expected allocated extent, got {other:?}"),
            }
        };
        let raw_device = fs.device();
        let mut junk = raw_device.allocate_buffer(block_size as usize).await;
        junk.fill(0xab);
        raw_device
            .write(block1_device_offset, junk.as_ref())
            .await
            .expect("raw device write failed");

        let shrunk_size = block_size + partial_size;
        let grown_size = 3 * block_size;
        object.truncate(shrunk_size).await.expect("truncate shrink failed");
        assert_eq!(object.get_size(), shrunk_size);
        object.truncate(grown_size).await.expect("truncate grow failed");
        assert_eq!(get_modes(&object, 0..2 * block_size).await, expected_modes);
        assert_eq!(
            object.is_allocated(2 * block_size).await.expect("is_allocated"),
            (false, block_size)
        );

        let mut read_buf = object.allocate_buffer(grown_size as usize).await;
        read_buf.fill(0xff);
        let bytes_read =
            object.read_aligned(0, read_buf.as_mut()).await.expect("read_aligned failed");
        assert_eq!(bytes_read as u64, grown_size);
        let mut expected = vec![0u8; grown_size as usize];
        expected[..block_size as usize].fill(0xcd);
        assert_eq!(read_buf.to_vec(), expected);

        let options = FsckOptions { fail_on_warning: true, ..Default::default() };
        fsck_with_options(fs.clone(), &options).await.expect("fsck_with_options failed");
        if let Some(crypt) = crypt {
            fsck_volume_with_options(&fs, &options, object.store().store_object_id(), Some(crypt))
                .await
                .expect("fsck_volume_with_options failed");
        }
        fs.close().await.expect("close failed");
    }

    #[test_case(false; "unencrypted")]
    #[test_case(true; "encrypted")]
    #[fuchsia::test]
    async fn test_grow_initialized_overwrite_partial_nonzero_block_index(use_encryption: bool) {
        let device = DeviceHolder::new(FakeDevice::new(8192, TEST_DEVICE_BLOCK_SIZE));
        let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
        let crypt: Option<Arc<dyn Crypt>> =
            use_encryption.then(|| Arc::new(new_insecure_crypt()) as Arc<dyn Crypt>);
        let object = create_object_with_key(fs.clone(), crypt.clone(), false).await;
        let block_size = fs.block_size().get();
        let partial_size = 100;

        object.truncate(0).await.expect("truncate to 0 failed");
        object.allocate(0..3 * block_size).await.expect("allocate failed");
        let mut write_buf = object.allocate_buffer(block_size as usize).await;
        write_buf.fill(0xcd);
        let mut transaction = object.new_transaction().await.expect("new_transaction failed");
        object
            .multi_overwrite(
                &mut transaction,
                AttributeId::DATA,
                &[block_size..2 * block_size],
                write_buf.as_mut(),
            )
            .await
            .expect("multi_overwrite failed");
        transaction.commit().await.expect("commit failed");

        let shrunk_size = block_size + partial_size;
        let grown_size = 3 * block_size;
        object.truncate(shrunk_size).await.expect("truncate shrink failed");
        assert_eq!(object.get_size(), shrunk_size);
        let mut expected_bitmap = Bitmap::from_elem(2, false);
        expected_bitmap.set(1, true);
        let expected_modes =
            vec![(0..2 * block_size, ExtentMode::OverwritePartial(expected_bitmap))];
        assert_eq!(get_modes(&object, 0..2 * block_size).await, expected_modes);

        object.truncate(grown_size).await.expect("truncate grow failed");
        assert_eq!(get_modes(&object, 0..2 * block_size).await, expected_modes);
        assert_eq!(
            object.is_allocated(2 * block_size).await.expect("is_allocated"),
            (false, block_size)
        );

        let mut read_buf = object.allocate_buffer(grown_size as usize).await;
        read_buf.fill(0xff);
        let bytes_read =
            object.read_aligned(0, read_buf.as_mut()).await.expect("read_aligned failed");
        assert_eq!(bytes_read as u64, grown_size);
        let mut expected = vec![0u8; grown_size as usize];
        expected[block_size as usize..(block_size + partial_size) as usize].fill(0xcd);
        assert_eq!(read_buf.to_vec(), expected);

        let options = FsckOptions { fail_on_warning: true, ..Default::default() };
        fsck_with_options(fs.clone(), &options).await.expect("fsck_with_options failed");
        if let Some(crypt) = crypt {
            fsck_volume_with_options(&fs, &options, object.store().store_object_id(), Some(crypt))
                .await
                .expect("fsck_volume_with_options failed");
        }
        fs.close().await.expect("close failed");
    }

    #[test_case(false; "unencrypted")]
    #[test_case(true; "encrypted")]
    #[fuchsia::test]
    async fn test_grow_overwrite_extent_preserves_mode_and_zeros_tail(use_encryption: bool) {
        let device = DeviceHolder::new(FakeDevice::new(8192, TEST_DEVICE_BLOCK_SIZE));
        let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
        let crypt: Option<Arc<dyn Crypt>> =
            use_encryption.then(|| Arc::new(new_insecure_crypt()) as Arc<dyn Crypt>);
        let object = create_object_with_key(fs.clone(), crypt.clone(), false).await;
        let block_size = fs.block_size().get();
        let partial_size = 100;

        object.truncate(0).await.expect("truncate to 0 failed");
        object.allocate(0..2 * block_size).await.expect("allocate failed");
        let mut write_buf = object.allocate_buffer((2 * block_size) as usize).await;
        write_buf.fill(0xcd);
        let mut transaction = object.new_transaction().await.expect("new_transaction failed");
        object
            .multi_overwrite(
                &mut transaction,
                AttributeId::DATA,
                &[0..2 * block_size],
                write_buf.as_mut(),
            )
            .await
            .expect("multi_overwrite failed");
        transaction.commit().await.expect("commit failed");

        let expected_modes = vec![(0..2 * block_size, ExtentMode::Overwrite)];
        assert_eq!(get_modes(&object, 0..2 * block_size).await, expected_modes);

        let shrunk_size = block_size + partial_size;
        let grown_size = 3 * block_size;
        object.truncate(shrunk_size).await.expect("truncate shrink failed");
        assert_eq!(object.get_size(), shrunk_size);
        assert_eq!(get_modes(&object, 0..2 * block_size).await, expected_modes);

        object.truncate(grown_size).await.expect("truncate grow failed");
        assert_eq!(get_modes(&object, 0..2 * block_size).await, expected_modes);
        assert_eq!(
            object.is_allocated(2 * block_size).await.expect("is_allocated"),
            (false, block_size)
        );

        let mut read_buf = object.allocate_buffer(grown_size as usize).await;
        read_buf.fill(0xff);
        let bytes_read =
            object.read_aligned(0, read_buf.as_mut()).await.expect("read_aligned failed");
        assert_eq!(bytes_read as u64, grown_size);
        let mut expected = vec![0u8; grown_size as usize];
        expected[..shrunk_size as usize].fill(0xcd);
        assert_eq!(read_buf.to_vec(), expected);

        let options = FsckOptions { fail_on_warning: true, ..Default::default() };
        fsck_with_options(fs.clone(), &options).await.expect("fsck_with_options failed");
        if let Some(crypt) = crypt {
            fsck_volume_with_options(&fs, &options, object.store().store_object_id(), Some(crypt))
                .await
                .expect("fsck_volume_with_options failed");
        }
        fs.close().await.expect("close failed");
    }

    // Writes 450 sparse extents starting at block 1 and commits a single `shrink(shrink_to)` batch
    // without running `commit_and_trim`, leaving >1 batch of untrimmed extents plus
    // `ObjectValue::Trim` in the graveyard (and nothing queued in the reaper yet).
    async fn populate_and_defer_trim(file: &DataObjectHandle<ObjectStore>, shrink_to: u64) -> u64 {
        let store = file.store();
        assert_eq!(file.get_size(), 0);
        assert_eq!(file.get_properties().await.unwrap().allocated_size, 0);
        assert_eq!(store.graveyard_entry(file.object_id()).await.unwrap(), None);
        populate_sparse_extents(file, 1..451).await;
        let mut transaction = file.new_transaction().await.expect("new_txn");
        let needs_trim = file.shrink(&mut transaction, shrink_to).await.expect("shrink");
        assert!(needs_trim.0);
        transaction.commit().await.expect("commit shrink");
        assert_eq!(file.get_size(), shrink_to);
        assert_eq!(store.graveyard_entry(file.object_id()).await.unwrap(), Some(ObjectValue::Trim));
        file.get_properties().await.unwrap().allocated_size
    }

    #[fuchsia::test]
    async fn test_grow_multi_batch_trim_clears_graveyard() {
        let (fs, store, file) = trim_test_setup(None).await;
        let initial_alloc = populate_and_defer_trim(&file, 0).await;
        assert!(initial_alloc > 4096);

        file.truncate(4096).await.expect("truncate(4096)");
        assert_eq!(file.get_size(), 4096);
        assert_eq!(file.get_properties().await.unwrap().allocated_size, 0);
        assert_eq!(store.graveyard_entry(file.object_id()).await.unwrap(), None);

        fsck(fs.clone()).await.expect("fsck failed");
        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_grow_dropped_before_commit_leaves_graveyard_untouched() {
        let (fs, store, file) = trim_test_setup(None).await;
        let initial_alloc = populate_and_defer_trim(&file, 0).await;

        {
            let commit_guard = fs.lock_commits().await;
            {
                let mut trunc_fut = std::pin::pin!(file.truncate(4096));
                assert!(futures::poll!(trunc_fut.as_mut()).is_pending());
            }
            drop(commit_guard);
        }
        assert_eq!(file.get_size(), 0);
        assert_eq!(file.get_properties().await.unwrap().allocated_size, initial_alloc);
        assert_eq!(store.graveyard_entry(file.object_id()).await.unwrap(), Some(ObjectValue::Trim));

        fsck(fs.clone()).await.expect("fsck failed");
        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_grow_dropped_after_trim_batch_queues_graveyard_trim() {
        let (fs, store, file, mut hooks) = trim_test_setup_with_hooks().await;

        let initial_alloc = populate_and_defer_trim(&file, 0).await;
        drop_at_nth_commit(&mut hooks, &fs, 2, file.truncate(4096)).await;
        let after_batch0 = file.get_properties().await.unwrap().allocated_size;
        assert!(after_batch0 > 0 && after_batch0 < initial_alloc);
        assert_eq!(file.get_size(), 0);
        fs.graveyard().flush().await;
        assert_eq!(file.get_properties().await.unwrap().allocated_size, 0);
        assert_eq!(store.graveyard_entry(file.object_id()).await.unwrap(), None);

        drop(hooks);
        fsck(fs.clone()).await.expect("fsck failed");
        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_grow_no_space_after_trim_batch_queues_graveyard_trim() {
        let held_reservations = fuchsia_sync::Mutex::new(Vec::new());
        let (fs, store, file, mut hooks) = trim_test_setup_with_hooks().await;

        let initial_alloc = populate_and_defer_trim(&file, 100).await;
        let fs_ref = &fs;
        let held_ref = &held_reservations;
        hooks.set_post_commit(move || {
            held_ref.lock().push(fs_ref.allocator().reserve_with(None, |limit| limit));
        });
        let res = file.truncate(4096).await;
        hooks.set_post_commit(|| {});
        held_reservations.lock().clear();

        assert!(
            matches!(&res, Err(e) if FxfsError::NoSpace.matches(e)),
            "Expected NoSpace, got: {:?}",
            res
        );
        assert_eq!(file.get_size(), 100);
        let after_err = file.get_properties().await.unwrap().allocated_size;
        assert!(after_err > 0 && after_err < initial_alloc);
        fs.graveyard().flush().await;
        assert_eq!(file.get_properties().await.unwrap().allocated_size, 0);
        assert_eq!(store.graveyard_entry(file.object_id()).await.unwrap(), None);

        drop(hooks);
        fsck(fs.clone()).await.expect("fsck failed");
        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_overwrite_grow_dropped_after_trim_batch_queues_graveyard_trim() {
        let (fs, store, file, mut hooks) = trim_test_setup_with_hooks().await;

        let initial_alloc = populate_and_defer_trim(&file, 0).await;
        let mut overwrite_buf = store.device().allocate_buffer(4096).await;
        overwrite_buf.as_mut_ptr_slice().fill(0xCC);
        drop_at_nth_commit(
            &mut hooks,
            &fs,
            2,
            file.overwrite(
                0,
                overwrite_buf.as_mut(),
                OverwriteOptions { allow_allocations: true, ..Default::default() },
            ),
        )
        .await;
        assert_eq!(file.get_size(), 0);
        let after_batch0 = file.get_properties().await.unwrap().allocated_size;
        assert!(after_batch0 > 0 && after_batch0 < initial_alloc);
        fs.graveyard().flush().await;
        assert_eq!(file.get_properties().await.unwrap().allocated_size, 0);
        assert_eq!(store.graveyard_entry(file.object_id()).await.unwrap(), None);

        drop(hooks);
        fsck(fs.clone()).await.expect("fsck failed");
        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_overwrite_grow_multi_batch_trim_clears_graveyard() {
        let (fs, store, file) = trim_test_setup(None).await;
        populate_and_defer_trim(&file, 0).await;

        let mut overwrite_buf = store.device().allocate_buffer(4096).await;
        overwrite_buf.as_mut_ptr_slice().fill(0xCC);
        file.overwrite(
            0,
            overwrite_buf.as_mut(),
            OverwriteOptions { allow_allocations: true, ..Default::default() },
        )
        .await
        .expect("overwrite failed");
        assert_eq!(file.get_size(), 4096);
        assert_eq!(file.get_properties().await.unwrap().allocated_size, 4096);
        assert_eq!(store.graveyard_entry(file.object_id()).await.unwrap(), None);
        let mut read_buf = file.allocate_buffer(4096).await;
        file.read_aligned(0, read_buf.as_mut()).await.expect("read_aligned");
        assert_eq!(&read_buf.to_vec()[..], &[0xCCu8; 4096]);

        fsck(fs.clone()).await.expect("fsck failed");
        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_overwrite_existing_raw_extent_grows_size_without_clobbering() {
        let (fs, store, file) = trim_test_setup(None).await;

        // Allocate a `Raw` extent at `0..4096`, then shrink to an unaligned size `100` (which
        // leaves the `0..4096` `Raw` extent allocated).
        let mut buf_aa = store.device().allocate_buffer(4096).await;
        buf_aa.as_mut_ptr_slice().fill(0xAA);
        file.overwrite(
            0,
            buf_aa.as_mut(),
            OverwriteOptions { allow_allocations: true, ..Default::default() },
        )
        .await
        .expect("initial overwrite");
        file.truncate(100).await.expect("truncate(100)");

        // 1. Overwrite `0..4096` in-place (no new allocation, `start_offset <= old_size`): size
        //    must grow to 4096 and newly written bytes `100..4096` must NOT be zeroed.
        let mut buf_cc = store.device().allocate_buffer(4096).await;
        buf_cc.as_mut_ptr_slice().fill(0xCC);
        file.overwrite(
            0,
            buf_cc.as_mut(),
            OverwriteOptions { allow_allocations: true, ..Default::default() },
        )
        .await
        .expect("overwrite existing raw extent");
        assert_eq!(file.get_size(), 4096);
        assert_eq!(file.read_bytes(0..4096).await.unwrap().as_ref(), &[0xCCu8; 4096]);

        // 2. Shrink back to 100 and overwrite sub-block `512..1024` (`start_offset > old_size`
        //    within the same filesystem block): gap `100..512` must be zeroed while `512..1024`
        //    keeps `0xDD`.
        file.truncate(100).await.expect("truncate(100) again");
        let mut buf_dd = store.device().allocate_buffer(512).await;
        buf_dd.as_mut_ptr_slice().fill(0xDD);
        file.overwrite(
            512,
            buf_dd.as_mut(),
            OverwriteOptions { allow_allocations: true, ..Default::default() },
        )
        .await
        .expect("sub-block overwrite past old_size");
        assert_eq!(file.get_size(), 1024);
        let data = file.read_bytes(0..1024).await.unwrap();
        assert_eq!(&data[0..100], &[0xCCu8; 100]);
        assert_eq!(&data[100..512], &[0u8; 412]);
        assert_eq!(&data[512..1024], &[0xDDu8; 512]);
        assert_eq!(get_modes(&file, 0..4096).await, vec![(0..4096, ExtentMode::Raw)]);

        // 3. Overwrite a new block `4096..8192` past unaligned `old_size = 1024`: tail `1024..4096`
        //    must be zeroed while `0..1024` and `4096..8192` are preserved.
        let mut buf_ee = store.device().allocate_buffer(4096).await;
        buf_ee.as_mut_ptr_slice().fill(0xEE);
        file.overwrite(
            4096,
            buf_ee.as_mut(),
            OverwriteOptions { allow_allocations: true, ..Default::default() },
        )
        .await
        .expect("overwrite new block past partial block");
        assert_eq!(file.get_size(), 8192);
        let full = file.read_bytes(0..8192).await.unwrap();
        assert_eq!(&full[0..100], &[0xCCu8; 100]);
        assert_eq!(&full[100..512], &[0u8; 412]);
        assert_eq!(&full[512..1024], &[0xDDu8; 512]);
        assert_eq!(&full[1024..4096], &[0u8; 3072]);
        assert_eq!(&full[4096..8192], &[0xEEu8; 4096]);

        // 4. Zeroing the tail of block 0 above must keep `0..4096` in `ExtentMode::Raw` so a
        //    follow-up `overwrite(0, ...)` succeeds rather than failing with wrong extent mode.
        let mut buf_ff = store.device().allocate_buffer(4096).await;
        buf_ff.as_mut_ptr_slice().fill(0xFF);
        file.overwrite(
            0,
            buf_ff.as_mut(),
            OverwriteOptions { allow_allocations: true, ..Default::default() },
        )
        .await
        .expect("follow-up overwrite at 0");
        assert_eq!(get_modes(&file, 0..4096).await, vec![(0..4096, ExtentMode::Raw)]);
        assert_eq!(get_modes(&file, 4096..8192).await, vec![(4096..8192, ExtentMode::Raw)]);
        assert_eq!(file.get_size(), 8192);
        let after_followup = file.read_bytes(0..8192).await.unwrap();
        assert_eq!(&after_followup[0..4096], &[0xFFu8; 4096]);
        assert_eq!(&after_followup[4096..8192], &[0xEEu8; 4096]);

        fsck_volume(&fs, store.store_object_id(), None).await.expect("fsck");
        fs.close().await.expect("close failed");
    }

    #[test_case(false; "unencrypted")]
    #[test_case(true; "encrypted")]
    #[fuchsia::test]
    async fn test_grow_raw_extent_preserves_mode_and_zeros_tail(use_encryption: bool) {
        let device = DeviceHolder::new(FakeDevice::new(8192, TEST_DEVICE_BLOCK_SIZE));
        let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
        let crypt: Option<Arc<dyn Crypt>> =
            use_encryption.then(|| Arc::new(new_insecure_crypt()) as Arc<dyn Crypt>);
        let object = create_object_with_key(fs.clone(), crypt, false).await;
        let block_size = fs.block_size().get();
        let partial_size = 100;

        object.truncate(0).await.expect("truncate to 0 failed");
        let mut write_buf = object.allocate_buffer((2 * block_size) as usize).await;
        write_buf.fill(0xcd);
        object
            .overwrite(
                0,
                write_buf.as_mut(),
                OverwriteOptions { allow_allocations: true, ..Default::default() },
            )
            .await
            .expect("initial overwrite failed");

        let expected_modes = vec![(0..2 * block_size, ExtentMode::Raw)];
        assert_eq!(get_modes(&object, 0..2 * block_size).await, expected_modes);

        let shrunk_size = block_size + partial_size;
        let grown_size = 3 * block_size;
        object.truncate(shrunk_size).await.expect("truncate shrink failed");
        assert_eq!(object.get_size(), shrunk_size);
        assert_eq!(get_modes(&object, 0..2 * block_size).await, expected_modes);

        object.truncate(grown_size).await.expect("truncate grow failed");
        assert_eq!(get_modes(&object, 0..2 * block_size).await, expected_modes);
        assert_eq!(
            object.is_allocated(2 * block_size).await.expect("is_allocated"),
            (false, block_size)
        );

        let mut read_buf = object.allocate_buffer(grown_size as usize).await;
        read_buf.fill(0xff);
        let bytes_read =
            object.read_aligned(0, read_buf.as_mut()).await.expect("read_aligned failed");
        assert_eq!(bytes_read as u64, grown_size);
        let mut expected = vec![0u8; grown_size as usize];
        expected[..shrunk_size as usize].fill(0xcd);
        assert_eq!(read_buf.to_vec(), expected);

        // A follow-up in-place `overwrite` (without allocations) on the grown tail block must
        // succeed because the extent remained `ExtentMode::Raw`.
        let mut followup_buf = object.allocate_buffer(block_size as usize).await;
        followup_buf.fill(0xef);
        object
            .overwrite(block_size, followup_buf.as_mut(), OverwriteOptions::default())
            .await
            .expect("follow-up overwrite on raw tail block failed");
        expected[block_size as usize..(2 * block_size) as usize].fill(0xef);
        read_buf.fill(0xff);
        let bytes_read =
            object.read_aligned(0, read_buf.as_mut()).await.expect("read_aligned failed");
        assert_eq!(bytes_read as u64, grown_size);
        assert_eq!(read_buf.to_vec(), expected);

        fsck_with_options(fs.clone(), &FsckOptions { fail_on_warning: true, ..Default::default() })
            .await
            .expect("fsck_with_options failed");
        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_grow_skip_checksums_raw_extent_replays_cleanly() {
        let device = DeviceHolder::new(FakeDevice::new(8192, TEST_DEVICE_BLOCK_SIZE));
        let fs = FxFilesystemBuilder::new()
            .barriers_enabled(false)
            .format(device)
            .await
            .expect("format failed");
        let store = fs.root_store();
        let root_directory = Directory::open(&store, store.root_directory_object_id())
            .await
            .expect("open root_directory failed");
        let object = {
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
            let object = ObjectStore::create_object(
                &store,
                &mut transaction,
                HandleOptions { skip_checksums: true, ..Default::default() },
                None,
            )
            .await
            .expect("create_object failed");
            root_directory
                .add_child_file(&mut transaction, "skip_checksums_test", &object)
                .await
                .expect("add_child_file failed");
            transaction.commit().await.expect("commit failed");
            object
        };

        let block_size = fs.block_size().get();
        let partial_size = 100;
        let grown_size = 2 * block_size;
        {
            let mut buf = object.allocate_buffer(block_size as usize).await;
            buf.fill(0xab);
            let mut transaction = object.new_transaction().await.expect("new_transaction failed");
            object
                .multi_write(&mut transaction, AttributeId::DATA, &[0..block_size], buf.as_mut())
                .await
                .expect("multi_write failed");
            object.txn_update_size(&mut transaction, block_size).await.expect("txn_update_size");
            transaction.commit().await.expect("commit failed");
        }
        assert_eq!(get_modes(&object, 0..block_size).await, vec![(0..block_size, ExtentMode::Raw)]);

        // Shrink and grow without flushing the device so the journal still carries the original
        // `first_write: true` DataChecksums record; growing in-place must journal the updated
        // `first_write: false` checksum so replay succeeds.
        object.truncate(partial_size).await.expect("truncate shrink failed");
        object.truncate(grown_size).await.expect("truncate grow failed");
        assert_eq!(get_modes(&object, 0..block_size).await, vec![(0..block_size, ExtentMode::Raw)]);

        // Sync the journal without a subsequent transaction (so no `DidFlushDevice` record is
        // emitted yet), then replay from a snapshot so `ChecksumList::verify` checks block 0.
        fs.sync(SyncOptions { flush_device: true, ..Default::default() })
            .await
            .expect("sync failed");
        let snapshot = fs.device().snapshot().expect("snapshot failed");
        let replayed_fs = FxFilesystemBuilder::new()
            .barriers_enabled(false)
            .open(snapshot)
            .await
            .expect("replay open failed");
        let replayed_store = replayed_fs.root_store();
        let replayed_object =
            ObjectStore::open_object(&replayed_store, object.object_id(), HandleOptions::default())
                .await
                .expect("open_object failed");
        assert_eq!(replayed_object.get_size(), grown_size);
        let mut read_buf = replayed_object.allocate_buffer(grown_size as usize).await;
        read_buf.fill(0xff);
        let bytes_read =
            replayed_object.read_aligned(0, read_buf.as_mut()).await.expect("read_aligned failed");
        assert_eq!(bytes_read as u64, grown_size);
        let mut expected = vec![0u8; grown_size as usize];
        expected[..partial_size as usize].fill(0xab);
        assert_eq!(read_buf.to_vec(), expected);

        fsck_with_options(
            replayed_fs.clone(),
            &FsckOptions { fail_on_warning: true, ..Default::default() },
        )
        .await
        .expect("fsck_with_options failed");
        replayed_fs.close().await.expect("replayed close failed");
        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_grow_clears_graveyard_at_exact_mutation_threshold() {
        let (fs, store, file) = trim_test_setup(None).await;

        // Populate exactly `TRANSACTION_MUTATION_THRESHOLD` sparse extents so a single `shrink(0)`
        // deallocates every extent while still returning `NeedsTrim(true)` and inserting
        // `ObjectValue::Trim`.
        populate_sparse_extents(&file, 0..TRANSACTION_MUTATION_THRESHOLD as u64).await;
        let mut transaction = file.new_transaction().await.expect("new_txn");
        let needs_trim = file.shrink(&mut transaction, 0).await.expect("shrink");
        assert!(needs_trim.0);
        transaction.commit().await.expect("commit shrink");
        assert_eq!(file.get_properties().await.unwrap().allocated_size, 0);
        assert_eq!(store.graveyard_entry(file.object_id()).await.unwrap(), Some(ObjectValue::Trim));

        // Growing must clear the `ObjectValue::Trim` entry even though 0 extents remain to trim.
        file.truncate(4096).await.expect("grow");
        assert_eq!(file.get_size(), 4096);
        assert_eq!(file.get_properties().await.unwrap().allocated_size, 0);
        assert_eq!(store.graveyard_entry(file.object_id()).await.unwrap(), None);

        fsck_volume(&fs, store.store_object_id(), None).await.expect("fsck");
        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_trim_before_grow_disarms_abort_guard_after_trim() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let held_reservations = fuchsia_sync::Mutex::new(Vec::new());
        let commits = AtomicUsize::new(0);
        let (fs, store, file, mut hooks) = trim_test_setup_with_hooks().await;

        populate_and_defer_trim(&file, 0).await;
        // Hold `truncate_guard`: if `overwrite` spuriously queues a `Message::Trim` after the trim
        // already finished, the graveyard worker will block on `truncate_guard` and `flush()` below
        // will not complete.
        let truncate_guard = fs.truncate_guard(store.store_object_id(), file.object_id()).await;

        // Exhaust space on commit #2 (the final trim commit inside `trim_before_grow`) so
        // `overwrite` fails with `NoSpace` *after* all trimming and graveyard cleanup committed.
        let fs_ref = &fs;
        let held_ref = &held_reservations;
        let commits_ref = &commits;
        hooks.set_post_commit(move || {
            if commits_ref.fetch_add(1, Ordering::Relaxed) + 1 == 2 {
                held_ref.lock().push(fs_ref.allocator().reserve_with(None, |limit| limit));
            }
        });
        let mut overwrite_buf = store.device().allocate_buffer(4096).await;
        overwrite_buf.as_mut_ptr_slice().fill(0xCC);
        let res = file
            .overwrite(
                0,
                overwrite_buf.as_mut(),
                OverwriteOptions { allow_allocations: true, ..Default::default() },
            )
            .await;
        hooks.set_post_commit(|| {});
        held_reservations.lock().clear();

        assert!(
            matches!(&res, Err(e) if FxfsError::NoSpace.matches(e)),
            "Expected NoSpace, got: {:?}",
            res
        );
        assert_eq!(file.get_properties().await.unwrap().allocated_size, 0);
        assert_eq!(store.graveyard_entry(file.object_id()).await.unwrap(), None);

        // Must complete immediately while `truncate_guard` is still held, proving no spurious
        // `Message::Trim` was queued after `trim_before_grow` committed its final batch.
        fs.graveyard().flush().await;
        drop(truncate_guard);

        drop(hooks);
        fsck_volume(&fs, store.store_object_id(), None).await.expect("fsck");
        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_allocate_after_dropped_truncate_trims_and_syncs_overwrite_ranges() {
        let (fs, store, file, mut hooks) = trim_test_setup_with_hooks().await;

        // Populate CoW extents (1..210) followed by Overwrite extents (210..225) so Batch 0 of
        // `truncate(0)` trims 1..201 and leaves both CoW and Overwrite extents untrimmed.
        populate_sparse_extents(&file, 1..210).await;
        for i in 210..225u64 {
            file.allocate((i * 8192)..(i * 8192 + 4096)).await.expect("allocate");
        }
        let mut marker = file.allocate_buffer(4096).await;
        marker.as_mut_ptr_slice().fill(0xBB);
        file.write_or_append(Some(224 * 8192), marker.as_ref()).await.expect("write marker");

        let truncate_guard = fs.truncate_guard(store.store_object_id(), file.object_id()).await;
        drop_at_nth_commit(&mut hooks, &fs, 2, file.truncate(0)).await;
        assert_eq!(file.get_size(), 0);
        assert!(file.overwrite_ranges_is_empty());
        assert_eq!(store.graveyard_entry(file.object_id()).await.unwrap(), Some(ObjectValue::Trim));

        // `allocate` past `old_size` must trim all leftover extents before scanning `store.tree`,
        // avoiding data resurrection and keeping in-memory `overwrite_ranges` in sync.
        file.allocate(0..225 * 8192).await.expect("allocate after dropped truncate");
        assert_eq!(store.graveyard_entry(file.object_id()).await.unwrap(), None);
        assert_eq!(
            file.read_bytes(205 * 8192..205 * 8192 + 4096).await.unwrap().as_ref(),
            &[0u8; 4096]
        );
        assert_eq!(
            file.read_bytes(224 * 8192..224 * 8192 + 4096).await.unwrap().as_ref(),
            &[0u8; 4096]
        );
        let ranges: Vec<_> =
            file.with_overwrite_ranges(|r| r.unwrap().overlap(0..225 * 8192).collect());
        assert_eq!(ranges, vec![super::RangeType::Overwrite(0..225 * 8192)]);

        drop(truncate_guard);
        drop(hooks);
        fsck_volume(&fs, store.store_object_id(), None).await.expect("fsck");
        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_allocate_reopened_after_interrupted_truncate_trims_overwrite_extents() {
        let (fs, store, file, mut hooks) = trim_test_setup_with_hooks().await;

        let last_offset = 424 * 8192;
        for i in 0..425u64 {
            file.allocate((i * 8192)..(i * 8192 + 4096)).await.expect("allocate");
        }
        {
            let mut buf = file.allocate_buffer(4096).await;
            buf.as_mut_ptr_slice().fill(0x55);
            let mut transaction = file.new_transaction().await.expect("new_txn");
            file.multi_overwrite(
                &mut transaction,
                AttributeId::DATA,
                &[last_offset..last_offset + 4096],
                buf.as_mut(),
            )
            .await
            .expect("multi_overwrite");
            transaction.commit().await.expect("commit");
        }

        let truncate_guard = fs.truncate_guard(store.store_object_id(), file.object_id()).await;
        drop_at_nth_commit(&mut hooks, &fs, 2, file.truncate(0)).await;
        assert_eq!(file.get_size(), 0);
        assert!(file.get_properties().await.unwrap().allocated_size > 4096);
        assert_eq!(store.graveyard_entry(file.object_id()).await.unwrap(), Some(ObjectValue::Trim));
        assert!(has_overwrite_extents_flag(&store, file.object_id()).await);

        // Reopening while the graveyard Trim entry is pending skips untrimmed overwrite extents
        // past EOF. Calling `allocate` over a previously-written overwrite extent must trim all
        // untrimmed extents first rather than skipping them (which would leave `overwrite_ranges`
        // stale and expose pre-truncate data).
        let reopened = ObjectStore::open_object(&store, file.object_id(), HandleOptions::default())
            .await
            .expect("open_object");
        assert_eq!(reopened.get_size(), 0);
        assert!(reopened.overwrite_ranges_is_empty());

        let new_size = last_offset + 4096;
        reopened
            .allocate(last_offset..new_size)
            .await
            .expect("allocate after interrupted truncate");
        assert_eq!(reopened.get_size(), new_size);
        assert_eq!(reopened.get_properties().await.unwrap().allocated_size, 4096);
        assert_eq!(store.graveyard_entry(reopened.object_id()).await.unwrap(), None);
        assert_eq!(
            reopened.with_overwrite_ranges(|r| r.unwrap().overlap(0..new_size).collect::<Vec<_>>()),
            vec![
                super::RangeType::Cow(0..last_offset),
                super::RangeType::Overwrite(last_offset..new_size),
            ]
        );
        assert!(has_overwrite_extents_flag(&store, reopened.object_id()).await);

        {
            let mut read_buf = reopened.allocate_buffer(4096).await;
            read_buf.as_mut_ptr_slice().fill(0xFF);
            assert_eq!(
                reopened.read_aligned(last_offset, read_buf.as_mut()).await.expect("read"),
                4096
            );
            assert_eq!(read_buf.to_vec(), vec![0u8; 4096]);
        }
        fsck_volume(&fs, store.store_object_id(), None).await.expect("fsck after allocate");

        drop(reopened);
        drop(truncate_guard);
        drop(hooks);
        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_write_or_append_write_attr_and_unlinked_grow_trim_leftover_extents() {
        let (fs, store, file, mut hooks) = trim_test_setup_with_hooks().await;

        // 1. `write_or_append` growing past `old_size` must trim leftover extents and clear
        //    `ObjectValue::Trim`.
        populate_and_defer_trim(&file, 0).await;
        let mut buf = file.allocate_buffer(4096).await;
        buf.as_mut_ptr_slice().fill(0xDD);
        file.write_or_append(Some(450 * 8192), buf.as_ref()).await.expect("write_or_append");
        assert_eq!(file.get_size(), 450 * 8192 + 4096);
        assert_eq!(file.get_properties().await.unwrap().allocated_size, 4096);
        assert_eq!(store.graveyard_entry(file.object_id()).await.unwrap(), None);
        assert_eq!(
            file.read_bytes(449 * 8192..449 * 8192 + 4096).await.unwrap().as_ref(),
            &[0u8; 4096]
        );

        // 2. `write_attr` growing an attribute that has untrimmed extents from a prior dropped
        //    shrink must trim the leftover extents and clear `ObjectValue::Trim`.
        let attr_id = AttributeId(10);
        populate_large_attr(&file, attr_id, 0xAA).await;
        let truncate_guard = fs.truncate_guard(store.store_object_id(), file.object_id()).await;
        drop_at_nth_commit(&mut hooks, &fs, 2, file.write_attr(attr_id, &[0xBBu8; 100])).await;
        assert_eq!(store.graveyard_entry(file.object_id()).await.unwrap(), Some(ObjectValue::Trim));

        file.write_attr(attr_id, &[0xCCu8; 200]).await.expect("growing write_attr");
        assert_eq!(file.read_attr(attr_id).await.unwrap().unwrap().as_ref(), &[0xCCu8; 200]);
        assert_eq!(file.get_properties().await.unwrap().allocated_size, 8192);
        assert_eq!(store.graveyard_entry(file.object_id()).await.unwrap(), None);
        drop(truncate_guard);

        // 3. Growing an unlinked open file (`ObjectValue::Some` in graveyard) after a deferred
        //    shrink must still trim leftover extents while preserving `ObjectValue::Some`.
        file.truncate(0).await.expect("truncate to 0");
        let root_dir =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open root");
        {
            let mut transaction = store
                .new_transaction(
                    lock_keys![
                        LockKey::object(store.store_object_id(), root_dir.object_id()),
                        LockKey::object(store.store_object_id(), file.object_id()),
                    ],
                    Options::default(),
                )
                .await
                .expect("unlink txn");
            replace_child(&mut transaction, None, (&root_dir, "trim_test"))
                .await
                .expect("replace_child");
            store.add_to_graveyard(&mut transaction, file.object_id());
            transaction.commit().await.expect("commit unlink");
        }
        assert_eq!(store.graveyard_entry(file.object_id()).await.unwrap(), Some(ObjectValue::Some));

        populate_sparse_extents(&file, 1..251).await;
        {
            let mut transaction = file.new_transaction().await.expect("shrink txn");
            assert!(file.shrink(&mut transaction, 0).await.expect("shrink").0);
            transaction.commit().await.expect("commit shrink");
        }
        assert_eq!(store.graveyard_entry(file.object_id()).await.unwrap(), Some(ObjectValue::Some));

        file.truncate(250 * 8192 + 4096).await.expect("grow unlinked file");
        assert_eq!(file.get_properties().await.unwrap().allocated_size, 4096);
        assert_eq!(
            file.read_bytes(249 * 8192..249 * 8192 + 4096).await.unwrap().as_ref(),
            &[0u8; 4096]
        );
        assert_eq!(store.graveyard_entry(file.object_id()).await.unwrap(), Some(ObjectValue::Some));

        drop(hooks);
        fsck_volume(&fs, store.store_object_id(), None).await.expect("fsck");
        fs.close().await.expect("close failed");
    }
}
