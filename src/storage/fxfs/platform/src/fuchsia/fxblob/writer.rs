// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Implements fuchsia.fxfs/BlobWriter for writing delivery blobs.

use crate::fuchsia::directory::FxDirectory;
use crate::fuchsia::errors::map_to_status;
use crate::fuchsia::fxblob::BlobDirectory;
use crate::fuchsia::fxblob::recompressor::Recompressor;
use crate::fuchsia::node::FxNode;
use crate::fuchsia::volume::{FxVolume, PurgeAction};
use anyhow::{Context as _, Error};
use base64::prelude::{BASE64_STANDARD, Engine as _};
use delivery_blob::compression::{
    ChunkInfo, ChunkedArchiveOptions, ChunkedDecompressor, CompressionAlgorithm,
    RAW_CHUNK_ALIGNMENT, decode_archive,
};
use delivery_blob::{DeliveryBlob, MAX_BLOB_SIZE, MINIMUM_HEADER_SIZE};
use fidl::endpoints::RequestStream as _;
use fidl_fuchsia_fxfs::{BlobWriterRequest, BlobWriterRequestStream};
use fuchsia_merkle::{BufferedMerkleRootBuilder, Hash};
use futures::TryStreamExt as _;
use fxfs::blob_metadata::{
    BlobFormat, BlobMetadata, BlobMetadataLeafHashCollector, FxfsBlobMetadataExt, MerkleLeaves,
};
use fxfs::errors::FxfsError;
use fxfs::object_handle::{ObjectHandle, ReadObjectHandle};
use fxfs::object_store::allocator::Preallocation;
use fxfs::object_store::directory::{ReplacedChild, replace_child_with_object};
use fxfs::object_store::transaction::{LockKey, lock_keys};
use fxfs::object_store::{
    DataObjectHandle, HandleOptions, ObjectDescriptor, ObjectStore, Timestamp,
};
use fxfs::round::round_up;
use fxfs_trace::{TraceFutureExt, trace_future_args};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};
use zx::Status;

static RING_BUFFER_SIZE: LazyLock<u64> = LazyLock::new(|| 64 * storage_units::page_size());

const PAYLOAD_BUFFER_FLUSH_THRESHOLD: usize = 131_072; /* 128 KiB */

/// Estimated LZ4-to-ZSTD payload ratio (numerator / denominator) plus a small fixed margin when
/// preallocating device space for ZSTD -> LZ4 recompression.  Chosen toward the lower end so an
/// occasional outlier simply falls back to regular per-flush allocation for the tail rather than
/// over-holding free space.
const LZ4_FROM_ZSTD_NUMERATOR: u64 = 3;
const LZ4_FROM_ZSTD_DENOMINATOR: u64 = 2;
const LZ4_FROM_ZSTD_MARGIN_BYTES: u64 = 16 * 1024;

/// Maximum amount of *compressed* data we'll record when we fail to decompress a chunk.
/// We use base64 encoding, so the actual storage of the data will be large (~50 KiB).
const MAX_CHUNK_DATA_ON_ERROR: usize = 32_768; /* 32 KiB */

fn on_decompression_error(
    merkle_root: Hash,
    chunk_index: usize,
    chunk_info: ChunkInfo,
    chunk_data: &[u8],
) {
    log::error!("Failed to decompress chunk {chunk_index} ({chunk_info:?}) for blob {merkle_root}");
    static RECORDED_CORRUPT_BLOB: AtomicBool = AtomicBool::new(false);
    if RECORDED_CORRUPT_BLOB.fetch_or(true, Ordering::Relaxed) == true {
        // To avoid buffering too much data in memory, we only keep the first corruption instance.
        return;
    }
    let len = std::cmp::min(chunk_data.len(), MAX_CHUNK_DATA_ON_ERROR);
    let encoded_chunk = BASE64_STANDARD.encode(&chunk_data[..len]);
    fxfs::metrics::detail().record_child("delivery_blob_corruption", |node| {
        node.record_string("merkle_root", &String::from(merkle_root));
        node.record_int("chunk_index", chunk_index as i64);
        node.record_int("compressed_length", chunk_info.compressed_range.len() as i64);
        node.record_int("decompressed_length", chunk_info.decompressed_range.len() as i64);
        node.record_string("chunk_data", encoded_chunk);
    });
}

enum Stage {
    Writing(DataObjectHandle<FxVolume>),
    Complete,
}

impl Stage {
    fn complete(&mut self) {
        if matches!(std::mem::replace(self, Stage::Complete), Stage::Complete) {
            panic!("Called complete twice!");
        }
    }

    fn handle(&self) -> &DataObjectHandle<FxVolume> {
        match self {
            Stage::Writing(handle) => handle,
            Stage::Complete => panic!("Tried to access handle after completion"),
        }
    }
}

/// Format for which a blob should be written to storage via `BlobWriter`.
///
/// Note that this only applies to blobs written by Fxblob at runtime; blobs in a flashed image may
/// be in a different format.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BlobStorageFormat {
    /// The blob will be written uncompressed.
    Uncompressed,
    /// Compressed delivery blobs will be re-compressed to the chunked-compression V3 format with
    /// Zstd. Uncompressed delivery blobs will still be written uncompressed.
    Zstd,
    /// Compressed delivery blobs will be re-compressed to the chunked-compression V3 format with
    /// LZ4. Uncompressed delivery blobs will still be written uncompressed.
    Lz4,
    /// The blob will be written in the format that it's received.
    DeliveryBlob,
}

/// Represents an RFC-0207 compliant delivery blob that is being written. Used to implement the
/// fuchsia.fxfs/BlobWriter protocol (see [`Self::handle_requests`]).
///
/// Once all data for the delivery blob has been written, the calculated Merkle root is verified
/// against [`Self::hash`]. On success, the blob is added under the [`Self::parent`] directory.
pub struct DeliveryBlobWriter {
    /// The expected hash for this blob. **MUST** match the Merkle root from [`Self::tree_builder`].
    hash: Hash,
    /// The parent directory we will add this blob to once verified.
    parent: Arc<FxDirectory>,
    /// Either Stage::Writing with an associated Handle to this blob within the filesystem, or
    /// Stage::Complete once the blob has finished writing.
    stage: Stage,
    /// Format for which a blob should be written to storage.
    storage_format: BlobStorageFormat,
    /// Ring buffer used for the fuchsia.fxfs/BlobWriter protocol. Initialized when
    /// [`Self::get_vmo`] is called.
    ring_buffer: Option<RingBuffer>,
    /// Temporary buffer used to copy data from [`Self::ring_buffer`].
    buffer: Vec<u8>,
    /// The header for this delivery blob. Decoded once we have enough data.
    header: Option<DeliveryBlob>,
    /// The Merkle tree builder for this blob. Once the Merkle tree is complete, the root hash of
    /// the blob is verified, before storing the Merkle tree as part of the blob's metadata.
    tree_builder: BufferedMerkleRootBuilder<BlobMetadataLeafHashCollector>,
    /// Streaming decompressor used to calculate the Merkle tree of compressed delivery blobs.
    /// Initialized once the seek table has been decoded and verified.
    decompressor: Option<ChunkedDecompressor>,
    /// Validated seek table metadata for compressed passthrough writes, cached during
    /// [`Self::decode_archive_header`] so [`Self::generate_metadata`] doesn't re-parse it.
    parsed_seek_table: Option<ParsedSeekTable>,
    /// State for re-compressing a blob into a different compressed format. Only set when
    /// `storage_format` requires re-compression.
    recompressor: Option<Recompressor>,
    /// Buffer holding bytes ready to be written to storage.
    write_buffer: Vec<u8>,
    /// How many bytes from `write_buffer` have been written to disk so far.
    payload_persisted: u64,
    /// Remaining bytes we know (or estimate) will still be written to storage, set once headers
    /// are decoded.  Blobs at or below `PAYLOAD_BUFFER_FLUSH_THRESHOLD` leave this at 0 because
    /// they already flush as a single extent.
    prealloc_remaining: u64,
    /// In-memory preallocated device run carved from the allocator for sequential flushes.
    preallocation: Option<Preallocation>,
}

impl DeliveryBlobWriter {
    /// Creates a new object in the `parent` object store that manages writing the blob `hash`.
    /// After the blob is fully written and verified, it will be added as an entry under `parent`.
    /// If this object is dropped before the blob is fully written/verified, it will be tombstoned.
    pub(crate) async fn new(
        parent: &Arc<BlobDirectory>,
        hash: Hash,
        storage_format: BlobStorageFormat,
    ) -> Result<Self, Error> {
        let parent = parent.directory().clone();
        let store = parent.store();
        let keys = lock_keys![LockKey::object(store.store_object_id(), parent.object_id())];
        let mut transaction = store
            .new_transaction(keys, Default::default())
            .await
            .context("Failed to create transaction.")?;
        let handle = ObjectStore::create_object(
            parent.volume(),
            &mut transaction,
            // Checksums are redundant for blobs, which are already content-verified.
            HandleOptions { skip_checksums: true, ..Default::default() },
            None,
        )
        .await
        .context("Failed to create object.")?;
        // Add the object to the graveyard so that it's cleaned up if we crash.
        store.add_to_graveyard(&mut transaction, handle.object_id());
        transaction.commit().await.context("Failed to commit transaction.")?;
        Ok(Self {
            hash,
            parent,
            stage: Stage::Writing(handle),
            storage_format,
            ring_buffer: None,
            buffer: Vec::with_capacity(PAYLOAD_BUFFER_FLUSH_THRESHOLD),
            header: None,
            tree_builder: BufferedMerkleRootBuilder::new(BlobMetadataLeafHashCollector::new()),
            decompressor: None,
            parsed_seek_table: None,
            recompressor: None,
            write_buffer: Vec::new(),
            payload_persisted: 0,
            prealloc_remaining: 0,
            preallocation: None,
        })
    }
}

impl Drop for DeliveryBlobWriter {
    /// Tombstone the object if we didn't finish writing the blob or the hash didn't match.
    fn drop(&mut self) {
        self.preallocation = None;
        if let Stage::Writing(handle) = &self.stage {
            let store = handle.store();
            store
                .filesystem()
                .ensure_local()
                .graveyard()
                .queue_tombstone_object(store.store_object_id(), handle.object_id());
        }
    }
}

impl DeliveryBlobWriter {
    fn header(&self) -> &DeliveryBlob {
        self.header.as_ref().unwrap()
    }

    fn ring_buffer(&self) -> &RingBuffer {
        self.ring_buffer.as_ref().unwrap()
    }

    async fn flush_write_buffer(&mut self, is_final: bool) -> Result<(), Error> {
        let handle = self.stage.handle();
        let block_size = handle.block_size();
        let flush_threshold =
            std::cmp::max(block_size.get() as usize, PAYLOAD_BUFFER_FLUSH_THRESHOLD);
        if !is_final && self.write_buffer.len() < flush_threshold {
            return Ok(());
        }
        let len = if is_final {
            self.write_buffer.len()
        } else {
            block_size.align_down(self.write_buffer.len() as u64) as usize
        };
        if len == 0 {
            if is_final {
                self.preallocation = None;
                self.prealloc_remaining = 0;
            }
            return Ok(());
        }
        let aligned_len = block_size.align_up(len as u64).ok_or(FxfsError::OutOfRange)? as usize;
        async {
            let mut transfer_buf = handle.allocate_buffer(aligned_len).await;
            {
                fxfs_trace::duration!("BlobWriter::flush_copy", "len" => len);
                transfer_buf
                    .as_mut()
                    .subslice_mut(..len)
                    .copy_from_slice(&self.write_buffer[..len]);
                transfer_buf.as_mut().subslice_mut(len..).fill(0);
            }

            let new_persisted =
                self.payload_persisted.checked_add(len as u64).ok_or(FxfsError::OutOfRange)?;
            let offset = self.payload_persisted;
            let range = offset..offset + aligned_len as u64;

            if !is_final && self.preallocation.as_ref().is_none_or(Preallocation::is_empty) {
                if let Some(prealloc_len) = block_size
                    .align_up(self.prealloc_remaining)
                    .filter(|&prealloc_len| prealloc_len > aligned_len as u64)
                {
                    let store = handle.store();
                    if let Ok(prealloc) = store
                        .filesystem()
                        .ensure_local()
                        .allocator()
                        .preallocate(store.store_object_id(), prealloc_len)
                        .trace(trace_future_args!("BlobWriter::preallocate", "len" => prealloc_len))
                        .await
                    {
                        if !prealloc.is_empty() {
                            self.preallocation = Some(prealloc);
                        }
                    }
                }
            }

            let mut transaction =
                handle.new_transaction().await.context("Failed to create transaction.")?;
            handle
                .multi_write_with_preallocation(
                    &mut transaction,
                    handle.attribute_id(),
                    self.preallocation.as_mut(),
                    std::slice::from_ref(&range),
                    transfer_buf.as_mut(),
                )
                .trace(trace_future_args!("BlobWriter::multi_write", "len" => aligned_len))
                .await
                .context("Failed to write data to object handle.")?;
            handle.txn_update_size(&mut transaction, new_persisted).await?;
            transaction
                .commit()
                .trace(trace_future_args!("BlobWriter::flush_commit"))
                .await
                .context("Failed to commit transaction.")?;

            self.prealloc_remaining = self.prealloc_remaining.saturating_sub(aligned_len as u64);
            if is_final {
                self.preallocation = None;
                self.prealloc_remaining = 0;
            }
            self.write_buffer.drain(..len);
            self.payload_persisted = new_persisted;
            Ok(())
        }
        .trace(trace_future_args!("BlobWriter::flush", "len" => len, "is_final" => is_final))
        .await
    }

    fn headers_decoded(&self) -> bool {
        self.header
            .as_ref()
            .is_some_and(|header| !header.is_compressed || self.decompressor.is_some())
    }

    /// Returns true if the delivery blob payload should be written directly to storage without
    /// transcoding (either because the incoming delivery blob is uncompressed or because
    /// `self.storage_format` is `BlobStorageFormat::DeliveryBlob`).
    fn is_passthrough(&self) -> bool {
        !self.header().is_compressed || self.storage_format == BlobStorageFormat::DeliveryBlob
    }

    /// Updates the Merkle tree and stages output bytes (or queues chunks for recompression) for a
    /// single decompressed chunk.
    fn process_decompressed_chunk(&mut self, chunk: &[u8]) {
        {
            fxfs_trace::duration!("BlobWriter::merkle", "len" => chunk.len());
            self.tree_builder.write(chunk);
        }
        match self.storage_format {
            BlobStorageFormat::DeliveryBlob => unreachable!(),
            BlobStorageFormat::Uncompressed => {
                self.write_buffer.extend_from_slice(chunk);
            }
            BlobStorageFormat::Zstd | BlobStorageFormat::Lz4 => {
                self.recompressor.as_mut().unwrap().write(chunk);
            }
        }
    }

    /// Feeds `input_slice` into `self.decompressor` and processes any resulting decompressed
    /// chunks.
    fn decompress_slice(&mut self, input_slice: &[u8]) -> Result<(), Error> {
        let mut decompressor = self.decompressor.take().unwrap();
        let res = {
            fxfs_trace::duration!("BlobWriter::decompress", "in_len" => input_slice.len());
            decompressor.update(input_slice, &mut |chunk| {
                self.process_decompressed_chunk(chunk);
            })
        };
        self.decompressor = Some(decompressor);
        res.context("Failed to decompress archive")?;
        Ok(())
    }

