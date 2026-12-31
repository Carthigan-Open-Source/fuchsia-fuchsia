// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::drop_event::DropEvent;
use crate::errors::FxfsError;
use crate::lsm_tree::merge::Merger;
use crate::lsm_tree::types::Item;
use crate::object_handle::{ObjectHandle, ReadObjectHandle};
use crate::object_store::data_object_handle::{
    AllocatedRanges, DataObjectHandle, DataObjectState, FileExtent,
};
use crate::object_store::extent_record::{ExtentMode, ExtentValue};
use crate::object_store::object_record::{
    AttributeKey, FsverityMetadata, ObjectKey, ObjectKeyData, ObjectValue,
};
use crate::object_store::transaction::{AssocObj, Mutation, ObjectStoreMutation, Transaction};
use crate::object_store::{
    AttributeId, FxfsDataKey, LocalHandleOwner, RootDigest, StoreObjectHandle, VOLUME_DATA_KEY_ID,
};
use crate::range::RangeExt;
use anyhow::{Error, anyhow, bail, ensure};
use event_listener::EventListener;
use fidl_fuchsia_io as fio;
use fsverity_merkle::{
    FsVerityDescriptor, FsVerityDescriptorRaw, FsVerityHash, FsVerityHasher, FsVerityHasherOptions,
    MerkleTree, MerkleTreeBuilder, Sha256Hash, Sha512Hash,
};
use futures::TryStreamExt;
use fxfs_crypto::XtsKey;
use fxfs_trace::trace;
use std::cmp::min;
use std::fmt;
use std::ops::Range;
use storage_ptr_slice::PtrByteSlice;
use storage_units::BlockSize;
use zerocopy::FromBytes;

/// Information needed to register an fsverity-enabled file with the block driver pager.
pub struct FsverityDriverInfo {
    /// Logical byte size of the file (`AttributeId::DATA`).
    pub size: u64,
    /// Allocated data extents (`AttributeId::DATA`), sorted by logical offset. Any unallocated
    /// ranges within `0..size` are sparse zero-filled holes.
    pub data_extents: Vec<FileExtent>,
    /// Byte length of the on-disk fsverity metadata (`AttributeId::FSVERITY_MERKLE`), which is
    /// block-aligned and starts at offset 0.
    pub metadata_size: u64,
    /// Allocated metadata extents (`AttributeId::FSVERITY_MERKLE`), sorted by logical offset and
    /// contiguously covering `0..metadata_size`.
    pub metadata_extents: Vec<FileExtent>,
    /// Unwrapped 64-byte two-key `FxfsCipher` key if the file is encrypted, or `None` if
    /// unencrypted.
    pub raw_key: Option<XtsKey>,
}

impl fmt::Debug for FsverityDriverInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FsverityDriverInfo")
            .field("size", &self.size)
            .field("data_extents", &self.data_extents)
            .field("metadata_size", &self.metadata_size)
            .field("metadata_extents", &self.metadata_extents)
            .field("encrypted", &self.raw_key.is_some())
            .finish()
    }
}

#[derive(Debug)]
pub struct FsverityStateInner {
    root_digest: RootDigest,
    salt: Vec<u8>,
    // TODO(b/309656632): This should store the entire merkle tree and not just the leaf nodes.
    // Potentially store a pager-backed vmo instead of passing around a boxed array.
    merkle_tree: Box<[u8]>,
    metadata: FsverityMetadata,
}

impl FsverityStateInner {
    pub fn new(
        root_digest: RootDigest,
        salt: Vec<u8>,
        merkle_tree: Box<[u8]>,
        metadata: FsverityMetadata,
    ) -> Self {
        Self { root_digest, salt, merkle_tree, metadata }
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
        metadata: FsverityMetadata,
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

        Ok((
            Self::new(root_digest, descriptor.salt().to_vec(), leaves.into_boxed_slice(), metadata),
            hasher,
        ))
    }
}

/// Serializes `tree`'s non-root levels (top-down, block-padded) followed by a block-padded
/// `FsVerityDescriptorRaw` for `AttributeId::FSVERITY_MERKLE`.
pub(crate) fn serialize_verity_tree(
    block_size: BlockSize,
    file_size: u64,
    hash_alg: fio::HashAlgorithm,
    salt: &[u8],
    tree: &MerkleTree,
) -> Result<Vec<u8>, Error> {
    // This will include a block for the root layer, which will be used to house the descriptor.
    let tree_data_len = tree
        .levels()
        .iter()
        .map(|layer| block_size.align_up(layer.len() as u64).unwrap() as usize)
        .sum();
    let mut merkle_tree_data = Vec::<u8>::with_capacity(tree_data_len);
    let root_len = tree.root().len();
    // Iterating from the top layers down to the leaves.
    for layer in tree.levels().iter().rev() {
        // Skip the root layer.
        if layer.len() <= root_len {
            continue;
        }
        merkle_tree_data.extend_from_slice(layer);
        // Pad to the end of the block.
        let padded_size = block_size.align_up(merkle_tree_data.len() as u64).unwrap() as usize;
        merkle_tree_data.resize(padded_size, 0);
    }

    // Zero the last block, then write the descriptor to the start of it.
    let descriptor_offset = merkle_tree_data.len();
    merkle_tree_data.resize(descriptor_offset + block_size.get() as usize, 0);
    let descriptor =
        FsVerityDescriptorRaw::new(hash_alg, block_size.get(), file_size, tree.root(), salt)?;
    descriptor.write_to_slice(&mut merkle_tree_data[descriptor_offset..])?;
    Ok(merkle_tree_data)
}