    /// Drains completed chunks from `self.recompressor` in strict chunk order, appending them to
    /// `self.write_buffer` and flushing to storage once the flush threshold is reached.
    ///
    /// When `drain_all` is false, this drains any already-completed chunks at the head of the
    /// queue and blocks only while the number of in-flight chunks is at or above the bounded
    /// per-writer limit, allowing background workers to keep running across `BytesReady` calls.
    async fn drain_recompressor(&mut self, drain_all: bool) -> Result<(), Error> {
        while let Some(recompressor) = self.recompressor.as_mut() {
            if !recompressor.drain_next(&mut self.write_buffer, drain_all).await? {
                break;
            }
            if drain_all && !recompressor.has_in_flight() {
                break;
            }
            self.flush_write_buffer(/*is_final=*/ false).await?;
        }
        Ok(())
    }

    /// Writes payload bytes that are already in `self.write_buffer` (where the last `new_bytes_len`
    /// bytes were newly added) directly to storage without transcoding.
    async fn write_passthrough_payload(&mut self, new_bytes_len: usize) -> Result<(), Error> {
        let new_bytes = &self.write_buffer[self.write_buffer.len() - new_bytes_len..];
        if !new_bytes.is_empty() {
            if self.header().is_compressed {
                fxfs_trace::duration!("BlobWriter::decompress", "in_len" => new_bytes.len());
                self.decompressor
                    .as_mut()
                    .unwrap()
                    .update(new_bytes, &mut |chunk| {
                        fxfs_trace::duration!("BlobWriter::merkle", "len" => chunk.len());
                        self.tree_builder.write(chunk);
                    })
                    .context("Failed to decompress archive")?;
            } else {
                fxfs_trace::duration!("BlobWriter::merkle", "len" => new_bytes.len());
                self.tree_builder.write(new_bytes);
            }
            self.flush_write_buffer(/*is_final=*/ false).await?;
        }
        Ok(())
    }

    /// Decompresses payload bytes from `self.buffer`, optionally re-compresses them into
    /// `self.write_buffer`, and flushes ready bytes to storage.
    async fn write_transcoded_payload(&mut self) -> Result<(), Error> {
        let buffer = std::mem::take(&mut self.buffer);
        let mut buf_offset = 0;
        let res = async {
            while buf_offset < buffer.len() {
                let step = match self.decompressor.as_ref().unwrap().bytes_needed_for_next_chunk() {
                    Some(needed) => std::cmp::min(buffer.len() - buf_offset, needed),
                    None => buffer.len() - buf_offset,
                };
                let input_slice = &buffer[buf_offset..buf_offset + step];
                buf_offset += step;

                self.decompress_slice(input_slice)?;
                if self.recompressor.is_some() {
                    self.drain_recompressor(/*drain_all=*/ false).await?;
                } else {
                    self.flush_write_buffer(/*is_final=*/ false).await?;
                }
            }
            Ok::<(), Error>(())
        }
        .await;
        self.buffer = buffer;
        self.buffer.clear();
        res
    }

    fn generate_metadata(&mut self, hashes: MerkleLeaves) -> Result<(BlobMetadata, u64), Error> {
        if !self.header().is_compressed || self.storage_format == BlobStorageFormat::Uncompressed {
            let uncompressed_size = self.stage.handle().get_size();
            return Ok((
                BlobMetadata { merkle_leaves: hashes, format: BlobFormat::Uncompressed },
                uncompressed_size,
            ));
        }
        let decompressor = self.decompressor.as_ref().unwrap();
        if decompressor.seek_table().is_empty() {
            return Ok((BlobMetadata::empty(), 0));
        }
        let (format, uncompressed_size) = match self.storage_format {
            BlobStorageFormat::Uncompressed => unreachable!(),
            BlobStorageFormat::Zstd => {
                let recompressor = self.recompressor.take().unwrap();
                (
                    BlobFormat::ChunkedZstd {
                        chunk_size: ChunkedArchiveOptions::V3_CHUNK_SIZE as u64,
                        compressed_offsets: recompressor.compressed_offsets,
                    },
                    recompressor.uncompressed_size,
                )
            }
            BlobStorageFormat::Lz4 => {
                let recompressor = self.recompressor.take().unwrap();
                (
                    BlobFormat::ChunkedLz4WithRawChunks {
                        chunk_size: ChunkedArchiveOptions::V3_CHUNK_SIZE as u64,
                        compressed_offsets: recompressor.compressed_offsets,
                    },
                    recompressor.uncompressed_size,
                )
            }
            BlobStorageFormat::DeliveryBlob => {
                let ParsedSeekTable { uncompressed_size, chunk_size, compressed_offsets } =
                    self.parsed_seek_table.take().unwrap();
                let format = match decompressor.algorithm() {
                    CompressionAlgorithm::Zstd => {
                        BlobFormat::ChunkedZstd { chunk_size, compressed_offsets }
                    }
                    CompressionAlgorithm::Lz4 => {
                        BlobFormat::ChunkedLz4WithRawChunks { chunk_size, compressed_offsets }
                    }
                };
                (format, uncompressed_size)
            }
        };
        Ok((BlobMetadata { merkle_leaves: hashes, format }, uncompressed_size))
    }

    async fn complete(&mut self) -> Result<(), Error> {
        if self.header.is_none() || !self.buffer.is_empty() {
            return Err(FxfsError::IntegrityError).context("Incomplete delivery blob header");
        }
        if self.header().is_compressed {
            let Some(decompressor) = &self.decompressor else {
                return Err(FxfsError::IntegrityError).context("Incomplete archive header");
            };
            if !decompressor.is_complete() {
                return Err(FxfsError::IntegrityError)
                    .context("Archive decompressor did not finish all chunks");
            }
        }

        // Finish building Merkle tree and verify the hash matches the filename.
        let (root, hashes) = {
            fxfs_trace::duration!("BlobWriter::merkle_complete");
            std::mem::replace(
                &mut self.tree_builder,
                BufferedMerkleRootBuilder::new(BlobMetadataLeafHashCollector::new()),
            )
            .complete()
        };
        if root != self.hash {
            return Err(FxfsError::IntegrityError).with_context(|| {
                format!(
                    "Calculated Merkle root ({root}) does not match given hash ({}).",
                    self.hash
                )
            });
        }

        // Compress any trailing uncompressed bytes and drain all in-flight recompression work.
        if let Some(recompressor) = &mut self.recompressor {
            recompressor.submit_trailing();
        }
        self.drain_recompressor(/*drain_all=*/ true).await?;
        self.flush_write_buffer(/*is_final=*/ true).await?;

        // Free temporary buffers and compression state before metadata generation and directory
        // replacement transactions.
        self.ring_buffer = None;
        self.buffer = Vec::new();
        self.write_buffer = Vec::new();

        // Write metadata to disk.
        let (metadata, uncompressed_size) =
            self.generate_metadata(hashes).context("Failed to generate metadata for blob.")?;
        self.decompressor = None;
        self.recompressor = None;
        metadata
            .write_to(self.stage.handle(), uncompressed_size)
            .trace(trace_future_args!("BlobWriter::write_metadata"))
            .await
            .context("Failed to write blob metadata")?;

        let name = format!("{}", self.hash);
        let (volume, store, object_id) = {
            let handle = self.stage.handle();
            (handle.owner().clone(), handle.store(), handle.object_id())
        };
        let dir = volume
            .cache()
            .get(store.root_directory_object_id())
            .unwrap()
            .into_any()
            .downcast::<BlobDirectory>()
            .expect("Expected blob directory");

        let mut transaction = dir
            .directory()
            .directory()
            .acquire_context_for_replace(None, &name, false, &[])
            .await
            .context("Failed to acquire context for replacement.")?
            .transaction;

        store.remove_from_graveyard(&mut transaction, object_id);

        let replacing = match replace_child_with_object(
            &mut transaction,
            Some((object_id, ObjectDescriptor::File)),
            (dir.directory().directory(), &name),
            0,
            false,
            Timestamp::now(),
        )
        .await
        .context("Replacing child failed.")?
        {
            ReplacedChild::None => None,
            ReplacedChild::Object(old) => Some(old),
            _ => return Err(FxfsError::Inconsistent.into()),
        };

        let mut replaced_open_blob = false;
        transaction
            .commit_with_callback(|_| {
                self.stage.complete();
                if replacing.is_some() {
                    self.parent.did_remove(&name);
                }
                self.parent.did_add(&name, None);
                if let Some(old_id) = replacing {
                    let cache = self.parent.volume().cache();
                    let purge_now = match cache.get(old_id) {
                        Some(old_blob) => {
                            cache.remove(old_blob.as_ref());
                            replaced_open_blob = true;
                            old_blob.mark_to_be_purged() == PurgeAction::PurgeNow
                        }
                        None => true,
                    };
                    if purge_now {
                        self.parent
                            .store()
                            .filesystem()
                            .ensure_local()
                            .graveyard()
                            .queue_tombstone_object(self.parent.store().store_object_id(), old_id);
                    }
                }
            })
            .await
            .context("Failed to commit transaction!")?;
        if replaced_open_blob {
            dir.mapping_provider().on_blob_overwritten(self.hash).await;
        }
        Ok(())
    }

    /// Attempts to decode the delivery blob header from `self.buffer`.
    /// Returns `Ok(true)` if the header is decoded, or `Ok(false)` if more data is needed.
    fn decode_delivery_blob_header(&mut self) -> Result<bool, Error> {
        // Type 3 delivery blobs are currently UNSTABLE / EXPERIMENTAL and subject to change,
        // so they are gated by `allow_type3_blobs` (defaults to false).
        let allow_type3 = self.parent.store().filesystem().options().allow_type3_blobs;
        let Some((header, payload)) = DeliveryBlob::parse(&self.buffer, allow_type3)
            .context("Failed to decode delivery blob header.")?
        else {
            return Ok(false); // Not enough data to decode header yet.
        };
        let expected_size = self.ring_buffer().expected_size();
        let delivery_size: u64 = (header.header.header_length as u64)
            .checked_add(header.payload_length as u64)
            .ok_or(FxfsError::OutOfRange)?;
        if expected_size != delivery_size {
            return Err(FxfsError::IntegrityError).with_context(|| {
                format!(
                    "Expected size ({}) does not match size from blob header ({})!",
                    expected_size, delivery_size
                )
            });
        }
        if !header.is_compressed && header.payload_length as u64 > MAX_BLOB_SIZE {
            return Err(FxfsError::TooBig).with_context(|| {
                format!(
                    "Uncompressed blob size ({}) exceeds maximum supported size ({MAX_BLOB_SIZE})",
                    header.payload_length
                )
            });
        }
        let header_len = self.buffer.len() - payload.len();
        self.buffer.drain(..header_len);
        self.header = Some(header);
        Ok(true)
    }

    /// Attempts to decode the chunked archive header and initialize the decompressor for compressed
    /// blobs. Returns `Ok(true)` if initialized, or `Ok(false)` if more data is needed.
    fn decode_archive_header(&mut self) -> Result<bool, Error> {
        let archive_length = self.header().payload_length;
        let Some((decoded_archive, chunk_data)) = decode_archive(&self.buffer, archive_length)
            .context("Failed to decode archive header")?
        else {
            return Ok(false); // Not enough data to decode archive header/seek table.
        };
        if decoded_archive.version() == 3
            && !self.parent.store().filesystem().options().allow_type3_blobs
        {
            return Err(FxfsError::IntegrityError).context("Type 3 blobs are not enabled");
        }
        if decoded_archive.decompressed_size() as u64 > MAX_BLOB_SIZE {
            return Err(FxfsError::TooBig).with_context(|| {
                format!(
                    "Decompressed blob size ({}) exceeds maximum supported size ({MAX_BLOB_SIZE})",
                    decoded_archive.decompressed_size()
                )
            });
        }
        let matches_storage_format = decoded_archive.version() == 3
            && ((self.storage_format == BlobStorageFormat::Lz4
                && decoded_archive.compression_algorithm() == CompressionAlgorithm::Lz4)
                || (self.storage_format == BlobStorageFormat::Zstd
                    && decoded_archive.compression_algorithm() == CompressionAlgorithm::Zstd));
        if self.storage_format == BlobStorageFormat::DeliveryBlob || matches_storage_format {
            if !decoded_archive.seek_table().is_empty() {
                self.parsed_seek_table = Some(
                    parse_seek_table(
                        decoded_archive.seek_table(),
                        decoded_archive.compression_algorithm(),
                        decoded_archive.version(),
                    )
                    .context("Failed to parse seek table.")?,
                );
            }
            // Short-circuit recompression for V3 archives whose algorithm already matches
            // `storage_format`.
            self.storage_format = BlobStorageFormat::DeliveryBlob;
        }
        if self.storage_format != BlobStorageFormat::DeliveryBlob {
            // PAYLOAD_BUFFER_FLUSH_THRESHOLD is a multiple of RAW_CHUNK_ALIGNMENT, so adding
            // V3_CHUNK_SIZE + RAW_CHUNK_ALIGNMENT reserves space for one more chunk plus alignment
            // padding or compressor scratch headroom.
            self.write_buffer.reserve(
                PAYLOAD_BUFFER_FLUSH_THRESHOLD
                    + ChunkedArchiveOptions::V3_CHUNK_SIZE
                    + RAW_CHUNK_ALIGNMENT,
            );
        }
        if self.storage_format == BlobStorageFormat::Zstd
            || self.storage_format == BlobStorageFormat::Lz4
        {
            let compression_algorithm = match self.storage_format {
                BlobStorageFormat::Zstd => CompressionAlgorithm::Zstd,
                BlobStorageFormat::Lz4 => CompressionAlgorithm::Lz4,
                _ => unreachable!(),
            };
            self.recompressor = Some(Recompressor::new(
                compression_algorithm,
                decoded_archive.decompressed_size(),
            )?);
        }
        let consumed = self.buffer.len() - chunk_data.len();
        let chunk_data_len = (archive_length - consumed) as u64;
        let decompressed_size = decoded_archive.decompressed_size() as u64;
        let estimated_output_size = match self.storage_format {
            BlobStorageFormat::DeliveryBlob => Some(chunk_data_len),
            BlobStorageFormat::Uncompressed => Some(decompressed_size),
            BlobStorageFormat::Lz4
                if decoded_archive.compression_algorithm() == CompressionAlgorithm::Zstd =>
            {
                let scaled = chunk_data_len
                    .saturating_mul(LZ4_FROM_ZSTD_NUMERATOR)
                    .div_ceil(LZ4_FROM_ZSTD_DENOMINATOR)
                    .saturating_add(LZ4_FROM_ZSTD_MARGIN_BYTES);
                Some(std::cmp::min(decompressed_size, scaled))
            }
            BlobStorageFormat::Zstd | BlobStorageFormat::Lz4 => None,
        };
        if let Some(size) =
            estimated_output_size.filter(|&s| s > PAYLOAD_BUFFER_FLUSH_THRESHOLD as u64)
        {
            self.prealloc_remaining = size;
        }
        self.buffer.drain(..consumed);
        let hash = self.hash;
        self.decompressor = Some(
            ChunkedDecompressor::new_with_error_handler(
                decoded_archive,
                Box::new(move |chunk_index, chunk_info, chunk_data| {
                    on_decompression_error(hash, chunk_index, chunk_info, chunk_data);
                }),
            )
            .context("Failed to create decompressor")?,
        );
        Ok(true)
    }