impl<S: LocalHandleOwner> DataObjectHandle<S> {
    pub fn is_verified_file(&self) -> bool {
        matches!(
            *self.state.lock(),
            DataObjectState::Verity(_) | DataObjectState::VerityUnloaded(..)
        )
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
    fn set_fsverity_state_started(&self) -> Result<(), Error> {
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
            other @ (DataObjectState::Verity(_) | DataObjectState::VerityUnloaded(..)) => {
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
    fn set_fsverity_state_pending(&self, descriptor: FsverityStateInner) {
        let mut state = self.state.lock();
        let old_state =
            std::mem::replace(&mut *state, DataObjectState::Standard(AllocatedRanges::empty()));
        match old_state {
            DataObjectState::VerityStarted(ranges) => {
                *state = DataObjectState::VerityPending(ranges, Box::new(descriptor));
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

    /// Reads the on-disk fs-verity Merkle tree for `descriptor` and validates it against the root
    /// digest.
    ///
    /// Returns:
    /// - `Ok(FsverityStateInner)` if the Merkle tree was read and verified.
    /// - `Err(_)` on I/O, missing encryption key (`FxfsError::NoKey`), inconsistency, or Merkle
    ///   tree integrity errors (`FxfsError::IntegrityError`).
    #[trace(name = DataObjectHandle::load_fsverity_state, "oid" => self.object_id())]
    async fn load_fsverity_state(
        &self,
        descriptor: &FsverityMetadata,
    ) -> Result<FsverityStateInner, Error> {
        let (metadata, hasher) = match descriptor {
            FsverityMetadata::Internal(root_digest, salt) => {
                let merkle_tree = self
                    .read_attr(AttributeId::FSVERITY_MERKLE)
                    .await?
                    .ok_or_else(|| anyhow!(FxfsError::Inconsistent))?;
                let metadata = FsverityStateInner {
                    root_digest: root_digest.clone(),
                    salt: salt.clone(),
                    merkle_tree,
                    metadata: descriptor.clone(),
                };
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
                FsverityStateInner::from_ptr_slice(data, self.block_size(), descriptor.clone())?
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
        Ok(metadata)
    }

    /// Transitions a newly opened handle from `DataObjectState::Standard` to
    /// `DataObjectState::VerityUnloaded`, deferring Merkle tree loading and validation until the
    /// first data read or `get_descriptor` call so metadata and unlink operations (including on
    /// locked fscrypt files) do not perform Merkle I/O or require the encryption key.
    ///
    /// # Panics
    ///
    /// Panics if the prior state was not `DataObjectState::Standard(_)`.
    pub(crate) fn set_fsverity_state_some(&self, descriptor: FsverityMetadata) {
        let mut state = self.state.lock();
        assert!(matches!(*state, DataObjectState::Standard(_)));
        *state = DataObjectState::VerityUnloaded(Box::new(descriptor), None);
    }

    /// Loads and validates the fs-verity Merkle tree if this handle is in
    /// `DataObjectState::VerityUnloaded`. Concurrent callers wait on the `Option<DropEvent>` while
    /// a load is in flight rather than duplicating it; if the loading task fails or is cancelled,
    /// the event is cleared and waiting callers are woken.
    pub async fn ensure_fsverity_loaded(&self) -> Result<(), Error> {
        enum Action {
            Load(Box<FsverityMetadata>),
            Wait(EventListener),
        }
        loop {
            let action = {
                let mut state = self.state.lock();
                match &mut *state {
                    DataObjectState::VerityUnloaded(descriptor, loading @ None) => {
                        *loading = Some(DropEvent::new());
                        Action::Load(descriptor.clone())
                    }
                    DataObjectState::VerityUnloaded(_, Some(event)) => Action::Wait(event.listen()),
                    _ => return Ok(()),
                }
            };
            match action {
                Action::Wait(listener) => listener.await,
                Action::Load(descriptor) => {
                    let guard = scopeguard::guard((), |()| {
                        let old_event = {
                            let mut state = self.state.lock();
                            match &mut *state {
                                DataObjectState::VerityUnloaded(_, loading) => loading.take(),
                                _ => None,
                            }
                        };
                        drop(old_event);
                    });
                    let metadata = Box::pin(self.load_fsverity_state(&descriptor)).await?;
                    let old = {
                        let mut state = self.state.lock();
                        let old = std::mem::replace(
                            &mut *state,
                            DataObjectState::Verity(Box::new(metadata)),
                        );
                        debug_assert!(matches!(old, DataObjectState::VerityUnloaded(_, Some(_))));
                        old
                    };
                    scopeguard::ScopeGuard::into_inner(guard);
                    drop(old);
                    return Ok(());
                }
            }
        }
    }

    /// Verifies contents of `buffer` against the corresponding hashes in the stored merkle tree.
    /// `offset` is the logical offset in the file that `buffer` starts at. Fails on non
    /// fsverity-enabled files.
    ///
    /// # Panics
    ///
    /// Panics if `offset` is not block-aligned.
    pub(super) fn verify_data(
        &self,
        mut offset: usize,
        buffer: PtrByteSlice<'_>,
    ) -> Result<(), Error> {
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
            DataObjectState::VerityUnloaded(..) => {
                unreachable!("ensure_fsverity_loaded must be called before verify_data")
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

    /// Returns the fs-verity verification options and root hash for this file, or `Ok(None)` if
    /// fs-verity is not enabled. If the handle is in `DataObjectState::VerityUnloaded`, lazily
    /// loads and validates the Merkle tree first.
    pub async fn get_descriptor(
        &self,
    ) -> Result<Option<(fio::VerificationOptions, Vec<u8>)>, Error> {
        self.ensure_fsverity_loaded().await?;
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
                Ok(Some((options, root_hash)))
            }
            DataObjectState::VerityUnloaded(..) => {
                unreachable!("ensure_fsverity_loaded must be called before get_descriptor")
            }
            _ => Ok(None),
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
        let merkle_tree_data =
            serialize_verity_tree(self.block_size(), self.get_size(), hash_alg, salt, &tree)?;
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
        self.enable_verity_impl(options, false, |_| async { Ok(()) }, |_| {}).await
    }

    /// Like [`Self::enable_verity`], but collects [`FsverityDriverInfo`] from the uncommitted
    /// transaction and runs `prepare` before committing, then invokes `on_commit` synchronously
    /// inside `Transaction::commit_with_callback` while holding the object write lock.
    ///
    /// If `prepare` or the final commit fails, the transaction is aborted and `on_commit` is never
    /// called.
    #[trace]
    pub async fn enable_verity_with_driver_info<T, Fut>(
        &self,
        options: fio::VerificationOptions,
        prepare: impl FnOnce(Option<FsverityDriverInfo>) -> Fut,
        on_commit: impl FnOnce(&T) + Send,
    ) -> Result<T, Error>
    where
        T: Send,
        Fut: Future<Output = Result<T, Error>>,
    {
        self.enable_verity_impl(options, true, prepare, on_commit).await
    }

    async fn enable_verity_impl<T, Fut>(
        &self,
        options: fio::VerificationOptions,
        collect_driver_info: bool,
        prepare: impl FnOnce(Option<FsverityDriverInfo>) -> Fut,
        on_commit: impl FnOnce(&T) + Send,
    ) -> Result<T, Error>
    where
        T: Send,
        Fut: Future<Output = Result<T, Error>>,
    {
        // Driver-paged fsverity currently requires 4KiB blocks; reject unsupported block sizes
        // here rather than enabling verity on files that cannot be served by the driver pager.
        ensure!(self.block_size() == BlockSize::SIZE_4KIB, FxfsError::NotSupported);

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
        let metadata_size = merkle_tree.len() as u64;
        let fsverity_metadata = FsverityMetadata::F2fs(0..metadata_size);
        let descriptor_decoded =
            FsVerityDescriptor::new(&merkle_tree[..], self.block_size().get() as usize)?;
        let descriptor = FsverityStateInner {
            root_digest,
            salt,
            merkle_tree: descriptor_decoded.leaf_digests()?.into(),
            metadata: fsverity_metadata.clone(),
        };
        self.set_fsverity_state_pending(descriptor);
        transaction.add_with_object(
            self.store().store_object_id(),
            Mutation::replace_or_insert_object(
                ObjectKey::attribute(self.object_id(), AttributeId::DATA, AttributeKey::Attribute),
                ObjectValue::verified_attribute(self.get_size(), fsverity_metadata),
            ),
            AssocObj::Borrowed(self),
        );

        let driver_info = if collect_driver_info {
            self.handle
                .collect_fsverity_driver_info(
                    self.attribute_id(),
                    self.get_size(),
                    metadata_size,
                    Some(&transaction),
                )
                .await?
        } else {
            None
        };
        let prepared = prepare(driver_info).await?;
        let prepared = transaction
            .commit_with_callback(move |_| {
                on_commit(&prepared);
                prepared
            })
            .await?;
        scopeguard::ScopeGuard::into_inner(state_guard);
        Ok(prepared)
    }

    /// Returns the number of 4 KiB blocks in this verified file's `FsverityMetadata::F2fs(0..end)`
    /// metadata attribute (`Some(0)` for an empty verified file), or `None` if the file is not
    /// verified or does not use block-aligned 4 KiB `F2fs` metadata starting at offset 0.
    pub fn fsverity_f2fs_metadata_blocks(&self) -> Option<u32> {
        if !self.is_verified_file() {
            return None;
        }
        if self.get_size() == 0 {
            return Some(0);
        }
        let block_size = self.block_size();
        if block_size != BlockSize::SIZE_4KIB {
            return None;
        }
        let state = self.state.lock();
        let metadata = match &*state {
            DataObjectState::Verity(inner) => &inner.metadata,
            DataObjectState::VerityUnloaded(metadata, _) => metadata.as_ref(),
            _ => return None,
        };
        match metadata {
            FsverityMetadata::F2fs(range)
                if range.start == 0 && range.end > 0 && block_size.is_aligned(range.end) =>
            {
                u32::try_from(range.end / block_size.get()).ok()
            }
            _ => None,
        }
    }

    /// Returns whether this verified file uses a metadata and encryption key format supported by
    /// the block driver pager (`4 KiB` blocks, `FsverityMetadata::F2fs(0..end)` within
    /// `max_metadata_size` or empty file, and unencrypted or two-key `EncryptionKey::Fxfs`).
    ///
    /// Does not unwrap keys, so this can be called on locked fscrypt files without failing. Legacy
    /// pre-v69 `FxfsSingleKey`, `FscryptInoLblk*`, oversized metadata, and
    /// `FsverityMetadata::Internal` files return `Ok(false)` so callers can fall back to in-process
    /// verification.
    ///
    /// TODO(https://fxbug.dev/596715773): Remove fallback once single-key XTS is removed (and
    /// inline-encrypted fsverity is supported by the driver pager).
    pub async fn supports_driver_fsverity(&self, max_metadata_size: u64) -> Result<bool, Error> {
        let Some(metadata_blocks) = self.fsverity_f2fs_metadata_blocks() else {
            return Ok(false);
        };
        if metadata_blocks == 0 {
            return Ok(true);
        }
        if u64::from(metadata_blocks) * self.block_size().get() > max_metadata_size {
            return Ok(false);
        }
        self.handle.has_fxfs_two_key().await
    }

    /// Returns data and Merkle extent mappings needed to register this verified file with the block
    /// driver pager, or `Ok(None)` if the file is not verified or uses a configuration unsupported
    /// by the driver pager (e.g. non-4KiB blocks, empty file, legacy/F2FS-offset verity metadata,
    /// or inline encryption).
    pub async fn fsverity_driver_info(&self) -> Result<Option<FsverityDriverInfo>, Error> {
        // Check `DataObjectState` first. Once a file reaches `Verity`, its size, data extents,
        // Merkle attribute extents, and encryption key are immutable for the lifetime of the
        // object, so we can query the LSM tree without acquiring `LockKey::object` (which callers
        // such as `FxVolume::open_file_by_id` may already hold as a non-reentrant read lock).
        let Some(metadata_blocks) = self.fsverity_f2fs_metadata_blocks() else {
            return Ok(None);
        };
        if metadata_blocks == 0 {
            return Ok(None);
        }
        let metadata_size = u64::from(metadata_blocks) * self.block_size().get();
        self.handle
            .collect_fsverity_driver_info(self.attribute_id(), self.get_size(), metadata_size, None)
            .await
    }
}

impl<S: LocalHandleOwner> StoreObjectHandle<S> {
    /// Collects [`FsverityDriverInfo`] for `size` bytes of `data_attribute_id` and `metadata_size`
    /// bytes of `AttributeId::FSVERITY_MERKLE`, folding in any uncommitted Merkle extent mutations
    /// staged in `transaction` when called before committing `enable_verity`.
    pub async fn collect_fsverity_driver_info(
        &self,
        data_attribute_id: AttributeId,
        size: u64,
        metadata_size: u64,
        transaction: Option<&Transaction<'_>>,
    ) -> Result<Option<FsverityDriverInfo>, Error> {
        let block_size = self.block_size();
        if block_size != BlockSize::SIZE_4KIB
            || size == 0
            || metadata_size == 0
            || !block_size.is_aligned(metadata_size)
        {
            return Ok(None);
        }

        let (expected_key_id, raw_key) = match self.unwrap_fxfs_data_key().await? {
            FxfsDataKey::Unencrypted => (VOLUME_DATA_KEY_ID, None),
            FxfsDataKey::Encrypted { key_id, key } => (key_id, Some(key)),
            FxfsDataKey::Unsupported => return Ok(None),
        };

        let aligned_data_size = block_size.align_up(size).ok_or(FxfsError::OutOfRange)?;
        let layer_set = self.store().tree.layer_set();
        let mut merger = layer_set.merger();
        let Some(data_extents) = self
            .collect_driver_extents(
                &mut merger,
                data_attribute_id,
                aligned_data_size,
                expected_key_id,
            )
            .await?
        else {
            return Ok(None);
        };
        let Some(mut metadata_extents) = self
            .collect_driver_extents(
                &mut merger,
                AttributeId::FSVERITY_MERKLE,
                metadata_size,
                expected_key_id,
            )
            .await?
        else {
            return Ok(None);
        };

        if let Some(transaction) = transaction {
            let store_object_id = self.store().store_object_id();
            for txn_mutation in transaction.mutations() {
                if txn_mutation.object_id != store_object_id {
                    continue;
                }
                if let Mutation::ObjectStore(ObjectStoreMutation {
                    item:
                        Item {
                            key:
                                ObjectKey {
                                    object_id,
                                    data:
                                        ObjectKeyData::Attribute(
                                            AttributeId::FSVERITY_MERKLE,
                                            AttributeKey::Extent(extent_key),
                                        ),
                                },
                            value: ObjectValue::Extent(extent_value),
                            ..
                        },
                    ..
                }) = &txn_mutation.mutation
                {
                    if *object_id != self.object_id() || extent_key.start >= metadata_size {
                        continue;
                    }
                    if !self.push_driver_extent(
                        &mut metadata_extents,
                        &extent_key.0,
                        extent_value,
                        metadata_size,
                        expected_key_id,
                    )? {
                        return Ok(None);
                    }
                }
            }
        }

        // Ensure `AttributeId::FSVERITY_MERKLE` is contiguously backed over `0..metadata_size`.
        let mut expected_offset = 0;
        for ext in &metadata_extents {
            if ext.logical_offset() != expected_offset {
                return Ok(None);
            }
            expected_offset = ext.logical_range().end;
        }
        if expected_offset != metadata_size {
            return Ok(None);
        }

        Ok(Some(FsverityDriverInfo {
            size,
            data_extents,
            metadata_size,
            metadata_extents,
            raw_key,
        }))
    }

    /// Collects initialized physical extents for `attribute_id` up to `aligned_limit`, returning
    /// `Ok(None)` if any extent uses a `key_id` different from `expected_key_id`.
    async fn collect_driver_extents(
        &self,
        merger: &mut Merger<'_, ObjectKey, ObjectValue>,
        attribute_id: AttributeId,
        aligned_limit: u64,
        expected_key_id: u64,
    ) -> Result<Option<Vec<FileExtent>>, Error> {
        let stream = self.extent_stream(merger, attribute_id).await?;
        let mut stream = std::pin::pin!(stream);
        let mut extents = Vec::new();
        while let Some((logical_range, extent_value)) = stream.try_next().await? {
            if logical_range.start >= aligned_limit {
                break;
            }
            if !self.push_driver_extent(
                &mut extents,
                &logical_range,
                &extent_value,
                aligned_limit,
                expected_key_id,
            )? {
                return Ok(None);
            }
        }
        Ok(Some(extents))
    }

    /// Validates and appends the initialized physical run(s) of a single extent up to
    /// `aligned_limit`. Returns `Ok(false)` if the extent uses a `key_id` other than
    /// `expected_key_id`.
    fn push_driver_extent(
        &self,
        extents: &mut Vec<FileExtent>,
        logical_range: &Range<u64>,
        extent_value: &ExtentValue,
        aligned_limit: u64,
        expected_key_id: u64,
    ) -> Result<bool, Error> {
        let block_size = self.block_size();
        if let ExtentValue::Some { device_offset, mode, key_id } = extent_value {
            ensure!(
                logical_range.start < logical_range.end
                    && block_size.is_aligned(logical_range)
                    && block_size.is_aligned(*device_offset),
                FxfsError::Inconsistent
            );
            if *key_id != expected_key_id {
                return Ok(false);
            }
            let logical_start = logical_range.start;
            let logical_end = min(logical_range.end, aligned_limit);
            match mode {
                ExtentMode::OverwritePartial(bitmap) => {
                    let block_count = ((logical_end - logical_start) / block_size) as usize;
                    let mut run_start: Option<usize> = None;
                    for i in 0..=block_count {
                        let is_init =
                            if i < block_count { bitmap.get(i).unwrap_or(false) } else { false };
                        match (run_start, is_init) {
                            (None, true) => run_start = Some(i),
                            (Some(start_idx), false) => {
                                let start_off = start_idx as u64 * block_size.get();
                                let end_off = i as u64 * block_size.get();
                                let dev_start = device_offset
                                    .checked_add(start_off)
                                    .ok_or(FxfsError::Inconsistent)?;
                                let dev_end = device_offset
                                    .checked_add(end_off)
                                    .ok_or(FxfsError::Inconsistent)?;
                                extents.push(FileExtent::new(
                                    logical_start + start_off,
                                    dev_start..dev_end,
                                )?);
                                run_start = None;
                            }
                            _ => {}
                        }
                    }
                }
                ExtentMode::Raw | ExtentMode::Cow(_) | ExtentMode::Overwrite => {
                    let len = logical_end - logical_start;
                    let dev_end = device_offset.checked_add(len).ok_or(FxfsError::Inconsistent)?;
                    extents.push(FileExtent::new(logical_start, *device_offset..dev_end)?);
                }
            }
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use crate::errors::FxfsError;
    use crate::filesystem::{FxFilesystem, FxFilesystemBuilder, OpenFxFilesystem};
    use crate::fsck::{fsck, fsck_volume};
    use crate::hooks::Hooks;
    use crate::object_handle::{ObjectHandle, ReadObjectHandle, WriteObjectHandle};
    use crate::object_store::data_object_handle::tests::{TEST_DEVICE_BLOCK_SIZE, test_filesystem};
    use crate::object_store::data_object_handle::{FileExtent, WRITE_ATTR_BATCH_SIZE};
    use crate::object_store::object_record::{FsverityMetadata, ObjectKey, ObjectValue};
    use crate::object_store::transaction::{Mutation, Options, lock_keys};
    use crate::object_store::volume::root_volume;
    use crate::object_store::{
        AttributeId, AttributeKey, Directory, HandleOptions, LockKey, NewChildStoreOptions,
        ObjectStore, StoreOptions,
    };
    use anyhow::anyhow;
    use fidl_fuchsia_io as fio;
    use fsverity_merkle::{
        FsVerityDescriptor, FsVerityDescriptorRaw, FsVerityHasher, FsVerityHasherOptions,
        MerkleTree,
    };
    use fxfs_insecure_crypto::new_insecure_crypt;
    use std::sync::Arc;
    use storage_device::DeviceHolder;
    use storage_device::fake_device::FakeDevice;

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
        let (verity_info, root_hash) = object.get_descriptor().await.unwrap().unwrap();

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

        // Reopening succeeds (Merkle tree loading is deferred), and reading data or descriptor
        // fails closed with `IntegrityError`.
        let handle =
            ObjectStore::open_object(&fs.root_store(), object_id, HandleOptions::default())
                .await
                .expect("open_object failed");
        assert!(handle.is_verified_file());
        let mut buf = handle.allocate_buffer(fs.block_size().get() as usize).await;
        let err = handle.read_aligned(0, buf.as_mut()).await.expect_err("read_aligned must fail");
        assert!(FxfsError::IntegrityError.matches(&err), "unexpected read error: {err:?}");
        let err = handle.get_descriptor().await.expect_err("get_descriptor must fail");
        assert!(FxfsError::IntegrityError.matches(&err), "unexpected descriptor error: {err:?}");
        drop(buf);
        drop(handle);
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
    async fn test_enable_verity_drop_safety() {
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

    #[fuchsia::test]
    async fn test_fsverity_driver_info() {
        let fs: OpenFxFilesystem = test_filesystem().await;
        let store = fs.root_store();
        let block_size = fs.block_size().get();

        // Create a sparse/partially-overwritten verified file with a non-block-aligned tail.
        let object_id = {
            let mut transaction = store
                .new_transaction(lock_keys![], Options::default())
                .await
                .expect("new_transaction failed");
            let object = ObjectStore::create_object(
                &store,
                &mut transaction,
                HandleOptions::default(),
                None,
            )
            .await
            .expect("create_object failed");
            transaction.commit().await.unwrap();

            object.allocate(0..3 * block_size).await.expect("allocate failed");
            let mut block_buf = object.allocate_buffer(2 * block_size as usize).await;
            block_buf.subslice_mut(0..block_size as usize).fill(0x11);
            block_buf.subslice_mut(block_size as usize..2 * block_size as usize).fill(0x33);
            let mut transaction = object.new_transaction().await.expect("new_transaction failed");
            object
                .multi_overwrite(
                    &mut transaction,
                    AttributeId::DATA,
                    &[0..block_size, 2 * block_size..3 * block_size],
                    block_buf.as_mut(),
                )
                .await
                .expect("multi_overwrite failed");
            transaction.commit().await.expect("commit multi_overwrite failed");

            let mut tail_buf = object.allocate_buffer(100).await;
            tail_buf.fill(0x44);
            object
                .write_or_append(Some(3 * block_size), tail_buf.as_ref())
                .await
                .expect("write tail failed");

            object
                .enable_verity(fio::VerificationOptions {
                    hash_algorithm: Some(fio::HashAlgorithm::Sha256),
                    salt: Some(vec![1, 2, 3, 4]),
                    ..Default::default()
                })
                .await
                .expect("enable_verity failed");
            object.object_id()
        };

        let reopened = ObjectStore::open_object(&store, object_id, HandleOptions::default())
            .await
            .expect("open_object failed");
        assert!(reopened.is_verified_file());

        let info = reopened
            .fsverity_driver_info()
            .await
            .expect("fsverity_driver_info failed")
            .expect("expected driver info");

        assert_eq!(info.size, 3 * block_size + 100);
        assert_eq!(info.metadata_size, 2 * block_size);
        assert!(info.raw_key.is_none());
        let (verity_opts, root_hash) = reopened.get_descriptor().await.unwrap().unwrap();

        let logical_ranges: Vec<_> =
            info.data_extents.iter().map(|ext| ext.logical_range()).collect();
        assert!(
            logical_ranges
                .iter()
                .all(|range| range.end <= block_size || range.start >= 2 * block_size),
            "uninitialized OverwritePartial block in data_extents: {logical_ranges:?}",
        );

        let enc_store = root_volume(fs.clone())
            .await
            .expect("root_volume failed")
            .new_volume(
                "enc",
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
        let enc_id = {
            let mut transaction = enc_store
                .new_transaction(lock_keys![], Options::default())
                .await
                .expect("new_transaction failed");
            let enc_obj = ObjectStore::create_object(
                &enc_store,
                &mut transaction,
                HandleOptions::default(),
                None,
            )
            .await
            .expect("create_object failed");
            transaction.commit().await.unwrap();
            let mut buf = enc_obj.allocate_buffer(block_size as usize).await;
            buf.fill(0x55);
            enc_obj.write_or_append(Some(0), buf.as_ref()).await.expect("write failed");
            enc_obj
                .enable_verity(fio::VerificationOptions {
                    hash_algorithm: Some(fio::HashAlgorithm::Sha256),
                    salt: Some(vec![9, 8, 7, 6]),
                    ..Default::default()
                })
                .await
                .expect("enable_verity failed");
            enc_obj.object_id()
        };

        // Clearing `key_manager` before opening confirms `open_object()` does not populate it.
        enc_store.key_manager.clear();
        let enc_reopened = ObjectStore::open_object(&enc_store, enc_id, HandleOptions::default())
            .await
            .expect("open_object failed");
        assert!(enc_reopened.is_verified_file());
        assert!(enc_store.key_manager.get(enc_id).await.unwrap().is_none());
        let enc_info = enc_reopened
            .fsverity_driver_info()
            .await
            .expect("fsverity_driver_info failed")
            .expect("expected encrypted driver info");
        assert!(enc_info.raw_key.is_some());
        assert!(enc_store.key_manager.get(enc_id).await.unwrap().is_none());

        // Empty verified files have no pages to fault in and return `None`.
        let empty_id = {
            let mut transaction = store
                .new_transaction(lock_keys![], Options::default())
                .await
                .expect("new_transaction failed");
            let empty = ObjectStore::create_object(
                &store,
                &mut transaction,
                HandleOptions::default(),
                None,
            )
            .await
            .expect("create_object failed");
            transaction.commit().await.unwrap();
            empty
                .enable_verity(fio::VerificationOptions {
                    hash_algorithm: Some(fio::HashAlgorithm::Sha256),
                    salt: Some(vec![]),
                    ..Default::default()
                })
                .await
                .expect("enable_verity on empty file failed");
            empty.object_id()
        };
        let empty_reopened = ObjectStore::open_object(&store, empty_id, HandleOptions::default())
            .await
            .expect("open_object failed");
        assert!(empty_reopened.fsverity_driver_info().await.unwrap().is_none());

        // Legacy `Internal` metadata and non-zero-offset `F2fs` metadata are unsupported by the
        // driver pager and must return `Ok(None)`.
        let merkle_bytes = reopened
            .read_attr(AttributeId::FSVERITY_MERKLE)
            .await
            .expect("read_attr")
            .expect("merkle attr missing");
        let leaves = FsVerityDescriptor::new(&merkle_bytes[..], block_size as usize)
            .expect("descriptor")
            .leaf_digests()
            .expect("leaf_digests");

        // 1. Non-zero-offset `F2fs` metadata (`block_size..3 * block_size`).
        {
            let mut shifted = vec![0u8; block_size as usize + merkle_bytes.len()];
            shifted[block_size as usize..].copy_from_slice(&merkle_bytes);
            reopened
                .write_attr(AttributeId::FSVERITY_MERKLE, &shifted)
                .await
                .expect("write_attr shifted merkle");
            let mut transaction = store
                .new_transaction(
                    lock_keys![LockKey::object(store.store_object_id(), object_id)],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            transaction.add(
                store.store_object_id(),
                Mutation::replace_or_insert_object(
                    ObjectKey::attribute(object_id, AttributeId::DATA, AttributeKey::Attribute),
                    ObjectValue::verified_attribute(
                        3 * block_size + 100,
                        FsverityMetadata::F2fs(block_size..shifted.len() as u64),
                    ),
                ),
            );
            transaction.commit().await.unwrap();
            let reopened_shifted =
                ObjectStore::open_object(&store, object_id, HandleOptions::default())
                    .await
                    .expect("open_object shifted failed");
            assert!(reopened_shifted.fsverity_driver_info().await.unwrap().is_none());
        }

        // 2. Legacy `Internal` metadata (leaf digests stored in `AttributeId::FSVERITY_MERKLE`).
        {
            reopened
                .write_attr(AttributeId::FSVERITY_MERKLE, &leaves)
                .await
                .expect("write_attr leaves");
            let mut transaction = store
                .new_transaction(
                    lock_keys![LockKey::object(store.store_object_id(), object_id)],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            transaction.add(
                store.store_object_id(),
                Mutation::replace_or_insert_object(
                    ObjectKey::attribute(object_id, AttributeId::DATA, AttributeKey::Attribute),
                    ObjectValue::verified_attribute(
                        3 * block_size + 100,
                        FsverityMetadata::Internal(
                            super::RootDigest::Sha256(root_hash.try_into().unwrap()),
                            verity_opts.salt.unwrap_or_default(),
                        ),
                    ),
                ),
            );
            transaction.commit().await.unwrap();
            let reopened_internal =
                ObjectStore::open_object(&store, object_id, HandleOptions::default())
                    .await
                    .expect("open_object internal failed");
            assert!(reopened_internal.fsverity_driver_info().await.unwrap().is_none());
        }

        fs.close().await.expect("Close failed");
    }

    #[fuchsia::test]
    async fn test_open_locked_fscrypt_verity_file() {
        let fs: OpenFxFilesystem = test_filesystem().await;
        let crypt = Arc::new(new_insecure_crypt());
        let store = root_volume(fs.clone())
            .await
            .expect("root_volume failed")
            .new_volume(
                "enc_locked_verity",
                NewChildStoreOptions {
                    options: StoreOptions { crypt: Some(crypt.clone()), ..StoreOptions::default() },
                    ..NewChildStoreOptions::default()
                },
            )
            .await
            .expect("new_volume failed");

        const USER_WRAPPING_KEY_ID: [u8; 16] = [7; 16];
        crypt.add_wrapping_key(USER_WRAPPING_KEY_ID, [0x42; 32].into()).expect("add key failed");

        let block_size = fs.block_size().get() as usize;
        let payload: Vec<u8> = (0..(2 * block_size + 100)).map(|i| (i % 251) as u8).collect();
        let verity_options = fio::VerificationOptions {
            hash_algorithm: Some(fio::HashAlgorithm::Sha256),
            salt: Some(vec![1, 2, 3, 4]),
            ..Default::default()
        };

        let (object_id, expected_descriptor) = {
            let mut transaction = store
                .new_transaction(lock_keys![], Options::default())
                .await
                .expect("new_transaction failed");
            let object = ObjectStore::create_object(
                &store,
                &mut transaction,
                HandleOptions::default(),
                Some(USER_WRAPPING_KEY_ID.into()),
            )
            .await
            .expect("create_object failed");
            transaction.commit().await.unwrap();

            let mut buf = object.allocate_buffer(payload.len()).await;
            buf.copy_from_slice(&payload);
            object.write_or_append(Some(0), buf.as_ref()).await.expect("write failed");
            object.enable_verity(verity_options.clone()).await.expect("enable_verity failed");
            let expected_descriptor = object.get_descriptor().await.unwrap().unwrap();
            (object.object_id(), expected_descriptor)
        };

        // Evict the user wrapping key and clear Fxfs's key manager cache so lazy loading will see
        // `FxfsError::NoKey` when trying to decrypt `AttributeId::FSVERITY_MERKLE`.
        crypt.forget_wrapping_key(&USER_WRAPPING_KEY_ID).expect("forget key failed");
        store.key_manager().clear();

        let locked_handle = ObjectStore::open_object(&store, object_id, HandleOptions::default())
            .await
            .expect("open_object on locked fscrypt verity file must succeed");
        let locked_handle_for_descriptor =
            ObjectStore::open_object(&store, object_id, HandleOptions::default())
                .await
                .expect("second open_object on locked fscrypt verity file must succeed");

        assert!(locked_handle.is_verified_file());
        assert_eq!(locked_handle.get_size(), payload.len() as u64);
        assert_eq!(
            locked_handle.get_properties().await.expect("get_properties").data_attribute_size,
            payload.len() as u64
        );

        let err = locked_handle.allocate(0..block_size as u64).await.expect_err("allocate");
        assert!(FxfsError::AccessDenied.matches(&err), "unexpected allocate error: {err:?}");
        let err = locked_handle.truncate(0).await.expect_err("truncate");
        assert!(FxfsError::AccessDenied.matches(&err), "unexpected truncate error: {err:?}");
        let err = locked_handle.enable_verity(verity_options).await.expect_err("enable_verity");
        assert!(FxfsError::AlreadyExists.matches(&err), "unexpected enable_verity error: {err:?}");

        let mut aligned_buf = locked_handle.allocate_buffer(3 * block_size).await;
        let err = locked_handle.read_aligned(0, aligned_buf.as_mut()).await.expect_err("read");
        assert!(FxfsError::NoKey.matches(&err), "unexpected read_aligned error: {err:?}");
        let err = locked_handle.read_bytes(0..payload.len() as u64).await.expect_err("read_bytes");
        assert!(FxfsError::NoKey.matches(&err), "unexpected read_bytes error: {err:?}");
        let err = locked_handle.get_descriptor().await.expect_err("get_descriptor");
        assert!(FxfsError::NoKey.matches(&err), "unexpected get_descriptor error: {err:?}");
        let err = locked_handle.fsverity_driver_info().await.expect_err("fsverity_driver_info");
        assert!(FxfsError::NoKey.matches(&err), "unexpected fsverity_driver_info error: {err:?}");

        // Unlock without reopening either handle: `fsverity_driver_info`, `read_aligned`,
        // `read_bytes`, and `get_descriptor` should all lazily recover and validate verity state.
        crypt.add_wrapping_key(USER_WRAPPING_KEY_ID, [0x42; 32].into()).expect("re-add key failed");

        assert!(locked_handle.fsverity_driver_info().await.expect("driver info").is_some());
        let read = locked_handle
            .read_aligned(0, aligned_buf.as_mut())
            .await
            .expect("read_aligned after unlock failed");
        assert_eq!(read, payload.len());
        let mut actual = vec![0u8; payload.len()];
        aligned_buf.subslice(0..payload.len()).copy_to_slice(&mut actual);
        assert_eq!(actual, payload);
        assert_eq!(
            &*locked_handle.read_bytes(0..payload.len() as u64).await.expect("read_bytes"),
            payload.as_slice()
        );
        assert_eq!(
            locked_handle.get_descriptor().await.expect("get_descriptor").unwrap(),
            expected_descriptor
        );

        assert_eq!(
            locked_handle_for_descriptor
                .get_descriptor()
                .await
                .expect("get_descriptor transitions VerityUnloaded")
                .unwrap(),
            expected_descriptor
        );
        assert_eq!(
            &*locked_handle_for_descriptor
                .read_bytes(0..payload.len() as u64)
                .await
                .expect("read_bytes after get_descriptor"),
            payload.as_slice()
        );

        drop(aligned_buf);
        drop(locked_handle);
        drop(locked_handle_for_descriptor);
        fsck(fs.clone()).await.expect("fsck failed");

        // Corrupt the stored Merkle tree while unlocked, then verify that opening while locked
        // succeeds and lazy loading after unlock fails closed with `IntegrityError`.
        {
            let unlocked = ObjectStore::open_object(&store, object_id, HandleOptions::default())
                .await
                .expect("open_object unlocked failed");
            let mut merkle = unlocked
                .read_attr(AttributeId::FSVERITY_MERKLE)
                .await
                .unwrap()
                .expect("merkle attr missing");
            merkle[0] = merkle[0].wrapping_add(1);
            let mut transaction = unlocked.new_transaction().await.expect("new_transaction failed");
            let mut buf = unlocked.allocate_buffer(merkle.len()).await;
            buf.copy_from_slice(&merkle);
            unlocked
                .multi_write(
                    &mut transaction,
                    AttributeId::FSVERITY_MERKLE,
                    &[0..merkle.len() as u64],
                    buf.as_mut(),
                )
                .await
                .expect("corrupt multi_write failed");
            transaction.commit().await.expect("commit failed");
        }
        crypt.forget_wrapping_key(&USER_WRAPPING_KEY_ID).expect("forget key failed");
        store.key_manager().clear();

        let locked_corrupt = ObjectStore::open_object(&store, object_id, HandleOptions::default())
            .await
            .expect("open_object while locked must still succeed");
        crypt.add_wrapping_key(USER_WRAPPING_KEY_ID, [0x42; 32].into()).expect("re-add key failed");

        let mut corrupt_buf = locked_corrupt.allocate_buffer(3 * block_size).await;
        let err = locked_corrupt
            .read_aligned(0, corrupt_buf.as_mut())
            .await
            .expect_err("corrupt merkle read_aligned must fail");
        assert!(FxfsError::IntegrityError.matches(&err), "unexpected read error: {err:?}");
        let err = locked_corrupt
            .get_descriptor()
            .await
            .expect_err("corrupt merkle get_descriptor must fail");
        assert!(FxfsError::IntegrityError.matches(&err), "unexpected descriptor error: {err:?}");

        drop(corrupt_buf);
        drop(locked_corrupt);
        fs.close().await.expect("Close failed");
    }

    #[fuchsia::test]
    async fn test_deferred_fsverity_load_coalescing_and_cancellation() {
        let fs: OpenFxFilesystem = test_filesystem().await;
        let crypt = Arc::new(new_insecure_crypt());
        let store = root_volume(fs.clone())
            .await
            .expect("root_volume failed")
            .new_volume(
                "enc_coalesce_verity",
                NewChildStoreOptions {
                    options: StoreOptions { crypt: Some(crypt.clone()), ..StoreOptions::default() },
                    ..NewChildStoreOptions::default()
                },
            )
            .await
            .expect("new_volume failed");

        const USER_WRAPPING_KEY_ID: [u8; 16] = [9; 16];
        crypt.add_wrapping_key(USER_WRAPPING_KEY_ID, [0x24; 32].into()).expect("add key failed");

        let block_size = fs.block_size().get() as usize;
        let payload: Vec<u8> = (0..(2 * block_size + 100)).map(|i| (i % 251) as u8).collect();
        let verity_options = fio::VerificationOptions {
            hash_algorithm: Some(fio::HashAlgorithm::Sha256),
            salt: Some(vec![5, 6, 7, 8]),
            ..Default::default()
        };

        let (object_id, expected_descriptor) = {
            let mut transaction = store
                .new_transaction(lock_keys![], Options::default())
                .await
                .expect("new_transaction failed");
            let object = ObjectStore::create_object(
                &store,
                &mut transaction,
                HandleOptions::default(),
                Some(USER_WRAPPING_KEY_ID.into()),
            )
            .await
            .expect("create_object failed");
            transaction.commit().await.unwrap();

            let mut buf = object.allocate_buffer(payload.len()).await;
            buf.copy_from_slice(&payload);
            object.write_or_append(Some(0), buf.as_ref()).await.expect("write failed");
            object.enable_verity(verity_options.clone()).await.expect("enable_verity failed");
            let expected_descriptor = object.get_descriptor().await.unwrap().unwrap();
            (object.object_id(), expected_descriptor)
        };

        crypt.forget_wrapping_key(&USER_WRAPPING_KEY_ID).expect("forget key failed");
        store.key_manager().clear();

        let handle1 = ObjectStore::open_object(&store, object_id, HandleOptions::default())
            .await
            .expect("open_object handle1 while locked must succeed");
        let handle2 = ObjectStore::open_object(&store, object_id, HandleOptions::default())
            .await
            .expect("open_object handle2 while locked must succeed");
        crypt.add_wrapping_key(USER_WRAPPING_KEY_ID, [0x24; 32].into()).expect("re-add key failed");

        // 1. Concurrent callers coalesce on `VerityUnloaded`'s `DropEvent` while loading.
        {
            let merkle_lock = fs
                .lock_manager()
                .write_lock(lock_keys![LockKey::object_attribute(
                    store.store_object_id(),
                    object_id,
                    AttributeId::FSVERITY_MERKLE,
                )])
                .await;
            let mut fut1 = std::pin::pin!(handle1.get_descriptor());
            assert!(futures::poll!(fut1.as_mut()).is_pending());
            let mut fut2 = std::pin::pin!(handle1.read_bytes(0..payload.len() as u64));
            assert!(futures::poll!(fut2.as_mut()).is_pending());

            assert!(matches!(
                &*handle1.state.lock(),
                super::DataObjectState::VerityUnloaded(_, Some(event))
                    if event.total_listeners() == 1
            ));
            assert!(handle1.is_verified_file());
            assert!(handle1.fsverity_driver_info().await.expect("driver info").is_some());
            let err = handle1
                .enable_verity(verity_options.clone())
                .await
                .expect_err("enable_verity while loading verity must fail");
            assert!(FxfsError::AlreadyExists.matches(&err), "unexpected error: {err:?}");

            drop(merkle_lock);
            let (desc_res, data_res) = futures::join!(fut1, fut2);
            assert_eq!(desc_res.expect("fut1 failed").unwrap(), expected_descriptor);
            assert_eq!(&*data_res.expect("fut2 failed"), payload.as_slice());
            assert!(matches!(*handle1.state.lock(), super::DataObjectState::Verity(_)));
        }

        // 2. Cancelling the in-flight loader clears the `DropEvent` and wakes waiters so a
        //    waiting caller takes over loading cleanly.
        {
            let merkle_lock = fs
                .lock_manager()
                .write_lock(lock_keys![LockKey::object_attribute(
                    store.store_object_id(),
                    object_id,
                    AttributeId::FSVERITY_MERKLE,
                )])
                .await;
            let mut fut1 = Box::pin(handle2.get_descriptor());
            assert!(futures::poll!(fut1.as_mut()).is_pending());
            let mut fut2 = std::pin::pin!(handle2.get_descriptor());
            assert!(futures::poll!(fut2.as_mut()).is_pending());
            assert!(matches!(
                &*handle2.state.lock(),
                super::DataObjectState::VerityUnloaded(_, Some(event))
                    if event.total_listeners() == 1
            ));

            drop(fut1);
            assert!(matches!(
                *handle2.state.lock(),
                super::DataObjectState::VerityUnloaded(_, None)
            ));

            assert!(futures::poll!(fut2.as_mut()).is_pending());
            assert!(matches!(
                *handle2.state.lock(),
                super::DataObjectState::VerityUnloaded(_, Some(_))
            ));

            drop(merkle_lock);
            assert_eq!(
                fut2.await.expect("waiter should succeed after takeover").unwrap(),
                expected_descriptor
            );
            assert!(matches!(*handle2.state.lock(), super::DataObjectState::Verity(_)));
        }

        drop(handle1);
        drop(handle2);
        fsck(fs.clone()).await.expect("fsck failed");
        fs.close().await.expect("Close failed");
    }

    #[fuchsia::test]
    async fn test_lazy_fsverity_internal_metadata() {
        let fs: OpenFxFilesystem = test_filesystem().await;
        let crypt = Arc::new(new_insecure_crypt());
        let store = root_volume(fs.clone())
            .await
            .expect("root_volume failed")
            .new_volume(
                "enc_internal_verity",
                NewChildStoreOptions {
                    options: StoreOptions { crypt: Some(crypt.clone()), ..StoreOptions::default() },
                    ..NewChildStoreOptions::default()
                },
            )
            .await
            .expect("new_volume failed");

        const USER_WRAPPING_KEY_ID: [u8; 16] = [11; 16];
        crypt.add_wrapping_key(USER_WRAPPING_KEY_ID, [0x33; 32].into()).expect("add key failed");

        let block_size = fs.block_size().get() as usize;
        let payload: Vec<u8> = (0..(2 * block_size + 100)).map(|i| (i % 251) as u8).collect();
        let salt = vec![3, 1, 4, 1];
        let verity_options = fio::VerificationOptions {
            hash_algorithm: Some(fio::HashAlgorithm::Sha256),
            salt: Some(salt.clone()),
            ..Default::default()
        };

        let root_dir = Directory::open(&store, store.root_directory_object_id())
            .await
            .expect("open root_dir failed");
        {
            let mut transaction = store
                .new_transaction(
                    lock_keys![LockKey::object(
                        store.store_object_id(),
                        store.root_directory_object_id(),
                    )],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            root_dir.set_wrapping_key(&mut transaction, USER_WRAPPING_KEY_ID).await.unwrap();
            transaction.commit().await.unwrap();
        }
        let root_dir = Directory::open(&store, store.root_directory_object_id())
            .await
            .expect("reopen root_dir failed");

        let (object_id, expected_descriptor) = {
            let mut transaction = store
                .new_transaction(
                    lock_keys![LockKey::object(
                        store.store_object_id(),
                        store.root_directory_object_id(),
                    )],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            let object = root_dir
                .create_child_file(&mut transaction, "internal_verity")
                .await
                .expect("create_child_file failed");
            transaction.commit().await.unwrap();

            let mut buf = object.allocate_buffer(payload.len()).await;
            buf.copy_from_slice(&payload);
            object.write_or_append(Some(0), buf.as_ref()).await.expect("write failed");
            drop(buf);

            // Populate legacy `FsverityMetadata::Internal` directly via `write_new_attr` so
            // `AttributeId::FSVERITY_MERKLE` is encrypted with `FSCRYPT_KEY_ID`.
            let tree = MerkleTree::from_data(
                &payload,
                FsVerityHasher::Sha256(FsVerityHasherOptions::new(salt.clone(), block_size)),
            );
            let root_hash: [u8; 32] = tree.root().try_into().unwrap();
            let leaves = &tree.levels()[0];
            let object_id = object.object_id();
            let transaction = store
                .new_transaction(
                    lock_keys![
                        LockKey::object_attribute(
                            store.store_object_id(),
                            object_id,
                            AttributeId::DATA,
                        ),
                        LockKey::object_attribute(
                            store.store_object_id(),
                            object_id,
                            AttributeId::FSVERITY_MERKLE,
                        ),
                        LockKey::object(store.store_object_id(), object_id),
                    ],
                    object.default_transaction_options(),
                )
                .await
                .expect("new_transaction failed");
            let mut transaction = object
                .handle
                .write_new_attr(transaction, AttributeId::FSVERITY_MERKLE, leaves)
                .await
                .expect("write_new_attr leaves failed");
            transaction.add(
                store.store_object_id(),
                Mutation::replace_or_insert_object(
                    ObjectKey::attribute(object_id, AttributeId::DATA, AttributeKey::Attribute),
                    ObjectValue::verified_attribute(
                        payload.len() as u64,
                        FsverityMetadata::Internal(super::RootDigest::Sha256(root_hash), salt),
                    ),
                ),
            );
            transaction.commit().await.expect("commit failed");
            (object_id, (verity_options, root_hash.to_vec()))
        };

        crypt.forget_wrapping_key(&USER_WRAPPING_KEY_ID).expect("forget key failed");
        store.key_manager().clear();

        let locked_handle = ObjectStore::open_object(&store, object_id, HandleOptions::default())
            .await
            .expect("open_object while locked must succeed");
        let locked_handle_for_descriptor =
            ObjectStore::open_object(&store, object_id, HandleOptions::default())
                .await
                .expect("second open_object while locked must succeed");
        assert!(locked_handle.is_verified_file());
        let mut aligned_buf = locked_handle.allocate_buffer(3 * block_size).await;
        let err = locked_handle
            .read_aligned(0, aligned_buf.as_mut())
            .await
            .expect_err("read_aligned while locked must fail");
        assert!(FxfsError::NoKey.matches(&err), "unexpected read error: {err:?}");
        let err = locked_handle
            .get_descriptor()
            .await
            .expect_err("get_descriptor while locked must fail");
        assert!(FxfsError::NoKey.matches(&err), "unexpected descriptor error: {err:?}");

        // Unlock without reopening and verify both read-first and descriptor-first paths succeed.
        crypt.add_wrapping_key(USER_WRAPPING_KEY_ID, [0x33; 32].into()).expect("re-add key");
        let read = locked_handle
            .read_aligned(0, aligned_buf.as_mut())
            .await
            .expect("read_aligned after unlock failed");
        assert_eq!(read, payload.len());
        let mut actual = vec![0u8; payload.len()];
        aligned_buf.subslice(0..payload.len()).copy_to_slice(&mut actual);
        assert_eq!(actual, payload);
        assert_eq!(
            locked_handle.get_descriptor().await.expect("get_descriptor").unwrap(),
            expected_descriptor
        );

        assert_eq!(
            locked_handle_for_descriptor
                .get_descriptor()
                .await
                .expect("get_descriptor transitions VerityUnloaded")
                .unwrap(),
            expected_descriptor
        );
        assert_eq!(
            &*locked_handle_for_descriptor
                .read_bytes(0..payload.len() as u64)
                .await
                .expect("read_bytes after get_descriptor"),
            payload.as_slice()
        );
        drop(aligned_buf);
        drop(locked_handle);
        drop(locked_handle_for_descriptor);
        fsck(fs.clone()).await.expect("fsck failed");
        fsck_volume(fs.as_ref(), store.store_object_id(), Some(crypt.clone()))
            .await
            .expect("fsck_volume failed");

        // Corrupt `FSVERITY_MERKLE` using `multi_write` so it remains encrypted under
        // `FSCRYPT_KEY_ID`, then confirm locked open succeeds and unlock loading fails closed.
        {
            let unlocked = ObjectStore::open_object(&store, object_id, HandleOptions::default())
                .await
                .expect("open_object unlocked");
            let mut merkle =
                unlocked.read_attr(AttributeId::FSVERITY_MERKLE).await.unwrap().expect("merkle");
            merkle[0] = merkle[0].wrapping_add(1);
            let mut transaction = unlocked
                .handle
                .new_transaction(AttributeId::FSVERITY_MERKLE)
                .await
                .expect("new_transaction failed");
            let aligned_len = fs.block_size().align_up(merkle.len() as u64).unwrap();
            let mut buf = unlocked.allocate_buffer(aligned_len as usize).await;
            let mut slice = buf.as_mut_ptr_slice();
            slice.subslice_mut(0..merkle.len()).copy_from_slice(&merkle);
            slice.subslice_mut(merkle.len()..slice.len()).fill(0);
            unlocked
                .multi_write(
                    &mut transaction,
                    AttributeId::FSVERITY_MERKLE,
                    &[0..aligned_len],
                    buf.as_mut(),
                )
                .await
                .expect("corrupt multi_write failed");
            transaction.commit().await.expect("commit failed");
        }
        crypt.forget_wrapping_key(&USER_WRAPPING_KEY_ID).expect("forget key failed");
        store.key_manager().clear();

        let corrupt_handle = ObjectStore::open_object(&store, object_id, HandleOptions::default())
            .await
            .expect("open_object corrupt locked Internal must succeed");
        crypt.add_wrapping_key(USER_WRAPPING_KEY_ID, [0x33; 32].into()).expect("re-add key");
        assert!(corrupt_handle.is_verified_file());
        let mut corrupt_buf = corrupt_handle.allocate_buffer(3 * block_size).await;
        let err = corrupt_handle
            .read_aligned(0, corrupt_buf.as_mut())
            .await
            .expect_err("read_aligned on corrupt Internal must fail");
        assert!(FxfsError::IntegrityError.matches(&err), "unexpected read error: {err:?}");
        let err = corrupt_handle
            .get_descriptor()
            .await
            .expect_err("get_descriptor on corrupt Internal must fail");
        assert!(FxfsError::IntegrityError.matches(&err), "unexpected descriptor error: {err:?}");
        drop(corrupt_buf);
        drop(corrupt_handle);
        fs.close().await.expect("Close failed");
    }

    #[fuchsia::test]
    async fn test_lazy_fsverity_empty_file_no_key_and_corrupt_merkle() {
        let fs: OpenFxFilesystem = test_filesystem().await;
        let crypt = Arc::new(new_insecure_crypt());
        let store = root_volume(fs.clone())
            .await
            .expect("root_volume failed")
            .new_volume(
                "enc_empty_verity",
                NewChildStoreOptions {
                    options: StoreOptions { crypt: Some(crypt.clone()), ..StoreOptions::default() },
                    ..NewChildStoreOptions::default()
                },
            )
            .await
            .expect("new_volume failed");

        const USER_WRAPPING_KEY_ID: [u8; 16] = [13; 16];
        crypt.add_wrapping_key(USER_WRAPPING_KEY_ID, [0x55; 32].into()).expect("add key failed");

        let block_size = fs.block_size().get() as usize;
        let (object_id, expected_descriptor) = {
            let mut transaction = store
                .new_transaction(lock_keys![], Options::default())
                .await
                .expect("new_transaction failed");
            let object = ObjectStore::create_object(
                &store,
                &mut transaction,
                HandleOptions::default(),
                Some(USER_WRAPPING_KEY_ID.into()),
            )
            .await
            .expect("create_object failed");
            transaction.commit().await.unwrap();
            object
                .enable_verity(fio::VerificationOptions {
                    hash_algorithm: Some(fio::HashAlgorithm::Sha256),
                    salt: Some(vec![]),
                    ..Default::default()
                })
                .await
                .expect("enable_verity failed");
            let expected_descriptor = object.get_descriptor().await.unwrap().unwrap();
            (object.object_id(), expected_descriptor)
        };

        crypt.forget_wrapping_key(&USER_WRAPPING_KEY_ID).expect("forget key failed");
        store.key_manager().clear();

        let locked_handle = ObjectStore::open_object(&store, object_id, HandleOptions::default())
            .await
            .expect("open_object on 0-byte locked verity file must succeed");
        assert!(locked_handle.is_verified_file());
        assert_eq!(locked_handle.get_size(), 0);
        let mut buf = locked_handle.allocate_buffer(block_size).await;
        let err = locked_handle.read_aligned(0, buf.as_mut()).await.expect_err("read_aligned");
        assert!(FxfsError::NoKey.matches(&err), "unexpected read_aligned error: {err:?}");
        let err = locked_handle.read_bytes(0..1).await.expect_err("read_bytes");
        assert!(FxfsError::NoKey.matches(&err), "unexpected read_bytes error: {err:?}");
        let err = locked_handle.get_descriptor().await.expect_err("get_descriptor");
        assert!(FxfsError::NoKey.matches(&err), "unexpected get_descriptor error: {err:?}");

        // Unlock without reopening and confirm 0-byte read and descriptor paths recover.
        crypt.add_wrapping_key(USER_WRAPPING_KEY_ID, [0x55; 32].into()).expect("re-add key");
        assert_eq!(locked_handle.read_aligned(0, buf.as_mut()).await.expect("read_aligned"), 0);
        assert!(locked_handle.read_bytes(0..1).await.expect("read_bytes").is_empty());
        assert_eq!(
            locked_handle.get_descriptor().await.expect("get_descriptor").unwrap(),
            expected_descriptor
        );
        drop(buf);
        drop(locked_handle);

        // Corrupt the descriptor's `root_digest` field (offset 16 in `FsVerityDescriptorRaw`:
        // version(1) + algorithm(1) + block_size_log2(1) + salt_size(1) + reserved(4) +
        // file_size(8)) so descriptor parsing succeeds and verification fails on root mismatch.
        const ROOT_DIGEST_OFFSET: usize = 16;
        let corrupt_at = |offset: usize| {
            let store = &store;
            async move {
                let unlocked = ObjectStore::open_object(store, object_id, HandleOptions::default())
                    .await
                    .expect("open_object unlocked");
                let mut merkle = unlocked
                    .read_attr(AttributeId::FSVERITY_MERKLE)
                    .await
                    .unwrap()
                    .expect("merkle");
                merkle[offset] = merkle[offset].wrapping_add(1);
                if offset == ROOT_DIGEST_OFFSET {
                    assert!(
                        FsVerityDescriptor::new(&merkle[..], block_size).is_ok(),
                        "corrupting root_digest must keep descriptor header valid"
                    );
                }
                let mut transaction =
                    unlocked.new_transaction().await.expect("new_transaction failed");
                let mut buf = unlocked.allocate_buffer(merkle.len()).await;
                buf.copy_from_slice(&merkle);
                unlocked
                    .multi_write(
                        &mut transaction,
                        AttributeId::FSVERITY_MERKLE,
                        &[0..merkle.len() as u64],
                        buf.as_mut(),
                    )
                    .await
                    .expect("corrupt multi_write failed");
                transaction.commit().await.expect("commit failed");
            }
        };

        for offset in [ROOT_DIGEST_OFFSET, 0] {
            corrupt_at(offset).await;
            crypt.forget_wrapping_key(&USER_WRAPPING_KEY_ID).expect("forget key failed");
            store.key_manager().clear();

            let handle = ObjectStore::open_object(&store, object_id, HandleOptions::default())
                .await
                .expect("open_object on 0-byte corrupt verity file must succeed");
            crypt.add_wrapping_key(USER_WRAPPING_KEY_ID, [0x55; 32].into()).expect("re-add key");
            assert!(handle.is_verified_file());
            assert_eq!(handle.get_size(), 0);
            let mut buf = handle.allocate_buffer(block_size).await;
            let err =
                handle.read_aligned(0, buf.as_mut()).await.expect_err("read_aligned must fail");
            assert!(FxfsError::IntegrityError.matches(&err), "unexpected read error: {err:?}");
            let err = handle.read_bytes(0..1).await.expect_err("read_bytes must fail");
            assert!(
                FxfsError::IntegrityError.matches(&err),
                "unexpected read_bytes error: {err:?}"
            );
            let err = handle.get_descriptor().await.expect_err("get_descriptor must fail");
            assert!(
                FxfsError::IntegrityError.matches(&err),
                "unexpected descriptor error: {err:?}"
            );
            drop(buf);
            drop(handle);
        }
        fs.close().await.expect("Close failed");
    }

    #[fuchsia::test]
    async fn test_enable_verity_with_driver_info_multi_chunk_and_rollback() {
        let device = DeviceHolder::new(FakeDevice::new(8192, TEST_DEVICE_BLOCK_SIZE));
        let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
        let root_store = fs.root_store();
        let mut transaction = root_store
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
        .expect("create_object failed");
        transaction.commit().await.expect("commit failed");

        // A 33 MiB sparse file with SHA-512 produces > `WRITE_ATTR_BATCH_SIZE` of Merkle metadata
        // across multiple transactions (committed chunks in `store.tree` plus the uncommitted tail
        // chunk in `transaction.mutations()`).
        let file_size = 33 * 1024 * 1024;
        handle.truncate(file_size).await.expect("truncate failed");
        let mut buf = handle.allocate_buffer(TEST_DEVICE_BLOCK_SIZE as usize).await;
        buf.fill(0x3C);
        handle.write_or_append(Some(0), buf.as_ref()).await.expect("write failed");

        let options = || fio::VerificationOptions {
            hash_algorithm: Some(fio::HashAlgorithm::Sha512),
            salt: Some(vec![7, 8, 9]),
            ..Default::default()
        };

        // Returning an error from `prepare` must abort the transaction without invoking
        // `on_commit` and clean up already-committed Merkle chunks via the graveyard.
        let mut on_commit_called = false;
        handle
            .enable_verity_with_driver_info(
                options(),
                |driver_info| async move {
                    let info = driver_info.expect("expected driver info before commit");
                    assert!(info.metadata_size > WRITE_ATTR_BATCH_SIZE as u64);
                    Err::<(), _>(anyhow!(FxfsError::NotSupported))
                },
                |_| {
                    on_commit_called = true;
                },
            )
            .await
            .expect_err("prepare error must abort enable_verity");
        assert!(!on_commit_called);
        assert!(!handle.is_verified_file());
        fs.graveyard().flush().await;
        assert!(handle.read_attr(AttributeId::FSVERITY_MERKLE).await.unwrap().is_none());

        // Succeeding must deliver the exact same `FsverityDriverInfo` to `prepare` (stitched from
        // committed + uncommitted Merkle extents) as `fsverity_driver_info()` returns post-commit.
        let pre_commit_info = handle
            .enable_verity_with_driver_info(
                options(),
                |driver_info| async move { Ok(driver_info.expect("expected driver info")) },
                |_| {
                    on_commit_called = true;
                },
            )
            .await
            .expect("enable_verity_with_driver_info failed");
        assert!(on_commit_called);
        assert!(handle.is_verified_file());
        assert!(pre_commit_info.metadata_size > WRITE_ATTR_BATCH_SIZE as u64);

        let post_commit_info = handle
            .fsverity_driver_info()
            .await
            .expect("fsverity_driver_info failed")
            .expect("expected post-commit driver info");
        let to_ranges = |extents: &[FileExtent]| -> Vec<_> {
            extents.iter().map(|ext| (ext.logical_range(), ext.device_range().clone())).collect()
        };
        assert_eq!(pre_commit_info.size, post_commit_info.size);
        assert_eq!(
            to_ranges(&pre_commit_info.data_extents),
            to_ranges(&post_commit_info.data_extents)
        );
        assert_eq!(pre_commit_info.metadata_size, post_commit_info.metadata_size);
        assert_eq!(
            to_ranges(&pre_commit_info.metadata_extents),
            to_ranges(&post_commit_info.metadata_extents)
        );
        assert_eq!(pre_commit_info.raw_key, post_commit_info.raw_key);

        fsck(fs.clone()).await.expect("fsck failed");
        fs.close().await.expect("close failed");
    }
}