    /// Attempts to decode the delivery blob header and (if compressed) the archive header from
    /// `self.buffer`. Returns `Ok(true)` if all headers have been decoded, or `Ok(false)` if more
    /// data is needed.
    fn decode_headers(&mut self) -> Result<bool, Error> {
        if self.headers_decoded() {
            return Ok(true);
        }
        if self.header.is_none() && !self.decode_delivery_blob_header()? {
            return Ok(false);
        }
        if self.header().is_compressed {
            if !self.decode_archive_header()? {
                return Ok(false);
            }
        } else {
            let payload_len = self.header().payload_length as u64;
            if payload_len > PAYLOAD_BUFFER_FLUSH_THRESHOLD as u64 {
                self.prealloc_remaining = payload_len;
            }
        }
        if self.is_passthrough() {
            debug_assert!(self.write_buffer.is_empty());
            std::mem::swap(&mut self.buffer, &mut self.write_buffer);
        }
        Ok(true)
    }

    fn get_vmo(&mut self, size: u64) -> Result<zx::Vmo, Error> {
        if self.ring_buffer.is_some() {
            return Err(Status::BAD_STATE).context("Blob was already truncated.");
        }
        let (ring_buffer, vmo_dup) = RingBuffer::new(size)
            .with_context(|| format!("Failed to truncate blob {} to size {}", self.hash, size))?;
        self.ring_buffer = Some(ring_buffer);

        Ok(vmo_dup)
    }

    /// Called when there is more data in the ring buffer ready to be processed. Once all data has
    /// been written and verified, it will be added to the parent directory.
    ///
    /// *WARNING*: If this function fails, the writer will remain in an invalid state. Errors should
    /// be latched by the caller instead of calling this function again. The writer can be closed,
    /// and a new one can be opened to attempt writing the delivery blob again.
    async fn bytes_ready(&mut self, bytes_written: u64) -> Result<(), Error> {
        let expected_size = self
            .ring_buffer
            .as_ref()
            .ok_or(Status::BAD_STATE)
            .context("BlobWriter.GetVmo must be called before BlobWriter.BytesReady.")?
            .expected_size();
        let prev_write_buf_len = self.write_buffer.len();
        let target_buffer = if self.headers_decoded() && self.is_passthrough() {
            &mut self.write_buffer
        } else {
            &mut self.buffer
        };
        let write_offset = {
            fxfs_trace::duration!("BlobWriter::ring_buffer_read", "bytes" => bytes_written);
            self.ring_buffer.as_mut().unwrap().read(bytes_written, target_buffer)?
        };
        let res = async {
            if self.decode_headers()? {
                if self.is_passthrough() {
                    let new_bytes_len = self.write_buffer.len() - prev_write_buf_len;
                    self.write_passthrough_payload(new_bytes_len).await?;
                } else {
                    self.write_transcoded_payload().await?;
                }
            }
            Ok::<(), Error>(())
        }
        .await;
        res.with_context(|| {
            // LINT.IfChange(blob_write_failure)
            format!(
                "failed to write blob {} (bytes_written = {}, offset = {}, delivery_size = {})",
                self.hash, bytes_written, write_offset, expected_size
            )
            // LINT.ThenChange(/tools/testing/tefmocheck/string_in_log_check.go:blob_write_failure)
        })?;
        // If all bytes for this delivery blob were written successfully, attempt to verify the blob
        // and add it to the parent directory.
        if self.ring_buffer().is_complete() {
            self.complete().trace(trace_future_args!("BlobWriter::complete")).await?;
        }
        Ok(())
    }

    /// Handle fuchsia.fxfs/BlobWriter requests for this delivery blob.
    pub(crate) async fn handle_requests(
        mut self,
        mut request_stream: BlobWriterRequestStream,
    ) -> Result<(), Error> {
        while let Some(request) = request_stream.try_next().await? {
            match request {
                BlobWriterRequest::GetVmo { size, responder } => {
                    fxfs_trace::duration!("BlobWriter::GetVmo");
                    let result = self.get_vmo(size).map_err(|error| {
                        log::error!(error:?; "BlobWriter.GetVmo failed.");
                        map_to_status(error).into_raw()
                    });
                    responder.send(result).unwrap_or_else(|error| {
                        log::error!(error:?; "Failed to send BlobWriter.GetVmo response.");
                    });
                }
                BlobWriterRequest::BytesReady { bytes_written, responder } => {
                    let result = async {
                        let result = self.bytes_ready(bytes_written).await.map_err(|error| {
                            log::error!(error:?; "BlobWriter.BytesReady failed.");
                            map_to_status(error)
                        });
                        responder.send(result.map_err(Status::into_raw)).unwrap_or_else(|error| {
                            log::error!(error:?; "Failed to send BlobWriter.BytesReady response.");
                        });
                        result
                    }
                    .trace(trace_future_args!("BlobWriter::BytesReady"))
                    .await;

                    // If any error occurs when handling a BytesReady request, the writer will
                    // remain in an unrecoverable state. The client must use the BlobCreator
                    // protocol to open a new writer and try writing the blob again.
                    if let Err(status) = result {
                        request_stream.control_handle().shutdown_with_epitaph(status);
                        break;
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg_attr(test, derive(Debug, PartialEq))]
struct ParsedSeekTable {
    uncompressed_size: u64,
    chunk_size: u64,
    compressed_offsets: Vec<u64>,
}

fn parse_seek_table(
    seek_table: &[ChunkInfo],
    compression_algorithm: CompressionAlgorithm,
    version: u16,
) -> Result<ParsedSeekTable, Error> {
    let (Some(first), Some(last)) = (seek_table.first(), seek_table.last()) else {
        return Err(FxfsError::IntegrityError).context("Empty seek table");
    };
    let uncompressed_size = last.decompressed_range.end;

    // Each offset is where the previous chunk ends. Chunks must be contiguous, except that raw LZ4
    // chunks are aligned. LZ4 chunks can't be larger than their uncompressed data.
    let is_lz4 = compression_algorithm == CompressionAlgorithm::Lz4;
    let mut compressed_offsets = Vec::with_capacity(seek_table.len());
    let mut prev_end: usize = 0;
    for entry in seek_table {
        let (compressed_len, decompressed_len) =
            (entry.compressed_range.len(), entry.decompressed_range.len());
        let start = if is_lz4 && compressed_len == decompressed_len {
            prev_end.checked_next_multiple_of(RAW_CHUNK_ALIGNMENT)
        } else {
            Some(prev_end)
        };
        if start != Some(entry.compressed_range.start)
            || (is_lz4 && compressed_len > decompressed_len)
        {
            return Err(FxfsError::IntegrityError).context("Unsupported archive chunk layout");
        }
        compressed_offsets.push(prev_end.try_into()?);
        prev_end = entry.compressed_range.end;
    }

    let aligned_chunk_size = if version == 3 {
        let v3_chunk_size = ChunkedArchiveOptions::V3_CHUNK_SIZE;
        if seek_table[..seek_table.len() - 1]
            .iter()
            .any(|entry| entry.decompressed_range.len() != v3_chunk_size)
            || last.decompressed_range.len() > v3_chunk_size
        {
            return Err(FxfsError::NotSupported).context(
                "Unsupported archive: V3 chunk uncompressed lengths must be V3_CHUNK_SIZE",
            );
        }
        v3_chunk_size as u64
    } else {
        let chunk_size = first.decompressed_range.len();
        // fxblob only supports archives with equally sized chunks.
        if seek_table.len() > 1
            && (seek_table[1..seek_table.len() - 1]
                .iter()
                .any(|entry| entry.decompressed_range.len() != chunk_size)
                || last.decompressed_range.len() > chunk_size)
        {
            return Err(FxfsError::NotSupported).context(
                "Unsupported archive: uncompressed length of each chunk must be the same",
            );
        }

        // TODO(https://fxbug.dev/42078146): The pager assumes chunk_size alignment is at least the
        // size of a Merkle tree block. We should allow arbitrary chunk sizes. For now, we reject
        // archives with multiple chunks that don't meet this requirement (since we control archive
        // generation), and round up the chunk size for archives with a single chunk, as we won't
        // read past the file end.
        let chunk_size: u64 = chunk_size.try_into()?;
        let alignment: u64 = fuchsia_merkle::BLOCK_SIZE.try_into()?;
        if seek_table.len() > 1 {
            if chunk_size < alignment || chunk_size % alignment != 0 {
                return Err(FxfsError::NotSupported).context(
                    "Unsupported archive: chunk size must be multiple of Merkle tree block",
                );
            }
            chunk_size
        } else {
            round_up(chunk_size, alignment).unwrap()
        }
    };

    Ok(ParsedSeekTable {
        uncompressed_size: uncompressed_size.try_into()?,
        chunk_size: aligned_chunk_size,
        compressed_offsets,
    })
}

/// Manages the ring buffer used for the fuchsia.fxfs/BlobWriter protocol.
struct RingBuffer {
    /// Total number of bytes we expect for this delivery blob (via fuchsia.fxfs/BlobWriter.GetVmo).
    /// This is checked against the header + payload size encoded within the delivery blob.
    expected_size: u64,
    /// Total number of bytes that have been written to this delivery blob so far. When this reaches
    /// [`Self::expected_size`], the entire blob will have been received.
    total_written: u64,
    /// Vmo for the ring buffer used for the fuchsia.fxfs/BlobWriter protocol.
    vmo: zx::Vmo,
}

impl RingBuffer {
    fn new(expected_size: u64) -> Result<(Self, zx::Vmo), Error> {
        if expected_size < MINIMUM_HEADER_SIZE as u64 {
            return Err(Status::INVALID_ARGS).context("Invalid size (too small).");
        }
        let vmo = zx::Vmo::create(*RING_BUFFER_SIZE).with_context(|| {
            format!("Failed to create VMO of size {} for writing", *RING_BUFFER_SIZE)
        })?;
        let vmo_dup = vmo
            .duplicate_handle(zx::Rights::SAME_RIGHTS)
            .context("Failed to duplicate VMO handle")?;
        Ok((Self { expected_size, total_written: 0, vmo }, vmo_dup))
    }

    fn expected_size(&self) -> u64 {
        self.expected_size
    }

    fn is_complete(&self) -> bool {
        self.total_written == self.expected_size
    }

    /// Reads `bytes_written` from the VMO and appends them to `buf`. Returns the offset at which
    /// the write started.
    fn read(&mut self, bytes_written: u64, buf: &mut Vec<u8>) -> Result<u64, Error> {
        if bytes_written > *RING_BUFFER_SIZE {
            return Err(FxfsError::OutOfRange).with_context(|| {
                format!(
                    "bytes_written ({}) exceeds size of ring buffer ({})",
                    bytes_written, *RING_BUFFER_SIZE
                )
            });
        }
        let write_offset = self.total_written;
        self.total_written = write_offset
            .checked_add(bytes_written)
            .ok_or(Status::OUT_OF_RANGE)
            .context("Total written bytes overflowed")?;
        if self.total_written > self.expected_size {
            return Err(Status::BUFFER_TOO_SMALL).with_context(|| {
                format!(
                    "Wrote more bytes than passed to BlobWriter.GetVmo\
                     (expected = {}, written = {}).",
                    self.expected_size, self.total_written
                )
            });
        }
        // Extend our write buffer by the amount of data that was written.
        let prev_len = buf.len();
        let new_len = prev_len.checked_add(bytes_written as usize).ok_or(Status::OUT_OF_RANGE)?;
        buf.resize(new_len, 0);

        let new_section = &mut buf[prev_len..];
        // Copy data from the ring buffer into our internal buffer.
        let vmo_offset = write_offset % *RING_BUFFER_SIZE;
        if vmo_offset + bytes_written > *RING_BUFFER_SIZE {
            let split = (*RING_BUFFER_SIZE - vmo_offset) as usize;
            self.vmo
                .read(&mut new_section[0..split], vmo_offset)
                .context("failed to read from VMO")?;
            self.vmo.read(&mut new_section[split..], 0).context("failed to read from VMO")?;
        } else {
            self.vmo.read(new_section, vmo_offset).context("failed to read from VMO")?;
        }
        Ok(write_offset)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fuchsia::fxblob::testing::{
        BlobFixture, new_blob_fixture, open_blob_fixture, overwrite_blob_metadata_attr,
    };
    use crate::fuchsia::testing::{TestFixture, TestFixtureOptions};
    use core::ops::Range;
    use delivery_blob::{CompressionMode, Type1Blob, Type2Blob, Type3Blob};
    use fidl_fuchsia_fxfs::{BlobCreatorMarker, BlobWriterProxy, CreateBlobError};
    use fidl_fuchsia_io::UnlinkOptions;
    use fuchsia_async::{self as fasync, TimeoutExt as _};
    use fuchsia_component_client::connect_to_protocol_at_dir_svc;
    use fxfs::serialized_types::VersionedLatest as _;
    use fxfs_make_blob_image::{CompressionAlgorithm, FxBlobBuilder};
    use storage_device::DeviceHolder;
    use storage_device::fake_device::FakeDevice;

    fn generate_list_of_writes(compressed_data_len: u64) -> Vec<Range<u64>> {
        let mut list_of_writes = vec![];
        let mut bytes_left_to_write = compressed_data_len;
        let mut write_offset = 0;
        let half_ring_buffer = *RING_BUFFER_SIZE / 2;
        while bytes_left_to_write > half_ring_buffer {
            list_of_writes.push(write_offset..write_offset + half_ring_buffer);
            write_offset += half_ring_buffer;
            bytes_left_to_write -= half_ring_buffer;
        }
        if bytes_left_to_write > 0 {
            list_of_writes.push(write_offset..write_offset + bytes_left_to_write);
        }
        list_of_writes
    }

    async fn write_delivery_blob_in_chunks(writer: &BlobWriterProxy, vmo: &zx::Vmo, data: &[u8]) {
        let vmo_size = vmo.get_size().expect("failed to get vmo size");
        let list_of_writes = generate_list_of_writes(data.len() as u64);
        for range in list_of_writes {
            let len = range.end - range.start;
            vmo.write(&data[range.start as usize..range.end as usize], range.start % vmo_size)
                .expect("failed to write to vmo");
            writer
                .bytes_ready(len)
                .await
                .expect("transport error on bytes_ready")
                .expect("failed to write data to vmo");
        }
    }

    async fn write_delivery_blob_all_at_once(writer: &BlobWriterProxy, vmo: &zx::Vmo, data: &[u8]) {
        vmo.write(data, 0).expect("failed to write to vmo");
        writer
            .bytes_ready(data.len() as u64)
            .await
            .expect("transport error on bytes_ready")
            .expect("failed to write data to vmo");
    }

    /// Tests for the new write API.
    #[fuchsia::test(threads = 10)]
    async fn test_new_write_empty_blob() {
        let fixture = new_blob_fixture().await;

        let data = vec![];
        let hash = fuchsia_merkle::root_from_slice(&data);
        let compressed_data = Type1Blob::generate(&data, CompressionMode::Always);

        {
            let writer =
                fixture.create_blob(&hash.into(), false).await.expect("failed to create blob");
            let vmo = writer
                .get_vmo(compressed_data.len() as u64)
                .await
                .expect("transport error on get_vmo")
                .expect("failed to get vmo");
            write_delivery_blob_in_chunks(&writer, &vmo, &compressed_data).await;
        }
        assert_eq!(fixture.read_blob(hash).await, data);
        fixture.close().await;
    }

    /// We should fail early when truncating a delivery blob if the size is too small.
    #[fuchsia::test(threads = 10)]
    async fn test_reject_too_small() {
        let fixture = new_blob_fixture().await;
        let hash = fuchsia_merkle::root_from_slice(&[]);
        // The smallest possible delivery blob should be an uncompressed null/empty Type 1 blob.
        let delivery_data = Type1Blob::generate(&[], CompressionMode::Never);

        {
            let writer =
                fixture.create_blob(&hash.into(), false).await.expect("failed to create blob");
            assert_eq!(
                writer
                    .get_vmo(delivery_data.len() as u64 - 1)
                    .await
                    .expect("transport error on get_vmo")
                    .map_err(Status::err_from_raw)
                    .expect_err("get_vmo unexpectedly succeeded"),
                zx::Status::INVALID_ARGS
            );
        }
        fixture.close().await;
    }

    /// Calling get_vmo a second time on the same writer should fail with BAD_STATE.
    #[fuchsia::test(threads = 10)]
    async fn test_reject_get_vmo_twice() {
        let fixture = new_blob_fixture().await;
        let data = vec![1; 100];
        let hash = fuchsia_merkle::root_from_slice(&data);
        let delivery_data = Type1Blob::generate(&data, CompressionMode::Never);

        {
            let writer =
                fixture.create_blob(&hash.into(), false).await.expect("failed to create blob");
            let _vmo = writer
                .get_vmo(delivery_data.len() as u64)
                .await
                .expect("transport error on get_vmo")
                .expect("failed to get vmo");

            assert_eq!(
                writer
                    .get_vmo(delivery_data.len() as u64)
                    .await
                    .expect("transport error on get_vmo")
                    .map_err(Status::err_from_raw)
                    .expect_err("second get_vmo unexpectedly succeeded"),
                zx::Status::BAD_STATE
            );
        }
        fixture.close().await;
    }

    /// Calling bytes_ready before get_vmo should fail with BAD_STATE.
    #[fuchsia::test(threads = 10)]
    async fn test_reject_bytes_ready_before_get_vmo() {
        let fixture = new_blob_fixture().await;
        let data = vec![1; 100];
        let hash = fuchsia_merkle::root_from_slice(&data);

        {
            let writer =
                fixture.create_blob(&hash.into(), false).await.expect("failed to create blob");

            assert_eq!(
                writer
                    .bytes_ready(100)
                    .await
                    .expect("transport error on bytes_ready")
                    .map_err(Status::err_from_raw)
                    .expect_err("bytes_ready unexpectedly succeeded"),
                zx::Status::BAD_STATE
            );
        }
        fixture.close().await;
    }

    /// Calling bytes_ready with a value that would cause integer overflow should fail.
    #[fuchsia::test(threads = 10)]
    async fn test_reject_exceeds_ring_buffer_size() {
        let fixture = new_blob_fixture().await;
        let data = vec![1; 100];
        let hash = fuchsia_merkle::root_from_slice(&data);
        let delivery_data = Type1Blob::generate(&data, CompressionMode::Never);

        {
            let writer =
                fixture.create_blob(&hash.into(), false).await.expect("failed to create blob");
            let _vmo = writer
                .get_vmo(delivery_data.len() as u64)
                .await
                .expect("transport error on get_vmo")
                .expect("failed to get vmo");

            assert_eq!(
                writer
                    .bytes_ready(*RING_BUFFER_SIZE + 10)
                    .await
                    .expect("transport error on bytes_ready")
                    .map_err(Status::err_from_raw)
                    .expect_err("bytes_ready unexpectedly succeeded"),
                zx::Status::OUT_OF_RANGE
            );
        }
        fixture.close().await;
    }

    /// A blob should fail to write if the calculated Merkle root doesn't match the filename.
    #[fuchsia::test(threads = 10)]
    async fn test_reject_bad_hash() {
        let fixture = new_blob_fixture().await;

        let data = vec![3; 1_000];
        let incorrect_hash = fuchsia_merkle::root_from_slice(&data[..data.len() - 1]);
        let delivery_data = Type1Blob::generate(&data, CompressionMode::Never);

        {
            let writer = fixture
                .create_blob(&incorrect_hash.into(), false)
                .await
                .expect("failed to create blob");
            let vmo = writer
                .get_vmo(delivery_data.len() as u64)
                .await
                .expect("transport error on get_vmo")
                .expect("failed to get vmo");
            vmo.write(&delivery_data, 0).expect("failed to write to vmo");

            assert_eq!(
                writer
                    .bytes_ready(delivery_data.len() as u64)
                    .await
                    .expect("transport error on bytes_ready")
                    .map_err(Status::err_from_raw)
                    .expect_err("write unexpectedly succeeded"),
                zx::Status::IO_DATA_INTEGRITY
            );
        }
        fixture.close().await;
    }

    /// Ensure we get `IO_DATA_INTEGRITY` if one of the compressed chunks is corrupted.
    #[fuchsia::test(threads = 10)]
    async fn test_detect_corruption() {
        let fixture = new_blob_fixture().await;

        let mut data = vec![1; 65536];
        rand::fill(&mut data[..]);

        let hash = fuchsia_merkle::root_from_slice(&data);
        let mut compressed_data = Type1Blob::generate(&data, CompressionMode::Always);
        let len = compressed_data.len();
        compressed_data[len - 1024..].fill(0);
        {
            let writer =
                fixture.create_blob(&hash.into(), false).await.expect("failed to create blob");
            let vmo = writer
                .get_vmo(compressed_data.len() as u64)
                .await
                .expect("transport error on get_vmo")
                .expect("failed to get vmo");
            vmo.write(&compressed_data, 0).expect("failed to write to vmo");

            assert_eq!(
                writer
                    .bytes_ready(compressed_data.len() as u64)
                    .await
                    .expect("transport error on bytes_ready")
                    .map_err(Status::err_from_raw)
                    .expect_err("write unexpectedly succeeded"),
                zx::Status::IO_DATA_INTEGRITY
            );
        }
        fixture.close().await;
    }

    #[fuchsia::test(threads = 10)]
    async fn test_new_rewrite_succeeds() {
        let fixture = new_blob_fixture().await;

        let mut data = vec![1; 196608];
        rand::fill(&mut data[..]);

        let hash = fuchsia_merkle::root_from_slice(&data);
        let compressed_data = Type1Blob::generate(&data, CompressionMode::Always);

        {
            let writer =
                fixture.create_blob(&hash.into(), false).await.expect("failed to create blob");
            let vmo = writer
                .get_vmo(compressed_data.len() as u64)
                .await
                .expect("transport error on get_vmo")
                .expect("failed to get vmo");

            let writer_2 =
                fixture.create_blob(&hash.into(), false).await.expect("failed to create blob");
            let vmo_2 = writer_2
                .get_vmo(compressed_data.len() as u64)
                .await
                .expect("transport error on get_vmo")
                .expect("failed to get vmo");

            write_delivery_blob_in_chunks(&writer, &vmo, &compressed_data).await;
            write_delivery_blob_in_chunks(&writer_2, &vmo_2, &compressed_data).await;
        }
        assert_eq!(fixture.read_blob(hash).await, data);
        fixture.close().await;
    }

    #[fuchsia::test(threads = 10)]
    async fn test_new_tombstone_dropped_incomplete_delivery_blobs() {
        let fixture = new_blob_fixture().await;
        const BLOB_SIZE: u64 = 4 * 1024 * 1024;
        // Sanity check that an empty fxfs isn't 4MiB.
        assert!(fixture.fs().allocator().get_allocated_bytes() < BLOB_SIZE);

        {
            let data = vec![1; BLOB_SIZE as usize];
            let hash = fuchsia_merkle::root_from_slice(&data);
            let compressed_data = Type1Blob::generate(&data, CompressionMode::Never);
            let writer =
                fixture.create_blob(&hash.into(), false).await.expect("failed to create blob");
            let vmo = writer
                .get_vmo(compressed_data.len() as u64)
                .await
                .expect("transport error on get_vmo")
                .expect("failed to get vmo");
            // Write all but the last byte to avoid completing the blob.
            write_delivery_blob_in_chunks(
                &writer,
                &vmo,
                &compressed_data[0..compressed_data.len() - 1],
            )
            .await;
            // At least 4MiB should now be allocated in fxfs.
            assert!(fixture.fs().allocator().get_allocated_bytes() > BLOB_SIZE);
        }

        // The BlobWriterProxy was dropped above but the DeliveryBlobWriter won't be dropped and the
        // blob added to the tombstone queue until the PEER_CLOSED signal from dropping the proxy is
        // handled. Waiting on the graveyard to flush doesn't work because the flush will be queued
        // before the blob.
        //
        // Wait for the allocated bytes to drop back below the size of the blob as a way of
        // verifying that the blob was removed.
        async {
            while fixture.fs().allocator().get_allocated_bytes() > BLOB_SIZE {
                fasync::Timer::new(std::time::Duration::from_millis(5)).await;
            }
        }
        .on_timeout(std::time::Duration::from_secs(10), || {
            panic!("The partially written blob was not cleaned up")
        })
        .await;

        fixture.close().await;
    }

    #[fuchsia::test(threads = 10)]
    async fn test_new_write_small_blob_no_wrap() {
        let fixture = new_blob_fixture().await;

        let mut data = vec![1; 196608];
        rand::fill(&mut data[..]);

        let hash = fuchsia_merkle::root_from_slice(&data);
        let compressed_data = Type1Blob::generate(&data, CompressionMode::Always);

        {
            let writer =
                fixture.create_blob(&hash.into(), false).await.expect("failed to create blob");
            let vmo = writer
                .get_vmo(compressed_data.len() as u64)
                .await
                .expect("transport error on get_vmo")
                .expect("failed to get vmo");
            write_delivery_blob_in_chunks(&writer, &vmo, &compressed_data).await;
        }
        assert_eq!(fixture.read_blob(hash).await, data);
        fixture.close().await;
    }

    #[fuchsia::test(threads = 10)]
    async fn test_new_write_blob_already_exists() {
        let fixture = new_blob_fixture().await;

        let data = vec![1; 65536];

        let hash = fuchsia_merkle::root_from_slice(&data);
        let delivery_data = Type1Blob::generate(&data, CompressionMode::Never);

        {
            let writer =
                fixture.create_blob(&hash.into(), false).await.expect("failed to create blob");
            let vmo = writer
                .get_vmo(delivery_data.len() as u64)
                .await
                .expect("transport error on get_vmo")
                .expect("failed to get vmo");
            write_delivery_blob_all_at_once(&writer, &vmo, &delivery_data).await;

            assert_eq!(fixture.read_blob(hash).await, data);
            assert_eq!(
                fixture.create_blob(&hash.into(), false).await.expect_err("rewrite succeeded"),
                CreateBlobError::AlreadyExists
            );
        }

        fixture.close().await;
    }

    #[fuchsia::test(threads = 10)]
    async fn test_new_write_large_blob_wraps() {
        let fixture = new_blob_fixture().await;

        let mut data = vec![1; 1024921];
        rand::fill(&mut data[..]);

        let hash = fuchsia_merkle::root_from_slice(&data);
        let compressed_data = Type1Blob::generate(&data, CompressionMode::Always);
        assert!(compressed_data.len() as u64 > *RING_BUFFER_SIZE);

        {
            let writer =
                fixture.create_blob(&hash.into(), false).await.expect("failed to create blob");
            let vmo = writer
                .get_vmo(compressed_data.len() as u64)
                .await
                .expect("transport error on get_vmo")
                .expect("failed to get vmo");
            write_delivery_blob_in_chunks(&writer, &vmo, &compressed_data).await;
        }
        assert_eq!(fixture.read_blob(hash).await, data);
        fixture.close().await;
    }

    #[fuchsia::test(threads = 10)]
    async fn test_allocate_with_large_transaction() {
        const NUM_BLOBS: usize = 1024;
        let fixture = new_blob_fixture().await;

        let mut data = [0; 128];
        let mut hashes = Vec::new();

        // It doesn't matter if these blobs are compressed. We just need to fragment space.
        for _ in 0..NUM_BLOBS {
            rand::fill(&mut data[..]);
            let hash = fixture.write_blob(&data, CompressionMode::Never).await;
            hashes.push(hash);
        }

        // Delete every second blob, fragmenting free space.
        for ix in 0..NUM_BLOBS / 2 {
            fixture
                .root()
                .unlink(&format!("{}", hashes[ix * 2]), &UnlinkOptions::default())
                .await
                .expect("FIDL failed")
                .expect("unlink failed");
        }

        // Create one large blob (reusing fragmented extents).
        {
            let mut data = vec![1; 1024921];
            rand::fill(&mut data[..]);

            let hash = fuchsia_merkle::root_from_slice(&data);
            let compressed_data = Type1Blob::generate(&data, CompressionMode::Always);
            assert!(compressed_data.len() as u64 > *RING_BUFFER_SIZE);

            let writer =
                fixture.create_blob(&hash.into(), false).await.expect("failed to create blob");
            let vmo = writer
                .get_vmo(compressed_data.len() as u64)
                .await
                .expect("transport error on get_vmo")
                .expect("failed to get vmo");
            write_delivery_blob_in_chunks(&writer, &vmo, &compressed_data).await;
            // Ensure that the blob is readable and matches what we expect.
            assert_eq!(fixture.read_blob(hash).await, data);
        }

        fixture.close().await;
    }

    #[fuchsia::test(threads = 10)]
    async fn bytes_ready_should_fail_if_size_invalid() {
        let fixture = new_blob_fixture().await;
        // Generate a delivery blob (size doesn't matter).
        let mut data = vec![1; 196608];
        rand::fill(&mut data[..]);
        let hash = fuchsia_merkle::root_from_slice(&data);
        let blob_data = Type1Blob::generate(&data, CompressionMode::Always);
        // To simplify the test, we make sure to write enough bytes on the first call to bytes_ready
        // so that the header can be decoded (and thus the length mismatch is detected).
        let bytes_to_write = std::cmp::min((*RING_BUFFER_SIZE / 2) as usize, blob_data.len());
        Type1Blob::parse(&blob_data[..bytes_to_write])
            .unwrap()
            .expect("bytes_to_write must be long enough to cover delivery blob header!");
        // We can call get_vmo with the wrong size, because we don't know what size the blob should
        // be. Once we call bytes_ready with enough data for the header to be decoded, we should
        // detect the failure.
        for incorrect_size in [blob_data.len() - 1, blob_data.len() + 1] {
            let writer =
                fixture.create_blob(&hash.into(), false).await.expect("failed to create blob");
            let vmo = writer
                .get_vmo(incorrect_size as u64)
                .await
                .expect("transport error on get_vmo")
                .expect("failed to get vmo");
            assert!(vmo.get_size().unwrap() >= bytes_to_write as u64);
            vmo.write(&blob_data[..bytes_to_write], 0).unwrap();
            writer
                .bytes_ready(bytes_to_write as u64)
                .await
                .expect("transport error on bytes_ready")
                .expect_err("should fail writing blob if size passed to get_vmo is incorrect");
        }
        fixture.close().await;
    }

    #[fuchsia::test(threads = 10)]
    async fn allow_existing_cleans_up_old_while_open() {
        let fixture = new_blob_fixture().await;

        let data = vec![1; 65536];

        let hash = fuchsia_merkle::root_from_slice(&data);
        let delivery_data = Type1Blob::generate(&data, CompressionMode::Never);

        {
            let writer =
                fixture.create_blob(&hash.into(), true).await.expect("failed to create blob");
            let vmo = writer
                .get_vmo(delivery_data.len() as u64)
                .await
                .expect("transport error on get_vmo")
                .expect("failed to get vmo");
            write_delivery_blob_all_at_once(&writer, &vmo, &delivery_data).await;

            assert_eq!(fixture.read_blob(hash).await, data);
        };
        {
            let old_blob = fixture.get_blob(hash).await.expect("Looking up blob");
            let old_id = old_blob.object_id();

            let writer =
                fixture.create_blob(&hash.into(), true).await.expect("failed to create blob");
            let vmo = writer
                .get_vmo(delivery_data.len() as u64)
                .await
                .expect("transport error on get_vmo")
                .expect("failed to get vmo");
            write_delivery_blob_all_at_once(&writer, &vmo, &delivery_data).await;

            let new_blob = fixture.get_blob(hash).await.expect("Looking up blob");
            assert_ne!(new_blob.object_id(), old_id);

            // Wait for our Arc to be the last strong ref, then it gets dropped. Nothing else
            // should be referencing it here after the tasks complete.
            async move {
                while Arc::strong_count(&old_blob) > 1 {
                    fasync::Timer::new(std::time::Duration::from_millis(25)).await;
                }
            }
            .on_timeout(std::time::Duration::from_secs(10), || {
                panic!("The old blob was not cleaned up")
            })
            .await;

            fixture.fs().graveyard().flush().await;
            fixture
                .volume()
                .volume()
                .get_or_load_node(old_id, ObjectDescriptor::File, None)
                .await
                .unwrap_err();

            // Blob is still readable.
            assert_eq!(fixture.read_blob(hash).await, data);
        };
        fixture.close().await;
    }

    #[fuchsia::test(threads = 10)]
    async fn allow_existing_cleans_up_old_while_vmo_held() {
        let fixture = new_blob_fixture().await;

        let data = vec![1; 65536];

        let hash = fuchsia_merkle::root_from_slice(&data);
        let hash_string: String = hash.into();
        let delivery_data = Type1Blob::generate(&data, CompressionMode::Never);

        {
            let writer =
                fixture.create_blob(&hash.into(), true).await.expect("failed to create blob");
            let vmo = writer
                .get_vmo(delivery_data.len() as u64)
                .await
                .expect("transport error on get_vmo")
                .expect("failed to get vmo");
            write_delivery_blob_all_at_once(&writer, &vmo, &delivery_data).await;

            assert_eq!(fixture.read_blob(hash).await, data);
        };
        // Evict any unreferenced pager VMO from `read_blob` so `read_vmo` opens an unfaulted
        // VMO and the read after overwrite genuinely faults pages from the replacement blob.
        fixture.blob_pager().expect("blob_pager missing").clear_cache().await;
        {
            let blob_dir =
                fixture.volume().root().clone().into_any().downcast::<BlobDirectory>().unwrap();
            let (old_id, _, _) =
                blob_dir.directory().directory().lookup(&hash_string).await.unwrap().expect("");
            let read_vmo = fixture.get_blob_vmo(hash).await;

            {
                let writer =
                    fixture.create_blob(&hash.into(), true).await.expect("failed to create blob");
                let vmo = writer
                    .get_vmo(delivery_data.len() as u64)
                    .await
                    .expect("transport error on get_vmo")
                    .expect("failed to get vmo");
                write_delivery_blob_all_at_once(&writer, &vmo, &delivery_data).await;
            }

            let (new_id, _, _) =
                blob_dir.directory().directory().lookup(&hash_string).await.unwrap().expect("");
            assert_ne!(new_id, old_id);

            // The old blob data should be gone.
            fixture.fs().graveyard().flush().await;
            fixture
                .volume()
                .volume()
                .get_or_load_node(old_id, ObjectDescriptor::File, None)
                .await
                .unwrap_err();

            // Can read from the original vmo.
            let mut buf = [0u8; 1];
            read_vmo.read(buf.as_mut_slice(), 0).expect("Reading from vmo");
            assert_eq!(buf[0], data[0]);
        };
        fixture.close().await;
    }

    #[fuchsia::test(threads = 10)]
    async fn allow_existing_cleans_up_old_while_closed() {
        let fixture = new_blob_fixture().await;

        let data = vec![1; 65536];

        let hash = fuchsia_merkle::root_from_slice(&data);
        let delivery_data = Type1Blob::generate(&data, CompressionMode::Never);

        {
            let writer =
                fixture.create_blob(&hash.into(), true).await.expect("failed to create blob");
            let vmo = writer
                .get_vmo(delivery_data.len() as u64)
                .await
                .expect("transport error on get_vmo")
                .expect("failed to get vmo");
            write_delivery_blob_all_at_once(&writer, &vmo, &delivery_data).await;

            assert_eq!(fixture.read_blob(hash).await, data);
        }

        let blob_dir =
            fixture.volume().root().clone().into_any().downcast::<BlobDirectory>().unwrap();
        let hash_string: String = hash.into();
        let (old_id, _, _) =
            blob_dir.directory().directory().lookup(&hash_string).await.unwrap().expect("");
        // The `read_blob` call above gets a VMO for the blob. Even though the VMO is dropped, the
        // blob receives the ON_ZERO_CHILDREN signal asynchronously meaning that the blob may still
        // be open here. Waiting for the blob to be removed from the node cache is the best
        // guarantee that the blob is actually closed.
        async {
            while fixture.volume().volume().cache().get(old_id).is_some() {
                fuchsia_async::Timer::new(std::time::Duration::from_millis(5)).await;
            }
        }
        .on_timeout(std::time::Duration::from_secs(10), || panic!("The old blob is still open"))
        .await;

        {
            let writer =
                fixture.create_blob(&hash.into(), true).await.expect("failed to create blob");
            let vmo = writer
                .get_vmo(delivery_data.len() as u64)
                .await
                .expect("transport error on get_vmo")
                .expect("failed to get vmo");
            write_delivery_blob_all_at_once(&writer, &vmo, &delivery_data).await;

            let new_blob = fixture.get_blob(hash).await.expect("Looking up blob");
            assert_ne!(new_blob.object_id(), old_id);

            fixture.fs().graveyard().flush().await;
            fixture
                .volume()
                .volume()
                .get_or_load_node(old_id, ObjectDescriptor::File, None)
                .await
                .unwrap_err();

            // Blob is still readable.
            assert_eq!(fixture.read_blob(hash).await, data);
        }
        std::mem::drop(blob_dir);
        fixture.close().await;
    }

    #[fuchsia::test(threads = 10)]
    async fn allow_existing_page_in_smoke_test() {
        let fixture = new_blob_fixture().await;

        const SIZE: usize = 65536;
        let data = vec![1; SIZE];

        let hash = fuchsia_merkle::root_from_slice(&data);
        let delivery_data = Type1Blob::generate(&data, CompressionMode::Never);

        // Create the initial blob.
        {
            let writer =
                fixture.create_blob(&hash.into(), false).await.expect("failed to create blob");
            let vmo = writer
                .get_vmo(delivery_data.len() as u64)
                .await
                .expect("transport error on get_vmo")
                .expect("failed to get vmo");
            write_delivery_blob_all_at_once(&writer, &vmo, &delivery_data).await;
        };

        let finished = Arc::new(AtomicBool::new(false));
        let stop_looping = finished.clone();
        let creator_proxy =
            connect_to_protocol_at_dir_svc::<BlobCreatorMarker>(fixture.volume_out_dir())
                .expect("failed to connect to the BlobCreator service");
        let hash_cpy = hash;
        let graveyard = fixture.fs().graveyard().clone();
        // Repeatedly overwrite the blob.
        let overwrite_loop = fasync::Task::spawn(async move {
            let hash = hash_cpy;
            while !stop_looping.load(Ordering::Relaxed) {
                let writer = creator_proxy
                    .create(&hash.into(), true)
                    .await
                    .expect("transport error on create")
                    .unwrap()
                    .into_proxy();
                let vmo = writer
                    .get_vmo(delivery_data.len() as u64)
                    .await
                    .expect("transport error on get_vmo")
                    .expect("failed to get vmo");
                write_delivery_blob_all_at_once(&writer, &vmo, &delivery_data).await;
                // Flush the graveyard so we don't fill up the disk.
                graveyard.flush().await;
            }
        });

        let mut last_koid = None;
        let mut reopen_count = 0;
        for _ in 0..1000 {
            // Evict any unreferenced pager VMO so the next `get_blob_vmo` reopens a fresh root VMO
            // and faults pages while overwrites run concurrently.
            fixture.blob_pager().expect("blob_pager missing").clear_cache().await;

            let child_vmo = fixture.get_blob_vmo(hash).await;
            let koid = child_vmo.info().expect("get_info failed").parent_koid.raw_koid();
            if last_koid.replace(koid).is_some_and(|prev| prev != koid) {
                reopen_count += 1;
            }
            assert_eq!(child_vmo.read_to_vec::<u8>(0, SIZE as u64).expect("vmo read failed"), data);
        }
        finished.store(true, Ordering::Relaxed);
        overwrite_loop.await;

        assert_ne!(reopen_count, 0);
        fixture.close().await;
    }

    #[fuchsia::test(threads = 10)]
    async fn test_overwrite_with_different_chunk_size() {
        // Overwriting an open blob with a different chunk size must still page in cleanly using the
        // existing root VMO.
        //
        // Write a blob with the default chunk size (at least 2 chunks), then rewrite its on-disk
        // metadata to appear as a single `BLOB_SIZE` chunk (not a multiple of 32 KiB) and reload
        // it. Overwriting it back to the default chunk size exercises verifying the new chunks
        // against the original root VMO's Merkle verifier.
        const BLOB_SIZE: usize = (128 + 16) * 1024;
        let fixture = new_blob_fixture().await;
        let blob_data = vec![0xAA; BLOB_SIZE];
        let hash = fixture.write_blob(&blob_data, CompressionMode::Always).await;
        {
            let blob_object_id =
                fixture.get_blob(hash).await.expect("Failed to get blob").object_id();
            assert!(fixture.volume().volume().cache().get(blob_object_id).is_none());

            let blob_object = ObjectStore::open_object(
                fixture.volume().volume(),
                blob_object_id,
                HandleOptions::default(),
            )
            .await
            .unwrap();
            let mut metadata =
                BlobMetadata::read_from(&blob_object).await.expect("Failed to read blob metadata");
            match &mut metadata.format {
                BlobFormat::Uncompressed => panic!("The blob should be compressed"),
                BlobFormat::ChunkedZstd { chunk_size, compressed_offsets } => {
                    assert!(compressed_offsets.len() > 1);
                    *chunk_size = BLOB_SIZE as u64;
                    compressed_offsets.truncate(1);
                }
                BlobFormat::ChunkedLz4 { .. } | BlobFormat::ChunkedLz4WithRawChunks { .. } => {
                    panic!("Expected Zstd")
                }
            }
            let mut buf = Vec::new();
            metadata.serialize_with_version(&mut buf).expect("Failed to serialize blob metadata");
            overwrite_blob_metadata_attr(&blob_object, &buf, BLOB_SIZE as u64).await;
        };
        // Hold a VMO from the original blob so overwrite updates the active mapping in place.
        let old_blob_vmo = fixture.get_blob_vmo(hash).await;

        {
            let writer =
                fixture.create_blob(&hash, true).await.expect("Failed to create BlobWriter");
            let delivery_data = Type1Blob::generate(&blob_data, CompressionMode::Always);
            let vmo = writer
                .get_vmo(delivery_data.len() as u64)
                .await
                .expect("transport error on get_vmo")
                .expect("failed to get vmo");
            write_delivery_blob_all_at_once(&writer, &vmo, &delivery_data).await;
        }

        assert_eq!(fixture.read_blob(hash).await, blob_data);
        std::mem::drop(old_blob_vmo);
        fixture.close().await;
    }

    #[fuchsia::test(threads = 10)]
    async fn test_overwrite_lz4_to_zstd() {
        // There's currently no LZ4 delivery blobs so only LZ4 -> ZSTD can be tested. That's also
        // why make-blob-image is used to generate the LZ4 blob.

        const BLOB_SIZE: usize = (128 + 16) * 1024;
        let device = DeviceHolder::new(FakeDevice::new(16384, 512));
        let blob_data = vec![0xAA; BLOB_SIZE];
        let fxblob_builder = FxBlobBuilder::new(device).await.unwrap();
        let blob = fxblob_builder
            .generate_blob(blob_data.clone(), Some(CompressionAlgorithm::Lz4))
            .unwrap();
        let blob_hash = blob.hash();
        fxblob_builder.install_blob(&blob).await.unwrap();
        let device = fxblob_builder.finalize().await.unwrap().0;
        device.reopen(/*read_only=*/ false);
        let fixture = open_blob_fixture(device).await;
        assert_eq!(fixture.read_blob(blob_hash).await, blob_data);
        // Evict any unreferenced pager VMO from `read_blob` so `old_blob_vmo` opens an
        // unfaulted VMO and the read after overwrite faults pages from the new ZSTD blob.
        fixture.blob_pager().expect("blob_pager missing").clear_cache().await;

        // Hold a VMO from the original blob so overwrite updates the active mapping in place.
        let old_blob_vmo = fixture.get_blob_vmo(blob_hash).await;

        {
            let writer =
                fixture.create_blob(&blob_hash, true).await.expect("Failed to create BlobWriter");
            let delivery_data = Type1Blob::generate(&blob_data, CompressionMode::Always);
            let vmo = writer
                .get_vmo(delivery_data.len() as u64)
                .await
                .expect("transport error on get_vmo")
                .expect("failed to get vmo");
            write_delivery_blob_all_at_once(&writer, &vmo, &delivery_data).await;
        }

        assert_eq!(fixture.read_blob(blob_hash).await, blob_data);
        std::mem::drop(old_blob_vmo);
        fixture.close().await;
    }

    #[fuchsia::test(threads = 10)]
    async fn test_write_type2_delivery_blob() {
        let fixture = new_blob_fixture().await;

        let mut data = vec![0xAB; 300_000];
        rand::fill(&mut data[..]);

        let hash = fixture
            .write_blob_with_type(
                &data,
                delivery_blob::DeliveryBlobType::Type2,
                CompressionMode::Always,
            )
            .await;

        assert_eq!(fixture.read_blob(hash).await, data);
        fixture.close().await;
    }

    #[fuchsia::test(threads = 10)]
    async fn test_write_type_3_blob_rejected_by_default() {
        let fixture = new_blob_fixture().await;
        let data = vec![1, 2, 3, 4, 5];
        let hash = fuchsia_merkle::root_from_slice(&data);
        let delivery_data = Type3Blob::generate(&data, CompressionMode::Always);

        let writer =
            fixture.create_blob(&hash.into(), false).await.expect("Failed to create BlobWriter");
        let vmo = writer
            .get_vmo(delivery_data.len() as u64)
            .await
            .expect("transport error on get_vmo")
            .expect("failed to get vmo");
        vmo.write(&delivery_data, 0).expect("failed to write to vmo");

        let result = writer.bytes_ready(delivery_data.len() as u64).await.expect("transport error");
        assert!(result.is_err());
        fixture.close().await;
    }

    #[fuchsia::test(threads = 10)]
    async fn test_write_type_3_blob_allowed_when_enabled() {
        let fixture = TestFixture::open(
            DeviceHolder::new(FakeDevice::new(16384, 512)),
            TestFixtureOptions {
                allow_type3_blobs: true,
                encrypted: false,
                as_blob: true,
                ..Default::default()
            },
        )
        .await;
        let data = vec![1, 2, 3, 4, 5];
        let hash = fuchsia_merkle::root_from_slice(&data);
        let delivery_data = Type3Blob::generate(&data, CompressionMode::Always);

        let writer =
            fixture.create_blob(&hash.into(), false).await.expect("Failed to create BlobWriter");
        let vmo = writer
            .get_vmo(delivery_data.len() as u64)
            .await
            .expect("transport error on get_vmo")
            .expect("failed to get vmo");
        write_delivery_blob_all_at_once(&writer, &vmo, &delivery_data).await;

        assert_eq!(fixture.read_blob(hash).await, data);
        fixture.close().await;
    }

    #[fuchsia::test]
    fn test_reject_overflow() {
        let (mut ring_buffer, _vmo) = RingBuffer::new(u64::MAX).unwrap();
        ring_buffer.total_written = u64::MAX - 10;
        let mut buf = Vec::new();
        ring_buffer.read(11, &mut buf).expect_err("Should overflow");
    }

    #[fuchsia::test(threads = 10)]
    async fn test_delivery_blob_to_lz4() {
        let fixture = new_blob_fixture().await;
        let mut data = vec![0x3c; 128 * 1024];
        rand::fill(&mut data[ChunkedArchiveOptions::V3_CHUNK_SIZE..]);
        let hash = fuchsia_merkle::root_from_slice(&data);
        // Type 1 blob is compressed with Zstd.
        let delivery_data = Type1Blob::generate(&data, CompressionMode::Always);

        {
            let blob_dir =
                fixture.volume().root().clone().into_any().downcast::<BlobDirectory>().unwrap();
            let mut writer =
                DeliveryBlobWriter::new(&blob_dir, hash, BlobStorageFormat::Lz4).await.unwrap();
            let vmo = writer.get_vmo(delivery_data.len() as u64).unwrap();
            vmo.write(&delivery_data, 0).unwrap();
            writer.bytes_ready(delivery_data.len() as u64).await.unwrap();
        }

        let handle = fixture.get_blob_handle(&format!("{}", hash)).await;
        let metadata = BlobMetadata::read_from(&handle).await.unwrap();
        assert_matches::assert_matches!(
            metadata.format,
            BlobFormat::ChunkedLz4WithRawChunks { .. }
        );
        std::mem::drop(handle);

        assert_eq!(fixture.read_blob(hash).await, data);
        fixture.close().await;
    }

    #[fuchsia::test(threads = 10)]
    async fn test_delivery_blob_to_uncompressed() {
        let fixture = new_blob_fixture().await;
        let mut data = vec![0x5a; 128 * 1024];
        rand::fill(&mut data[..]);
        let hash = fuchsia_merkle::root_from_slice(&data);
        // Type 1 blob is compressed with Zstd.
        let delivery_data = Type1Blob::generate(&data, CompressionMode::Always);

        {
            let blob_dir =
                fixture.volume().root().clone().into_any().downcast::<BlobDirectory>().unwrap();
            let mut writer =
                DeliveryBlobWriter::new(&blob_dir, hash, BlobStorageFormat::Uncompressed)
                    .await
                    .unwrap();
            let vmo = writer.get_vmo(delivery_data.len() as u64).unwrap();
            vmo.write(&delivery_data, 0).unwrap();
            writer.bytes_ready(delivery_data.len() as u64).await.unwrap();
        }

        let handle = fixture.get_blob_handle(&format!("{}", hash)).await;
        let metadata = BlobMetadata::read_from(&handle).await.unwrap();
        assert_matches::assert_matches!(metadata.format, BlobFormat::Uncompressed);
        std::mem::drop(handle);

        assert_eq!(fixture.read_blob(hash).await, data);
        fixture.close().await;
    }

    #[fuchsia::test(threads = 10)]
    async fn test_uncompressed_delivery_blob_ignores_storage_format() {
        let fixture = new_blob_fixture().await;
        let data = vec![0x7b; 64 * 1024];
        let hash = fuchsia_merkle::root_from_slice(&data);
        // Uncompressed delivery blob.
        let delivery_data = Type1Blob::generate(&data, CompressionMode::Never);

        {
            let blob_dir =
                fixture.volume().root().clone().into_any().downcast::<BlobDirectory>().unwrap();
            let mut writer =
                DeliveryBlobWriter::new(&blob_dir, hash, BlobStorageFormat::Lz4).await.unwrap();
            let vmo = writer.get_vmo(delivery_data.len() as u64).unwrap();
            vmo.write(&delivery_data, 0).unwrap();
            writer.bytes_ready(delivery_data.len() as u64).await.unwrap();
        }

        let handle = fixture.get_blob_handle(&format!("{}", hash)).await;
        let metadata = BlobMetadata::read_from(&handle).await.unwrap();
        assert_matches::assert_matches!(metadata.format, BlobFormat::Uncompressed);
        std::mem::drop(handle);

        assert_eq!(fixture.read_blob(hash).await, data);
        fixture.close().await;
    }

    #[fuchsia::test(threads = 10)]
    async fn test_recompress_delivery_blob_unaligned_trailing_chunk() {
        let fixture = new_blob_fixture().await;
        // 100 KiB has 3 full 32 KiB chunks + 4 KiB remainder, exercising complete() trailing chunk
        // compression.
        let mut data = vec![0x4a; 100 * 1024];
        rand::fill(&mut data[..]);
        let hash = fuchsia_merkle::root_from_slice(&data);
        let delivery_data = Type1Blob::generate(&data, CompressionMode::Always);

        {
            let blob_dir =
                fixture.volume().root().clone().into_any().downcast::<BlobDirectory>().unwrap();
            let mut writer =
                DeliveryBlobWriter::new(&blob_dir, hash, BlobStorageFormat::Lz4).await.unwrap();
            let vmo = writer.get_vmo(delivery_data.len() as u64).unwrap();
            vmo.write(&delivery_data, 0).unwrap();
            writer.bytes_ready(delivery_data.len() as u64).await.unwrap();
        }

        let handle = fixture.get_blob_handle(&format!("{}", hash)).await;
        let metadata = BlobMetadata::read_from(&handle).await.unwrap();
        assert_matches::assert_matches!(
            metadata.format,
            BlobFormat::ChunkedLz4WithRawChunks { .. }
        );
        std::mem::drop(handle);

        assert_eq!(fixture.read_blob(hash).await, data);
        fixture.close().await;
    }

    #[fuchsia::test(threads = 10)]
    async fn test_recompress_small_delivery_blob() {
        let fixture = new_blob_fixture().await;
        // 10 KiB is smaller than the 32 KiB chunk size.
        let mut data = vec![0x2b; 10 * 1024];
        rand::fill(&mut data[..]);
        let hash = fuchsia_merkle::root_from_slice(&data);
        let delivery_data = Type1Blob::generate(&data, CompressionMode::Always);

        {
            let blob_dir =
                fixture.volume().root().clone().into_any().downcast::<BlobDirectory>().unwrap();
            let mut writer =
                DeliveryBlobWriter::new(&blob_dir, hash, BlobStorageFormat::Lz4).await.unwrap();
            let vmo = writer.get_vmo(delivery_data.len() as u64).unwrap();
            vmo.write(&delivery_data, 0).unwrap();
            writer.bytes_ready(delivery_data.len() as u64).await.unwrap();
        }

        let handle = fixture.get_blob_handle(&format!("{}", hash)).await;
        let metadata = BlobMetadata::read_from(&handle).await.unwrap();
        assert_matches::assert_matches!(
            metadata.format,
            BlobFormat::ChunkedLz4WithRawChunks { .. }
        );
        std::mem::drop(handle);

        assert_eq!(fixture.read_blob(hash).await, data);
        fixture.close().await;
    }

    #[fuchsia::test(threads = 10)]
    async fn test_type2_delivery_blob_to_zstd() {
        let fixture = new_blob_fixture().await;
        let mut data = vec![0x6c; 128 * 1024];
        rand::fill(&mut data[..]);
        let hash = fuchsia_merkle::root_from_slice(&data);
        // Type 2 delivery blob uses 128 KiB chunks (Zstd V2), testing recompression to 32 KiB V3
        // chunks.
        let delivery_data = Type2Blob::generate(&data, CompressionMode::Always);

        {
            let blob_dir =
                fixture.volume().root().clone().into_any().downcast::<BlobDirectory>().unwrap();
            let mut writer =
                DeliveryBlobWriter::new(&blob_dir, hash, BlobStorageFormat::Zstd).await.unwrap();
            let vmo = writer.get_vmo(delivery_data.len() as u64).unwrap();
            vmo.write(&delivery_data, 0).unwrap();
            writer.bytes_ready(delivery_data.len() as u64).await.unwrap();
        }

        let handle = fixture.get_blob_handle(&format!("{}", hash)).await;
        let metadata = BlobMetadata::read_from(&handle).await.unwrap();
        assert_matches::assert_matches!(metadata.format, BlobFormat::ChunkedZstd { .. });
        std::mem::drop(handle);

        assert_eq!(fixture.read_blob(hash).await, data);
        fixture.close().await;
    }

    #[fuchsia::test(threads = 10)]
    async fn test_type3_delivery_blob_to_zstd() {
        let fixture = TestFixture::open(
            DeviceHolder::new(FakeDevice::new(16384, 512)),
            TestFixtureOptions {
                allow_type3_blobs: true,
                encrypted: false,
                as_blob: true,
                ..Default::default()
            },
        )
        .await;
        let mut data = vec![0x6c; 128 * 1024];
        rand::fill(&mut data[ChunkedArchiveOptions::V3_CHUNK_SIZE..]);
        let hash = fuchsia_merkle::root_from_slice(&data);
        // Type 3 delivery blob is compressed with LZ4.
        let delivery_data = Type3Blob::generate(&data, CompressionMode::Always);

        {
            let blob_dir =
                fixture.volume().root().clone().into_any().downcast::<BlobDirectory>().unwrap();
            let mut writer =
                DeliveryBlobWriter::new(&blob_dir, hash, BlobStorageFormat::Zstd).await.unwrap();
            let vmo = writer.get_vmo(delivery_data.len() as u64).unwrap();
            vmo.write(&delivery_data, 0).unwrap();
            writer.bytes_ready(delivery_data.len() as u64).await.unwrap();
        }

        let handle = fixture.get_blob_handle(&format!("{}", hash)).await;
        let metadata = BlobMetadata::read_from(&handle).await.unwrap();
        assert_matches::assert_matches!(metadata.format, BlobFormat::ChunkedZstd { .. });
        std::mem::drop(handle);

        assert_eq!(fixture.read_blob(hash).await, data);
        fixture.close().await;
    }

    #[fuchsia::test(threads = 10)]
    async fn test_recompress_delivery_blob_chunked_streaming() {
        let fixture = new_blob_fixture().await;
        let mut data = vec![0x8e; 200 * 1024];
        rand::fill(&mut data[..]);
        let hash = fuchsia_merkle::root_from_slice(&data);
        let delivery_data = Type1Blob::generate(&data, CompressionMode::Always);

        {
            let blob_dir =
                fixture.volume().root().clone().into_any().downcast::<BlobDirectory>().unwrap();
            let mut writer =
                DeliveryBlobWriter::new(&blob_dir, hash, BlobStorageFormat::Lz4).await.unwrap();
            let vmo = writer.get_vmo(delivery_data.len() as u64).unwrap();
            let list_of_writes = generate_list_of_writes(delivery_data.len() as u64);
            let mut write_offset = 0;
            let vmo_size = *RING_BUFFER_SIZE;
            for range in list_of_writes {
                let len = range.end - range.start;
                vmo.write(
                    &delivery_data[range.start as usize..range.end as usize],
                    write_offset % vmo_size,
                )
                .unwrap();
                writer.bytes_ready(len).await.unwrap();
                write_offset += len;
            }
        }

        let handle = fixture.get_blob_handle(&format!("{}", hash)).await;
        let metadata = BlobMetadata::read_from(&handle).await.unwrap();
        assert_matches::assert_matches!(
            metadata.format,
            BlobFormat::ChunkedLz4WithRawChunks { .. }
        );
        std::mem::drop(handle);

        assert_eq!(fixture.read_blob(hash).await, data);
        fixture.close().await;
    }

    #[fuchsia::test(threads = 10)]
    async fn test_delivery_blob_format_type1_zstd() {
        let fixture = new_blob_fixture().await;
        let mut data = vec![0x3c; 150 * 1024];
        rand::fill(&mut data[..]);
        let hash = fuchsia_merkle::root_from_slice(&data);
        let delivery_data = Type1Blob::generate(&data, CompressionMode::Always);

        {
            let blob_dir =
                fixture.volume().root().clone().into_any().downcast::<BlobDirectory>().unwrap();
            let mut writer =
                DeliveryBlobWriter::new(&blob_dir, hash, BlobStorageFormat::DeliveryBlob)
                    .await
                    .unwrap();
            let vmo = writer.get_vmo(delivery_data.len() as u64).unwrap();
            vmo.write(&delivery_data, 0).unwrap();
            writer.bytes_ready(delivery_data.len() as u64).await.unwrap();
        }

        let handle = fixture.get_blob_handle(&format!("{}", hash)).await;
        let metadata = BlobMetadata::read_from(&handle).await.unwrap();
        assert_matches::assert_matches!(metadata.format, BlobFormat::ChunkedZstd { .. });
        std::mem::drop(handle);

        assert_eq!(fixture.read_blob(hash).await, data);
        fixture.close().await;
    }

    #[fuchsia::test(threads = 10)]
    async fn test_delivery_blob_format_type3_lz4() {
        let fixture = TestFixture::open(
            DeviceHolder::new(FakeDevice::new(16384, 512)),
            TestFixtureOptions {
                allow_type3_blobs: true,
                encrypted: false,
                as_blob: true,
                ..Default::default()
            },
        )
        .await;
        let mut data = vec![0x5d; 150 * 1024];
        rand::fill(&mut data[ChunkedArchiveOptions::V3_CHUNK_SIZE..]);
        let hash = fuchsia_merkle::root_from_slice(&data);
        let delivery_data = Type3Blob::generate(&data, CompressionMode::Always);

        {
            let blob_dir =
                fixture.volume().root().clone().into_any().downcast::<BlobDirectory>().unwrap();
            let mut writer =
                DeliveryBlobWriter::new(&blob_dir, hash, BlobStorageFormat::DeliveryBlob)
                    .await
                    .unwrap();
            let vmo = writer.get_vmo(delivery_data.len() as u64).unwrap();
            vmo.write(&delivery_data, 0).unwrap();
            writer.bytes_ready(delivery_data.len() as u64).await.unwrap();
        }

        let handle = fixture.get_blob_handle(&format!("{}", hash)).await;
        let metadata = BlobMetadata::read_from(&handle).await.unwrap();
        assert_matches::assert_matches!(
            metadata.format,
            BlobFormat::ChunkedLz4WithRawChunks { .. }
        );
        std::mem::drop(handle);

        assert_eq!(fixture.read_blob(hash).await, data);
        fixture.close().await;
    }

    #[fuchsia::test(threads = 10)]
    async fn test_delivery_blob_format_uncompressed() {
        let fixture = new_blob_fixture().await;
        let mut data = vec![0x7e; 50 * 1024];
        rand::fill(&mut data[..]);
        let hash = fuchsia_merkle::root_from_slice(&data);
        let delivery_data = Type1Blob::generate(&data, CompressionMode::Never);

        {
            let blob_dir =
                fixture.volume().root().clone().into_any().downcast::<BlobDirectory>().unwrap();
            let mut writer =
                DeliveryBlobWriter::new(&blob_dir, hash, BlobStorageFormat::DeliveryBlob)
                    .await
                    .unwrap();
            let vmo = writer.get_vmo(delivery_data.len() as u64).unwrap();
            vmo.write(&delivery_data, 0).unwrap();
            writer.bytes_ready(delivery_data.len() as u64).await.unwrap();
        }

        let handle = fixture.get_blob_handle(&format!("{}", hash)).await;
        let metadata = BlobMetadata::read_from(&handle).await.unwrap();
        assert_matches::assert_matches!(metadata.format, BlobFormat::Uncompressed);
        std::mem::drop(handle);

        assert_eq!(fixture.read_blob(hash).await, data);
        fixture.close().await;
    }

    #[fuchsia::test(threads = 10)]
    async fn test_recompress_large_highly_compressible_blob() {
        // 512 KiB of zeros is 4x PAYLOAD_BUFFER_FLUSH_THRESHOLD (128 KiB), exercising
        // multi-batch streaming flushes during decompression while compressing to < 1 KiB
        // in Zstd so it arrives in a single VMO write.
        let data = vec![0u8; 512 * 1024];
        let hash = fuchsia_merkle::root_from_slice(&data);
        let delivery_data = Type1Blob::generate(&data, CompressionMode::Always);
        assert!(delivery_data.len() < *RING_BUFFER_SIZE as usize);

        for format in [BlobStorageFormat::Uncompressed, BlobStorageFormat::Lz4] {
            let fixture = new_blob_fixture().await;
            {
                let blob_dir =
                    fixture.volume().root().clone().into_any().downcast::<BlobDirectory>().unwrap();
                let mut writer = DeliveryBlobWriter::new(&blob_dir, hash, format).await.unwrap();
                let vmo = writer.get_vmo(delivery_data.len() as u64).unwrap();
                vmo.write(&delivery_data, 0).unwrap();
                writer.bytes_ready(delivery_data.len() as u64).await.unwrap();
            }

            assert_eq!(fixture.read_blob(hash).await, data);
            fixture.close().await;
        }
    }

    #[fuchsia::test(threads = 10)]
    async fn test_reject_truncated_archive_header() {
        let fixture = new_blob_fixture().await;
        let hash = fuchsia_merkle::root_from_slice(&[]);
        // Construct a compressed Type 1 blob header with payload_length = 4 bytes (too small for a
        // chunked archive header).
        let header =
            Type1Blob { header: Type1Blob::HEADER, payload_length: 4, is_compressed: true };
        let mut delivery_data = header.header_bytes();
        delivery_data.extend_from_slice(&[0u8; 4]);

        {
            let blob_dir =
                fixture.volume().root().clone().into_any().downcast::<BlobDirectory>().unwrap();
            let mut writer =
                DeliveryBlobWriter::new(&blob_dir, hash, BlobStorageFormat::Lz4).await.unwrap();
            let vmo = writer.get_vmo(delivery_data.len() as u64).unwrap();
            vmo.write(&delivery_data, 0).unwrap();
            assert!(writer.bytes_ready(delivery_data.len() as u64).await.is_err());
        }
        fixture.close().await;
    }

    #[fuchsia::test(threads = 10)]
    async fn test_reject_oversized_uncompressed_blob() {
        let fixture = new_blob_fixture().await;
        let hash = fuchsia_merkle::root_from_slice(&[]);
        let payload_length = (MAX_BLOB_SIZE + 1) as usize;
        let header = Type1Blob { header: Type1Blob::HEADER, payload_length, is_compressed: false };
        let header_bytes = header.header_bytes();
        let total_size = header_bytes.len() as u64 + payload_length as u64;

        {
            let blob_dir =
                fixture.volume().root().clone().into_any().downcast::<BlobDirectory>().unwrap();
            let mut writer =
                DeliveryBlobWriter::new(&blob_dir, hash, BlobStorageFormat::Lz4).await.unwrap();
            let vmo = writer.get_vmo(total_size).unwrap();
            vmo.write(&header_bytes, 0).unwrap();
            let err = writer.bytes_ready(header_bytes.len() as u64).await.unwrap_err();
            assert_eq!(map_to_status(err), Status::FILE_BIG);
        }
        fixture.close().await;
    }

    fn crc32_iso_hdlc(chunks: &[&[u8]]) -> u32 {
        let mut crc = 0xffff_ffffu32;
        for chunk in chunks {
            for &byte in *chunk {
                crc ^= byte as u32;
                for _ in 0..8 {
                    let mask = (crc & 1).wrapping_neg();
                    crc = (crc >> 1) ^ (0xedb8_8320 & mask);
                }
            }
        }
        !crc
    }

    #[fuchsia::test(threads = 10)]
    async fn test_reject_oversized_compressed_blob() {
        let fixture = new_blob_fixture().await;
        let hash = fuchsia_merkle::root_from_slice(&[]);

        // Build a 1-entry V2 ChunkedArchiveHeader (32 B) + SeekTableEntry (32 B) claiming
        // `decompressed_size = MAX_BLOB_SIZE + 1` and a 1-byte compressed payload.
        let mut archive_header = [0u8; 32];
        archive_header[0..8].copy_from_slice(&[0x46, 0x9b, 0x78, 0xef, 0x0f, 0xd0, 0xb2, 0x03]);
        archive_header[8..10].copy_from_slice(&2u16.to_le_bytes());
        archive_header[12..16].copy_from_slice(&1u32.to_le_bytes());

        let mut seek_entry = [0u8; 32];
        seek_entry[0..8].copy_from_slice(&0u64.to_le_bytes());
        seek_entry[8..16].copy_from_slice(&(MAX_BLOB_SIZE + 1).to_le_bytes());
        seek_entry[16..24].copy_from_slice(&64u64.to_le_bytes());
        seek_entry[24..32].copy_from_slice(&1u64.to_le_bytes());

        let checksum =
            crc32_iso_hdlc(&[&archive_header[0..16], &archive_header[20..32], &seek_entry]);
        archive_header[16..20].copy_from_slice(&checksum.to_le_bytes());

        let archive_length = archive_header.len() + seek_entry.len() + 1;
        let header = Type1Blob {
            header: Type1Blob::HEADER,
            payload_length: archive_length,
            is_compressed: true,
        };
        let mut delivery_data = header.header_bytes();
        delivery_data.extend_from_slice(&archive_header);
        delivery_data.extend_from_slice(&seek_entry);
        delivery_data.push(0);

        {
            let blob_dir =
                fixture.volume().root().clone().into_any().downcast::<BlobDirectory>().unwrap();
            let mut writer =
                DeliveryBlobWriter::new(&blob_dir, hash, BlobStorageFormat::Lz4).await.unwrap();
            let vmo = writer.get_vmo(delivery_data.len() as u64).unwrap();
            vmo.write(&delivery_data, 0).unwrap();
            let err = writer.bytes_ready(delivery_data.len() as u64).await.unwrap_err();
            assert_eq!(map_to_status(err), Status::FILE_BIG);
        }
        fixture.close().await;
    }

    #[fuchsia::test(threads = 10)]
    async fn test_short_circuit_type3_lz4_to_lz4() {
        let fixture = TestFixture::open(
            DeviceHolder::new(FakeDevice::new(16384, 512)),
            TestFixtureOptions {
                allow_type3_blobs: true,
                encrypted: false,
                as_blob: true,
                ..Default::default()
            },
        )
        .await;
        let mut data = vec![0x42; 150 * 1024];
        rand::fill(&mut data[ChunkedArchiveOptions::V3_CHUNK_SIZE..]);
        let hash = fuchsia_merkle::root_from_slice(&data);
        let delivery_data = Type3Blob::generate(&data, CompressionMode::Always);

        {
            let blob_dir =
                fixture.volume().root().clone().into_any().downcast::<BlobDirectory>().unwrap();
            let mut writer =
                DeliveryBlobWriter::new(&blob_dir, hash, BlobStorageFormat::Lz4).await.unwrap();
            assert!(writer.recompressor.is_none());
            let vmo = writer.get_vmo(delivery_data.len() as u64).unwrap();
            vmo.write(&delivery_data, 0).unwrap();
            writer.bytes_ready(delivery_data.len() as u64).await.unwrap();
            assert_eq!(writer.storage_format, BlobStorageFormat::DeliveryBlob);
            assert!(writer.recompressor.is_none());
        }

        let handle = fixture.get_blob_handle(&format!("{}", hash)).await;
        let metadata = BlobMetadata::read_from(&handle).await.unwrap();
        assert_matches::assert_matches!(
            metadata.format,
            BlobFormat::ChunkedLz4WithRawChunks { .. }
        );
        std::mem::drop(handle);

        assert_eq!(fixture.read_blob(hash).await, data);
        fixture.close().await;
    }

    #[fuchsia::test]
    fn test_parse_seek_table() {
        const CHUNK: usize = ChunkedArchiveOptions::V3_CHUNK_SIZE;
        let chunk = |decompressed_range, compressed_range| ChunkInfo {
            decompressed_range,
            compressed_range,
        };
        let lz4 = CompressionAlgorithm::Lz4;
        let zstd = CompressionAlgorithm::Zstd;

        // Empty seek tables are rejected cleanly without panicking.
        assert!(parse_seek_table(&[], lz4, 3).is_err());

        // A compressed chunk followed by an aligned raw chunk, and a raw final chunk. Offsets are
        // where the previous chunk ends.
        let seek_table = [
            chunk(0..CHUNK, 0..100),
            chunk(CHUNK..CHUNK * 2, RAW_CHUNK_ALIGNMENT..RAW_CHUNK_ALIGNMENT + CHUNK),
            chunk(
                CHUNK * 2..CHUNK * 2 + 5000,
                RAW_CHUNK_ALIGNMENT + CHUNK..RAW_CHUNK_ALIGNMENT + CHUNK + 5000,
            ),
        ];
        assert_eq!(
            parse_seek_table(&seek_table, lz4, 3).unwrap(),
            ParsedSeekTable {
                uncompressed_size: (CHUNK * 2 + 5000) as u64,
                chunk_size: CHUNK as u64,
                compressed_offsets: vec![0, 100, (RAW_CHUNK_ALIGNMENT + CHUNK) as u64],
            }
        );

        // Single-chunk V3 blobs always use V3_CHUNK_SIZE as the metadata chunk_size.
        assert_eq!(
            parse_seek_table(&[chunk(0..5000, 0..5000)], lz4, 3).unwrap(),
            ParsedSeekTable {
                uncompressed_size: 5000,
                chunk_size: CHUNK as u64,
                compressed_offsets: vec![0],
            }
        );
        assert_eq!(
            parse_seek_table(&[chunk(0..5000, 0..100)], zstd, 3).unwrap(),
            ParsedSeekTable {
                uncompressed_size: 5000,
                chunk_size: CHUNK as u64,
                compressed_offsets: vec![0],
            }
        );

        // V3 archives with a single chunk larger than V3_CHUNK_SIZE are rejected.
        assert!(parse_seek_table(&[chunk(0..CHUNK + 1, 0..CHUNK + 1)], lz4, 3).is_err());
        assert!(parse_seek_table(&[chunk(0..CHUNK + 1, 0..100)], zstd, 3).is_err());

        // V2 archives preserve rounding single-chunk blobs up to a Merkle block multiple.
        assert_eq!(
            parse_seek_table(&[chunk(0..5000, 0..100)], zstd, 2).unwrap(),
            ParsedSeekTable {
                uncompressed_size: 5000,
                chunk_size: fuchsia_merkle::BLOCK_SIZE as u64,
                compressed_offsets: vec![0],
            }
        );
        assert_eq!(
            parse_seek_table(&[chunk(0..65536, 0..100), chunk(65536..70536, 100..200)], zstd, 2)
                .unwrap(),
            ParsedSeekTable {
                uncompressed_size: 70536,
                chunk_size: 65536,
                compressed_offsets: vec![0, 100],
            }
        );

        // Zstd chunks are never aligned as raw and must always be contiguous.
        assert_eq!(
            parse_seek_table(
                &[chunk(0..CHUNK, 0..100), chunk(CHUNK..CHUNK * 2, 100..100 + CHUNK)],
                zstd,
                3
            )
            .unwrap(),
            ParsedSeekTable {
                uncompressed_size: (CHUNK * 2) as u64,
                chunk_size: CHUNK as u64,
                compressed_offsets: vec![0, 100],
            }
        );
        assert!(
            parse_seek_table(
                &[
                    chunk(0..CHUNK, 0..100),
                    chunk(CHUNK..CHUNK * 2, RAW_CHUNK_ALIGNMENT..RAW_CHUNK_ALIGNMENT + CHUNK)
                ],
                zstd,
                3
            )
            .is_err()
        );

        // Raw LZ4 chunks must be aligned, other chunks must be contiguous, and LZ4 chunks can't be
        // larger than their uncompressed data.
        assert!(
            parse_seek_table(
                &[chunk(0..CHUNK, 0..100), chunk(CHUNK..CHUNK * 2, 100..100 + CHUNK)],
                lz4,
                3
            )
            .is_err()
        );
        assert!(
            parse_seek_table(&[chunk(0..CHUNK, 0..100), chunk(CHUNK..CHUNK * 2, 200..300)], lz4, 3)
                .is_err()
        );
        assert!(parse_seek_table(&[chunk(0..CHUNK, 0..CHUNK + 1)], lz4, 3).is_err());
        assert!(
            parse_seek_table(
                &[
                    chunk(0..CHUNK, 0..100),
                    chunk(CHUNK..CHUNK * 3, RAW_CHUNK_ALIGNMENT..RAW_CHUNK_ALIGNMENT + CHUNK * 2)
                ],
                lz4,
                3
            )
            .is_err()
        );
    }

    /// Returns the coalesced physical device ranges backing `handle`'s data attribute.
    async fn data_device_ranges(handle: &DataObjectHandle<FxVolume>) -> Vec<Range<u64>> {
        use futures::StreamExt as _;
        let layer_set = handle.store().tree().layer_set();
        let mut merger = layer_set.merger();
        let stream =
            handle.extent_stream(&mut merger, fxfs::object_store::AttributeId::DATA).await.unwrap();
        let mut stream = std::pin::pin!(stream);
        let mut raw: Vec<Range<u64>> = Vec::new();
        while let Some(ext) = stream.next().await {
            let (logical_range, extent_value) = ext.unwrap();
            let fxfs::object_store::ExtentValue::Some { device_offset, .. } = extent_value else {
                continue;
            };
            let dev = device_offset..device_offset + (logical_range.end - logical_range.start);
            if let Some(last) = raw.last_mut()
                && last.end == dev.start
            {
                last.end = dev.end;
            } else {
                raw.push(dev);
            }
        }
        raw
    }

    #[fuchsia::test(threads = 10)]
    async fn test_interleaved_uncompressed_blobs_are_contiguous_on_device() {
        let fixture = new_blob_fixture().await;
        let mut data_a = vec![0xaa; 640 * 1024];
        let mut data_b = vec![0xbb; 640 * 1024];
        rand::fill(&mut data_a[..64]);
        rand::fill(&mut data_b[..64]);
        let hash_a = fuchsia_merkle::root_from_slice(&data_a);
        let hash_b = fuchsia_merkle::root_from_slice(&data_b);
        let delivery_a = Type1Blob::generate(&data_a, CompressionMode::Never);
        let delivery_b = Type1Blob::generate(&data_b, CompressionMode::Never);

        {
            let blob_dir =
                fixture.volume().root().clone().into_any().downcast::<BlobDirectory>().unwrap();
            let mut writer_a =
                DeliveryBlobWriter::new(&blob_dir, hash_a, BlobStorageFormat::DeliveryBlob)
                    .await
                    .unwrap();
            let mut writer_b =
                DeliveryBlobWriter::new(&blob_dir, hash_b, BlobStorageFormat::DeliveryBlob)
                    .await
                    .unwrap();
            let vmo_a = writer_a.get_vmo(delivery_a.len() as u64).unwrap();
            let vmo_b = writer_b.get_vmo(delivery_b.len() as u64).unwrap();
            let vmo_size = vmo_a.get_size().unwrap();
            let writes_a = generate_list_of_writes(delivery_a.len() as u64);
            let writes_b = generate_list_of_writes(delivery_b.len() as u64);
            assert!(writes_a.len() >= 5);
            for i in 0..std::cmp::max(writes_a.len(), writes_b.len()) {
                if let Some(r) = writes_a.get(i) {
                    vmo_a
                        .write(&delivery_a[r.start as usize..r.end as usize], r.start % vmo_size)
                        .unwrap();
                    writer_a.bytes_ready(r.end - r.start).await.unwrap();
                }
                if let Some(r) = writes_b.get(i) {
                    vmo_b
                        .write(&delivery_b[r.start as usize..r.end as usize], r.start % vmo_size)
                        .unwrap();
                    writer_b.bytes_ready(r.end - r.start).await.unwrap();
                }
            }
        }

        let handle_a = fixture.get_blob_handle(&format!("{hash_a}")).await;
        let handle_b = fixture.get_blob_handle(&format!("{hash_b}")).await;
        assert_eq!(data_device_ranges(&handle_a).await.len(), 1);
        assert_eq!(data_device_ranges(&handle_b).await.len(), 1);
        std::mem::drop(handle_a);
        std::mem::drop(handle_b);

        assert_eq!(fixture.read_blob(hash_a).await, data_a);
        assert_eq!(fixture.read_blob(hash_b).await, data_b);
        fixture.close().await;
    }

    #[fuchsia::test(threads = 10)]
    async fn test_prealloc_falls_back_cleanly_under_tight_byte_limit() {
        let fixture = new_blob_fixture().await;
        let data = vec![0x5a; 300 * 1024];
        let hash = fuchsia_merkle::root_from_slice(&data);
        let delivery = Type1Blob::generate(&data, CompressionMode::Never);

        let store = fixture.volume().volume().store();
        let bs = fixture.fs().block_size().get();
        let used = fixture.fs().allocator().owner_allocation_info(store.store_object_id()).0;
        let mut txn = fixture
            .fs()
            .root_store()
            .new_transaction(fxfs::object_store::transaction::lock_keys![], Default::default())
            .await
            .unwrap();
        fixture
            .fs()
            .allocator()
            .set_bytes_limit(&mut txn, store.store_object_id(), used + 340 * 1024 + 8 * bs)
            .unwrap();
        txn.commit().await.unwrap();

        // Temporarily hold 200 KiB of the store's byte limit (and physical range `[start, +200K)`)
        // across the first 128 KiB flush so `writer`'s initial 300 KiB preallocation is clamped to
        // ~172 KiB, then release the temporary hold so subsequent flushes tear out of the clamped
        // preallocation and fall back into the lower freed range (producing multiple extents).
        let mut temp_prealloc = Some(
            fixture
                .fs()
                .allocator()
                .preallocate(store.store_object_id(), 200 * 1024)
                .await
                .unwrap(),
        );
        assert_eq!(temp_prealloc.as_ref().unwrap().remaining(), 200 * 1024);

        {
            let blob_dir =
                fixture.volume().root().clone().into_any().downcast::<BlobDirectory>().unwrap();
            let mut writer =
                DeliveryBlobWriter::new(&blob_dir, hash, BlobStorageFormat::DeliveryBlob)
                    .await
                    .unwrap();
            let vmo = writer.get_vmo(delivery.len() as u64).unwrap();
            let vmo_size = vmo.get_size().unwrap();
            let mut offset = 0u64;
            // Write in 140 KiB chunks so the first chunk still exceeds the 128 KiB payload buffer
            // flush threshold after stripping the 12-byte Type1 delivery blob header.
            for chunk in delivery.chunks(140 * 1024) {
                let vmo_offset = offset % vmo_size;
                let first_len = std::cmp::min(chunk.len(), (vmo_size - vmo_offset) as usize);
                vmo.write(&chunk[..first_len], vmo_offset).unwrap();
                if first_len < chunk.len() {
                    vmo.write(&chunk[first_len..], 0).unwrap();
                }
                offset += chunk.len() as u64;
                writer.bytes_ready(chunk.len() as u64).await.unwrap();
                if writer.payload_persisted > 0 && temp_prealloc.is_some() {
                    let remaining = writer.preallocation.as_ref().unwrap().remaining();
                    assert!(
                        remaining < (300 - 128) * 1024,
                        "expected clamped preallocation, got {remaining} remaining"
                    );
                    temp_prealloc = None;
                }
            }
        }
        let handle = fixture.get_blob_handle(&format!("{hash}")).await;
        let ranges = data_device_ranges(&handle).await;
        assert!(ranges.len() >= 2, "expected multiple extents after fallback, got {ranges:?}");
        std::mem::drop(handle);

        assert_eq!(fixture.read_blob(hash).await, data);
        fixture.close().await;
    }

    #[fuchsia::test(threads = 10)]
    async fn test_recompress_zstd_to_lz4_over_estimate_releases_tail() {
        let fixture = new_blob_fixture().await;
        // Each 256-byte block has 160 fresh random bytes followed by 96 zero bytes: both ZSTD and
        // LZ4 compress the zero runs while emitting literals for the random bytes (~330 KiB each),
        // so `min(512 KiB, 1.5 * zstd + 16 KiB)` (~503 KiB) over-estimates the ~330 KiB LZ4 output
        // and must release the unused ~173 KiB tail on completion.
        let mut data = vec![0u8; 512 * 1024];
        rand::fill(&mut data[..]);
        for chunk in data.chunks_exact_mut(256) {
            chunk[160..].fill(0);
        }
        let hash = fuchsia_merkle::root_from_slice(&data);
        let delivery = Type1Blob::generate(&data, CompressionMode::Always);

        {
            let blob_dir =
                fixture.volume().root().clone().into_any().downcast::<BlobDirectory>().unwrap();
            let mut writer =
                DeliveryBlobWriter::new(&blob_dir, hash, BlobStorageFormat::Lz4).await.unwrap();
            let vmo = writer.get_vmo(delivery.len() as u64).unwrap();
            let vmo_size = vmo.get_size().unwrap();
            for r in generate_list_of_writes(delivery.len() as u64) {
                vmo.write(&delivery[r.start as usize..r.end as usize], r.start % vmo_size).unwrap();
                writer.bytes_ready(r.end - r.start).await.unwrap();
            }
        }

        let handle = fixture.get_blob_handle(&format!("{hash}")).await;
        let stored_size = fxfs::object_handle::ReadObjectHandle::get_size(&handle);
        assert!(
            stored_size > 2 * PAYLOAD_BUFFER_FLUSH_THRESHOLD as u64,
            "expected multiple flushes, got stored_size={stored_size}"
        );
        let estimate_lower_bound =
            (delivery.len() as u64 * LZ4_FROM_ZSTD_NUMERATOR) / LZ4_FROM_ZSTD_DENOMINATOR;
        assert!(
            stored_size < estimate_lower_bound,
            "expected over-estimated preallocation: stored_size={stored_size}, \
            estimate_lower_bound={estimate_lower_bound}"
        );
        let ranges = data_device_ranges(&handle).await;
        assert_eq!(ranges.len(), 1, "expected contiguous LZ4 output, got {ranges:?}");
        let bs = fixture.fs().block_size();
        assert_eq!(ranges[0].end - ranges[0].start, bs.align_up(stored_size).unwrap());
        std::mem::drop(handle);

        assert_eq!(fixture.read_blob(hash).await, data);
        // `close()` runs fsck, verifying that no over-held bytes leaked in allocator accounting.
        fixture.close().await;
    }

    #[fuchsia::test(threads = 10)]
    async fn test_recompress_zstd_to_lz4_under_estimate_falls_back_to_extra_extent() {
        let fixture = new_blob_fixture().await;
        // Random bytes drawn from 16 values have no long repeats for LZ4 to match, but ZSTD's
        // entropy coding halves them, so LZ4 output is ~1.75x the ZSTD payload and exceeds the
        // preallocation estimate.
        let mut data = vec![0u8; 1024 * 1024];
        rand::fill(&mut data[..]);
        for byte in &mut data {
            *byte &= 0x0f;
        }
        let hash = fuchsia_merkle::root_from_slice(&data);
        let delivery = Type1Blob::generate(&data, CompressionMode::Always);

        {
            let blob_dir =
                fixture.volume().root().clone().into_any().downcast::<BlobDirectory>().unwrap();
            let mut writer =
                DeliveryBlobWriter::new(&blob_dir, hash, BlobStorageFormat::Lz4).await.unwrap();
            let vmo = writer.get_vmo(delivery.len() as u64).unwrap();
            let vmo_size = vmo.get_size().unwrap();
            for r in generate_list_of_writes(delivery.len() as u64) {
                vmo.write(&delivery[r.start as usize..r.end as usize], r.start % vmo_size).unwrap();
                writer.bytes_ready(r.end - r.start).await.unwrap();
            }
        }

        // Check the data really was under-estimated; the estimate can't exceed this bound because
        // the ZSTD payload is smaller than the delivery blob.
        let handle = fixture.get_blob_handle(&format!("{hash}")).await;
        let estimate_bound = (delivery.len() as u64 * LZ4_FROM_ZSTD_NUMERATOR)
            .div_ceil(LZ4_FROM_ZSTD_DENOMINATOR)
            + LZ4_FROM_ZSTD_MARGIN_BYTES;
        let stored_size = fxfs::object_handle::ReadObjectHandle::get_size(&handle);
        assert!(stored_size > estimate_bound, "{stored_size} <= {estimate_bound}");
        std::mem::drop(handle);

        assert_eq!(fixture.read_blob(hash).await, data);
        fixture.close().await;
    }

    async fn write_delivery_blob_ranges(
        fixture: &TestFixture,
        hash: Hash,
        delivery: &[u8],
        ranges: &[Range<u64>],
        storage_format: BlobStorageFormat,
    ) {
        let blob_dir =
            fixture.volume().root().clone().into_any().downcast::<BlobDirectory>().unwrap();
        let mut writer = DeliveryBlobWriter::new(&blob_dir, hash, storage_format).await.unwrap();
        let vmo = writer.get_vmo(delivery.len() as u64).unwrap();
        let vmo_size = vmo.get_size().unwrap();
        for r in ranges {
            vmo.write(&delivery[r.start as usize..r.end as usize], r.start % vmo_size).unwrap();
            writer.bytes_ready(r.end - r.start).await.unwrap();
        }
    }

    #[fuchsia::test(threads = 10)]
    async fn test_parallel_recompress_mixed_raw_and_compressed_chunks_concurrent() {
        let fixture = new_blob_fixture().await;
        // 64 chunks (2 MiB) + unaligned tail exceeds the per-writer in-flight window across any
        // supported worker count, exercising backpressure, strict ordered reassembly, mixed
        // compressed/raw-aligned chunks, and concurrent writers sharing `COMPRESSION_POOL`.
        let make_blob = |seed_byte: u8| {
            let chunk_size = ChunkedArchiveOptions::V3_CHUNK_SIZE;
            let mut data = vec![0u8; 64 * chunk_size + 137];
            for (idx, chunk) in data.chunks_mut(chunk_size).enumerate() {
                if idx % 3 == 0 {
                    // Incompressible chunk: triggers raw-chunk fallback & alignment.
                    rand::fill(chunk);
                } else {
                    // Compressible chunk with unique pattern per chunk to detect any reordering.
                    for (i, b) in chunk.iter_mut().enumerate() {
                        *b = seed_byte
                            .wrapping_add((idx as u8).wrapping_mul(7))
                            .wrapping_add(if i % 16 < 12 { 0 } else { (i & 0xff) as u8 });
                    }
                }
            }
            let hash = fuchsia_merkle::root_from_slice(&data);
            let delivery = Type1Blob::generate(&data, CompressionMode::Always);
            (data, hash, delivery)
        };

        let (data_a, hash_a, delivery_a) = make_blob(0x11);
        let (data_b, hash_b, delivery_b) = make_blob(0x73);
        let writes_a = generate_list_of_writes(delivery_a.len() as u64);
        let writes_b = generate_list_of_writes(delivery_b.len() as u64);

        futures::future::join(
            write_delivery_blob_ranges(
                &fixture,
                hash_a,
                &delivery_a,
                &writes_a,
                BlobStorageFormat::Lz4,
            ),
            write_delivery_blob_ranges(
                &fixture,
                hash_b,
                &delivery_b,
                &writes_b,
                BlobStorageFormat::Lz4,
            ),
        )
        .await;

        assert_eq!(fixture.read_blob(hash_a).await, data_a);
        assert_eq!(fixture.read_blob(hash_b).await, data_b);
        fixture.close().await;
    }

    #[fuchsia::test(threads = 10)]
    async fn test_parallel_recompress_drop_mid_write_cancels_cleanly() {
        let fixture = new_blob_fixture().await;
        // Semi-compressible 2 MiB payload so the ZSTD delivery blob spans many `BytesReady` calls
        // (~1.25 MiB compressed) and has chunks actively queued in `COMPRESSION_POOL` when dropped.
        let mut data = vec![0u8; 64 * ChunkedArchiveOptions::V3_CHUNK_SIZE];
        rand::fill(&mut data[..]);
        for block in data.chunks_exact_mut(256) {
            block[160..].fill(0);
        }
        let hash = fuchsia_merkle::root_from_slice(&data);
        let delivery = Type1Blob::generate(&data, CompressionMode::Always);
        let writes = generate_list_of_writes(delivery.len() as u64);
        assert!(writes.len() >= 4, "expected multiple BytesReady writes, got {}", writes.len());

        // Feed half of the blob so chunks are queued/in-flight in `COMPRESSION_POOL`, then drop.
        write_delivery_blob_ranges(
            &fixture,
            hash,
            &delivery,
            &writes[..writes.len() / 2],
            BlobStorageFormat::Lz4,
        )
        .await;

        // Now write the same blob to completion and verify it reads back intact.
        write_delivery_blob_ranges(&fixture, hash, &delivery, &writes, BlobStorageFormat::Lz4)
            .await;

        assert_eq!(fixture.read_blob(hash).await, data);
        fixture.close().await;
    }
}
