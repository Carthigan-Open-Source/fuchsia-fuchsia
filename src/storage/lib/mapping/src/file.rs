// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::fsverity::read_fsverity_metadata;
use crate::reader::{
    BlockService, GuardedBlockService, MAX_READ_BUFFER_SIZE, read_aligned_range,
    read_aligned_range_with_precommit,
};
use crate::{
    BLOCK_SIZE, DeliveryAlignment, Extents, MAPPING_SLOT_PAYLOAD, MappingCommand, MappingPayload,
    NullPageRequest, PageRequest, RawEncryptionKey, RawMappingCommand,
};
use anyhow::{Error, anyhow, bail};
use blob_metadata::{BlobMetadata, BlobMetadataV53, BlobMetadataV64, MerkleLeaves};
use byteorder::{LittleEndian, ReadBytesExt};
use delivery_blob::compression::{
    ChunkedArchiveError, CompressionAlgorithm, CompressionInfo, DataBuffer, StreamingDecompressor,
};
use delivery_blob::{expected_merkle_leaf_bytes, expected_merkle_leaf_count};
use fsverity_merkle::MerkleVerifier;
use fuchsia_sync::{Mutex, MutexGuard};
use futures::channel::oneshot;
use fxfs_crypto::{Cipher, FxfsCipher, XtsKey};
use std::borrow::Borrow;
use std::cmp::{max, min};
use std::collections::hash_map::{Entry, HashMap};
use std::num::NonZero;
use std::ops::{ControlFlow, Range};
use std::sync::{Arc, OnceLock, Weak};
use storage_profile::{FileMessage, Message as _};
use storage_ptr_slice::{MutPtrByteSlice, PtrByteSlice};
use storage_units::{BlockSize, page_size};
use vmo_fifo::{Message, Receiver, SlotGuard};
use zx::sys::zx_page_request_command_t::{ZX_PAGER_VMO_COMPLETE, ZX_PAGER_VMO_READ};

/// Target readahead size (128 KiB), matching Fxfs.
///
/// Uncompressed and encrypted files always use this size. For compressed files, the effective size
/// is adjusted so that each readahead window aligns to a whole number of compression chunks.
pub const TARGET_READ_AHEAD_SIZE: u64 = 128 * 1024;

/// Default Merkle verification alignment (32 KiB) for uncompressed blobs, matching standard
/// compressed blob chunk sizes.
pub const DEFAULT_VERIFICATION_ALIGNMENT: u64 = 32 * 1024;

/// Fxfs attribute ID for regular file contents (`AttributeId::DATA` in Fxfs).
///
/// `FxfsCipher` derives the upper 64 bits of its AES-XTS tweak from `attribute_id`, so file data
/// blocks and metadata blocks are decrypted with their respective attribute IDs.
pub const DATA_ATTRIBUTE_ID: u64 = 0;

/// Upper bound on serialized `BlobMetadata` read into driver memory (16 MiB, covering the 8 MiB
/// Merkle leaf table for `delivery_blob::MAX_BLOB_SIZE` plus framing, compressed seek offsets, and
/// block alignment).
pub const MAX_BLOB_METADATA_SIZE: u64 = 16 * 1024 * 1024;

/// Calculates the readahead size for a given `compression_chunk_size`, rounding down
/// `target_read_ahead_size` to a multiple of `compression_chunk_size`, or returning
/// `compression_chunk_size` if it is larger than `target_read_ahead_size`.
fn read_ahead_size_for_chunk_size(compression_chunk_size: u64, target_read_ahead_size: u64) -> u64 {
    if compression_chunk_size >= target_read_ahead_size {
        compression_chunk_size
    } else {
        (target_read_ahead_size / compression_chunk_size) * compression_chunk_size
    }
}

// Begins a `page_fault` trace flow and returns its non-zero ID when the `"storage"` trace
// category is enabled, or `0` without calling `Id::new()` when tracing is disabled.
fn begin_page_fault_flow() -> u64 {
    let mut trace_flow_id = 0;
    storage_trace::flow_begin!("storage", "page_fault", {
        let id = storage_trace::Id::new();
        trace_flow_id = id.into();
        id
    });
    trace_flow_id
}

fn trace_read_callback_flow(trace_flow_id: u64, end_flow: bool) {
    if trace_flow_id != 0 {
        if end_flow {
            storage_trace::flow_end!("storage", "page_fault", trace_flow_id.into());
        } else {
            storage_trace::flow_step!("storage", "page_fault", trace_flow_id.into());
        }
    }
}

/// Returns the trace flow ID for the next child delivery command, consuming the incoming
/// `trace_flow_id` for the first command and starting a fresh flow for subsequent split commands
/// when tracing is enabled.
fn next_child_trace_flow_id(trace_flow_id: &mut u64, has_trace_flow: bool) -> u64 {
    if *trace_flow_id != 0 {
        std::mem::take(trace_flow_id)
    } else if has_trace_flow {
        begin_page_fault_flow()
    } else {
        0
    }
}

/// Transformation applied to stored data before it can be presented to the reader.
#[derive(Default)]
pub enum Transform {
    /// The file is stored uncompressed and unencrypted.
    #[default]
    None,
    /// The file is stored compressed with chunked metadata.
    Compressed(CompressionInfo),
    /// The file is stored encrypted with a cipher.
    Encrypted(Arc<dyn Cipher>),
    /// The file is protected by fsverity (and optionally encrypted with a cipher).
    Fsverity { cipher: Option<Arc<dyn Cipher>>, verifier: MerkleVerifier },
}

impl std::fmt::Debug for Transform {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::None => write!(f, "Transform::None"),
            Self::Compressed(_) => write!(f, "Transform::Compressed(..)"),
            Self::Encrypted(cipher) => f.debug_tuple("Transform::Encrypted").field(cipher).finish(),
            Self::Fsverity { cipher, .. } => f
                .debug_struct("Transform::Fsverity")
                .field("cipher", cipher)
                .finish_non_exhaustive(),
        }
    }
}

impl From<Option<CompressionInfo>> for Transform {
    fn from(info: Option<CompressionInfo>) -> Self {
        match info {
            Some(info) => Self::Compressed(info),
            None => Self::None,
        }
    }
}

impl From<CompressionInfo> for Transform {
    fn from(info: CompressionInfo) -> Self {
        Self::Compressed(info)
    }
}

impl From<Arc<dyn Cipher>> for Transform {
    fn from(cipher: Arc<dyn Cipher>) -> Self {
        Self::Encrypted(cipher)
    }
}

#[derive(Clone)]
struct FileCompression(Arc<File>);

impl Borrow<CompressionInfo> for FileCompression {
    fn borrow(&self) -> &CompressionInfo {
        self.0.compression_info().expect("compression_info missing")
    }
}

struct CompressedChild {
    parent_key: u64,
    spec: erofs_zmap::ErofsZmapSpec,
}

// Backing target for a `File`'s extents.
enum FileBacking {
    // Extents map to physical byte offsets on `Files::service`, with an optional compression or
    // encryption transform.
    Device(Transform),

    // Extents map to logical byte offsets within the parent file registered under this key in
    // `Files::parent_files`.
    ParentKey(u64),

    // Compressed EROFS child file whose zmap resides in the parent file's VMO (looked up via
    // `parent_files.delivery_handler.get_vmo(parent_key)`) and whose compressed pclusters are read
    // from `parent_key` in `Files::parent_files`.
    ParentCompressed(CompressedChild),
}

// `Transform` has unused discriminant values and is larger than `u64` / `CompressedChild`, so
// niche optimization keeps `FileBacking` the exact same size as `Transform` (zero per-`File`
// memory overhead).
const _: () = assert!(std::mem::size_of::<FileBacking>() == std::mem::size_of::<Transform>());

/// A mapped file containing extents and either an optional storage transformation (compression or
/// encryption) or a backing parent file key.
pub struct File {
    extents: Extents,
    uncompressed_size: u64,
    backing: FileBacking,

    // Holds the first FIFO `SlotGuard` that retired or began replacing this `File` so its slot
    // stays unpopped until all in-flight block reads on this `File` complete. Because a `Files`
    // session is driven by a single FIFO `Receiver` whose `read_head` advances only across
    // contiguous completed slots, keeping the first retiring slot unpopped also prevents any later
    // superseding `Mappings` or `CloseBlob` slot from retiring early.
    retired_slot_guard: OnceLock<Arc<SlotGuard<RawMappingCommand>>>,
}

impl File {
    pub fn new(extents: Extents, uncompressed_size: u64, transform: Transform) -> Self {
        Self {
            extents,
            uncompressed_size,
            backing: FileBacking::Device(transform),
            retired_slot_guard: OnceLock::new(),
        }
    }

    /// Creates a child file whose extents map to logical byte offsets in `parent_key`.
    pub fn new_child(extents: Extents, uncompressed_size: u64, parent_key: u64) -> Self {
        Self {
            extents,
            uncompressed_size,
            backing: FileBacking::ParentKey(parent_key),
            retired_slot_guard: OnceLock::new(),
        }
    }

    /// Creates a compressed EROFS child file backed by `parent_key` and described by `spec`.
    pub fn new_child_compressed(parent_key: u64, spec: erofs_zmap::ErofsZmapSpec) -> Self {
        Self {
            extents: Extents::default(),
            uncompressed_size: spec.file_size,
            backing: FileBacking::ParentCompressed(CompressedChild { parent_key, spec }),
            retired_slot_guard: OnceLock::new(),
        }
    }

    fn attach_slot_guard(&self, slot_guard: Option<Arc<SlotGuard<RawMappingCommand>>>) {
        if let Some(guard) = slot_guard {
            let _ = self.retired_slot_guard.set(guard);
        }
    }

    /// Returns `parent_key` if this file maps logical byte offsets within a parent file.
    pub fn parent_key(&self) -> Option<u64> {
        match &self.backing {
            FileBacking::ParentKey(parent_key) => Some(*parent_key),
            FileBacking::ParentCompressed(child) => Some(child.parent_key),
            FileBacking::Device(_) => None,
        }
    }

    /// Returns the EROFS zmap spec if this is a compressed child file.
    pub fn compressed_spec(&self) -> Option<&erofs_zmap::ErofsZmapSpec> {
        match &self.backing {
            FileBacking::ParentCompressed(child) => Some(&child.spec),
            FileBacking::Device(_) | FileBacking::ParentKey(_) => None,
        }
    }

    /// Returns the extents mapping logical offsets to device or parent-file offsets.
    pub fn extents(&self) -> &Extents {
        &self.extents
    }

    /// Returns the uncompressed size of the file in bytes.
    pub fn uncompressed_size(&self) -> u64 {
        self.uncompressed_size
    }

    /// Returns the transform applied to the file if compressed or encrypted.
    pub fn transform(&self) -> &Transform {
        match &self.backing {
            FileBacking::Device(transform) => transform,
            FileBacking::ParentKey(_) | FileBacking::ParentCompressed(_) => &Transform::None,
        }
    }

    /// Returns decompression metadata if the file is compressed.
    pub fn compression_info(&self) -> Option<&CompressionInfo> {
        match self.transform() {
            Transform::Compressed(info) => Some(info),
            _ => None,
        }
    }

    /// Returns the cipher if the file is encrypted.
    pub fn cipher(&self) -> Option<&Arc<dyn Cipher>> {
        match self.transform() {
            Transform::Encrypted(cipher) | Transform::Fsverity { cipher: Some(cipher), .. } => {
                Some(cipher)
            }
            _ => None,
        }
    }

    /// Returns the read-ahead window size in bytes for this file.
    pub fn read_ahead_size(&self) -> u64 {
        match self.transform() {
            Transform::Compressed(info) => {
                read_ahead_size_for_chunk_size(info.chunk_size(), TARGET_READ_AHEAD_SIZE)
            }
            Transform::None | Transform::Encrypted(_) | Transform::Fsverity { .. } => {
                TARGET_READ_AHEAD_SIZE
            }
        }
    }

    /// Returns the Merkle verification alignment in bytes for this file (`chunk_size` for
    /// compressed files, or [`DEFAULT_VERIFICATION_ALIGNMENT`] for uncompressed/encrypted files).
    pub fn verification_alignment(&self) -> u64 {
        match self.transform() {
            Transform::Compressed(info) => info.chunk_size(),
            Transform::None | Transform::Encrypted(_) | Transform::Fsverity { .. } => {
                DEFAULT_VERIFICATION_ALIGNMENT
            }
        }
    }

    /// Returns the maximum uncompressed byte length for a single [`PageRequest`] window on a file
    /// with `window_alignment` (`MAX_READ_BUFFER_SIZE` rounded down to a multiple of
    /// `window_alignment`, or `window_alignment` if larger).
    fn max_page_request_window(window_alignment: u64) -> u64 {
        max((MAX_READ_BUFFER_SIZE as u64 / window_alignment) * window_alignment, window_alignment)
    }

    /// Expands `original_range` to `window_alignment` boundaries, clamped to the page-aligned end
    /// of the file, or returns `None` if `original_range` is empty, starts past the end of the
    /// file, or aligning the file size overflows.
    fn aligned_read_range(
        &self,
        original_range: Range<u64>,
        window_alignment: u64,
    ) -> Option<Range<u64>> {
        self.aligned_read_range_for_page_size(original_range, window_alignment, page_size().into())
    }

    fn aligned_read_range_for_page_size(
        &self,
        original_range: Range<u64>,
        window_alignment: u64,
        page_size: BlockSize,
    ) -> Option<Range<u64>> {
        if original_range.is_empty() {
            return None;
        }
        let page_aligned_size = page_size.align_up(self.uncompressed_size)?;
        if original_range.start >= page_aligned_size {
            return None;
        }
        Some(
            (original_range.start / window_alignment) * window_alignment
                ..min(original_range.end.next_multiple_of(window_alignment), page_aligned_size),
        )
    }

    /// Copies or decrypts a block-aligned `src` chunk starting at `chunk_offset` into `dest`,
    /// preserving zero-filled sparse holes and zeroing any trailing bytes past
    /// `self.uncompressed_size` (including any extra page-alignment tail in `dest`).
    fn maybe_decrypt(
        &self,
        chunk_offset: u64,
        src: PtrByteSlice<'_>,
        mut dest: MutPtrByteSlice<'_>,
    ) -> Result<(), Error> {
        let buf_len = src.len();
        let dest_len = dest.len();
        debug_assert!(dest_len >= buf_len);
        let valid_len =
            min(buf_len as u64, self.uncompressed_size.saturating_sub(chunk_offset)) as usize;

        if let Some(cipher) = self.cipher() {
            if !self.extents.has_sparse() {
                cipher.decrypt_to(
                    0,
                    DATA_ATTRIBUTE_ID,
                    0,
                    chunk_offset,
                    src,
                    dest.reborrow().subslice_mut(0..buf_len),
                )?;
            } else {
                // Decrypt contiguous non-sparse runs while keeping sparse holes (which
                // `read_aligned_range` zero-fills in `src`) as zeros instead of XTS-decrypting
                // them into non-zero ciphertext.
                let chunk_end = chunk_offset + buf_len as u64;
                let mut decrypt_run: Option<Range<u64>> = None;
                for extent in self
                    .extents
                    .iter_extents(chunk_offset)
                    .take_while(|e| e.logical_range().start < chunk_end)
                {
                    let logical = extent.logical_range();
                    let slice_start = max(logical.start, chunk_offset);
                    let slice_end = min(logical.end, chunk_end);
                    if slice_start >= slice_end {
                        continue;
                    }
                    if extent.is_sparse() {
                        if let Some(run) = decrypt_run.take() {
                            let rel = (run.start - chunk_offset) as usize
                                ..(run.end - chunk_offset) as usize;
                            cipher.decrypt_to(
                                0,
                                DATA_ATTRIBUTE_ID,
                                0,
                                run.start,
                                src.subslice(rel.clone()),
                                dest.reborrow().subslice_mut(rel),
                            )?;
                        }
                        let rel_range = (slice_start - chunk_offset) as usize
                            ..(slice_end - chunk_offset) as usize;
                        dest.reborrow().subslice_mut(rel_range).fill(0);
                    } else if let Some(run) = &mut decrypt_run {
                        run.end = slice_end;
                    } else {
                        decrypt_run = Some(slice_start..slice_end);
                    }
                }
                if let Some(run) = decrypt_run {
                    let rel =
                        (run.start - chunk_offset) as usize..(run.end - chunk_offset) as usize;
                    cipher.decrypt_to(
                        0,
                        DATA_ATTRIBUTE_ID,
                        0,
                        run.start,
                        src.subslice(rel.clone()),
                        dest.reborrow().subslice_mut(rel),
                    )?;
                }
            }

            // Zero any bytes past `uncompressed_size` in the final block/page. In Fxfs, the full
            // trailing allocated block is encrypted on disk, so we decrypt at block granularity
            // first (matching XTS sector boundaries) and then zero the post-EOF tail before Merkle
            // verification or page delivery.
            dest.subslice_mut(valid_len..dest_len).fill(0);
        } else {
            let (mut head, mut tail) = dest.split_at_mut(valid_len);
            head.copy_from_ptr_slice(src.subslice(0..valid_len));
            tail.fill(0);
        }
        Ok(())
    }

    /// Streams and decodes the uncompressed range requested by `page_request`, applying readahead.
    pub fn read_range(
        self: &Arc<Self>,
        service: &(impl BlockService + ?Sized),
        page_request: impl PageRequest,
    ) {
        self.read_range_with_recording(self.read_ahead_size(), service, page_request, None);
    }

    /// Streams and decodes the uncompressed range requested by `page_request`, aligning the read
    /// window to `window_alignment` rounded up to a multiple of `self.verification_alignment()`.
    ///
    /// Unlike [`Self::read_range`] (which expands the read window to `self.read_ahead_size()`),
    /// this allows a caller (such as a child file mapping) to bound the read window to a smaller
    /// alignment (e.g. a single verification chunk of the parent file).
    pub fn read_range_with_alignment(
        self: &Arc<Self>,
        window_alignment: u64,
        service: &(impl BlockService + ?Sized),
        page_request: impl PageRequest,
    ) {
        let verification_alignment = self.verification_alignment();
        let window_alignment = std::cmp::max(window_alignment, verification_alignment)
            .next_multiple_of(verification_alignment);
        self.read_range_with_recording(window_alignment, service, page_request, None);
    }

    // Streams and decodes `page_request` in bounded windows aligned to `window_alignment`.
    //
    // - `window_alignment`: alignment used both to expand each read window (e.g.
    //   `self.read_ahead_size()` on direct faults, or a smaller parent alignment on child reads to
    //   avoid over-reading unrelated parent data) and as the step size for profile recording.
    // - `record_offset`: optional boot/storage profile callback (`Some` only on root pager faults
    //   in `Files::dispatch_page_request`). Callers outside root paging (`read_range`,
    //   `read_range_with_alignment`, and compressed child parent reads) pass `None` to skip the
    //   recording loop and avoid double-recording child reads under the parent file. Taking
    //   `Option<&dyn Fn(u64)>` instead of a generic `impl Fn(u64)` prevents the compiler from
    //   monomorphizing the full read/decrypt/decompress pipeline separately for every distinct
    //   closure type, keeping I-cache footprint small on the pager hot path.
    //
    // Requests spanning more than `max_page_request_window(window_alignment)` are split via
    // `page_request.split_at` so each window stays within delivery/DMA buffer limits.
    fn read_range_with_recording(
        self: &Arc<Self>,
        window_alignment: u64,
        service: &(impl BlockService + ?Sized),
        mut page_request: impl PageRequest,
        record_offset: Option<&dyn Fn(u64)>,
    ) {
        let max_window = Self::max_page_request_window(window_alignment);
        loop {
            let range = page_request.range();
            let max_end = (range.start / max_window + 1) * max_window;
            if range.end > max_end {
                let head = page_request.split_at(max_end);
                self.read_single_window(window_alignment, service, head, record_offset);
            } else {
                self.read_single_window(window_alignment, service, page_request, record_offset);
                break;
            }
        }
    }

    // Production adapter for `read_single_window_for_page_size_impl` using the runtime system
    // `page_size()` (separated so unit tests can inject arbitrary `BlockSize` page sizes).
    fn read_single_window(
        self: &Arc<Self>,
        window_alignment: u64,
        service: &(impl BlockService + ?Sized),
        page_request: impl PageRequest,
        record_offset: Option<&dyn Fn(u64)>,
    ) {
        self.read_single_window_for_page_size_impl(
            window_alignment,
            page_size().into(),
            service,
            page_request,
            record_offset,
        );
    }

    /// Services a single bounded window of `page_request` using an explicit `page_size` and
    /// profile-recording callback `record_offset`.
    ///
    /// Exists primarily so tests can exercise non-native page sizes and verify profile-recording
    /// offsets directly while preserving a generic `&impl Fn(u64)` public API; delegates to the
    /// non-monomorphized `read_single_window_for_page_size_impl`.
    pub fn read_single_window_for_page_size(
        self: &Arc<Self>,
        window_alignment: u64,
        page_size: BlockSize,
        service: &(impl BlockService + ?Sized),
        page_request: impl PageRequest,
        record_offset: &impl Fn(u64),
    ) {
        self.read_single_window_for_page_size_impl(
            window_alignment,
            page_size,
            service,
            page_request,
            Some(record_offset),
        );
    }

    // Core single-window read pipeline shared by all root and child-backed parent reads.
    //
    // - `window_alignment`: alignment used to expand `page_request.range()` and step size for
    //   `record_offset`.
    // - `page_size`: page granularity used to align the read range and EOF zero-padding.
    // - `service`: underlying block device (wrapped in `GuardedBlockService` so `Arc<File>` and
    //   any attached `SlotGuard` outlive every submitted physical read even on early failure).
    // - `page_request`: destination buffer prepared once for the aligned window.
    // - `record_offset`: `Some(cb)` records each `window_alignment`-aligned logical offset into
    //   the active storage profile on root pager faults; `None` omits profile recording (e.g.
    //   child-initiated parent reads) so the loop is skipped entirely. Erased behind `Option<&dyn
    //   Fn(u64)>` so all callers share one monomorphized copy per `(BlockService, PageRequest)`.
    fn read_single_window_for_page_size_impl(
        self: &Arc<Self>,
        window_alignment: u64,
        page_size: BlockSize,
        service: &(impl BlockService + ?Sized),
        mut page_request: impl PageRequest,
        record_offset: Option<&dyn Fn(u64)>,
    ) {
        let trace_flow_id = page_request.trace_flow_id();
        let Some(read_range) = self.aligned_read_range_for_page_size(
            page_request.range(),
            window_alignment,
            page_size,
        ) else {
            return;
        };
        storage_trace::duration!(
            "storage",
            "File::read_single_window",
            "len" => read_range.end - read_range.start
        );

        enum ReadMode {
            Raw(u64),
            Decompress,
        }
        let mode = (read_range.start < self.uncompressed_size).then(|| match self.transform() {
            Transform::None | Transform::Encrypted(_) | Transform::Fsverity { .. } => {
                ReadMode::Raw(read_range.start)
            }
            Transform::Compressed(info) => {
                match info.raw_offset_for_uncompressed_range(&read_range, BLOCK_SIZE) {
                    Some(offset) => ReadMode::Raw(offset),
                    None => ReadMode::Decompress,
                }
            }
        });

        // Only flush intermediate 32 KiB chunks incrementally when decompressing LZ4, where
        // decompressing a chunk is faster than SHA-256 verification so `pkg-cache` verifies chunks
        // in one continuous wake cycle. For ZSTD (where decompression is much slower than SHA-256)
        // and raw/encrypted reads, keep buffering until the full window is ready (only flushing
        // complete verification chunks on failure) to avoid repeated wake/sleep cycles.
        let delivery_alignment = match NonZero::new(self.verification_alignment() as usize) {
            Some(align) => match (self.transform(), &mode) {
                (Transform::Compressed(info), Some(ReadMode::Decompress))
                    if info.compression_algorithm() == CompressionAlgorithm::Lz4 =>
                {
                    DeliveryAlignment::Incremental(align)
                }
                _ => DeliveryAlignment::OnFailureOnly(align),
            },
            None => DeliveryAlignment::None,
        };
        if page_request.prepare(read_range.clone(), delivery_alignment).is_err() {
            return;
        }

        if let Some(record_offset) = record_offset {
            for offset in (read_range.start..read_range.end).step_by(window_alignment as usize) {
                record_offset(offset);
            }
        }

        let Some(mode) = mode else {
            let len = (read_range.end - read_range.start) as usize;
            page_request.mut_ptr_slice().subslice_mut(0..len).fill(0);
            let _ = page_request.commit(len);
            return;
        };

        // Obtain the deferred VMAR pre-commit handle before moving `page_request` into the
        // completion closure. `read_aligned_range_with_precommit` executes `precommit.run()` on
        // this thread right after the first asynchronous block read is submitted to overlap
        // `zx::VmarOp::COMMIT` with storage DMA.
        let precommit = page_request.precommit();
        let forwards_trace_flow = page_request.forwards_trace_flow();
        // Wrap `service` so every submitted `read_blocks` sub-request holds `Arc<File>` (and any
        // attached `SlotGuard`) until its physical read callback finishes, even if
        // `SplittableBuffer` or `ReadContext` aborts early on a sibling extent or chunk error.
        let guarded_service = GuardedBlockService::new(service, self.clone());
        let service = &guarded_service;

        let is_encrypted = self.cipher().is_some();
        let raw_offset = match mode {
            ReadMode::Raw(offset) => Some(offset),
            ReadMode::Decompress => None,
        };
        if let Some(raw_offset) = raw_offset {
            let stored_len = min(read_range.end, self.uncompressed_size)
                .saturating_sub(read_range.start)
                .next_multiple_of(BLOCK_SIZE);
            let mut current_offset = read_range.start;
            let stored_end_offset = read_range.start + stored_len;
            let stored_range = raw_offset..raw_offset + stored_len;
            let this = self.clone();

            read_aligned_range_with_precommit(
                &self.extents,
                stored_range,
                service,
                precommit,
                move |res| {
                    let buffer = match res {
                        Ok(buffer) => buffer,
                        Err(error) => {
                            if is_encrypted {
                                storage_trace::duration!("storage", "blob-decrypt", "len" => 0u64);
                            } else {
                                storage_trace::duration!("storage", "blob-read-raw", "len" => 0u64);
                            }
                            trace_read_callback_flow(trace_flow_id, true);
                            if !is_cancelled(&error) {
                                log::error!(error:?; "Failed to read blocks for mapped file");
                                page_request.set_failure_status(zx::Status::IO);
                            }
                            return ControlFlow::Break(());
                        }
                    };
                    let buf_len = buffer.len();
                    if is_encrypted {
                        storage_trace::duration!("storage", "blob-decrypt", "len" => buf_len as u64);
                    } else {
                        storage_trace::duration!(
                            "storage",
                            "blob-read-raw",
                            "len" => buf_len as u64
                        );
                    }
                    let is_final_chunk = current_offset + buf_len as u64 >= stored_end_offset;
                    trace_read_callback_flow(trace_flow_id, !forwards_trace_flow && is_final_chunk);
                    let chunk_offset = current_offset;
                    current_offset += buf_len as u64;
                    let commit_len =
                        if current_offset == stored_end_offset && current_offset < read_range.end {
                            let total_len = buf_len + (read_range.end - current_offset) as usize;
                            current_offset = read_range.end;
                            total_len
                        } else {
                            buf_len
                        };
                    let mut dest = page_request.mut_ptr_slice().subslice_mut(0..commit_len);
                    let decrypt_res =
                        this.maybe_decrypt(chunk_offset, buffer.as_ptr_slice(), dest.reborrow());
                    drop(buffer);
                    if let Err(error) = decrypt_res {
                        log::error!(error:?; "Failed to decrypt mapped file chunk");
                        page_request.set_failure_status(zx::Status::IO);
                        return ControlFlow::Break(());
                    }
                    if let Transform::Fsverity { verifier, .. } = this.transform() {
                        if let Err(status) =
                            verifier.verify(chunk_offset as usize, dest.subslice_mut(0..buf_len))
                        {
                            log::error!(
                                status:?,
                                offset = chunk_offset;
                                "Failed to verify fsverity chunk"
                            );
                            page_request.set_failure_status(zx::Status::IO_DATA_INTEGRITY);
                            return ControlFlow::Break(());
                        }
                    }
                    if page_request.commit(commit_len).is_err() {
                        return ControlFlow::Break(());
                    }
                    ControlFlow::Continue(())
                },
            );
        } else {
            let Ok((mut decompressor, aligned_range)) = StreamingDecompressor::new(
                FileCompression(self.clone()),
                self.uncompressed_size,
                page_request,
            ) else {
                // The range must be out of range. This should be handled when `page_request`
                // is dropped.
                return;
            };
            let mut remaining_compressed = aligned_range.end - aligned_range.start;

            read_aligned_range_with_precommit(
                &self.extents,
                aligned_range,
                service,
                precommit,
                move |res| {
                    let buffer = match res {
                        Ok(buffer) => buffer,
                        Err(error) => {
                            storage_trace::duration!(
                                "storage",
                                "blob-decompress",
                                "len" => 0u64
                            );
                            trace_read_callback_flow(trace_flow_id, true);
                            if !is_cancelled(&error) {
                                log::error!(
                                    error:?;
                                    "Failed to read blocks for compressed mapped file"
                                );
                                decompressor.data_buffer_mut().set_failure_status(zx::Status::IO);
                            }
                            return ControlFlow::Break(());
                        }
                    };
                    storage_trace::duration!(
                        "storage",
                        "blob-decompress",
                        "len" => buffer.len() as u64
                    );
                    remaining_compressed = remaining_compressed.saturating_sub(buffer.len() as u64);
                    trace_read_callback_flow(
                        trace_flow_id,
                        !forwards_trace_flow && remaining_compressed == 0,
                    );
                    let push_res = decompressor.push(buffer.as_ptr_slice());
                    drop(buffer);
                    if let Err(error) = push_res {
                        if !matches!(error, ChunkedArchiveError::CommitError) {
                            log::warn!(error:?; "Failed to decompress mapped file chunk");
                            decompressor
                                .data_buffer_mut()
                                .set_failure_status(zx::Status::IO_DATA_INTEGRITY);
                        }
                        return ControlFlow::Break(());
                    }
                    ControlFlow::Continue(())
                },
            );
        }
    }

    /// Services a page request for a child file (`self`, identified by `child_key`) whose extents
    /// map to logical byte offsets in `parent_file`.
    ///
    /// Expands `original_range` to `self.read_ahead_size()` and iterates over the overlapping
    /// child extents:
    /// - [`DeviceExtent::Sparse`]: notifies `delivery_handler` via
    ///   [`DeliveryHandler::deliver_child_sparse`] to zero-fill the child slice.
    /// - [`DeviceExtent::Block`]: reads the corresponding byte range of `parent_file` aligned to
    ///   `parent_file.verification_alignment()` so the downstream verifier can verify the parent
    ///   chunks before supplying the child VMO pages.
    /// - [`DeviceExtent::InlineTail`]: enqueues a header-only command via
    ///   [`DeliveryHandler::deliver_child_inline_tail`] so the verifier can copy the tail bytes
    ///   directly from the verified parent VMO without performing additional block I/O.
    ///
    /// Returns `true` if at least one asynchronous block read was initiated.
    pub fn read_child_range<D: DeliveryHandler>(
        self: &Arc<Self>,
        child_key: u64,
        original_range: Range<u64>,
        mut trace_flow_id: u64,
        parent_file: &Arc<File>,
        service: &(impl BlockService + ?Sized),
        delivery_handler: &Arc<D>,
    ) -> bool {
        let Some(child_read_range) =
            self.aligned_read_range(original_range, self.read_ahead_size())
        else {
            trace_read_callback_flow(trace_flow_id, true);
            return false;
        };
        storage_trace::duration!(
            "storage",
            "File::read_child_range",
            "key" => child_key,
            "offset" => child_read_range.start,
            "len" => child_read_range.end - child_read_range.start
        );
        let parent_align = parent_file.verification_alignment();
        let has_trace_flow = trace_flow_id != 0;

        let mut started_async_io = false;
        for extent in self
            .extents
            .iter_extents(child_read_range.start)
            .take_while(|e| e.logical_range().start < child_read_range.end)
        {
            let slice_start = std::cmp::max(extent.logical_range().start, child_read_range.start);
            let slice_end = min(extent.logical_range().end, child_read_range.end);
            if slice_start >= slice_end {
                continue;
            }
            let slice_len = slice_end - slice_start;
            let extent_flow_id = next_child_trace_flow_id(&mut trace_flow_id, has_trace_flow);
            match extent.device_extent() {
                crate::DeviceExtent::Sparse => {
                    let _ = delivery_handler.deliver_child_sparse(
                        child_key,
                        slice_start,
                        slice_len,
                        extent_flow_id,
                    );
                }
                crate::DeviceExtent::Block(dev_offset) => {
                    let parent_start = dev_offset + (slice_start - extent.logical_range().start);
                    let child_req = delivery_handler
                        .get_child_page_request(
                            child_key,
                            slice_start,
                            parent_start..(parent_start + slice_len),
                        )
                        .with_trace_flow_id(extent_flow_id);
                    parent_file.read_range_with_alignment(parent_align, service, child_req);
                    started_async_io = true;
                }
                crate::DeviceExtent::InlineTail(dev_offset) => {
                    let tail_end_in_file = min(extent.logical_range().end, self.uncompressed_size);
                    let tail_length = tail_end_in_file.saturating_sub(slice_start) as u32;
                    delivery_handler.deliver_child_inline_tail(
                        dev_offset,
                        child_key,
                        slice_start,
                        tail_length,
                        extent_flow_id,
                    );
                }
            }
        }
        started_async_io
    }

    /// Computes the smallest multiple of `lcm(base_align, unit)` that is at least
    /// `requested_align`, where `unit` is a power of two (`max(BLOCK_SIZE, page_size)`). Returns
    /// `None` if `base_align` is zero or the result overflows `u64`.
    fn compute_parent_align(base_align: u64, requested_align: u64, unit: u64) -> Option<u64> {
        debug_assert!(unit.is_power_of_two());
        if base_align == 0 {
            return None;
        }
        let shift = unit.trailing_zeros().saturating_sub(base_align.trailing_zeros());
        let min_align = base_align.checked_mul(1u64 << shift)?;
        max(requested_align, min_align).checked_next_multiple_of(min_align)
    }

    /// Services a page request on a compressed EROFS child file (`FileBacking::ParentCompressed`).
    ///
    /// Reads only the zmap slice covering the readahead window from `parent_vmo`, coalesces parent
    /// runs, and dispatches each sub-window through `delivery_handler`.
    ///
    /// # Re-entrancy, deadlock freedom, and lifecycle contract
    /// Reading `parent_vmo` may fault if the zmap pages were evicted, and `PagerThread::drop`
    /// cannot interrupt a blocked `zx_vmo_read` on `"child-pager"`. Progress and clean teardown
    /// rely on the following invariants:
    /// - [`DeliveryHandler::get_vmo`] must return a VMO backed by the root session's separate
    ///   pager thread (`"blob-pager"` in verifier sessions, `"pager"` in direct sessions; in
    ///   verified mode, `blob_pager_and_verifier` workers also never fault back into child VMOs).
    /// - Callers (`Files::dispatch_page_request`) drop the `Files` state lock and disarm/drop the
    ///   incoming child request before calling this method, and no delivery buffer reservations
    ///   are acquired until after `parent_vmo.read()` completes.
    /// - **Mandatory detach on retirement and teardown:** Because `dispatch_page_request` obtains
    ///   an `Arc<zx::Vmo>` and reads outside locks, pager owners MUST call `zx::Pager::detach_vmo`
    ///   whenever retiring a parent VMO (e.g., on cache eviction) and whenever tearing down the
    ///   backing `MapperSession` or `DirectPager`. Detaching synchronously fails any in-flight or
    ///   future `parent_vmo.read()` with `ZX_ERR_BAD_STATE` and emits `ZX_PAGER_VMO_COMPLETE`,
    ///   preventing `"child-pager"` from hanging on an expired key or stalling driver unbind.
    /// - Callers should not register a `REFERENCE` child VMO while relying solely on `CloseBlob`
    ///   for cleanup, since the registered child keeps `ZX_VMO_ZERO_CHILDREN` from firing until
    ///   the handle is unregistered explicitly.
    ///
    /// Returns `true` if at least one asynchronous block read was initiated.
    #[inline(never)]
    pub fn read_child_compressed_range<D: DeliveryHandler>(
        self: &Arc<Self>,
        child_key: u64,
        original_range: Range<u64>,
        mut trace_flow_id: u64,
        parent_file: &Arc<File>,
        parent_vmo: &zx::Vmo,
        service: &(impl BlockService + ?Sized),
        delivery_handler: &Arc<D>,
    ) -> bool {
        let Some(spec) = self.compressed_spec() else {
            trace_read_callback_flow(trace_flow_id, true);
            return false;
        };
        let Some(child_read_range) =
            self.aligned_read_range(original_range, self.read_ahead_size())
        else {
            trace_read_callback_flow(trace_flow_id, true);
            return false;
        };
        storage_trace::duration!(
            "storage",
            "File::read_child_compressed_range",
            "key" => child_key,
            "offset" => child_read_range.start,
            "len" => child_read_range.end - child_read_range.start
        );

        let page_size_bytes = page_size().get();
        let unit = max(BLOCK_SIZE, page_size_bytes);
        let base_align = match parent_file.transform() {
            Transform::Compressed(info) => info.chunk_size(),
            Transform::Fsverity { .. } => parent_file.verification_alignment(),
            Transform::None | Transform::Encrypted(_) => unit,
        };
        let requested_align = delivery_handler.child_parent_alignment(parent_file);
        let Some(parent_align) = Self::compute_parent_align(base_align, requested_align, unit)
        else {
            log::warn!(
                child_key,
                base_align,
                requested_align,
                unit;
                "Invalid or overflowing parent alignment for compressed child"
            );
            delivery_handler.fail_child_compressed_range(
                child_key,
                child_read_range,
                zx::Status::IO_DATA_INTEGRITY,
                trace_flow_id,
            );
            return false;
        };
        let parent_len = parent_file.uncompressed_size();

        struct VmoZmapReader<'a>(&'a zx::Vmo);
        impl erofs_zmap::ZmapReader for VmoZmapReader<'_> {
            type Error = zx::Status;

            fn read(&self, offset: u64, buf: &mut [u8]) -> Result<(), Self::Error> {
                self.0.read(buf, offset)
            }
        }

        let plan_config = erofs_zmap::WindowPlanConfig {
            parent_len,
            parent_align,
            page_size: page_size_bytes,
            max_parent_bytes: erofs_zmap::MAX_COMPRESSED_WINDOW_PARENT_BYTES,
            max_metadata_bytes: erofs_zmap::METADATA_PAGE_SIZE,
        };
        // Bound each planned logical chunk to `MAX_READ_BUFFER_SIZE` so multi-megabyte
        // `ZX_PAGER_VMO_READ` requests cannot exceed wire/pool output limits even on high
        // compression ratios or large sparse spans.
        let max_logical_chunk = Self::max_page_request_window(page_size_bytes);

        let has_trace_flow = trace_flow_id != 0;
        let mut started_async_io = false;
        let mut chunk_start = child_read_range.start;

        while chunk_start < child_read_range.end {
            let chunk_end =
                min(chunk_start.saturating_add(max_logical_chunk), child_read_range.end);
            let sub_windows = match spec.plan_compressed_windows(
                VmoZmapReader(parent_vmo),
                chunk_start..chunk_end,
                &plan_config,
            ) {
                Ok(windows) => windows,
                Err(err) => {
                    let status = match err {
                        erofs_zmap::ResolveError::Zmap(_) => zx::Status::IO_DATA_INTEGRITY,
                        erofs_zmap::ResolveError::Read(status) => status,
                    };
                    let err_flow_id = next_child_trace_flow_id(&mut trace_flow_id, has_trace_flow);
                    log::warn!(child_key, err:?; "Failed to plan compressed EROFS child window");
                    delivery_handler.fail_child_compressed_range(
                        child_key,
                        chunk_start..child_read_range.end,
                        status,
                        err_flow_id,
                    );
                    return started_async_io;
                }
            };

            for sub in sub_windows {
                let sub_flow_id = next_child_trace_flow_id(&mut trace_flow_id, has_trace_flow);
                if sub.is_sparse() {
                    if let Err(err) = delivery_handler.deliver_child_sparse(
                        child_key,
                        sub.logical_range.start,
                        sub.logical_range.end - sub.logical_range.start,
                        sub_flow_id,
                    ) {
                        if is_cancelled(&err) {
                            trace_read_callback_flow(sub_flow_id, true);
                            return started_async_io;
                        }
                        log::warn!(
                            child_key,
                            err:?;
                            "Failed to deliver sparse compressed child range"
                        );
                        delivery_handler.fail_child_compressed_range(
                            child_key,
                            sub.logical_range,
                            status_from_error(&err, zx::Status::IO),
                            sub_flow_id,
                        );
                    }
                    continue;
                }
                let header = match sub.header(spec.zero_padding) {
                    Ok(h) => h,
                    Err(err) => {
                        log::warn!(child_key, err:?; "Failed to build compressed window header");
                        delivery_handler.fail_child_compressed_range(
                            child_key,
                            sub.logical_range,
                            zx::Status::IO_DATA_INTEGRITY,
                            sub_flow_id,
                        );
                        continue;
                    }
                };
                match delivery_handler.begin_child_compressed_delivery(
                    child_key,
                    sub.logical_range.clone(),
                    header,
                    &sub.runs,
                    sub.extents,
                    spec.file_size,
                    sub_flow_id,
                    |run_req| {
                        // Call `read_range_with_recording` directly rather than
                        // `read_range_with_alignment`: `parent_align` already honors
                        // `delivery_handler.child_parent_alignment(parent_file)` (which direct
                        // pagers lower to `page_size()` for unverified parents) and skips parent
                        // profile recording via `None`.
                        parent_file.read_range_with_recording(parent_align, service, run_req, None);
                        started_async_io = true;
                    },
                ) {
                    Ok(()) => {}
                    Err(err) => {
                        if is_cancelled(&err) {
                            trace_read_callback_flow(sub_flow_id, true);
                            return started_async_io;
                        }
                        log::warn!(child_key, err:?; "Failed to begin compressed child delivery");
                        delivery_handler.fail_child_compressed_range(
                            child_key,
                            sub.logical_range,
                            status_from_error(&err, zx::Status::IO),
                            sub_flow_id,
                        );
                    }
                }
            }
            chunk_start = chunk_end;
        }
        started_async_io
    }
}

struct LoadingSlot<R> {
    requests: Vec<R>,
    waiters: Vec<oneshot::Sender<Result<Arc<File>, zx::Status>>>,
}

impl<R> Default for LoadingSlot<R> {
    fn default() -> Self {
        Self { requests: Vec::new(), waiters: Vec::new() }
    }
}

enum FileState<R> {
    Loading(Option<Box<LoadingSlot<R>>>),
    Loaded(Arc<File>),
    // Metadata loading failed with this status; kept until `CloseBlob` or a subsequent overwrite
    // `Mappings` command so incoming page faults fail immediately instead of re-entering `Loading`.
    Failed(zx::Status),
}

/// A pre-allocated reservation for registering a blob's Merkle tree leaf hashes with the
/// downstream verifier.
///
/// Reserving space upfront on the submission thread before issuing metadata block reads ensures
/// that all paths acquire resources in a consistent order (`delivery_vmo` -> `BufferAllocator`)
/// and avoids blocking block-completion threads on `delivery_vmo` space.
pub trait BlobRegistration: Send + 'static {
    /// Commits the blob registration with `merkle_leaves` and `read_alignment`.
    fn commit(self, merkle_leaves: &[[u8; 32]], read_alignment: usize) -> Result<(), Error>;
}

impl BlobRegistration for () {
    fn commit(self, _merkle_leaves: &[[u8; 32]], _read_alignment: usize) -> Result<(), Error> {
        Ok(())
    }
}

/// Trait for handling deliveries (page request buffers and blob registrations) from [`Files`].
pub trait DeliveryHandler: Send + Sync + 'static {
    type Request: PageRequest;
    type BlobRegistration: BlobRegistration;

    /// Produces a [`PageRequest`] to receive decompressed or uncompressed page data.
    ///
    /// May be invoked while [`Files`] holds its internal state lock (when queueing a fault that
    /// arrived while a file is loading), so implementations must not block or re-enter [`Files`].
    fn get_page_request(self: &Arc<Self>, key: u64, range: Range<u64>) -> Self::Request;

    /// Produces a [`PageRequest`] to receive parent file data for a child file mapping.
    ///
    /// `parent_byte_range` is the unaligned slice within the parent file that backs the child
    /// extent starting at page-aligned `child_target_offset` in `child_key`. The returned
    /// [`PageRequest`] will be prepared and committed with chunks aligned to the parent file's
    /// verification alignment.
    fn get_child_page_request(
        self: &Arc<Self>,
        _child_key: u64,
        _child_target_offset: u64,
        _parent_byte_range: Range<u64>,
    ) -> Self::Request {
        unreachable!()
    }

    /// Enqueues a header-only `ChildInlineTail` command instructing the downstream verifier to
    /// supply a single inline-tail page at `child_target_offset` in `child_key` by copying
    /// `tail_length` bytes directly from `parent_byte_offset` in the verified parent VMO.
    fn deliver_child_inline_tail(
        self: &Arc<Self>,
        _parent_byte_offset: u64,
        _child_key: u64,
        _child_target_offset: u64,
        _tail_length: u32,
        _trace_flow_id: u64,
    ) {
        unreachable!()
    }

    /// Delivers a sparse (zero-filled) range of `child_length` bytes at `child_target_offset` in
    /// `child_key`.
    fn deliver_child_sparse(
        &self,
        _child_key: u64,
        _child_target_offset: u64,
        _child_length: u64,
        _trace_flow_id: u64,
    ) -> Result<(), Error> {
        unreachable!()
    }

    /// Returns the alignment in bytes required for parent reads when servicing a compressed child
    /// file backed by `parent_file`.
    ///
    /// External-verifier sessions (`Verifier`) keep the default
    /// `parent_file.verification_alignment()` (e.g. 32 KiB for uncompressed Merkle-verified blobs).
    /// Direct pagers without parent Merkle verification can override this to `page_size()` for
    /// plain/encrypted parent files.
    fn child_parent_alignment(&self, parent_file: &File) -> u64 {
        parent_file.verification_alignment()
    }

    /// Prepares a compressed child delivery covering page-aligned `child_range` in `child_key`
    /// from `runs`, invoking `on_request` once per run in `runs` with a [`Self::Request`] whose
    /// `range()` is `run.parent_offset()..run.parent_offset() + run.length()`.
    ///
    /// Implementations must perform all fallible validation and resource reservations before
    /// invoking `on_request` so returning `Err` guarantees no run requests were emitted.
    fn begin_child_compressed_delivery(
        self: &Arc<Self>,
        _child_key: u64,
        _child_range: Range<u64>,
        _header: erofs_zmap::CompressedWindowHeader,
        _runs: &[erofs_zmap::RawParentRun],
        _extents: erofs_zmap::PlannedWindowExtents,
        _child_file_size: u64,
        _trace_flow_id: u64,
        _on_request: impl FnMut(Self::Request),
    ) -> Result<(), Error> {
        unreachable!()
    }

    /// Fails a page-aligned `child_range` in `child_key` with `status` when planning or starting a
    /// compressed child delivery fails before parent reads are submitted.
    ///
    /// Note that `child_range` may exceed `u32::MAX` bytes (for example on child VMOs larger than
    /// 4 GiB), so implementations whose wire format uses 32-bit range lengths must chunk
    /// `child_range` across multiple commands.
    fn fail_child_compressed_range(
        &self,
        child_key: u64,
        child_range: Range<u64>,
        status: zx::Status,
        trace_flow_id: u64,
    ) {
        self.fail_page_request(child_key, status, child_range);
        trace_read_callback_flow(trace_flow_id, true);
    }

    /// Reserves space to register a blob (`key`) with at most `max_leaf_bytes` of Merkle tree leaf
    /// hashes with the downstream verifier.
    fn prepare_register_blob(
        &self,
        key: u64,
        max_leaf_bytes: usize,
    ) -> Result<Self::BlobRegistration, Error>;

    /// Notifies the downstream pager/verifier that loading metadata for `key` failed with `status`.
    ///
    /// Default target for both [`Self::fail_page_request`] and [`Self::fail_blob_transition`].
    ///
    /// For verifier-backed parent sessions with child sessions created via [`Files::new_child`],
    /// `fail_blob(parent_key, status)` must also fail any dependent child VMOs backed by
    /// `parent_key` so [`Files::on_parent_failed`] does not push per-child commands on the block
    /// completion thread.
    fn fail_blob(&self, _key: u64, _status: zx::Status) {}

    /// Notifies the downstream pager/verifier that a page fault on `range` for already-failed
    /// `key` failed with `status`. Direct pagers with `SUPPLY_ZEROES_ON_ERROR` override this to
    /// zero-supply only `range`.
    fn fail_page_request(&self, key: u64, status: zx::Status, _range: Range<u64>) {
        self.fail_blob(key, status);
    }

    /// Notifies the downstream pager/verifier that `key` just transitioned to failed with `status`,
    /// transferring any queued [`PageRequest`]s so direct pagers can disarm `Drop` and resolve all
    /// queued requests after a single VMO lookup.
    fn fail_blob_transition(&self, key: u64, status: zx::Status, _requests: Vec<Self::Request>) {
        self.fail_blob(key, status);
    }

    /// Returns `true` if `key` refers to a currently live file or VMO in the downstream handler.
    ///
    /// Checked outside `Files::state` before retaining a `Failed` tombstone so direct pagers do not
    /// leak entries for bogus, never-opened, or already-closed keys. Verifier-backed sessions keep
    /// the default `true` and rely on the trusted producer pairing every `Mappings` command with
    /// `CloseBlob`.
    fn is_known_key(&self, _key: u64) -> bool {
        true
    }

    /// Returns a readable handle to the backing pager VMO for `key`, if available.
    ///
    /// Used by child sessions servicing compressed EROFS faults to read verified zmap metadata
    /// directly from the parent file's VMO. Implementations must only return VMOs backed by the
    /// root session's separate pager thread and must ensure `zx::Pager::detach_vmo` is called on
    /// retirement and teardown (see [`File::read_child_compressed_range`]).
    fn get_vmo(&self, _key: u64) -> Option<Arc<zx::Vmo>> {
        None
    }

    /// Unregisters a file when it is closed.
    fn unregister_file(&self, _key: u64) {}
}

/// A no-op [`DeliveryHandler`] for sessions that do not run a kernel pager or verify blobs
/// (such as intermediate partition mapping sessions).
pub struct NoopDeliveryHandler;

impl DeliveryHandler for NoopDeliveryHandler {
    type Request = NullPageRequest;
    type BlobRegistration = ();

    fn get_page_request(self: &Arc<Self>, _key: u64, _range: Range<u64>) -> NullPageRequest {
        NullPageRequest
    }

    fn prepare_register_blob(
        &self,
        _key: u64,
        _max_leaf_bytes: usize,
    ) -> Result<Self::BlobRegistration, Error> {
        Ok(())
    }
}

const PAGER_SHUTDOWN_KEY: u64 = 0;
const PAGER_WAKE_KEY: u64 = 1;
const PAGER_THREAD_ROLE: &str = "fuchsia.storage.blob.delivery";

/// An RAII guard for the background pager thread spawned by [`Files::spawn_pager_thread`].
///
/// The thread is detached on spawn rather than joined synchronously in `Drop`: this guard is
/// normally dropped on an async executor thread (which may be single-threaded), while the pager
/// thread can be blocked waiting for `BufferAllocator` capacity that is only freed when in-flight
/// async `BlockService` reads complete or are cancelled on that same executor. Calling
/// `thread.join()` in `Drop` would therefore deadlock the executor.
///
/// Instead, dropping this guard only queues `PAGER_SHUTDOWN_KEY` to stop the thread
/// asynchronously. The thread retains its `Arc<Files>` (and therefore `Arc<S>`) until just before
/// it exits, so callers that need to wait for teardown can cancel in-flight reads first and then
/// await `S` being dropped.
#[must_use = "Dropping PagerThread immediately signals the background pager thread to stop"]
pub struct PagerThread<S: ?Sized, D: DeliveryHandler> {
    files: Arc<Files<S, D>>,
}

impl<S: ?Sized, D: DeliveryHandler> Drop for PagerThread<S, D> {
    fn drop(&mut self) {
        let packet = zx::Packet::from_user_packet(
            PAGER_SHUTDOWN_KEY,
            0,
            zx::UserPacket::from_u8_array([0; 32]),
        );
        let _ = self.files.port.queue(&packet);
    }
}

// Upper bound on the profile VMO size to prevent unbounded memory growth if a recording runs for a
// long time, since entries are appended without deduplication.
const MAX_PROFILE_VMO_SIZE: u64 = 64 * 1024 * 1024;

struct ProfileRecording {
    vmo: zx::Vmo,
    vmo_offset: u64,
    buffer: Vec<u8>,
}

impl ProfileRecording {
    fn new() -> Result<Self, zx::Status> {
        let vmo = zx::Vmo::create_with_opts(zx::VmoOptions::RESIZABLE, 0)?;
        Ok(Self { vmo, vmo_offset: 0, buffer: Vec::with_capacity(BLOCK_SIZE as usize) })
    }

    fn record(&mut self, key: u64, offset: u64) {
        const MSG_SIZE: usize = std::mem::size_of::<FileMessage>();
        // `FileMessage::decode_from_vmo` decodes in `BLOCK_SIZE` chunks and expects messages not
        // to cross `BLOCK_SIZE` boundaries.
        const { assert!((BLOCK_SIZE as usize).is_multiple_of(MSG_SIZE)) };

        if self.vmo_offset >= MAX_PROFILE_VMO_SIZE {
            return;
        }
        let mut buf = [0u8; MSG_SIZE];
        FileMessage { id: key, offset }.encode_to((&mut buf[..]).into());
        self.buffer.extend_from_slice(&buf);
        if self.buffer.len() == BLOCK_SIZE as usize
            && let Err(error) = self.flush()
        {
            log::warn!(error:?; "Failed to flush profile buffer to VMO");
        }
    }

    fn flush(&mut self) -> Result<(), zx::Status> {
        let new_size = self.vmo_offset + BLOCK_SIZE;
        let res = self.vmo.set_size(new_size).and_then(|()| {
            self.vmo.write(&self.buffer, self.vmo_offset)?;
            self.vmo_offset = new_size;
            Ok(())
        });
        self.buffer.clear();
        res
    }

    fn finish(mut self) -> Result<zx::Vmo, zx::Status> {
        if !self.buffer.is_empty() {
            self.flush()?;
        }
        Ok(self.vmo)
    }
}

struct FileEntry<R> {
    // Sequence number of the latest `Mappings` command for this key (`0` if created by a page
    // request before the first `Mappings` command arrived).
    generation: u64,
    state: FileState<R>,
}

struct FilesState<R> {
    map: HashMap<u64, FileEntry<R>>,
    next_generation: u64,

    // Child files waiting for their backing `parent_key` to finish loading in `parent_files`:
    // `child_key -> (generation, file)`.
    pending_children: HashMap<u64, (u64, Arc<File>)>,
}

impl<R> FilesState<R> {
    // Advances `key`'s generation and returns `(generation, needs_registration)`, where
    // `needs_registration` is `true` unless `key` is already in `FileState::Loaded`.
    fn begin_loading(
        &mut self,
        key: u64,
        slot_guard: Option<&Arc<SlotGuard<RawMappingCommand>>>,
    ) -> (u64, bool) {
        let generation = self.next_generation;
        self.next_generation += 1;
        let needs_registration = match self.map.entry(key) {
            Entry::Occupied(mut entry) => {
                let entry = entry.get_mut();
                entry.generation = generation;
                match &entry.state {
                    FileState::Loaded(old_file) => {
                        // Attach a clone of `slot_guard` immediately so that even if this
                        // overwrite's metadata read is later superseded (by `CloseBlob` or another
                        // overwrite) and completes before `old_file`'s in-flight block reads
                        // finish, this FIFO slot will not retire until `old_file` is also dropped.
                        old_file.attach_slot_guard(slot_guard.cloned());
                        false
                    }
                    FileState::Failed(_) => {
                        entry.state = FileState::Loading(None);
                        true
                    }
                    FileState::Loading(_) => true,
                }
            }
            Entry::Vacant(entry) => {
                entry.insert(FileEntry { generation, state: FileState::Loading(None) });
                true
            }
        };
        (generation, needs_registration)
    }
}

enum FileLookup {
    Loaded(Arc<File>),
    Failed(zx::Status),
    Loading,
    Missing,
}

const REGISTRATION_LOCK_STRIPES: usize = 16;
const _: () = assert!(REGISTRATION_LOCK_STRIPES.is_power_of_two());

/// A thread-safe registry of active [`File`] instances indexed by their Zircon pager port key.
pub struct Files<S: ?Sized, D: DeliveryHandler> {
    service: Arc<S>,
    delivery_handler: Arc<D>,
    port: zx::Port,

    // When `Some(parent_files)`, this registry belongs to a child mapper session whose [`File`]
    // entries resolve their `parent_key` dynamically against `parent_files`.
    parent_files: Option<Arc<Files<S, D>>>,

    // Striped per-key locks serializing `RegisterBlob` / `FailBlob` transitions and failed-entry
    // page faults against `Files::state` updates so concurrent overwrite recoveries and failures
    // cannot reorder commands in the downstream delivery queue while reducing contention across
    // unrelated keys. Never acquired on healthy `Loaded` or `Loading` page faults, and no path
    // locks two keys simultaneously.
    //
    // Lock order: `registration_lock(key)` -> `parent_files.state` -> `child_files.state`.
    registration_locks: [Mutex<()>; REGISTRATION_LOCK_STRIPES],

    // Weak references to child file registries backed by `self`, notified when parent keys load,
    // fail, or are removed.
    children: Mutex<Vec<Weak<Files<S, D>>>>,
    state: Mutex<FilesState<D::Request>>,

    // Page requests queued while a file's metadata (or a child file's parent) was still loading,
    // paired with `(key, file, req)` to be dispatched on `PagerThread`.
    deferred_page_requests: Mutex<Vec<(u64, D::Request)>>,

    // Active profile recording, if one is in progress.
    recording: Mutex<Option<ProfileRecording>>,
}

impl<S: BlockService + ?Sized + 'static, D: DeliveryHandler> Files<S, D> {
    /// Creates a new file registry with the provided block service, delivery handler, and port.
    pub fn new(service: Arc<S>, delivery_handler: D, port: zx::Port) -> Self {
        Self::new_with_shared_handler(service, Arc::new(delivery_handler), port)
    }

    /// Creates a new root file registry sharing an existing `Arc<D>` delivery handler.
    pub fn new_with_shared_handler(
        service: Arc<S>,
        delivery_handler: Arc<D>,
        port: zx::Port,
    ) -> Self {
        Self {
            service,
            delivery_handler,
            port,
            parent_files: None,
            registration_locks: std::array::from_fn(|_| Mutex::new(())),
            children: Mutex::new(Vec::new()),
            state: Mutex::new(FilesState {
                map: HashMap::new(),
                next_generation: 1,
                pending_children: HashMap::new(),
            }),
            deferred_page_requests: Mutex::new(Vec::new()),
            recording: Mutex::new(None),
        }
    }

    /// Creates a child file registry sharing `parent_files`'s delivery handler and resolving each
    /// child file's `parent_key` against `parent_files`.
    ///
    /// When a parent fails to load, pending children transition to `Failed` locally without
    /// issuing per-child `fail_blob_transition` calls, so `parent_files`'s [`DeliveryHandler`]
    /// must fail any dependent child VMOs when notified of the parent failure.
    pub fn new_child(service: Arc<S>, port: zx::Port, parent_files: Arc<Files<S, D>>) -> Arc<Self> {
        assert!(!parent_files.has_parent(), "nested child file registries are not supported");
        let child = Arc::new(Self {
            service,
            delivery_handler: parent_files.delivery_handler().clone(),
            port,
            parent_files: Some(parent_files.clone()),
            registration_locks: std::array::from_fn(|_| Mutex::new(())),
            children: Mutex::new(Vec::new()),
            state: Mutex::new(FilesState {
                map: HashMap::new(),
                next_generation: 1,
                pending_children: HashMap::new(),
            }),
            deferred_page_requests: Mutex::new(Vec::new()),
            recording: Mutex::new(None),
        });
        parent_files.children.lock().push(Arc::downgrade(&child));
        child
    }

    /// Starts recording a profile of page requests serviced by `self`.
    ///
    /// While active, each serviced page request records a [`FileMessage`] containing the file's
    /// Zircon pager port `key` and the readahead-aligned uncompressed logical byte `offset` within
    /// that file.
    ///
    /// Returns `Err(zx::Status::BAD_STATE)` if a recording is already active.
    pub fn start_recording(&self) -> Result<(), zx::Status> {
        let mut recording = self.recording.lock();
        if recording.is_some() {
            return Err(zx::Status::BAD_STATE);
        }
        *recording = Some(ProfileRecording::new()?);
        Ok(())
    }

    pub fn is_recording(&self) -> bool {
        self.recording.lock().is_some()
    }

    /// Stops the active profile recording and returns a VMO containing the recorded
    /// [`FileMessage`] items.
    ///
    /// Returns `Err(zx::Status::BAD_STATE)` if no recording is active.
    pub fn stop_recording(&self) -> Result<zx::Vmo, zx::Status> {
        let recording = self.recording.lock().take().ok_or(zx::Status::BAD_STATE)?;
        recording.finish()
    }

    /// Aborts any active profile recording.
    pub fn abort_recording(&self) {
        *self.recording.lock() = None;
    }

    /// Returns a reference to the [`DeliveryHandler`] backing this registry.
    pub fn delivery_handler(&self) -> &Arc<D> {
        &self.delivery_handler
    }

    /// Returns `true` if this registry belongs to a child session whose files map logical byte
    /// ranges within parent files.
    pub fn has_parent(&self) -> bool {
        self.parent_files.is_some()
    }

    /// Spawns a detached background thread with `name` to service pager requests for `self`.
    pub fn spawn_pager_thread(self: &Arc<Self>, name: &str) -> PagerThread<S, D> {
        let files = self.clone();
        std::thread::Builder::new()
            .name(name.to_string())
            .spawn(move || {
                if let Err(error) = fuchsia_scheduler::set_role_for_this_thread(PAGER_THREAD_ROLE) {
                    log::warn!(error:?; "Failed to set pager thread role");
                }
                files.run_pager_loop();
            })
            .expect("failed to spawn pager thread");
        PagerThread { files: self.clone() }
    }

    // Dispatches a `D::Request` to either `file.read_child_range` /
    // `file.read_child_compressed_range` (for child sessions) or `file.read_range_with_recording`
    // (for root sessions).
    fn dispatch_page_request(&self, key: u64, file: &Arc<File>, req: D::Request) {
        if let Some(parent_files) = &self.parent_files {
            let range = req.range();
            let trace_flow_id = req.trace_flow_id();

            let parent_key = file.parent_key().expect("child file must have parent_key");
            let is_compressed = file.compressed_spec().is_some();

            // `insert_child_with_slot_guard` waits for `parent_key` to load before transitioning
            // `key` to `Loaded`, and parent overwrites keep `old_file` in `Loaded` while new
            // metadata loads, so `parent_key` is non-`Loaded` only if the parent was closed
            // (`Missing`), transitioned to `Failed` after an overwrite metadata error, or is
            // currently `Loading` while recovering from `Failed`.
            let parent_file = match parent_files.get_file_or_status(parent_key) {
                FileLookup::Loaded(parent_file) => parent_file,
                FileLookup::Failed(status) => {
                    req.disarm();
                    self.delivery_handler.fail_page_request(key, status, range);
                    return;
                }
                FileLookup::Loading => {
                    req.disarm();
                    self.delivery_handler.fail_page_request(key, zx::Status::BAD_STATE, range);
                    return;
                }
                // Leave `req` armed on `FileLookup::Missing` so direct pagers fail the child VMO
                // fault on drop rather than hanging if the parent was removed.
                FileLookup::Missing => return,
            };
            // Direct pagers fail `req`'s uncommitted range on drop unless disarmed (used above on
            // `FileLookup::Missing` and below when `aligned_read_range` rejects an out-of-range
            // fault). Check `aligned_read_range` before disarming so out-of-range faults leave
            // `req` armed for direct pagers (while preserving `Verifier::Buffer`'s non-poisoning
            // drop), then disarm (consuming and dropping) `req` before entering
            // `read_child_*_range` so no child request state is held across blocking `parent_vmo`
            // reads or parent I/O.
            if file.aligned_read_range(range.clone(), file.read_ahead_size()).is_none() {
                trace_read_callback_flow(trace_flow_id, true);
                return;
            }
            req.disarm();
            if is_compressed {
                let Some(parent_vmo) = parent_files.delivery_handler.get_vmo(parent_key) else {
                    log::warn!(
                        key,
                        parent_key;
                        "Compressed child fault without registered parent_vmo"
                    );
                    self.delivery_handler.fail_child_compressed_range(
                        key,
                        range,
                        zx::Status::BAD_STATE,
                        trace_flow_id,
                    );
                    return;
                };
                let _ = file.read_child_compressed_range(
                    key,
                    range,
                    trace_flow_id,
                    &parent_file,
                    &parent_vmo,
                    self.service.as_ref(),
                    &self.delivery_handler,
                );
            } else {
                let _ = file.read_child_range(
                    key,
                    range,
                    trace_flow_id,
                    &parent_file,
                    self.service.as_ref(),
                    &self.delivery_handler,
                );
            }
        } else {
            file.read_range_with_recording(
                file.read_ahead_size(),
                self.service.as_ref(),
                req,
                Some(&|offset| {
                    if let Some(recording) = self.recording.lock().as_mut() {
                        recording.record(key, offset);
                    }
                }),
            );
        }
    }

    // Runs a synchronous event loop that listens on `self.port` for pager page requests and
    // dispatches them to `Self::handle_page_request`.
    fn run_pager_loop(self: &Arc<Self>) {
        while let Ok(packet) = self.port.wait(zx::MonotonicInstant::INFINITE) {
            match packet.contents() {
                zx::PacketContents::User(_) => match packet.key() {
                    PAGER_SHUTDOWN_KEY => break,
                    PAGER_WAKE_KEY => {
                        let requests = std::mem::take(&mut *self.deferred_page_requests.lock());
                        for (key, req) in requests {
                            let trace_flow_id = req.trace_flow_id();
                            if let Some(current) = self.get_file(key) {
                                let range = req.range();
                                storage_trace::duration!(
                                    "storage",
                                    "Files::dispatch_deferred_page_request",
                                    "key" => key,
                                    "offset" => range.start,
                                    "len" => range.end - range.start
                                );
                                if trace_flow_id != 0 {
                                    storage_trace::flow_step!(
                                        "storage",
                                        "page_fault",
                                        trace_flow_id.into()
                                    );
                                }
                                self.dispatch_page_request(key, &current, req);
                            } else if trace_flow_id != 0 {
                                storage_trace::flow_end!(
                                    "storage",
                                    "page_fault",
                                    trace_flow_id.into()
                                );
                            }
                        }
                    }
                    _ => {}
                },
                zx::PacketContents::Pager(pager_packet) => match pager_packet.command() {
                    ZX_PAGER_VMO_READ => {
                        self.handle_page_request(packet.key(), pager_packet.range());
                    }
                    ZX_PAGER_VMO_COMPLETE => {
                        self.handle_vmo_complete(packet.key());
                    }
                    _ => {}
                },
                _ => {}
            }
        }
    }

    /// Returns a reference to the block service.
    pub fn service(&self) -> &Arc<S> {
        &self.service
    }

    /// Reserves space with the downstream delivery handler to register `key` with at most
    /// `max_leaf_bytes` of Merkle tree leaf hashes.
    pub fn prepare_register_blob(
        &self,
        key: u64,
        max_leaf_bytes: usize,
    ) -> Result<D::BlobRegistration, Error> {
        self.delivery_handler.prepare_register_blob(key, max_leaf_bytes)
    }

    fn registration_lock(&self, key: u64) -> MutexGuard<'_, ()> {
        self.registration_locks[(key as usize) & (REGISTRATION_LOCK_STRIPES - 1)].lock()
    }

    // Handles a page request from `PagerThread`.
    //
    // If the file is loaded, reads the range into a newly allocated buffer immediately. If the
    // file is currently loading or unmapped, queues the request to be fulfilled when loaded. If
    // metadata loading failed, notifies `delivery_handler.fail_page_request` with the recorded
    // status under `registration_lock(key)`.
    pub fn handle_page_request(&self, key: u64, range: Range<u64>) {
        storage_trace::duration!(
            "storage",
            "Files::handle_page_request",
            "key" => key,
            "offset" => range.start,
            "len" => range.end - range.start
        );
        let make_req = || {
            self.delivery_handler
                .get_page_request(key, range.clone())
                .with_trace_flow_id(begin_page_fault_flow())
        };
        loop {
            let mut state = self.state.lock();
            match state.map.entry(key) {
                Entry::Occupied(mut entry) => match &mut entry.get_mut().state {
                    FileState::Loaded(file) => {
                        let file = Arc::clone(file);
                        drop(state);
                        self.dispatch_page_request(key, &file, make_req());
                        return;
                    }
                    FileState::Loading(slot) => {
                        slot.get_or_insert_with(Box::default).requests.push(make_req());
                        return;
                    }
                    FileState::Failed(_) => {
                        drop(state);
                        let _reg_guard = self.registration_lock(key);
                        let status = match self.state.lock().map.get(&key).map(|e| &e.state) {
                            Some(FileState::Failed(status)) => Some(*status),
                            _ => None,
                        };
                        if let Some(status) = status {
                            self.delivery_handler.fail_page_request(key, status, range);
                            return;
                        }
                        // Entry recovered or closed before we acquired `registration_lock`;
                        // re-evaluate under `self.state`.
                    }
                },
                Entry::Vacant(entry) => {
                    // Page requests can arrive before the corresponding `Mappings` command
                    // is processed. We create a loading entry and queue the request so it can be
                    // serviced once the mapping arrives and metadata finishes loading.
                    //
                    // Potential weakness: Unknown keys are unbounded. If an invalid or bogus page
                    // request arrives for a key that is never mapped, this entry will remain in
                    // memory until the session is dropped.
                    entry.insert(FileEntry {
                        generation: 0,
                        state: FileState::Loading(Some(Box::new(LoadingSlot {
                            requests: vec![make_req()],
                            waiters: Vec::new(),
                        }))),
                    });
                    return;
                }
            }
        }
    }

    // Handles `ZX_PAGER_VMO_COMPLETE` after a VMO is detached or closed.
    //
    // No further pager requests will arrive for `key`, so any queued `Loading` page requests can
    // be dropped immediately (outside `self.state`), and if the entry is a `Failed` tombstone or a
    // `Loading` entry created solely by an in-flight `ZX_PAGER_VMO_READ` (e.g. racing after
    // `CloseBlob`), remove it from `map`.
    fn handle_vmo_complete(&self, key: u64) {
        let dropped_requests = {
            let mut state = self.state.lock();
            if let Entry::Occupied(mut entry) = state.map.entry(key) {
                let generation = entry.get().generation;
                match &mut entry.get_mut().state {
                    FileState::Loading(slot) => {
                        let requests = slot
                            .as_mut()
                            .map_or_else(Vec::new, |s| std::mem::take(&mut s.requests));
                        let has_waiters = slot.as_ref().is_some_and(|s| !s.waiters.is_empty());
                        if generation == 0 && !has_waiters {
                            entry.remove();
                        }
                        requests
                    }
                    FileState::Failed(_) => {
                        entry.remove();
                        Vec::new()
                    }
                    FileState::Loaded(_) => Vec::new(),
                }
            } else {
                Vec::new()
            }
        };
        drop(dropped_requests);
    }

    /// Marks `key` as currently loading metadata, preserving any page requests that arrived
    /// prior to the mapping command.
    pub fn begin_loading(&self, key: u64) {
        let _ = self.begin_loading_with_slot_guard(key, None);
    }

    // Marks `key` as currently loading metadata (or advances its generation if already present so
    // an existing `Loaded` entry remains readable while replacement metadata loads), preserving
    // any page requests that arrived prior to the mapping command. Returns
    // `(generation, needs_registration)`.
    fn begin_loading_with_slot_guard(
        &self,
        key: u64,
        slot_guard: Option<&Arc<SlotGuard<RawMappingCommand>>>,
    ) -> (u64, bool) {
        self.state.lock().begin_loading(key, slot_guard)
    }

    /// Inserts a file into the registry under `key` and dispatches any page requests that
    /// arrived while metadata was loading.
    #[cfg(test)]
    pub(crate) fn insert(&self, key: u64, file: Arc<File>) {
        self.insert_with_slot_guard(key, file, None);
    }

    fn insert_with_slot_guard(
        &self,
        key: u64,
        file: Arc<File>,
        slot_guard: Option<Arc<SlotGuard<RawMappingCommand>>>,
    ) {
        let (reqs, waiters, old_file, stale_pending) = {
            let mut state = self.state.lock();
            let stale_pending = state.pending_children.remove(&key);
            let generation = state.next_generation;
            state.next_generation += 1;
            let prev = state
                .map
                .insert(key, FileEntry { generation, state: FileState::Loaded(file.clone()) });
            match prev.map(|entry| entry.state) {
                Some(FileState::Loading(Some(slot))) => {
                    (slot.requests, slot.waiters, None, stale_pending)
                }
                Some(FileState::Loaded(old_file)) => {
                    (Vec::new(), Vec::new(), Some(old_file), stale_pending)
                }
                Some(FileState::Loading(None) | FileState::Failed(_)) | None => {
                    (Vec::new(), Vec::new(), None, stale_pending)
                }
            }
        };
        drop(stale_pending);
        if let Some(old_file) = old_file {
            old_file.attach_slot_guard(slot_guard);
        } else {
            drop(slot_guard);
        }
        self.finish_insert(key, file, reqs, waiters);
    }

    // Inserts a child file into `self` once its `parent_key` is loaded in `self.parent_files`.
    //
    // Root `Mappings` are sent by Fxfs on a separate FIFO and read `BlobMetadata` asynchronously,
    // so `ChildMappings` can arrive before `parent_key` finishes loading in `parent_files`. When
    // `parent_key` is not yet loaded, `key` stays in `FileState::Loading` and is recorded in
    // `self.state.pending_children` (without mutating `parent_files`, so an already-closed
    // `parent_key` never creates an orphaned entry in `parent_files`). If `parent_key` is already
    // `FileState::Failed`, `key` transitions directly to `Failed` with the parent's status.
    fn insert_child_with_slot_guard(
        &self,
        key: u64,
        file: Arc<File>,
        slot_guard: Option<Arc<SlotGuard<RawMappingCommand>>>,
    ) {
        let parent_files = self.parent_files.as_ref().expect("child session must have parent");
        let parent_key = file.parent_key().expect("child file must have parent_key");
        let stale_pending = {
            let parent_state = parent_files.state.lock();
            match parent_state.map.get(&parent_key).map(|e| &e.state) {
                Some(FileState::Loaded(_)) => {
                    drop(parent_state);
                    self.insert_with_slot_guard(key, file, slot_guard);
                    return;
                }
                Some(FileState::Failed(status)) => {
                    let status = *status;
                    drop(parent_state);
                    drop(file);
                    self.fail_with_slot_guard(key, status, slot_guard);
                    return;
                }
                _ => {
                    let mut state = self.state.lock();
                    let (generation, _) = state.begin_loading(key, slot_guard.as_ref());
                    state.pending_children.insert(key, (generation, file))
                }
            }
        };
        drop(stale_pending);
        drop(slot_guard);
    }

    fn commit_loading(
        &self,
        key: u64,
        generation: u64,
        file: Arc<File>,
        registration: Option<D::BlobRegistration>,
        merkle_leaves: &[[u8; 32]],
    ) {
        // `registration` is only preallocated for initial root-blob opens and recoveries from
        // `Failed` (never child files or overwrites of `Loaded` blobs), so if `generation` still
        // matches, `entry.state` is guaranteed to be `Loading`.
        let reg_guard = registration.as_ref().map(|_| self.registration_lock(key));
        if let Some(registration) = registration {
            let is_current = self.state.lock().map.get(&key).is_some_and(|entry| {
                if entry.generation != generation {
                    return false;
                }
                debug_assert!(matches!(entry.state, FileState::Loading(_)) && !self.has_parent());
                true
            });
            if !is_current {
                return;
            }
            if let Err(error) =
                registration.commit(merkle_leaves, file.verification_alignment() as usize)
            {
                if is_cancelled(&error) {
                    drop(reg_guard);
                    self.abort_loading(key, generation);
                } else {
                    log::error!(error:?, key; "Failed to register blob");
                    self.fail_loading_locked(
                        key,
                        generation,
                        status_from_error(&error, zx::Status::BAD_STATE),
                        reg_guard.expect("registration_lock held when registration is Some"),
                    );
                }
                return;
            }
        }
        let (reqs, waiters, old_file) = {
            let mut state = self.state.lock();
            let Some(entry) = state.map.get_mut(&key).filter(|e| e.generation == generation) else {
                return;
            };
            match std::mem::replace(&mut entry.state, FileState::Loaded(file.clone())) {
                FileState::Loading(Some(slot)) => (slot.requests, slot.waiters, None),
                FileState::Loading(None) => (Vec::new(), Vec::new(), None),
                // `begin_loading_with_slot_guard` already attached `slot_guard` to `old_file`.
                FileState::Loaded(old_file) => (Vec::new(), Vec::new(), Some(old_file)),
                FileState::Failed(_) => {
                    unreachable!("generation {generation} cannot be Failed during commit_loading")
                }
            }
        };
        drop(reg_guard);
        drop(old_file);
        self.finish_insert(key, file, reqs, waiters);
    }

    fn fail_with_slot_guard(
        &self,
        key: u64,
        status: zx::Status,
        slot_guard: Option<Arc<SlotGuard<RawMappingCommand>>>,
    ) {
        let reg_guard = self.registration_lock(key);
        let keep_tombstone = self.delivery_handler.is_known_key(key);
        let (prev, stale_pending, inserted_gen) = {
            let mut state = self.state.lock();
            let stale_pending = state.pending_children.remove(&key);
            if keep_tombstone {
                let generation = state.next_generation;
                state.next_generation += 1;
                let prev = state
                    .map
                    .insert(key, FileEntry { generation, state: FileState::Failed(status) })
                    .map(|entry| entry.state);
                (prev, stale_pending, Some(generation))
            } else {
                (state.map.remove(&key).map(|entry| entry.state), stale_pending, None)
            }
        };
        let parent_generation =
            inserted_gen.filter(|&generation| self.prune_failed_if_unknown(key, generation));
        let unattached_slot_guard = if let Some(FileState::Loaded(old_file)) = &prev {
            old_file.attach_slot_guard(slot_guard);
            None
        } else {
            slot_guard
        };
        self.finish_fail(key, parent_generation, status, prev, reg_guard);
        drop(unattached_slot_guard);
        drop(stale_pending);
    }

    fn fail_loading(&self, key: u64, generation: u64, status: zx::Status) {
        let reg_guard = self.registration_lock(key);
        self.fail_loading_locked(key, generation, status, reg_guard);
    }

    fn fail_loading_locked(
        &self,
        key: u64,
        generation: u64,
        status: zx::Status,
        reg_guard: MutexGuard<'_, ()>,
    ) {
        let keep_tombstone = self.delivery_handler.is_known_key(key);
        let failed = {
            let mut state = self.state.lock();
            match state.map.entry(key) {
                Entry::Occupied(mut entry) if entry.get().generation == generation => {
                    let prev = if keep_tombstone {
                        std::mem::replace(&mut entry.get_mut().state, FileState::Failed(status))
                    } else {
                        entry.remove().state
                    };
                    let stale_pending = state.pending_children.remove(&key);
                    Some((prev, stale_pending))
                }
                _ => None,
            }
        };
        if let Some((prev, stale_pending)) = failed {
            let parent_generation = (keep_tombstone
                && self.prune_failed_if_unknown(key, generation))
            .then_some(generation);
            self.finish_fail(key, parent_generation, status, Some(prev), reg_guard);
            drop(stale_pending);
        }
    }

    // Closes the race where `CloseVmo` and `ZX_PAGER_VMO_COMPLETE` run between the pre-lock
    // `is_known_key` check and inserting `FileState::Failed`, without holding `Files::state`
    // across `is_known_key`. Because `DirectPager` removes `key` before dropping its VMO handle
    // (and Zircon emits `ZX_PAGER_VMO_COMPLETE` only after all handles close), seeing `true` here
    // guarantees `handle_vmo_complete` will observe `Failed` (or a later generation); seeing
    // `false` removes the tombstone and returns `false` so callers skip `fail_blob_transition`.
    fn prune_failed_if_unknown(&self, key: u64, generation: u64) -> bool {
        if self.delivery_handler.is_known_key(key) {
            return true;
        }
        let mut state = self.state.lock();
        if let Entry::Occupied(entry) = state.map.entry(key)
            && entry.get().generation == generation
            && matches!(entry.get().state, FileState::Failed(_))
        {
            entry.remove();
        }
        false
    }

    fn finish_fail(
        &self,
        key: u64,
        failed_generation: Option<u64>,
        status: zx::Status,
        prev: Option<FileState<D::Request>>,
        reg_guard: MutexGuard<'_, ()>,
    ) {
        let (waiters, requests, old_file) = match prev {
            Some(FileState::Loading(Some(slot))) => (slot.waiters, slot.requests, None),
            Some(FileState::Loaded(old_file)) => (Vec::new(), Vec::new(), Some(old_file)),
            Some(FileState::Loading(None) | FileState::Failed(_)) | None => {
                (Vec::new(), Vec::new(), None)
            }
        };
        if let Some(generation) = failed_generation {
            if self.parent_files.is_none() {
                // Transition pending children to `Failed` before pushing `FailBlob(parent_key)` so
                // any child fault arriving after `FailBlob(parent_key)` is processed observes
                // `FileState::Failed` and emits `FailBlob(child_key)` instead of queueing into
                // `Loading` and hanging when `slot.requests` is later dropped.
                self.for_each_child(|child| child.on_parent_failed(key, generation, status));
            }
            // Notify the downstream pager/verifier with any queued requests so direct pagers can
            // disarm `Drop` and resolve all queued requests after a single VMO lookup.
            self.delivery_handler.fail_blob_transition(key, status, requests);
        } else {
            drop(requests);
        }
        drop(reg_guard);
        if failed_generation.is_none() && self.parent_files.is_none() {
            self.for_each_child(|child| child.on_parent_removed(key));
        }
        drop(old_file);
        for waiter in waiters {
            let _ = waiter.send(Err(status));
        }
    }

    fn abort_loading(&self, key: u64, generation: u64) {
        let removed = {
            let mut state = self.state.lock();
            match state.map.entry(key) {
                Entry::Occupied(entry)
                    if entry.get().generation == generation
                        && matches!(entry.get().state, FileState::Loading(_)) =>
                {
                    let removed_entry = entry.remove();
                    let stale_pending = state.pending_children.remove(&key);
                    Some((removed_entry, stale_pending))
                }
                _ => None,
            }
        };
        if let Some(removed) = removed {
            drop(removed);
            if self.parent_files.is_none() {
                self.delivery_handler.unregister_file(key);
                self.for_each_child(|child| child.on_parent_removed(key));
            }
        }
    }

    fn for_each_child(&self, mut f: impl FnMut(&Files<S, D>)) {
        let children = {
            let mut children = self.children.lock();
            if children.is_empty() {
                return;
            }
            let mut alive = Vec::with_capacity(children.len());
            children.retain(|w| match w.upgrade() {
                Some(child) => {
                    alive.push(child);
                    true
                }
                None => false,
            });
            alive
        };
        for child in children {
            f(&child);
        }
    }

    fn take_pending_children_if_parent(
        &self,
        parent_key: u64,
        pred: impl FnOnce(Option<&FileEntry<D::Request>>) -> bool,
    ) -> Vec<(u64, (u64, Arc<File>))> {
        let parent_files = self.parent_files.as_ref().expect("child session must have parent");
        let parent_state = parent_files.state.lock();
        if !pred(parent_state.map.get(&parent_key)) {
            return Vec::new();
        }
        let mut state = self.state.lock();
        if state.pending_children.is_empty() {
            return Vec::new();
        }
        state
            .pending_children
            .extract_if(|_, (_, file)| file.parent_key() == Some(parent_key))
            .collect()
    }

    fn on_parent_loaded(&self, parent_key: u64) {
        let pending = self.take_pending_children_if_parent(parent_key, |entry| {
            matches!(entry.map(|e| &e.state), Some(FileState::Loaded(_)))
        });
        for (child_key, (generation, file)) in pending {
            self.commit_loading(child_key, generation, file, None, &[]);
        }
    }

    fn on_parent_removed(&self, parent_key: u64) {
        let pending = self.take_pending_children_if_parent(parent_key, |entry| entry.is_none());
        for (child_key, (generation, file)) in pending {
            drop(file);
            self.abort_loading(child_key, generation);
        }
    }

    fn on_parent_failed(&self, parent_key: u64, parent_generation: u64, status: zx::Status) {
        let parent_files = self.parent_files.as_ref().expect("child session must have parent");
        // Hold `parent_files.state` -> `self.state` (matching `insert_child_with_slot_guard`) so a
        // concurrent recovery `Mappings(parent_key, G2)` cannot transition `parent_key` out of
        // `Failed(parent_generation)` while we extract pending children and mark them `Failed`.
        let failed_children = {
            let parent_state = parent_files.state.lock();
            if !parent_state.map.get(&parent_key).is_some_and(|entry| {
                entry.generation == parent_generation && matches!(entry.state, FileState::Failed(_))
            }) {
                return;
            }
            let mut state = self.state.lock();
            if state.pending_children.is_empty() {
                return;
            }
            let pending: Vec<(u64, (u64, Arc<File>))> = state
                .pending_children
                .extract_if(|_, (_, file)| file.parent_key() == Some(parent_key))
                .collect();
            let mut failed_children = Vec::with_capacity(pending.len());
            for (child_key, (generation, file)) in pending {
                let prev = if let Entry::Occupied(mut entry) = state.map.entry(child_key)
                    && entry.get().generation == generation
                {
                    Some(std::mem::replace(&mut entry.get_mut().state, FileState::Failed(status)))
                } else {
                    None
                };
                failed_children.push((prev, file));
            }
            failed_children
        };
        // The parent's `fail_blob_transition(parent_key, status, ...)` covers dependent child VMOs
        // in the downstream verifier, avoiding O(N) blocking FIFO pushes on the block completion
        // thread.
        for (prev, file) in failed_children {
            drop(file);
            if let Some(FileState::Loading(Some(slot))) = prev {
                drop(slot.requests);
                for waiter in slot.waiters {
                    let _ = waiter.send(Err(status));
                }
            }
        }
    }
    fn finish_insert(
        &self,
        key: u64,
        file: Arc<File>,
        reqs: Vec<D::Request>,
        waiters: Vec<oneshot::Sender<Result<Arc<File>, zx::Status>>>,
    ) {
        for waiter in waiters {
            let _ = waiter.send(Ok(file.clone()));
        }

        if !reqs.is_empty() {
            // `insert` / `commit_loading` can be called inside a block I/O completion
            // callback. Calling `file.read_range` here would deadlock a single-threaded block
            // completion worker when a read requires multiple buffer allocations from a full pool:
            // allocating the next chunk blocks the completion thread waiting for earlier chunks to
            // complete and free their buffers, which that same thread is responsible for
            // completing. Instead, hand `reqs` to `PagerThread` so the callback can return
            // immediately.
            self.deferred_page_requests.lock().extend(reqs.into_iter().map(|req| (key, req)));
            let packet = zx::Packet::from_user_packet(
                PAGER_WAKE_KEY,
                0,
                zx::UserPacket::from_u8_array([0; 32]),
            );
            let _ = self.port.queue(&packet);
        }

        self.for_each_child(|child| child.on_parent_loaded(key));
    }

    fn get_file_or_status(&self, key: u64) -> FileLookup {
        match self.state.lock().map.get(&key).map(|entry| &entry.state) {
            Some(FileState::Loaded(file)) => FileLookup::Loaded(file.clone()),
            Some(FileState::Failed(status)) => FileLookup::Failed(*status),
            Some(FileState::Loading(_)) => FileLookup::Loading,
            None => FileLookup::Missing,
        }
    }

    /// Returns the loaded [`File`] registered under `key`, if present.
    pub fn get_file(&self, key: u64) -> Option<Arc<File>> {
        match self.get_file_or_status(key) {
            FileLookup::Loaded(file) => Some(file),
            FileLookup::Failed(_) | FileLookup::Loading | FileLookup::Missing => None,
        }
    }

    /// Returns a future that completes with the loaded [`File`] registered under `key`,
    /// waiting asynchronously if the file is currently loading or hasn't arrived yet.
    pub async fn wait_for_file(&self, key: u64) -> Result<Arc<File>, Error> {
        let receiver = {
            let mut state = self.state.lock();
            match state.map.entry(key) {
                Entry::Occupied(mut entry) => match &mut entry.get_mut().state {
                    FileState::Loaded(file) => return Ok(file.clone()),
                    FileState::Failed(status) => {
                        return Err(Error::from(*status).context("File failed to load"));
                    }
                    FileState::Loading(slot) => {
                        let (sender, receiver) = oneshot::channel();
                        slot.get_or_insert_with(Box::default).waiters.push(sender);
                        receiver
                    }
                },
                Entry::Vacant(entry) => {
                    let (sender, receiver) = oneshot::channel();
                    entry.insert(FileEntry {
                        generation: 0,
                        state: FileState::Loading(Some(Box::new(LoadingSlot {
                            requests: Vec::new(),
                            waiters: vec![sender],
                        }))),
                    });
                    receiver
                }
            }
        };

        match receiver.await {
            Ok(Ok(file)) => Ok(file),
            Ok(Err(status)) => Err(Error::from(status).context("File failed to load")),
            Err(_) => Err(anyhow!("File loading cancelled")),
        }
    }

    /// Removes the file registered under `key`.
    pub fn remove(&self, key: u64) {
        self.remove_with_slot_guard(key, None);
    }

    fn remove_with_slot_guard(
        &self,
        key: u64,
        slot_guard: Option<Arc<SlotGuard<RawMappingCommand>>>,
    ) {
        // Drop any `FileEntry` (and its queued `PageRequest`s) outside the lock before
        // unregistering `key` from `delivery_handler`.
        let (removed, stale_pending) = {
            let mut state = self.state.lock();
            (state.map.remove(&key), state.pending_children.remove(&key))
        };
        drop(stale_pending);
        if let Some(FileEntry { state: FileState::Loaded(old_file), .. }) = removed {
            old_file.attach_slot_guard(slot_guard);
        } else {
            drop(removed);
            drop(slot_guard);
        }
        if self.parent_files.is_none() {
            self.delivery_handler.unregister_file(key);
            self.for_each_child(|child| child.on_parent_removed(key));
        }
    }

    /// Returns `true` if `key` is currently in the loading state.
    #[cfg(test)]
    pub fn is_loading(&self, key: u64) -> bool {
        matches!(self.state.lock().map.get(&key).map(|e| &e.state), Some(FileState::Loading(_)))
    }

    /// Returns `true` if `key` is currently in the loading state with at least one queued page
    /// request.
    #[cfg(test)]
    pub fn has_queued_page_requests(&self, key: u64) -> bool {
        matches!(
            self.state.lock().map.get(&key).map(|e| &e.state),
            Some(FileState::Loading(Some(slot))) if !slot.requests.is_empty()
        )
    }

    /// Returns `true` if `key` is currently in the loaded state.
    #[cfg(test)]
    pub(crate) fn is_loaded(&self, key: u64) -> bool {
        matches!(self.state.lock().map.get(&key).map(|e| &e.state), Some(FileState::Loaded(_)))
    }

    /// Returns the failure status if `key` is currently in the failed state.
    #[cfg(test)]
    pub(crate) fn failed_status(&self, key: u64) -> Option<zx::Status> {
        match self.state.lock().map.get(&key).map(|e| &e.state) {
            Some(FileState::Failed(status)) => Some(*status),
            _ => None,
        }
    }
}

impl<S: ?Sized, D: DeliveryHandler> Drop for Files<S, D> {
    fn drop(&mut self) {
        if let Some(parent_files) = &self.parent_files {
            parent_files.children.lock().retain(|w| w.strong_count() > 0);
        }
    }
}

impl<S: BlockService + ?Sized + 'static> Files<S, NoopDeliveryHandler> {
    /// Creates a file registry without a pager for intermediate (e.g. partition) sessions.
    pub fn new_without_pager(service: Arc<S>) -> Self {
        Self::new(service, NoopDeliveryHandler, zx::Port::create())
    }
}

const MIN_BLOB_METADATA_VERSION: u32 = 53;

/// The latest version of `BlobMetadata` in Fxfs.
/// Eventually, we'll need to integrate Fxfs's code for upgrading data structures.
pub(crate) const BLOB_METADATA_VERSION: u32 = 66;

/// Deserializes versioned `BlobMetadata` from the raw on-disk bytes.
fn deserialize_blob_metadata(mut bytes: &[u8]) -> Result<BlobMetadata, anyhow::Error> {
    use bincode::Options;
    let options = bincode::DefaultOptions::new().allow_trailing_bytes();

    // Fxfs versions are a 24-bit major version followed by an 8-bit minor version.
    let version = bytes.read_u24::<LittleEndian>()?;
    let _minor_version = bytes.read_u8()?;

    // Unlike Fxfs, newer versions aren't rejected so that this doesn't need updating every time the
    // Fxfs version changes. Fxfs won't mount a filesystem that is newer than it.
    match version {
        MIN_BLOB_METADATA_VERSION..64 => options
            .deserialize::<BlobMetadataV53>(bytes)
            .map(|v53| BlobMetadataV64::from(v53).into()),
        64..BLOB_METADATA_VERSION => options.deserialize::<BlobMetadataV64>(bytes).map(Into::into),
        BLOB_METADATA_VERSION.. => options.deserialize::<BlobMetadata>(bytes),
        _ => bail!(
            "Unsupported blob metadata version: {version} (expected >= {MIN_BLOB_METADATA_VERSION})"
        ),
    }
    .map_err(|e| anyhow!("Failed to deserialize BlobMetadata: {e:?}"))
}

/// Metadata decoded from on-disk storage describing a blob's compression info and Merkle leaves.
/// Compression info will be None if the blob is uncompressed.
pub struct DecodedBlobMetadata {
    pub compression_info: Option<CompressionInfo>,
    pub merkle_leaves: MerkleLeaves,
}

// Extracts the first `zx::Status` found anywhere in `error`'s chain.
fn extract_status(error: &Error) -> Option<zx::Status> {
    error.chain().find_map(|e| e.downcast_ref::<zx::Status>()).copied()
}

fn status_from_error(error: &Error, default: zx::Status) -> zx::Status {
    extract_status(error).unwrap_or(default)
}

// Returns true if `error` was caused by `zx::Status::CANCELED` (e.g. when a mapper session is
// closed while a read is pending).
pub fn is_cancelled(error: &Error) -> bool {
    extract_status(error) == Some(zx::Status::CANCELED)
}

/// Reads blob metadata asynchronously from `metadata_extents` using `service`, invoking `callback`
/// with `Ok(DecodedBlobMetadata)` on success or `Err(zx::Status)` on cancellation, I/O error, or
/// metadata corruption.
pub fn read_blob_metadata(
    service: &(impl BlockService + ?Sized),
    metadata_extents: &Extents,
    stored_data_size: u64,
    uncompressed_size: u64,
    callback: impl FnOnce(Result<DecodedBlobMetadata, zx::Status>) + Send + 'static,
) {
    read_blob_metadata_boxed(
        service,
        metadata_extents,
        stored_data_size,
        uncompressed_size,
        Box::new(callback),
    );
}

fn read_blob_metadata_boxed(
    service: &(impl BlockService + ?Sized),
    metadata_extents: &Extents,
    stored_data_size: u64,
    uncompressed_size: u64,
    callback: Box<dyn FnOnce(Result<DecodedBlobMetadata, zx::Status>) + Send>,
) {
    let total_metadata_len = metadata_extents.logical_len();
    if total_metadata_len == 0 {
        if uncompressed_size != stored_data_size {
            log::error!(
                uncompressed_size,
                stored_data_size;
                "Uncompressed size does not match stored size without blob metadata"
            );
            callback(Err(zx::Status::IO_DATA_INTEGRITY));
            return;
        }
        callback(Ok(DecodedBlobMetadata {
            compression_info: None,
            merkle_leaves: MerkleLeaves::new(),
        }));
        return;
    }

    if total_metadata_len > MAX_BLOB_METADATA_SIZE {
        log::error!(
            total_metadata_len,
            max = MAX_BLOB_METADATA_SIZE;
            "Blob metadata length exceeds maximum"
        );
        callback(Err(zx::Status::IO_DATA_INTEGRITY));
        return;
    }

    let mut callback = Some(callback);
    let mut metadata_bytes = Some(Vec::with_capacity(total_metadata_len as usize));
    read_aligned_range(metadata_extents, 0..total_metadata_len, service, move |res| {
        let buffer = match res {
            Ok(buffer) => buffer,
            Err(error) => {
                let status = extract_status(&error).unwrap_or(zx::Status::IO);
                if status != zx::Status::CANCELED {
                    log::error!(error:?; "Failed to read metadata blocks");
                }
                if let Some(cb) = callback.take() {
                    cb(Err(status));
                }
                return ControlFlow::Break(());
            }
        };
        let bytes = metadata_bytes.as_mut().unwrap();
        let copy_len = min(buffer.len(), total_metadata_len as usize - bytes.len());
        buffer.as_ptr_slice().subslice(0..copy_len).append_to(bytes);
        drop(buffer);
        if bytes.len() < total_metadata_len as usize {
            return ControlFlow::Continue(());
        }

        let metadata_bytes = metadata_bytes.take().unwrap();
        let cb = callback.take().unwrap();
        let decoded = deserialize_blob_metadata(&metadata_bytes);
        drop(metadata_bytes);
        let metadata = match decoded {
            Ok(metadata) => metadata,
            Err(error) => {
                log::error!(error:?; "Failed to deserialize BlobMetadata");
                cb(Err(zx::Status::IO_DATA_INTEGRITY));
                return ControlFlow::Break(());
            }
        };

        // Guard `prepare_register_blob`'s reservation so extra leaves fail with
        // `IO_DATA_INTEGRITY` instead of overflowing `BlobRegistration::commit` with `BAD_STATE`.
        let expected_leaves = expected_merkle_leaf_count(uncompressed_size);
        if metadata.merkle_leaves.len() as u64 > expected_leaves {
            log::error!(
                leaf_count = metadata.merkle_leaves.len(),
                expected_leaves,
                uncompressed_size;
                "Blob metadata contains more Merkle leaves than expected"
            );
            cb(Err(zx::Status::IO_DATA_INTEGRITY));
            return ControlFlow::Break(());
        }

        let compression_info =
            match metadata.format.compression_info(stored_data_size, uncompressed_size) {
                Ok(compression_info) => compression_info,
                Err(error) => {
                    log::error!(error:?; "Failed to parse CompressionInfo");
                    cb(Err(zx::Status::IO_DATA_INTEGRITY));
                    return ControlFlow::Break(());
                }
            };
        cb(Ok(DecodedBlobMetadata { compression_info, merkle_leaves: metadata.merkle_leaves }));
        ControlFlow::Break(())
    });
}

/// RAII guard that manages the lifecycle of a file while its metadata is being fetched
/// asynchronously from storage.
///
/// For an initial open, the file entry in [`Files`] starts in [`FileState::Loading`], accumulating
/// incoming page requests in its queue. For an overwrite of an already-loaded file, the existing
/// [`FileState::Loaded`] entry stays in place until the new metadata finishes loading.
///
/// - On success: [`LoadingFileGuard::commit`] consumes the guard, registers the blob's Merkle
///   leaves on initial load (or recovery from [`FileState::Failed`]), replaces any prior entry
///   with the newly initialised [`File`] (dropping its own [`SlotGuard`] reference while any
///   replaced [`File`] retains the clone attached in `begin_loading_with_slot_guard` until its
///   in-flight reads finish), and dispatches any queued page requests to [`PagerThread`].
/// - On metadata failure: [`LoadingFileGuard::fail`] consumes the guard, transitions `key` to
///   [`FileState::Failed`] (preserving any replaced [`File`]'s attached [`SlotGuard`] until its
///   in-flight reads finish), notifies `delivery_handler.fail_blob_transition`, and propagates the
///   status to suspended waiters and child sessions.
/// - On cancellation: If dropped without calling `commit` or `fail` while `key` is still at
///   `generation`, `Drop` removes `key` from [`Files`], both when `key` is in
///   [`FileState::Loading`] (dropping any queued [`PageRequest`] objects) and when `key` holds
///   [`FileState::Loaded`] during a cancelled overwrite (since retiring the overwrite's
///   [`SlotGuard`] allows Fxfs to free the old file's extents).
struct LoadingFileGuard<S: BlockService + ?Sized + 'static, D: DeliveryHandler> {
    files: Arc<Files<S, D>>,
    key: u64,
    generation: u64,
    committed: bool,
    slot_guard: Arc<SlotGuard<RawMappingCommand>>,
    registration: Option<D::BlobRegistration>,
}

impl<S: BlockService + ?Sized + 'static, D: DeliveryHandler> LoadingFileGuard<S, D> {
    /// Begins loading `key` and, when `max_leaf_bytes` is `Some` and the entry requires initial
    /// verifier registration, reserves delivery-queue space via `prepare_register_blob`.
    fn new(
        files: Arc<Files<S, D>>,
        key: u64,
        slot_guard: Arc<SlotGuard<RawMappingCommand>>,
        max_leaf_bytes: Option<usize>,
    ) -> Result<Self, Error> {
        let (generation, needs_registration) =
            files.begin_loading_with_slot_guard(key, Some(&slot_guard));
        let mut guard =
            Self { files, key, generation, committed: false, slot_guard, registration: None };
        if needs_registration && let Some(max_leaf_bytes) = max_leaf_bytes {
            match guard.files.prepare_register_blob(key, max_leaf_bytes) {
                Ok(registration) => guard.registration = Some(registration),
                Err(err) => {
                    if !is_cancelled(&err) {
                        guard.fail(status_from_error(&err, zx::Status::BAD_STATE));
                    }
                    return Err(err);
                }
            }
        }
        Ok(guard)
    }

    /// Commits `registration` (on initial load of a root blob) and stores the loaded file in the
    /// registry if `self.generation` is still current.
    fn commit(mut self, file: Arc<File>, merkle_leaves: &[[u8; 32]]) {
        self.committed = true;
        let registration = self.registration.take();
        self.files.commit_loading(self.key, self.generation, file, registration, merkle_leaves);
    }

    /// Transitions the entry to `FileState::Failed(status)` and notifies the downstream verifier if
    /// `self.generation` is still current.
    fn fail(mut self, status: zx::Status) {
        self.committed = true;

        // Release any pre-allocated delivery payload before notifying the verifier.
        drop(self.registration.take());
        self.files.fail_loading(self.key, self.generation, status);
    }
}

impl<S: BlockService + ?Sized + 'static, D: DeliveryHandler> Drop for LoadingFileGuard<S, D> {
    fn drop(&mut self) {
        // Release any pre-allocated delivery payload before aborting (which may unregister the
        // file with the downstream verifier).
        drop(self.registration.take());
        if !self.committed {
            self.files.abort_loading(self.key, self.generation);
        }
    }
}

fn decode_cipher(raw_key: &RawEncryptionKey) -> Result<Arc<dyn Cipher>, Error> {
    let xts_key = XtsKey::try_from(raw_key.as_bytes().as_slice())
        .map_err(|s| anyhow!("Invalid encryption key: {s}"))?;
    Ok(Arc::new(FxfsCipher::from(&xts_key)) as Arc<dyn Cipher>)
}

/// Processes a claimed raw mapping command (`RawMappingCommand`), decoding extent descriptors,
/// reading any blob or fsverity metadata from storage, registering blob Merkle leaves when
/// applicable, inserting/removing the file from `files`, and holding the command's [`SlotGuard`]
/// until any asynchronous metadata read completes and any replaced or removed [`File`] (including
/// all in-flight block reads on it) has been dropped.
pub fn process_mapping_command<S: BlockService + ?Sized + 'static, D: DeliveryHandler>(
    msg: Message<'_, RawMappingCommand>,
    receiver: &Arc<Receiver<RawMappingCommand>>,
    files: &Arc<Files<S, D>>,
) -> Result<(), Error> {
    let raw = *msg;
    let cmd = match MappingCommand::decode(&msg) {
        Ok(cmd) => cmd,
        Err(err) => {
            if raw.opcode == MAPPING_SLOT_PAYLOAD {
                let slot_guard = Arc::new(msg.into_slot_guard(Arc::clone(receiver)));
                files.fail_with_slot_guard(raw.key, zx::Status::INVALID_ARGS, Some(slot_guard));
            }
            return Err(err);
        }
    };
    let slot_guard = Arc::new(msg.into_slot_guard(Arc::clone(receiver)));
    match (files.has_parent(), &cmd) {
        (_, MappingCommand::CloseBlob { .. })
        | (
            false,
            MappingCommand::Payload {
                payload:
                    MappingPayload::Blob { .. }
                    | MappingPayload::Encrypted { .. }
                    | MappingPayload::Fsverity { .. },
                ..
            },
        )
        | (
            true,
            MappingCommand::Payload {
                payload: MappingPayload::Child { .. } | MappingPayload::ChildCompressed { .. },
                ..
            },
        ) => {}
        (true, MappingCommand::Payload { key, .. }) => {
            files.fail_with_slot_guard(*key, zx::Status::INVALID_ARGS, Some(slot_guard));
            bail!("Root mapping command is not valid on child sessions");
        }
        (
            false,
            MappingCommand::Payload {
                key,
                payload: MappingPayload::Child { .. } | MappingPayload::ChildCompressed { .. },
            },
        ) => {
            files.fail_with_slot_guard(*key, zx::Status::INVALID_ARGS, Some(slot_guard));
            bail!("Child mapping command is only valid on child sessions");
        }
    }
    match cmd {
        MappingCommand::CloseBlob { key } => {
            files.remove_with_slot_guard(key, Some(slot_guard));
            Ok(())
        }
        MappingCommand::Payload {
            key,
            payload:
                MappingPayload::Blob { stored_size, uncompressed_size, data_extents, metadata_extents },
        } => {
            let decoded: Result<_, Error> = (|| {
                let metadata_len = metadata_extents.logical_len();
                if metadata_len > MAX_BLOB_METADATA_SIZE {
                    bail!(
                        "Metadata byte length ({metadata_len}) exceeds maximum \
                         ({MAX_BLOB_METADATA_SIZE})"
                    );
                }
                let has_metadata = metadata_len > 0;
                if !has_metadata && uncompressed_size != stored_size {
                    bail!(
                        "Uncompressed size ({uncompressed_size}) must match stored size \
                         ({stored_size}) without blob metadata"
                    );
                }
                let max_leaf_bytes = if has_metadata {
                    expected_merkle_leaf_bytes(uncompressed_size) as usize
                } else {
                    0
                };
                Ok(max_leaf_bytes)
            })();
            let max_leaf_bytes = match decoded {
                Ok(max_leaf_bytes) => max_leaf_bytes,
                Err(err) => {
                    files.fail_with_slot_guard(key, zx::Status::INVALID_ARGS, Some(slot_guard));
                    return Err(err);
                }
            };

            // Advance `key`'s generation before reserving `delivery_vmo` space so any in-flight
            // overwrite is immediately superseded and cannot transition a `Loaded` entry to
            // `Failed`. Overwritten root blobs (`!needs_registration`) keep their existing verifier
            // initialised on initial open; for initial opens and recoveries from `Failed`,
            // preallocate the delivery VMO space outside `files.state` and before issuing the
            // metadata block read so blocking reservations stay off the block-completion thread and
            // resources are acquired in `delivery_vmo` -> `BufferAllocator` order.
            //
            // Reserve only the exact Merkle leaf hash length for `uncompressed_size` rather than
            // `metadata_extents.logical_len()`, so metadata framing, block alignment, and
            // compressed seek offsets do not reduce the maximum blob size below
            // `delivery_blob::MAX_BLOB_SIZE`.
            let guard =
                LoadingFileGuard::new(files.clone(), key, slot_guard, Some(max_leaf_bytes))?;
            if metadata_extents.logical_len() == 0 {
                let file = Arc::new(File::new(data_extents, stored_size, Transform::None));
                guard.commit(file, &[]);
            } else {
                let service = files.service().clone();
                let guarded_service =
                    GuardedBlockService::new(service.as_ref(), Arc::clone(&guard.slot_guard));
                read_blob_metadata(
                    &guarded_service,
                    &metadata_extents,
                    stored_size,
                    uncompressed_size,
                    move |result| match result {
                        Ok(metadata) => {
                            let file = Arc::new(File::new(
                                data_extents,
                                uncompressed_size,
                                metadata.compression_info.into(),
                            ));
                            guard.commit(file, &metadata.merkle_leaves);
                        }
                        Err(zx::Status::CANCELED) => {}
                        Err(status) => {
                            guard.fail(status);
                        }
                    },
                );
            }
            Ok(())
        }
        MappingCommand::Payload {
            key,
            payload: MappingPayload::Encrypted { raw_key, stored_size, data_extents },
        } => match decode_cipher(&raw_key) {
            Ok(cipher) => {
                let file =
                    Arc::new(File::new(data_extents, stored_size, Transform::Encrypted(cipher)));
                files.insert_with_slot_guard(key, file, Some(slot_guard));
                Ok(())
            }
            Err(err) => {
                files.fail_with_slot_guard(key, zx::Status::INVALID_ARGS, Some(slot_guard));
                Err(err)
            }
        },
        MappingCommand::Payload {
            key,
            payload: MappingPayload::Child { parent_key, stored_size, data_extents },
        } => {
            if data_extents.base_device_offset() != 0 {
                files.fail_with_slot_guard(key, zx::Status::INVALID_ARGS, Some(slot_guard));
                bail!(
                    "Child mapping command cannot have non-zero base_device_offset ({})",
                    data_extents.base_device_offset()
                );
            }
            let file = Arc::new(File::new_child(data_extents, stored_size, parent_key));
            files.insert_child_with_slot_guard(key, file, Some(slot_guard));
            Ok(())
        }
        MappingCommand::Payload {
            key,
            payload:
                MappingPayload::ChildCompressed {
                    parent_key,
                    stored_size,
                    image_offset,
                    zmap_offset,
                    zmap_length,
                    block_size,
                    layout,
                    zero_padding,
                },
        } => {
            // Structural validation runs with `parent_len = u64::MAX` because the parent file may
            // still be loading when this command arrives; exact parent-length bounds are enforced
            // at fault time in `File::read_child_compressed_range` once the parent `File` is
            // loaded.
            let decoded: Result<_, Error> = (|| {
                let layout = erofs_zmap::ZmapLayout::try_from(layout)
                    .map_err(|e| anyhow!("Invalid compressed spec layout: {e}"))?;
                let spec = erofs_zmap::ErofsZmapSpec {
                    image_offset,
                    zmap_offset,
                    zmap_length,
                    file_size: stored_size,
                    block_size,
                    layout,
                    zero_padding,
                };
                spec.validate(u64::MAX).map_err(|e| anyhow!("Invalid compressed spec: {e}"))?;
                Ok(spec)
            })();
            match decoded {
                Ok(spec) => {
                    let file = Arc::new(File::new_child_compressed(parent_key, spec));
                    files.insert_child_with_slot_guard(key, file, Some(slot_guard));
                    Ok(())
                }
                Err(err) => {
                    files.fail_with_slot_guard(key, zx::Status::INVALID_ARGS, Some(slot_guard));
                    Err(err)
                }
            }
        }
        MappingCommand::Payload {
            key,
            payload:
                MappingPayload::Fsverity { raw_key, stored_size, data_extents, metadata_extents },
        } => {
            let decoded: Result<_, Error> = (|| {
                if metadata_extents.is_empty() {
                    bail!("Fsverity files must have metadata extents");
                }
                raw_key.as_ref().map(decode_cipher).transpose()
            })();
            let cipher = match decoded {
                Ok(cipher) => cipher,
                Err(error) => {
                    files.fail_with_slot_guard(
                        key,
                        zx::Status::IO_DATA_INTEGRITY,
                        Some(slot_guard),
                    );
                    return Err(error);
                }
            };

            let guard = LoadingFileGuard::new(files.clone(), key, slot_guard, None)?;
            let service = files.service().clone();
            let guarded_service =
                GuardedBlockService::new(service.as_ref(), Arc::clone(&guard.slot_guard));
            read_fsverity_metadata(
                &guarded_service,
                &metadata_extents,
                stored_size,
                cipher,
                move |res| match res {
                    Ok(transform) => {
                        let file = Arc::new(File::new(data_extents, stored_size, transform));
                        guard.commit(file, &[]);
                    }
                    Err(zx::Status::CANCELED) => {}
                    Err(status) => {
                        guard.fail(status);
                    }
                },
            );
            Ok(())
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::reader::tests::FakeBlockService;
    use crate::reader::{MAX_READ_BUFFER_SIZE, OwnedBuffer};
    use crate::testing::{TestDeliveryHandler, TestVecBuffer, TestVecBufferReceiver};
    use crate::{BLOCK_SIZE, ENCRYPTION_KEY_SIZE, Extent, ExtentsRef};
    use anyhow::Error;
    use bincode::Options;
    use blob_metadata::{BlobFormat, BlobFormatV64};
    use byteorder::WriteBytesExt;
    use delivery_blob::compression::{ChunkedArchive, ChunkedArchiveOptions};
    use fuchsia_async as fasync;
    use fxfs_crypto::{Cipher, FxfsCipher, UnwrappedKey, derive_xts_key};
    use std::collections::VecDeque;
    use std::pin::pin;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use storage_device::buffer_allocator::{BufferAllocator, BufferSource};
    use vmo_fifo::{Receiver, SyncSender};
    use zerocopy::IntoBytes as _;

    fn test_raw_key(seed: u8) -> [u8; ENCRYPTION_KEY_SIZE] {
        *derive_xts_key(&[seed; 32]).unwrap().as_bytes()
    }

    fn test_key(seed: u8) -> UnwrappedKey {
        UnwrappedKey::new(test_raw_key(seed).to_vec())
    }

    fn serialize_metadata(metadata: &BlobMetadata) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.write_u32::<LittleEndian>(BLOB_METADATA_VERSION).unwrap();
        bincode::DefaultOptions::new()
            .allow_trailing_bytes()
            .serialize_into(&mut bytes, metadata)
            .unwrap();
        bytes
    }

    #[test]
    fn test_read_range_uncompressed() {
        let block_count = 8;
        let mut expected_data = vec![0u8; (block_count as u64 * BLOCK_SIZE) as usize];
        for (i, byte) in expected_data.iter_mut().enumerate() {
            *byte = (i % 255) as u8;
        }
        let service = FakeBlockService::new(expected_data.clone());

        let extents = Extents::try_new([Extent::new(0..(8 * BLOCK_SIZE), Some(0))], 0).unwrap();
        let file = Arc::new(File::new(extents, 8 * BLOCK_SIZE, Transform::None));

        let (page_request, rx) = TestVecBuffer::new_with_range(0..(8 * BLOCK_SIZE));
        file.read_range(&service, page_request);

        assert_eq!(rx.commits(), vec![(0, (8 * BLOCK_SIZE) as usize)]);
        assert_eq!(rx.output(), expected_data);
    }

    #[test]
    fn test_read_range_compressed_zstd() {
        let uncompressed_size = 32768 * 2 + 1024;
        let mut uncompressed_data = vec![0u8; uncompressed_size];
        for (i, byte) in uncompressed_data.iter_mut().enumerate() {
            *byte = ((i * 7) % 255) as u8;
        }

        let options =
            ChunkedArchiveOptions::V3 { compression_algorithm: CompressionAlgorithm::Zstd };
        let archive =
            delivery_blob::compression::ChunkedArchive::new(&uncompressed_data, options).unwrap();

        let mut compressed_offsets = vec![0];
        let mut compressed_data = vec![];
        for chunk in archive.chunks() {
            compressed_data.extend_from_slice(&chunk.compressed_data);
            compressed_offsets.push(compressed_data.len() as u64);
        }
        compressed_offsets.pop();

        let chunk_size = archive.chunk_size();
        let stored_size = compressed_data.len() as u64;
        let stored_blocks = stored_size.div_ceil(BLOCK_SIZE);
        let mut device_data = vec![0u8; (stored_blocks * BLOCK_SIZE) as usize];
        device_data[..compressed_data.len()].copy_from_slice(&compressed_data);
        let service = FakeBlockService::new(device_data);

        let extents =
            Extents::try_new([Extent::new(0..(stored_blocks * BLOCK_SIZE), Some(0))], 0).unwrap();
        let compression_info = CompressionInfo::new(
            chunk_size as u64,
            stored_size,
            &compressed_offsets,
            CompressionAlgorithm::Zstd,
        )
        .unwrap();
        let file = Arc::new(File::new(extents, uncompressed_size as u64, compression_info.into()));

        let dest_alloc_size = uncompressed_size.next_multiple_of(chunk_size);
        let (mut page_request, rx) = TestVecBuffer::new_with_range(0..(uncompressed_size as u64));
        page_request.data.resize(dest_alloc_size, 0);
        file.read_range(&service, page_request);

        assert_eq!(
            rx.commits(),
            vec![
                (0, chunk_size),
                (chunk_size as u64, chunk_size),
                (chunk_size as u64 * 2, chunk_size)
            ]
        );
        assert_eq!(&rx.output()[..uncompressed_size], &uncompressed_data[..]);
    }

    #[test]
    fn test_read_range_compressed_lz4_split_across_buffers() {
        let uncompressed_size = 32768 * 2;
        let mut uncompressed_data = vec![0u8; uncompressed_size];
        for (i, byte) in uncompressed_data.iter_mut().enumerate() {
            *byte = ((i * 13) % 255) as u8;
        }

        let options =
            ChunkedArchiveOptions::V3 { compression_algorithm: CompressionAlgorithm::Lz4 };
        let archive =
            delivery_blob::compression::ChunkedArchive::new(&uncompressed_data, options).unwrap();

        let mut compressed_offsets = vec![0];
        let mut compressed_data = vec![];
        for chunk in archive.chunks() {
            compressed_data.extend_from_slice(&chunk.compressed_data);
            compressed_offsets.push(compressed_data.len() as u64);
        }
        compressed_offsets.pop();

        let chunk_size = archive.chunk_size();
        let stored_size = compressed_data.len() as u64;
        let stored_blocks = stored_size.div_ceil(BLOCK_SIZE);
        let mut device_data = vec![0u8; (stored_blocks * BLOCK_SIZE) as usize];
        device_data[..compressed_data.len()].copy_from_slice(&compressed_data);

        // Force a small block allocation limit (e.g. 4096 bytes) so that read_aligned_range
        // splits the compressed chunks across multiple consecutive OwnedBuffers!
        let service = FakeBlockService::new_with_cap(device_data, Some(4096));

        let extents =
            Extents::try_new([Extent::new(0..(stored_blocks * BLOCK_SIZE), Some(0))], 0).unwrap();
        let compression_info = CompressionInfo::new(
            chunk_size as u64,
            stored_size,
            &compressed_offsets,
            CompressionAlgorithm::Lz4,
        )
        .unwrap();
        let file = Arc::new(File::new(extents, uncompressed_size as u64, compression_info.into()));

        let (page_request, rx) = TestVecBuffer::new_with_range(0..(uncompressed_size as u64));
        file.read_range(&service, page_request);

        assert_eq!(rx.commits(), vec![(0, chunk_size), (chunk_size as u64, chunk_size)]);
        assert_eq!(rx.output(), uncompressed_data);
    }

    #[test]
    fn test_read_range_invalid_range_noop() {
        let service = FakeBlockService::new(vec![0u8; 8192]);
        let extents = Extents::try_new([Extent::new(0..8192, Some(0))], 0).unwrap();
        let file = Arc::new(File::new(extents, 8192, Transform::None));

        let (page_request, rx) = TestVecBuffer::new_with_range(4096..4096);
        // start >= end should be a no-op returning Ok(())
        file.read_range(&service, page_request);
        assert_eq!(rx.commits().len(), 0);
    }

    #[test]
    fn test_file_getters() {
        let extents = Extents::try_new([Extent::new(0..8192, Some(0))], 0).unwrap();
        let uncompressed_size = 8192u64;

        let file_uncompressed = File::new(extents, uncompressed_size, Transform::None);
        assert_eq!(file_uncompressed.uncompressed_size(), 8192);
        assert!(matches!(file_uncompressed.transform(), Transform::None));
        assert!(file_uncompressed.compression_info().is_none());
        assert!(file_uncompressed.cipher().is_none());

        let compression_info =
            CompressionInfo::new(32768, 4096, &[0], CompressionAlgorithm::Zstd).unwrap();
        let file_compressed = File::new(
            Extents::try_new([Extent::new(0..8192, Some(0))], 0).unwrap(),
            uncompressed_size,
            compression_info.into(),
        );
        assert!(matches!(file_compressed.transform(), Transform::Compressed(_)));
        assert!(file_compressed.compression_info().is_some());
        assert!(file_compressed.cipher().is_none());

        let key = test_key(0x42);
        let cipher: Arc<dyn Cipher> = Arc::new(FxfsCipher::new(&key));
        let file_encrypted = File::new(
            Extents::try_new([Extent::new(0..8192, Some(0))], 0).unwrap(),
            uncompressed_size,
            cipher.into(),
        );
        assert!(matches!(file_encrypted.transform(), Transform::Encrypted(_)));
        assert!(file_encrypted.compression_info().is_none());
        assert!(file_encrypted.cipher().is_some());
    }

    #[test]
    fn test_read_range_block_service_error_returns_err() {
        struct FailingBlockService;
        impl BlockService for FailingBlockService {
            fn allocate_buffer(
                &self,
                max_len: usize,
            ) -> Result<storage_device::buffer::OwnedBuffer, Error> {
                FakeBlockService::new(vec![0u8; max_len]).allocate_buffer(max_len)
            }
            fn read_blocks(
                &self,
                _device_offset: u64,
                _dest_buffer: storage_device::buffer::OwnedBuffer,
                _on_complete: Box<
                    dyn FnOnce(Result<storage_device::buffer::OwnedBuffer, Error>) + Send,
                >,
            ) -> Result<(), Error> {
                Err(anyhow::anyhow!("block read failure"))
            }
        }

        let extents = Extents::try_new([Extent::new(0..8192, Some(0))], 0).unwrap();
        let file = Arc::new(File::new(extents, 8192, Transform::None));

        let (page_request, rx) = TestVecBuffer::new_with_range(0..8192);

        file.read_range(&FailingBlockService, page_request);
        assert_eq!(rx.commits().len(), 0);
        assert_eq!(rx.failure_status(), Some(zx::Status::IO));
    }

    #[test]
    fn test_read_range_uncompressed_multi_chunk() {
        let block_count = 4;
        let mut expected_data = vec![0u8; (block_count as u64 * BLOCK_SIZE) as usize];
        for (i, byte) in expected_data.iter_mut().enumerate() {
            *byte = ((i * 11) % 255) as u8;
        }
        // Force capping to 4096 bytes per buffer allocation so read_range processes
        // 4 separate chunks.
        let service = FakeBlockService::new_with_cap(expected_data.clone(), Some(4096));

        let extents =
            Extents::try_new([Extent::new(0..(block_count * BLOCK_SIZE), Some(0))], 0).unwrap();
        let file = Arc::new(File::new(extents, block_count * BLOCK_SIZE, Transform::None));

        let (page_request, rx) = TestVecBuffer::new_with_range(0..(block_count * BLOCK_SIZE));
        file.read_range(&service, page_request);

        assert_eq!(rx.commits().len(), 4);
        assert_eq!(rx.output(), expected_data);
    }

    #[test]
    fn test_read_range_uncompressed_unaligned_uncompressed_size() {
        let uncompressed_size = 5000u64;
        let mut expected_data = vec![0u8; 8192];
        for (i, byte) in expected_data.iter_mut().enumerate() {
            *byte = (i % 251) as u8;
        }
        let service = FakeBlockService::new(expected_data.clone());

        let extents = Extents::try_new([Extent::new(0..8192, Some(0))], 0).unwrap();
        let file = Arc::new(File::new(extents, uncompressed_size, Transform::None));

        let (page_request, rx) = TestVecBuffer::new_with_range(0..8192);
        file.read_range(&service, page_request);

        assert_eq!(rx.commits(), vec![(0, 8192)]);
        assert_eq!(&rx.output()[..5000], &expected_data[..5000]);
    }

    #[test]
    fn test_read_range_uncompressed_readahead() {
        let total_blocks = 64; // 256 KiB
        let mut expected_data = vec![0u8; (total_blocks * BLOCK_SIZE) as usize];
        for (i, byte) in expected_data.iter_mut().enumerate() {
            *byte = ((i * 17) % 251) as u8;
        }
        let service = FakeBlockService::new(expected_data.clone());

        let extents =
            Extents::try_new([Extent::new(0..(total_blocks * BLOCK_SIZE), Some(0))], 0).unwrap();
        let file = Arc::new(File::new(extents, total_blocks * BLOCK_SIZE, Transform::None));

        // Request 1 block at offset 4096. Readahead should expand to 0..128 KiB.
        let (page_request, rx) = TestVecBuffer::new_with_range(4096..8192);
        file.read_range(&service, page_request);

        assert_eq!(rx.commits(), vec![(0, TARGET_READ_AHEAD_SIZE as usize)]);
        assert_eq!(
            &rx.output()[..TARGET_READ_AHEAD_SIZE as usize],
            &expected_data[..TARGET_READ_AHEAD_SIZE as usize]
        );
    }

    #[test]
    fn test_read_range_uncompressed_readahead_second_window() {
        let total_blocks = 64; // 256 KiB
        let mut expected_data = vec![0u8; (total_blocks * BLOCK_SIZE) as usize];
        for (i, byte) in expected_data.iter_mut().enumerate() {
            *byte = ((i * 19) % 251) as u8;
        }
        let service = FakeBlockService::new(expected_data.clone());

        let extents =
            Extents::try_new([Extent::new(0..(total_blocks * BLOCK_SIZE), Some(0))], 0).unwrap();
        let file = Arc::new(File::new(extents, total_blocks * BLOCK_SIZE, Transform::None));

        // Request 1 block at offset 132 KiB (135168..139264).
        // Readahead should expand to 128 KiB..256 KiB (131072..262144).
        let (page_request, rx) = TestVecBuffer::new_with_range(135168..139264);
        file.read_range(&service, page_request);

        assert_eq!(rx.commits(), vec![(TARGET_READ_AHEAD_SIZE, TARGET_READ_AHEAD_SIZE as usize)]);
        assert_eq!(
            &rx.output()[..TARGET_READ_AHEAD_SIZE as usize],
            &expected_data[TARGET_READ_AHEAD_SIZE as usize..2 * TARGET_READ_AHEAD_SIZE as usize]
        );
    }

    #[test]
    fn test_read_range_uncompressed_readahead_tail_capped() {
        let uncompressed_size = 140_000u64;
        let total_blocks = (uncompressed_size.next_multiple_of(BLOCK_SIZE) / BLOCK_SIZE) as u64;
        let mut expected_data = vec![0u8; (total_blocks * BLOCK_SIZE) as usize];
        for i in 0..uncompressed_size as usize {
            expected_data[i] = ((i * 23) % 251) as u8;
        }
        let service = FakeBlockService::new(expected_data.clone());

        let extents =
            Extents::try_new([Extent::new(0..(total_blocks * BLOCK_SIZE), Some(0))], 0).unwrap();
        let file = Arc::new(File::new(extents, uncompressed_size, Transform::None));

        // Request 1 block at offset 132 KiB (135168..139264).
        // Readahead window starts at 128 KiB (131072) and would normally extend to 256 KiB
        // (262144), but should be capped at page_aligned_size (143360).
        let (page_request, rx) = TestVecBuffer::new_with_range(135168..139264);
        file.read_range(&service, page_request);

        let expected_start = TARGET_READ_AHEAD_SIZE;
        let page_aligned_size = uncompressed_size.next_multiple_of(BLOCK_SIZE);
        let expected_len = (page_aligned_size - expected_start) as usize;
        assert_eq!(rx.commits(), vec![(expected_start, expected_len)]);

        let valid_len = (uncompressed_size - expected_start) as usize;
        assert_eq!(
            &rx.output()[..valid_len],
            &expected_data[expected_start as usize..uncompressed_size as usize]
        );
        // The remaining tail bytes within the last page must be zero-filled.
        assert!(rx.output()[valid_len..expected_len].iter().all(|&b| b == 0));
    }

    #[test]
    fn test_read_range_compressed_second_readahead_window() {
        let chunk_count = 8;
        let chunk_size = 32768usize;
        let uncompressed_size = chunk_count * chunk_size;
        let mut uncompressed_data = vec![0u8; uncompressed_size];
        for (i, byte) in uncompressed_data.iter_mut().enumerate() {
            *byte = ((i * 7) % 251) as u8;
        }

        let options =
            ChunkedArchiveOptions::V3 { compression_algorithm: CompressionAlgorithm::Zstd };
        let archive =
            delivery_blob::compression::ChunkedArchive::new(&uncompressed_data, options).unwrap();

        let mut compressed_offsets = vec![0];
        let mut compressed_data = vec![];
        for chunk in archive.chunks() {
            compressed_data.extend_from_slice(&chunk.compressed_data);
            compressed_offsets.push(compressed_data.len() as u64);
        }
        compressed_offsets.pop();

        let stored_size = compressed_data.len() as u64;
        let stored_blocks = stored_size.div_ceil(BLOCK_SIZE);
        let mut device_data = vec![0u8; (stored_blocks * BLOCK_SIZE) as usize];
        device_data[..compressed_data.len()].copy_from_slice(&compressed_data);
        let service = FakeBlockService::new(device_data);

        let extents =
            Extents::try_new([Extent::new(0..(stored_blocks * BLOCK_SIZE), Some(0))], 0).unwrap();
        let compression_info = CompressionInfo::new(
            chunk_size as u64,
            stored_size,
            &compressed_offsets,
            CompressionAlgorithm::Zstd,
        )
        .unwrap();
        let file = Arc::new(File::new(extents, uncompressed_size as u64, compression_info.into()));

        // Request 1 block in the second 128 KiB readahead window (e.g. 135168..139264).
        // Readahead should expand to 131072..262144 (chunks 4, 5, 6, 7).
        let (page_request, rx) = TestVecBuffer::new_with_range(135168..139264);
        file.read_range(&service, page_request);

        assert_eq!(
            rx.commits(),
            vec![
                (131072, chunk_size),
                (163840, chunk_size),
                (196608, chunk_size),
                (229376, chunk_size),
            ]
        );
        assert_eq!(&rx.output()[..131072], &uncompressed_data[131072..262144]);
    }

    #[test]
    fn test_read_range_compressed_partial_final_chunk_zero_tail() {
        let uncompressed_size = 32768 + 1024;
        let mut uncompressed_data = vec![0u8; uncompressed_size];
        for (i, byte) in uncompressed_data.iter_mut().enumerate() {
            *byte = ((i * 13) % 251) as u8;
        }

        let options =
            ChunkedArchiveOptions::V3 { compression_algorithm: CompressionAlgorithm::Zstd };
        let archive =
            delivery_blob::compression::ChunkedArchive::new(&uncompressed_data, options).unwrap();

        let mut compressed_offsets = vec![0];
        let mut compressed_data = vec![];
        for chunk in archive.chunks() {
            compressed_data.extend_from_slice(&chunk.compressed_data);
            compressed_offsets.push(compressed_data.len() as u64);
        }
        compressed_offsets.pop();

        let chunk_size = archive.chunk_size();
        let stored_size = compressed_data.len() as u64;
        let stored_blocks = stored_size.div_ceil(BLOCK_SIZE);
        let mut device_data = vec![0u8; (stored_blocks * BLOCK_SIZE) as usize];
        device_data[..compressed_data.len()].copy_from_slice(&compressed_data);
        let service = FakeBlockService::new(device_data);

        let extents =
            Extents::try_new([Extent::new(0..(stored_blocks * BLOCK_SIZE), Some(0))], 0).unwrap();
        let compression_info = CompressionInfo::new(
            chunk_size as u64,
            stored_size,
            &compressed_offsets,
            CompressionAlgorithm::Zstd,
        )
        .unwrap();
        let file = Arc::new(File::new(extents, uncompressed_size as u64, compression_info.into()));

        // Pre-fill destination buffer with 0xFF bytes to verify tail zeroing
        let (mut page_request, rx) = TestVecBuffer::new_with_range(0..(uncompressed_size as u64));
        page_request.data.resize(65536, 0);
        page_request.data.fill(0xFF);
        file.read_range(&service, page_request);

        assert_eq!(rx.commits(), vec![(0, chunk_size), (chunk_size as u64, chunk_size)]);
        assert_eq!(&rx.output()[..uncompressed_size], &uncompressed_data[..]);
        assert_eq!(&rx.output()[uncompressed_size..65536], &[0u8; 31744]);
    }

    #[test]
    fn test_files_registry() {
        let extents = Extents::try_new([Extent::new(0..4096, Some(0))], 0).unwrap();
        let file = Arc::new(File::new(extents, 4096, Transform::None));
        let service = Arc::new(FakeBlockService::new(vec![0u8; 4096]));
        let files = Files::new(
            service,
            TestDeliveryHandler(|_key, _range| TestVecBuffer::new(4096).0),
            zx::Port::create(),
        );

        assert!(!files.is_loading(100));
        files.begin_loading(100);
        assert!(files.is_loading(100));

        files.insert(100, file.clone());
        assert!(!files.is_loading(100));
        files.remove(100);
        assert!(!files.is_loading(100));
    }

    #[test]
    fn test_files_new_without_pager() {
        let extents = Extents::try_new([Extent::new(0..4096, Some(0))], 0).unwrap();
        let file = Arc::new(File::new(extents, 4096, Transform::None));
        let service = Arc::new(FakeBlockService::new(vec![0u8; 4096]));
        let files = Files::new_without_pager(service);

        files.insert(100, file.clone());
        assert_eq!(files.get_file(100).unwrap().uncompressed_size(), 4096);
    }

    pub struct DelayedBlockService {
        device_data: Vec<u8>,
        pending: Mutex<Vec<Box<dyn FnOnce() + Send>>>,
        fail_offsets: Mutex<Vec<(u64, Option<zx::Status>)>>,
        allocator: Option<Arc<BufferAllocator>>,
    }

    impl DelayedBlockService {
        pub fn new(device_data: Vec<u8>) -> Arc<Self> {
            Arc::new(Self {
                device_data,
                pending: Mutex::new(Vec::new()),
                fail_offsets: Mutex::new(Vec::new()),
                allocator: None,
            })
        }

        pub fn new_with_pool_capacity(device_data: Vec<u8>, pool_capacity: usize) -> Arc<Self> {
            Arc::new(Self {
                device_data,
                pending: Mutex::new(Vec::new()),
                fail_offsets: Mutex::new(Vec::new()),
                allocator: Some(Arc::new(BufferAllocator::new(
                    const { BlockSize::new(BLOCK_SIZE).unwrap() },
                    BufferSource::new(pool_capacity),
                ))),
            })
        }

        pub fn fail_at_offset(&self, offset: u64) {
            self.fail_offsets.lock().push((offset, None));
        }

        fn fail_at_offset_with_status(&self, offset: u64, status: zx::Status) {
            self.fail_offsets.lock().push((offset, Some(status)));
        }

        pub fn wait_for_pending(&self, min_count: usize) {
            while self.pending.lock().len() < min_count {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        }

        pub fn wait_and_trigger_sync(&self) {
            loop {
                let callbacks = std::mem::take(&mut *self.pending.lock());
                if !callbacks.is_empty() {
                    for cb in callbacks {
                        cb();
                    }
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
    }

    impl BlockService for DelayedBlockService {
        fn allocate_buffer(&self, max_len: usize) -> Result<OwnedBuffer, Error> {
            if let Some(allocator) = &self.allocator {
                let max_len = std::cmp::min(
                    std::cmp::min(max_len, MAX_READ_BUFFER_SIZE),
                    allocator.buffer_source().size(),
                );
                Ok(allocator.allocate_buffer_sync_owned(max_len))
            } else {
                FakeBlockService::new(vec![0u8; max_len]).allocate_buffer(max_len)
            }
        }

        fn read_blocks(
            &self,
            device_offset: u64,
            mut dest_buffer: OwnedBuffer,
            on_complete: Box<dyn FnOnce(Result<OwnedBuffer, Error>) + Send>,
        ) -> Result<(), Error> {
            let fail_status = {
                let mut fail_offsets = self.fail_offsets.lock();
                fail_offsets
                    .iter()
                    .position(|(off, _)| *off == device_offset)
                    .map(|pos| fail_offsets.swap_remove(pos).1)
            };
            if let Some(status) = fail_status {
                self.pending.lock().push(Box::new(move || {
                    let err = match status {
                        Some(status) => Error::from(status).context("injected block read failure"),
                        None => anyhow!("injected block read failure"),
                    };
                    on_complete(Err(err));
                }));
                return Ok(());
            }
            let start = device_offset as usize;
            let end = (start + dest_buffer.len()).min(self.device_data.len());
            dest_buffer
                .as_mut_ptr_slice()
                .subslice_mut(0..end - start)
                .copy_from_slice(&self.device_data[start..end]);
            self.pending.lock().push(Box::new(move || {
                on_complete(Ok(dest_buffer));
            }));
            Ok(())
        }
    }

    #[fuchsia::test]
    fn test_read_blob_metadata_callback() {
        let uncompressed_size = 65536u64;
        let chunk_size = 32768u64;
        let compressed_offsets = vec![0u64, 1200u64];
        let metadata = BlobMetadata {
            merkle_leaves: MerkleLeaves::new(),
            format: BlobFormat::ChunkedZstd {
                chunk_size,
                compressed_offsets: compressed_offsets.clone(),
            },
        };
        let encoded_metadata = serialize_metadata(&metadata);
        let mut device_data = vec![0u8; BLOCK_SIZE as usize];
        device_data[..encoded_metadata.len()].copy_from_slice(&encoded_metadata);

        let service = DelayedBlockService::new(device_data);
        let metadata_extents = Extents::try_new([Extent::new(0..BLOCK_SIZE, Some(0))], 0).unwrap();

        let (tx, rx) = std::sync::mpsc::channel();
        read_blob_metadata(
            service.as_ref(),
            &metadata_extents,
            2400,
            uncompressed_size,
            move |res| {
                let _ = tx.send(res);
            },
        );

        // Trigger delayed storage read completion.
        service.wait_and_trigger_sync();

        let metadata = rx.recv().expect("recv failed").expect("metadata read should succeed");
        assert!(metadata.compression_info.is_some());
        assert_eq!(metadata.merkle_leaves, MerkleLeaves::new());
    }

    #[fuchsia::test]
    fn test_read_blob_metadata_uncompressed_size_mismatch_reports_integrity_error() {
        let metadata = BlobMetadata {
            merkle_leaves: MerkleLeaves::new(),
            format: BlobFormat::ChunkedZstd {
                chunk_size: 32768,
                compressed_offsets: vec![0, 1200],
            },
        };
        let encoded_metadata = serialize_metadata(&metadata);
        let mut device_data = vec![0u8; BLOCK_SIZE as usize];
        device_data[..encoded_metadata.len()].copy_from_slice(&encoded_metadata);

        let service = DelayedBlockService::new(device_data);
        let metadata_extents =
            Extents::try_new([Extent::new(0..BLOCK_SIZE, Some(0))], 0).expect("try_new failed");

        let (tx, rx) = std::sync::mpsc::channel();
        read_blob_metadata(service.as_ref(), &metadata_extents, 2400, 32768, move |res| {
            let _ = tx.send(res);
        });

        service.wait_and_trigger_sync();

        assert_eq!(rx.recv().expect("recv failed").err(), Some(zx::Status::IO_DATA_INTEGRITY));
    }

    #[fuchsia::test]
    fn test_read_blob_metadata_extra_merkle_leaves_reports_integrity_error() {
        for (uncompressed_size, leaf_count) in [(BLOCK_SIZE, 1), (16384, 3)] {
            let metadata = BlobMetadata {
                merkle_leaves: vec![[0xAAu8; 32]; leaf_count],
                format: BlobFormat::Uncompressed,
            };
            let encoded_metadata = serialize_metadata(&metadata);
            let mut device_data = vec![0u8; BLOCK_SIZE as usize];
            device_data[..encoded_metadata.len()].copy_from_slice(&encoded_metadata);

            let service = DelayedBlockService::new(device_data);
            let metadata_extents =
                Extents::try_new([Extent::new(0..BLOCK_SIZE, Some(0))], 0).expect("try_new failed");

            let (tx, rx) = std::sync::mpsc::channel();
            read_blob_metadata(
                service.as_ref(),
                &metadata_extents,
                uncompressed_size,
                uncompressed_size,
                move |res| {
                    let _ = tx.send(res);
                },
            );

            service.wait_and_trigger_sync();
            assert_eq!(rx.recv().expect("recv failed").err(), Some(zx::Status::IO_DATA_INTEGRITY));
        }
    }

    #[fuchsia::test]
    fn test_oversized_blob_metadata_rejected() {
        let oversized_len = MAX_BLOB_METADATA_SIZE + BLOCK_SIZE;
        let data_extents =
            Extents::try_new([Extent::new(0..BLOCK_SIZE, Some(0))], 0).expect("data extents");
        let meta_extents = Extents::try_new([Extent::new(0..oversized_len, Some(BLOCK_SIZE))], 0)
            .expect("meta extents");

        // `read_blob_metadata` fails synchronously with `IO_DATA_INTEGRITY` without allocating.
        let service = Arc::new(FakeBlockService::new(vec![0u8; BLOCK_SIZE as usize]));
        let (tx, rx) = std::sync::mpsc::channel();
        read_blob_metadata(service.as_ref(), &meta_extents, BLOCK_SIZE, BLOCK_SIZE, move |res| {
            let _ = tx.send(res);
        });
        assert_eq!(rx.recv().expect("recv failed").err(), Some(zx::Status::IO_DATA_INTEGRITY));

        // `process_mapping_command` rejects oversized metadata extents with `INVALID_ARGS`.
        let files =
            Arc::new(Files::new(service, TrackingDeliveryHandler::default(), zx::Port::create()));
        let vmo = zx::Vmo::create(65536).expect("create VMO failed");
        let mut sender = vmo_fifo::SyncSender::<crate::RawMappingCommand>::new(
            vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("duplicate VMO failed"),
            vmo_fifo::Alignment::SIZE_8B,
            16,
        )
        .expect("SyncSender::new failed");
        MappingPayload::Blob {
            stored_size: BLOCK_SIZE,
            uncompressed_size: BLOCK_SIZE,
            data_extents: data_extents.as_ref(),
            metadata_extents: meta_extents.as_ref(),
        }
        .send_sync(&mut sender, 999)
        .expect("send_sync");
        let receiver =
            Arc::new(vmo_fifo::Receiver::<crate::RawMappingCommand>::new(vmo, 16).unwrap());
        let msg = receiver.claim().expect("claim");
        assert!(process_mapping_command(msg, &receiver, &files).is_err());
        assert_eq!(files.failed_status(999), Some(zx::Status::INVALID_ARGS));
    }

    #[fuchsia::test]
    fn test_read_blob_metadata_empty_extents_size_mismatch_reports_integrity_error() {
        let service = FakeBlockService::new(vec![0u8; BLOCK_SIZE as usize]);
        let metadata_extents =
            Extents::try_new(std::iter::empty::<Extent>(), 0).expect("empty extents failed");

        let (tx, rx) = std::sync::mpsc::channel();
        read_blob_metadata(&service, &metadata_extents, BLOCK_SIZE, BLOCK_SIZE * 2, move |res| {
            let _ = tx.send(res);
        });

        assert_eq!(rx.recv().expect("recv failed").err(), Some(zx::Status::IO_DATA_INTEGRITY));
    }

    #[fuchsia::test]
    fn test_process_mapping_command_rejects_size_mismatch_without_metadata() {
        let service = Arc::new(FakeBlockService::new(vec![0u8; BLOCK_SIZE as usize]));
        let parent_files =
            Arc::new(Files::new(service, TrackingDeliveryHandler::default(), zx::Port::create()));

        let vmo = zx::Vmo::create(65536).expect("create VMO failed");
        let mut sender = vmo_fifo::SyncSender::<crate::RawMappingCommand>::new(
            vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("duplicate VMO failed"),
            vmo_fifo::Alignment::SIZE_8B,
            16,
        )
        .expect("SyncSender::new failed");
        let receiver = Arc::new(
            vmo_fifo::Receiver::<crate::RawMappingCommand>::new(vmo, 16)
                .expect("Receiver::new failed"),
        );

        let data_extents =
            Extents::try_new([Extent::new(0..BLOCK_SIZE, Some(0))], 0).expect("data extents");
        MappingPayload::Blob {
            stored_size: BLOCK_SIZE,
            uncompressed_size: BLOCK_SIZE * 2,
            data_extents: data_extents.as_ref(),
            metadata_extents: ExtentsRef::EMPTY,
        }
        .send_sync(&mut sender, 42)
        .expect("send_sync failed");
        let msg = receiver.claim().expect("claim failed");
        assert!(process_mapping_command(msg, &receiver, &parent_files).is_err());
    }

    #[fuchsia::test]
    fn test_read_blob_metadata_invalid_compression_reports_integrity_error() {
        // Corrupt CompressionInfo where compressed_offsets are invalid (descending)
        let metadata = BlobMetadata {
            merkle_leaves: MerkleLeaves::new(),
            format: BlobFormat::ChunkedZstd {
                chunk_size: 32768,
                compressed_offsets: vec![1000, 500],
            },
        };
        let encoded_metadata = serialize_metadata(&metadata);
        let mut device_data = vec![0u8; BLOCK_SIZE as usize];
        device_data[..encoded_metadata.len()].copy_from_slice(&encoded_metadata);

        let service = DelayedBlockService::new(device_data);
        let metadata_extents = Extents::try_new([Extent::new(0..BLOCK_SIZE, Some(0))], 0).unwrap();

        let (tx, rx) = std::sync::mpsc::channel();
        read_blob_metadata(service.as_ref(), &metadata_extents, 1200, 65536, move |res| {
            let _ = tx.send(res);
        });

        service.wait_and_trigger_sync();

        assert_eq!(rx.recv().expect("recv failed").err(), Some(zx::Status::IO_DATA_INTEGRITY));
    }

    #[fuchsia::test]
    fn test_read_blob_metadata_corrupt_bincode_reports_integrity_error() {
        // Corrupt random bytes that cannot be deserialized as BlobMetadata
        let device_data = vec![0xFFu8; BLOCK_SIZE as usize];
        let service = DelayedBlockService::new(device_data);
        let metadata_extents = Extents::try_new([Extent::new(0..BLOCK_SIZE, Some(0))], 0).unwrap();

        let (tx, rx) = std::sync::mpsc::channel();
        read_blob_metadata(service.as_ref(), &metadata_extents, 1200, 1200, move |res| {
            let _ = tx.send(res);
        });

        service.wait_and_trigger_sync();

        assert_eq!(rx.recv().expect("recv failed").err(), Some(zx::Status::IO_DATA_INTEGRITY));
    }

    #[fuchsia::test]
    fn test_read_blob_metadata_io_error_reports_status() {
        let service = DelayedBlockService::new(vec![0u8; BLOCK_SIZE as usize]);
        service.fail_at_offset(0);
        let metadata_extents =
            Extents::try_new([Extent::new(0..BLOCK_SIZE, Some(0))], 0).expect("try_new failed");

        let (tx, rx) = std::sync::mpsc::channel();
        read_blob_metadata(service.as_ref(), &metadata_extents, 1200, 1200, move |res| {
            let _ = tx.send(res);
        });

        service.wait_and_trigger_sync();

        assert_eq!(rx.recv().expect("recv failed").err(), Some(zx::Status::IO));

        // An explicit wrapped `zx::Status` must be preserved rather than mapped to `IO`.
        service.fail_at_offset_with_status(0, zx::Status::NO_SPACE);
        let (tx, rx) = std::sync::mpsc::channel();
        read_blob_metadata(service.as_ref(), &metadata_extents, 1200, 1200, move |res| {
            let _ = tx.send(res);
        });
        service.wait_and_trigger_sync();
        assert_eq!(rx.recv().expect("recv failed").err(), Some(zx::Status::NO_SPACE));

        // `CANCELED` must be reported to the callback without logging an error.
        service.fail_at_offset_with_status(0, zx::Status::CANCELED);
        let (tx, rx) = std::sync::mpsc::channel();
        read_blob_metadata(service.as_ref(), &metadata_extents, 1200, 1200, move |res| {
            let _ = tx.send(res);
        });
        service.wait_and_trigger_sync();
        assert_eq!(rx.recv().expect("recv failed").err(), Some(zx::Status::CANCELED));
    }

    #[fuchsia::test]
    fn test_process_mapping_command_error_marks_blob_failed() {
        let metadata = BlobMetadata {
            merkle_leaves: MerkleLeaves::new(),
            format: BlobFormat::ChunkedZstd {
                chunk_size: 32768,
                compressed_offsets: vec![1000, 500],
            },
        };
        let encoded_metadata = serialize_metadata(&metadata);
        let mut device_data = vec![0u8; (2 * BLOCK_SIZE) as usize];
        device_data[BLOCK_SIZE as usize..BLOCK_SIZE as usize + encoded_metadata.len()]
            .copy_from_slice(&encoded_metadata);

        let service = DelayedBlockService::new(device_data);
        let files = Arc::new(Files::new(
            service.clone(),
            TestDeliveryHandler(|_k, _r| TestVecBuffer::new(4096).0),
            zx::Port::create(),
        ));

        let data_extents = Extents::try_new([Extent::new(0..BLOCK_SIZE, Some(0))], 0).unwrap();
        let meta_extents =
            Extents::try_new([Extent::new(0..BLOCK_SIZE, Some(BLOCK_SIZE))], 0).unwrap();

        let vmo = zx::Vmo::create(65536).unwrap();
        let mut sender = vmo_fifo::SyncSender::<crate::RawMappingCommand>::new(
            vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
            vmo_fifo::Alignment::SIZE_1KIB,
            16,
        )
        .unwrap();
        MappingPayload::Blob {
            stored_size: 4096,
            uncompressed_size: 65536,
            data_extents: data_extents.as_ref(),
            metadata_extents: meta_extents.as_ref(),
        }
        .send_sync(&mut sender, 99)
        .unwrap();
        let receiver =
            Arc::new(vmo_fifo::Receiver::<crate::RawMappingCommand>::new(vmo, 16).unwrap());

        let msg = receiver.claim().unwrap();
        process_mapping_command(msg, &receiver, &files).unwrap();

        // File is initially in Loading state.
        assert!(files.is_loading(99));

        // Complete metadata read (which will fail due to corrupt CompressionInfo).
        service.wait_and_trigger_sync();

        // Files map should record the failed status rather than staying in Loading.
        assert!(!files.is_loading(99));
        assert_eq!(files.failed_status(99), Some(zx::Status::IO_DATA_INTEGRITY));
    }

    #[fuchsia::test]
    fn test_process_mapping_command_registers_blob_merkle_leaves() {
        let leaf1 = [1u8; 32];
        let leaf2 = [2u8; 32];

        // Prepare serialized BlobMetadata with Merkle leaves on a mock block device.
        let metadata =
            BlobMetadata { merkle_leaves: vec![leaf1, leaf2], format: BlobFormat::Uncompressed };
        let encoded_metadata = serialize_metadata(&metadata);
        let mut device_data = vec![0u8; (2 * BLOCK_SIZE) as usize];
        device_data[BLOCK_SIZE as usize..BLOCK_SIZE as usize + encoded_metadata.len()]
            .copy_from_slice(&encoded_metadata);

        // Use DelayedBlockService to hold back the block read completion for the blob's metadata.
        let service = DelayedBlockService::new(device_data);
        let registered = Arc::new(std::sync::Mutex::new(None));
        let registered_clone = registered.clone();
        struct TestRegistration {
            key: u64,
            max_leaf_bytes: usize,
            registered: Arc<std::sync::Mutex<Option<(u64, usize, Vec<[u8; 32]>, usize)>>>,
        }
        impl BlobRegistration for TestRegistration {
            fn commit(self, leaves: &[[u8; 32]], read_alignment: usize) -> Result<(), Error> {
                *self.registered.lock().unwrap() =
                    Some((self.key, self.max_leaf_bytes, leaves.to_vec(), read_alignment));
                Ok(())
            }
        }
        struct TestRegisterHandler(
            Arc<std::sync::Mutex<Option<(u64, usize, Vec<[u8; 32]>, usize)>>>,
        );
        impl DeliveryHandler for TestRegisterHandler {
            type Request = TestVecBuffer;
            type BlobRegistration = TestRegistration;
            fn get_page_request(self: &Arc<Self>, _key: u64, _range: Range<u64>) -> Self::Request {
                TestVecBuffer::new(4096).0
            }
            fn prepare_register_blob(
                &self,
                key: u64,
                max_leaf_bytes: usize,
            ) -> Result<Self::BlobRegistration, Error> {
                Ok(TestRegistration { key, max_leaf_bytes, registered: self.0.clone() })
            }
        }
        let files = Arc::new(Files::new(
            service.clone(),
            TestRegisterHandler(registered_clone),
            zx::Port::create(),
        ));

        // Encode extent descriptors for data (block 0) and metadata (block 1).
        let data_extents = Extents::try_new([Extent::new(0..BLOCK_SIZE, Some(0))], 0).unwrap();
        let meta_extents =
            Extents::try_new([Extent::new(0..BLOCK_SIZE, Some(BLOCK_SIZE))], 0).unwrap();

        // Inject the Mappings command and extent payload into the VMO FIFO.
        let vmo = zx::Vmo::create(65536).unwrap();
        let mut sender = vmo_fifo::SyncSender::<crate::RawMappingCommand>::new(
            vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
            vmo_fifo::Alignment::SIZE_1KIB,
            16,
        )
        .unwrap();
        MappingPayload::Blob {
            stored_size: 16384,
            uncompressed_size: 16384,
            data_extents: data_extents.as_ref(),
            metadata_extents: meta_extents.as_ref(),
        }
        .send_sync(&mut sender, 42)
        .unwrap();
        let receiver =
            Arc::new(vmo_fifo::Receiver::<crate::RawMappingCommand>::new(vmo, 16).unwrap());

        // Process the mapping command.
        let msg = receiver.claim().unwrap();
        process_mapping_command(msg, &receiver, &files).unwrap();

        // While the block read for metadata is pending completion, the file is in the "loading"
        // state and leaves are not yet registered.
        assert!(files.is_loading(42));
        assert!(registered.lock().unwrap().is_none());

        // Trigger completion of the pending block read.
        service.wait_and_trigger_sync();

        // Once the block read completes and metadata is decoded, verify that:
        // - The file transitioned out of "loading" and is committed into `Files`.
        // - The `BlobRegistration::commit` callback was invoked with the expected key, reserved
        //   max_leaf_bytes, Merkle leaves, and read_alignment.
        assert!(!files.is_loading(42));
        assert!(files.get_file(42).is_some());
        let (reg_key, reg_max_leaf_bytes, reg_leaves, reg_read_alignment) =
            registered.lock().unwrap().take().expect("registered callback called");
        assert_eq!(reg_key, 42);
        assert_eq!(reg_max_leaf_bytes, expected_merkle_leaf_bytes(16384) as usize);
        assert_eq!(reg_leaves, vec![leaf1, leaf2]);
        assert_eq!(reg_read_alignment, DEFAULT_VERIFICATION_ALIGNMENT as usize);
    }

    #[fuchsia::test]
    fn test_loading_page_request_buffer_dropped_on_failure() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use storage_ptr_slice::MutPtrByteSlice;

        struct DroppingBuffer {
            data: Vec<u8>,
            range: Range<u64>,
            dropped: Arc<AtomicBool>,
        }
        impl Drop for DroppingBuffer {
            fn drop(&mut self) {
                self.dropped.store(true, Ordering::Relaxed);
            }
        }
        impl DataBuffer for DroppingBuffer {
            fn range(&self) -> Range<u64> {
                self.range.clone()
            }
            fn mut_ptr_slice(&mut self) -> MutPtrByteSlice<'_> {
                MutPtrByteSlice::from(&mut self.data[..])
            }
            fn commit(&mut self, _size: usize) -> Result<(), ChunkedArchiveError> {
                Ok(())
            }
        }
        impl PageRequest for DroppingBuffer {
            fn prepare(
                &mut self,
                _range: Range<u64>,
                _delivery_alignment: DeliveryAlignment,
            ) -> Result<(), ChunkedArchiveError> {
                Ok(())
            }
            fn split_at(&mut self, _mid: u64) -> Self {
                unreachable!()
            }
        }

        let metadata = BlobMetadata {
            merkle_leaves: MerkleLeaves::new(),
            format: BlobFormat::ChunkedZstd {
                chunk_size: 32768,
                compressed_offsets: vec![1000, 500],
            },
        };
        let encoded_metadata = serialize_metadata(&metadata);
        let mut device_data = vec![0u8; (2 * BLOCK_SIZE) as usize];
        device_data[BLOCK_SIZE as usize..BLOCK_SIZE as usize + encoded_metadata.len()]
            .copy_from_slice(&encoded_metadata);

        let service = DelayedBlockService::new(device_data);
        let dropped = Arc::new(AtomicBool::new(false));
        let dropped_clone = dropped.clone();
        let files = Arc::new(Files::new(
            service.clone(),
            TestDeliveryHandler(move |_k, r| DroppingBuffer {
                data: vec![0u8; 4096],
                range: r,
                dropped: dropped_clone.clone(),
            }),
            zx::Port::create(),
        ));

        let data_extents = Extents::try_new([Extent::new(0..BLOCK_SIZE, Some(0))], 0).unwrap();
        let meta_extents =
            Extents::try_new([Extent::new(0..BLOCK_SIZE, Some(BLOCK_SIZE))], 0).unwrap();

        let vmo = zx::Vmo::create(65536).unwrap();
        let mut sender = vmo_fifo::SyncSender::<crate::RawMappingCommand>::new(
            vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
            vmo_fifo::Alignment::SIZE_1KIB,
            16,
        )
        .unwrap();
        MappingPayload::Blob {
            stored_size: 4096,
            uncompressed_size: 65536,
            data_extents: data_extents.as_ref(),
            metadata_extents: meta_extents.as_ref(),
        }
        .send_sync(&mut sender, 99)
        .unwrap();
        let receiver =
            Arc::new(vmo_fifo::Receiver::<crate::RawMappingCommand>::new(vmo, 16).unwrap());

        let msg = receiver.claim().unwrap();
        process_mapping_command(msg, &receiver, &files).unwrap();

        assert!(files.is_loading(99));

        // Pager request arrives while loading. Buffer should be created and held.
        files.handle_page_request(99, 0..4096);
        assert!(!dropped.load(Ordering::Relaxed));

        // Complete metadata read (which will fail due to corrupt CompressionInfo).
        service.wait_and_trigger_sync();

        // Failing metadata load transitions `key` to `Failed` and drains the queued buffer.
        assert!(dropped.load(Ordering::Relaxed));
        assert!(!files.is_loading(99));
    }

    #[fuchsia::test]
    async fn test_pager_concurrent_request_during_metadata_read() {
        use vmo_fifo::{Alignment, SyncSender};
        use zx::{Pager, PagerOptions, Port, Rights, Vmo, VmoOptions};

        let metadata =
            BlobMetadata { merkle_leaves: MerkleLeaves::new(), format: BlobFormat::Uncompressed };
        let encoded_metadata = serialize_metadata(&metadata);
        let mut device_data = vec![0u8; (2 * BLOCK_SIZE) as usize];
        // Metadata stored at physical block 1
        device_data[BLOCK_SIZE as usize..BLOCK_SIZE as usize + encoded_metadata.len()]
            .copy_from_slice(&encoded_metadata);
        // Data stored at physical block 0
        device_data[..4].copy_from_slice(&[10, 20, 30, 40]);

        let service = DelayedBlockService::new(device_data);
        let port = Port::create();

        let (page_request, rx) = TestVecBuffer::new(BLOCK_SIZE as usize);
        let page_request_holder = Arc::new(Mutex::new(Some(page_request)));
        let page_request_clone = page_request_holder.clone();

        let files = Arc::new(Files::new(
            service.clone(),
            TestDeliveryHandler(move |_key, _range| page_request_clone.lock().take().unwrap()),
            port.duplicate_handle(Rights::SAME_RIGHTS).unwrap(),
        ));

        let _pager_thread = files.spawn_pager_thread("pager");

        let pager = Pager::create(PagerOptions::empty()).unwrap();
        let vmo_blob = pager.create_vmo(VmoOptions::empty(), &port, 42, BLOCK_SIZE).unwrap();
        let vmo_blob_clone = vmo_blob.duplicate_handle(Rights::SAME_RIGHTS).unwrap();

        // Encode mapping command with 1 data extent and 1 metadata extent
        let data_extents = Extents::try_new([Extent::new(0..BLOCK_SIZE, Some(0))], 0).unwrap();
        let meta_extents =
            Extents::try_new([Extent::new(0..BLOCK_SIZE, Some(BLOCK_SIZE))], 0).unwrap();

        let vmo = Vmo::create(65536).unwrap();
        let mut sender = SyncSender::<crate::RawMappingCommand>::new(
            vmo.duplicate_handle(Rights::SAME_RIGHTS).unwrap(),
            Alignment::SIZE_1KIB,
            16,
        )
        .unwrap();
        MappingPayload::Blob {
            stored_size: BLOCK_SIZE,
            uncompressed_size: BLOCK_SIZE,
            data_extents: data_extents.as_ref(),
            metadata_extents: meta_extents.as_ref(),
        }
        .send_sync(&mut sender, 42)
        .unwrap();
        let receiver =
            Arc::new(vmo_fifo::Receiver::<crate::RawMappingCommand>::new(vmo, 16).unwrap());

        std::thread::scope(|s| {
            let msg = receiver.claim().unwrap();
            let receiver_for_process = receiver.clone();
            let files_for_process = files.clone();
            s.spawn(move || {
                process_mapping_command(msg, &receiver_for_process, &files_for_process).unwrap();
            });

            // Wait until metadata block read has been submitted to service
            // (file is in Loading state).
            while service.pending.lock().is_empty() {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }

            // Trigger page fault from a detached background thread while file is loading metadata.
            std::thread::spawn(move || {
                let mut b = [0u8; 1];
                let _ = vmo_blob_clone.read(&mut b, 0);
            });

            // Wait until the page request arrives and is queued in the loading entry before
            // completing the metadata read.
            while !files.has_queued_page_requests(42) {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }

            // Complete metadata block read; this will insert the file and immediately
            // drain queued page requests.
            service.wait_and_trigger_sync();
        });

        // Complete data block read requested by pager thread when draining queued request.
        service.wait_and_trigger_sync();

        // Check if page request made during metadata read was serviced!
        assert!(
            !rx.wait_for_commits(1).is_empty(),
            "Page request made during metadata read was dropped!"
        );
    }

    #[fuchsia::test]
    async fn test_pager_request_arrives_before_mapping_command() {
        use vmo_fifo::{Alignment, SyncSender};
        use zx::{Pager, PagerOptions, Port, Rights, Vmo, VmoOptions};

        let metadata =
            BlobMetadata { merkle_leaves: MerkleLeaves::new(), format: BlobFormat::Uncompressed };
        let encoded_metadata = serialize_metadata(&metadata);
        let mut device_data = vec![0u8; (2 * BLOCK_SIZE) as usize];
        // Metadata stored at physical block 1
        device_data[BLOCK_SIZE as usize..BLOCK_SIZE as usize + encoded_metadata.len()]
            .copy_from_slice(&encoded_metadata);
        // Data stored at physical block 0
        device_data[..4].copy_from_slice(&[10, 20, 30, 40]);

        let service = DelayedBlockService::new(device_data);
        let port = Port::create();

        let (page_request, rx) = TestVecBuffer::new(BLOCK_SIZE as usize);
        let page_request_holder = Arc::new(Mutex::new(Some(page_request)));
        let page_request_clone = page_request_holder.clone();

        let files = Arc::new(Files::new(
            service.clone(),
            TestDeliveryHandler(move |_key, _range| page_request_clone.lock().take().unwrap()),
            port.duplicate_handle(Rights::SAME_RIGHTS).unwrap(),
        ));

        let _pager_thread = files.spawn_pager_thread("pager");

        let pager = Pager::create(PagerOptions::empty()).unwrap();
        let vmo_blob = pager.create_vmo(VmoOptions::empty(), &port, 42, BLOCK_SIZE).unwrap();
        let vmo_blob_clone = vmo_blob.duplicate_handle(Rights::SAME_RIGHTS).unwrap();

        // Encode mapping command with 1 data extent and 1 metadata extent
        let data_extents = Extents::try_new([Extent::new(0..BLOCK_SIZE, Some(0))], 0).unwrap();
        let meta_extents =
            Extents::try_new([Extent::new(0..BLOCK_SIZE, Some(BLOCK_SIZE))], 0).unwrap();

        let vmo = Vmo::create(65536).unwrap();
        let mut sender = SyncSender::<crate::RawMappingCommand>::new(
            vmo.duplicate_handle(Rights::SAME_RIGHTS).unwrap(),
            Alignment::SIZE_1KIB,
            16,
        )
        .unwrap();
        MappingPayload::Blob {
            stored_size: BLOCK_SIZE,
            uncompressed_size: BLOCK_SIZE,
            data_extents: data_extents.as_ref(),
            metadata_extents: meta_extents.as_ref(),
        }
        .send_sync(&mut sender, 42)
        .unwrap();
        let receiver =
            Arc::new(vmo_fifo::Receiver::<crate::RawMappingCommand>::new(vmo, 16).unwrap());

        // Trigger page fault from a background thread BEFORE the mapping command is processed.
        std::thread::spawn(move || {
            let mut b = [0u8; 1];
            let _ = vmo_blob_clone.read(&mut b, 0);
        });

        // Wait until the page request arrives and is queued as pending mapping in `files`.
        while !files.has_queued_page_requests(42) {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        std::thread::scope(|s| {
            let msg = receiver.claim().unwrap();
            let receiver_for_process = receiver.clone();
            let files_for_process = files.clone();
            s.spawn(move || {
                process_mapping_command(msg, &receiver_for_process, &files_for_process).unwrap();
            });

            // Trigger metadata read completion.
            service.wait_and_trigger_sync();
        });

        // Complete data block read requested by pager thread when draining queued request.
        service.wait_and_trigger_sync();

        // Check if page request made before mapping command was serviced!
        assert!(
            !rx.wait_for_commits(1).is_empty(),
            "Page request made before mapping command was dropped!"
        );
    }

    #[fuchsia::test]
    fn test_process_mapping_command_close_blob() {
        let service = Arc::new(FakeBlockService::new(vec![0u8; 8192]));
        let files = Arc::new(Files::new(
            service,
            TestDeliveryHandler(|_k, _r| TestVecBuffer::new(4096).0),
            zx::Port::create(),
        ));

        let vmo = zx::Vmo::create(65536).unwrap();
        let mut sender = vmo_fifo::SyncSender::<crate::RawMappingCommand>::new(
            vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
            vmo_fifo::Alignment::SIZE_1KIB,
            16,
        )
        .unwrap();

        // 1. Send Blob payload with 0 metadata extents (uncompressed file, loads immediately).
        let data_extents = Extents::try_new([Extent::new(0..BLOCK_SIZE, Some(0))], 0).unwrap();
        MappingPayload::Blob {
            stored_size: 4096,
            uncompressed_size: 4096,
            data_extents: data_extents.as_ref(),
            metadata_extents: ExtentsRef::EMPTY,
        }
        .send_sync(&mut sender, 123)
        .unwrap();

        let receiver =
            Arc::new(vmo_fifo::Receiver::<crate::RawMappingCommand>::new(vmo, 16).unwrap());
        let msg = receiver.claim().unwrap();
        process_mapping_command(msg, &receiver, &files).unwrap();

        assert!(files.is_loaded(123));

        // 2. Send CloseBlob command.
        sender.push(RawMappingCommand::close(123)).unwrap();

        let msg = receiver.claim().unwrap();
        process_mapping_command(msg, &receiver, &files).unwrap();

        assert!(!files.is_loaded(123));
    }

    #[test]
    fn test_read_ahead_size_for_chunk_size() {
        assert_eq!(read_ahead_size_for_chunk_size(32 * 1024, 32 * 1024), 32 * 1024);
        assert_eq!(read_ahead_size_for_chunk_size(48 * 1024, 32 * 1024), 48 * 1024);
        assert_eq!(read_ahead_size_for_chunk_size(64 * 1024, 32 * 1024), 64 * 1024);

        assert_eq!(read_ahead_size_for_chunk_size(32 * 1024, 64 * 1024), 64 * 1024);
        assert_eq!(read_ahead_size_for_chunk_size(48 * 1024, 64 * 1024), 48 * 1024);
        assert_eq!(read_ahead_size_for_chunk_size(64 * 1024, 64 * 1024), 64 * 1024);
        assert_eq!(read_ahead_size_for_chunk_size(96 * 1024, 64 * 1024), 96 * 1024);

        assert_eq!(read_ahead_size_for_chunk_size(32 * 1024, 128 * 1024), 128 * 1024);
        assert_eq!(read_ahead_size_for_chunk_size(48 * 1024, 128 * 1024), 96 * 1024);
        assert_eq!(read_ahead_size_for_chunk_size(64 * 1024, 128 * 1024), 128 * 1024);
        assert_eq!(read_ahead_size_for_chunk_size(96 * 1024, 128 * 1024), 96 * 1024);
    }

    #[test]
    fn test_deserialize_blob_metadata() {
        let metadata =
            BlobMetadata { merkle_leaves: MerkleLeaves::new(), format: BlobFormat::Uncompressed };

        // Valid metadata with latest version (v66).
        let bytes = serialize_metadata(&metadata);
        let deserialized = deserialize_blob_metadata(&bytes).expect("decode v66 failed");
        assert_eq!(deserialized, metadata);

        // Buffer too short (< 4 bytes).
        assert!(deserialize_blob_metadata(&[1, 2, 3]).is_err());

        // Unsupported version (< 53).
        let with_version = |bytes: &[u8], version: u32| {
            let mut bytes = bytes.to_vec();
            (&mut bytes[..4]).write_u32::<LittleEndian>(version).expect("write version failed");
            bytes
        };
        assert!(deserialize_blob_metadata(&with_version(&bytes, 52)).is_err());

        let serialize_v64 = |v64: &BlobMetadataV64, version: u32| {
            let mut out = Vec::new();
            out.write_u32::<LittleEndian>(version).expect("write version failed");
            bincode::DefaultOptions::new()
                .allow_trailing_bytes()
                .serialize_into(&mut out, v64)
                .expect("serialize v64 failed");
            out
        };

        // Versions before 64 decode legacy `BlobMetadataV53` and reject raw chunks; v64 and v65
        // decode `BlobMetadataV64` (including raw chunks) and migrate to v66.
        let make_old_v64 = || BlobMetadataV64 {
            merkle_leaves: MerkleLeaves::new(),
            format: BlobFormatV64::ChunkedLz4 {
                uncompressed_size: 65536,
                chunk_size: 32768,
                compressed_offsets: vec![0, 100],
            },
        };
        assert_eq!(
            deserialize_blob_metadata(&serialize_v64(&make_old_v64(), 63))
                .expect("decode v63 failed"),
            BlobMetadata::from(make_old_v64())
        );
        assert_eq!(
            deserialize_blob_metadata(&serialize_v64(&make_old_v64(), 64))
                .expect("decode v64 failed"),
            BlobMetadata::from(make_old_v64())
        );
        assert_eq!(
            deserialize_blob_metadata(&serialize_v64(&make_old_v64(), 65))
                .expect("decode v65 failed"),
            BlobMetadata::from(make_old_v64())
        );

        let make_raw_v64 = || BlobMetadataV64 {
            merkle_leaves: MerkleLeaves::new(),
            format: BlobFormatV64::ChunkedLz4WithRawChunks {
                uncompressed_size: 65536,
                chunk_size: 32768,
                compressed_offsets: vec![0, 100],
            },
        };
        assert!(deserialize_blob_metadata(&serialize_v64(&make_raw_v64(), 63)).is_err());
        assert_eq!(
            deserialize_blob_metadata(&serialize_v64(&make_raw_v64(), 64))
                .expect("decode v64 raw failed"),
            BlobMetadata::from(make_raw_v64())
        );
        assert_eq!(
            deserialize_blob_metadata(&serialize_v64(&make_raw_v64(), 65))
                .expect("decode v65 raw failed"),
            BlobMetadata::from(make_raw_v64())
        );

        // Latest v66 (including minor versions) decodes directly without `uncompressed_size`.
        let raw_v66 = BlobMetadata {
            merkle_leaves: MerkleLeaves::new(),
            format: BlobFormat::ChunkedLz4WithRawChunks {
                chunk_size: 32768,
                compressed_offsets: vec![0, 100],
            },
        };
        let raw_bytes = serialize_metadata(&raw_v66);
        assert_eq!(deserialize_blob_metadata(&raw_bytes).expect("decode v66 raw failed"), raw_v66);
        assert_eq!(
            deserialize_blob_metadata(&with_version(&raw_bytes, BLOB_METADATA_VERSION | (1 << 24)))
                .expect("decode v66.1 raw failed"),
            raw_v66
        );
    }

    #[fuchsia::test]
    async fn test_wait_for_file_before_and_after_insert() {
        let service = Arc::new(FakeBlockService::new(vec![]));
        let files = Arc::new(Files::new_without_pager(service));

        let extents = Extents::try_new([Extent::new(0..BLOCK_SIZE, Some(0))], 0).unwrap();
        let file = Arc::new(File::new(extents, BLOCK_SIZE, Transform::None));

        // Wait before insert.
        let files_clone = files.clone();
        let file_clone = file.clone();
        let wait_task =
            fasync::Task::spawn(async move { files_clone.wait_for_file(42).await.unwrap() });

        // Insert the file.
        files.insert(42, file_clone);
        let loaded_file = wait_task.await;
        assert_eq!(loaded_file.uncompressed_size(), BLOCK_SIZE);

        // Wait after insert.
        let loaded_file2 = files.wait_for_file(42).await.unwrap();
        assert_eq!(loaded_file2.uncompressed_size(), BLOCK_SIZE);
    }

    #[test]
    fn test_read_range_encrypted() {
        let block_count = 8;
        let mut expected_data = vec![0u8; (block_count as u64 * BLOCK_SIZE) as usize];
        for (i, byte) in expected_data.iter_mut().enumerate() {
            *byte = (i % 255) as u8;
        }

        let key = test_key(0x42);
        let cipher: Arc<dyn Cipher> = Arc::new(FxfsCipher::new(&key));

        let mut encrypted_data = expected_data.clone();
        cipher.encrypt(0, 0, 0, 0, MutPtrByteSlice::from(&mut encrypted_data[..])).unwrap();
        let service = FakeBlockService::new(encrypted_data);

        let extents = Extents::try_new([Extent::new(0..(8 * BLOCK_SIZE), Some(0))], 0).unwrap();
        let file = Arc::new(File::new(extents, 8 * BLOCK_SIZE, cipher.into()));

        let (page_request, rx) = TestVecBuffer::new_with_range(0..(8 * BLOCK_SIZE));
        file.read_range(&service, page_request);

        assert_eq!(rx.commits(), vec![(0, (8 * BLOCK_SIZE) as usize)]);
        assert_eq!(rx.output(), expected_data);
    }

    #[test]
    fn test_read_range_encrypted_with_offset() {
        let total_blocks = 64; // 256 KiB
        let mut expected_data = vec![0u8; (total_blocks * BLOCK_SIZE) as usize];
        for (i, byte) in expected_data.iter_mut().enumerate() {
            *byte = ((i * 17) % 255) as u8;
        }

        let key = test_key(0x5a);
        let cipher: Arc<dyn Cipher> = Arc::new(FxfsCipher::new(&key));

        let mut encrypted_data = expected_data.clone();
        cipher.encrypt(0, 0, 0, 0, MutPtrByteSlice::from(&mut encrypted_data[..])).unwrap();
        let service = FakeBlockService::new(encrypted_data);

        let extents =
            Extents::try_new([Extent::new(0..(total_blocks * BLOCK_SIZE), Some(0))], 0).unwrap();
        let file = Arc::new(File::new(extents, total_blocks * BLOCK_SIZE, cipher.into()));

        // Request 1 block at offset 132 KiB (135168..139264).
        // Readahead window expands to 128 KiB..256 KiB (131072..262144), ensuring that
        // current_offset starts at a non-zero offset (128 KiB) with correct sector tweak.
        let (page_request, rx) = TestVecBuffer::new_with_range(135168..139264);
        file.read_range(&service, page_request);

        assert_eq!(rx.commits(), vec![(TARGET_READ_AHEAD_SIZE, TARGET_READ_AHEAD_SIZE as usize)]);
        assert_eq!(
            &rx.output()[..TARGET_READ_AHEAD_SIZE as usize],
            &expected_data[TARGET_READ_AHEAD_SIZE as usize..2 * TARGET_READ_AHEAD_SIZE as usize]
        );
    }

    #[test]
    fn test_read_range_encrypted_multi_chunk() {
        let block_count = 4;
        let mut expected_data = vec![0u8; (block_count as u64 * BLOCK_SIZE) as usize];
        for (i, byte) in expected_data.iter_mut().enumerate() {
            *byte = ((i * 31) % 255) as u8;
        }

        let key = test_key(0x7f);
        let cipher: Arc<dyn Cipher> = Arc::new(FxfsCipher::new(&key));

        let mut encrypted_data = expected_data.clone();
        cipher.encrypt(0, 0, 0, 0, MutPtrByteSlice::from(&mut encrypted_data[..])).unwrap();
        // Capping to BLOCK_SIZE forces read_aligned_range to issue separate buffer reads for each chunk.
        let service = FakeBlockService::new_with_cap(encrypted_data, Some(BLOCK_SIZE as usize));

        let extents =
            Extents::try_new([Extent::new(0..(block_count * BLOCK_SIZE), Some(0))], 0).unwrap();
        let file = Arc::new(File::new(extents, block_count * BLOCK_SIZE, cipher.into()));

        let (page_request, rx) = TestVecBuffer::new_with_range(0..(block_count * BLOCK_SIZE));
        file.read_range(&service, page_request);

        assert_eq!(rx.commits().len(), 4);
        assert_eq!(rx.output(), expected_data);
    }

    #[test]
    fn test_read_range_decryption_error() {
        #[derive(Debug)]
        struct FailingCipher(FxfsCipher);
        impl Cipher for FailingCipher {
            fn encrypt(
                &self,
                ino: u64,
                attr: u64,
                dev: u64,
                file: u64,
                buf: MutPtrByteSlice<'_>,
            ) -> Result<(), Error> {
                self.0.encrypt(ino, attr, dev, file, buf)
            }
            fn decrypt(
                &self,
                _ino: u64,
                _attribute_id: u64,
                _device_offset: u64,
                _file_offset: u64,
                _buffer: MutPtrByteSlice<'_>,
            ) -> Result<(), Error> {
                bail!("decrypt failed")
            }
            fn encrypt_filename(&self, ino: u64, name: &mut Vec<u8>) -> Result<(), Error> {
                self.0.encrypt_filename(ino, name)
            }
            fn decrypt_filename(&self, ino: u64, name: &mut Vec<u8>) -> Result<(), Error> {
                self.0.decrypt_filename(ino, name)
            }
            fn hash_code(&self, name: &[u8], filename: &[u8]) -> Option<u32> {
                self.0.hash_code(name, filename)
            }
            fn hash_code_casefold(&self, filename: &[u8]) -> u32 {
                self.0.hash_code_casefold(filename)
            }
            fn supports_inline_encryption(&self) -> bool {
                self.0.supports_inline_encryption()
            }
            fn crypt_ctx(&self, ino: u64, attr: u64, offset: u64) -> Option<(u64, u8)> {
                self.0.crypt_ctx(ino, attr, offset)
            }
        }

        let key = test_key(0x42);
        let failing_cipher: Arc<dyn Cipher> = Arc::new(FailingCipher(FxfsCipher::new(&key)));
        let service = FakeBlockService::new(vec![0u8; 8192]);
        let extents = Extents::try_new([Extent::new(0..8192, Some(0))], 0).unwrap();
        let file = Arc::new(File::new(extents, 8192, failing_cipher.into()));

        let (page_request, rx) = TestVecBuffer::new_with_range(0..8192);
        file.read_range(&service, page_request);
        assert_eq!(rx.commits().len(), 0);
    }

    #[fuchsia::test]
    fn test_process_mapping_command_unencrypted_no_metadata() {
        let block_count = 2;
        let mut expected_data = vec![0u8; (block_count as u64 * BLOCK_SIZE) as usize];
        for (i, byte) in expected_data.iter_mut().enumerate() {
            *byte = (i % 251) as u8;
        }
        let service = Arc::new(FakeBlockService::new(expected_data.clone()));
        let files = Arc::new(Files::new(
            service.clone(),
            TestDeliveryHandler(|_k, r| TestVecBuffer::new_with_range(r).0),
            zx::Port::create(),
        ));

        let data_extents =
            Extents::try_new([Extent::new(0..(block_count as u64 * BLOCK_SIZE), Some(0))], 0)
                .unwrap();

        let vmo = zx::Vmo::create(65536).unwrap();
        let mut sender = vmo_fifo::SyncSender::<crate::RawMappingCommand>::new(
            vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
            vmo_fifo::Alignment::SIZE_1KIB,
            16,
        )
        .unwrap();
        MappingPayload::Blob {
            stored_size: block_count as u64 * BLOCK_SIZE,
            uncompressed_size: block_count as u64 * BLOCK_SIZE,
            data_extents: data_extents.as_ref(),
            metadata_extents: ExtentsRef::EMPTY,
        }
        .send_sync(&mut sender, 100)
        .unwrap();
        let receiver =
            Arc::new(vmo_fifo::Receiver::<crate::RawMappingCommand>::new(vmo, 16).unwrap());

        let msg = receiver.claim().unwrap();
        process_mapping_command(msg, &receiver, &files).unwrap();

        let file = files.get_file(100).expect("File should be loaded immediately");
        let (page_request, rx) =
            TestVecBuffer::new_with_range(0..(block_count as u64 * BLOCK_SIZE));
        file.read_range(service.as_ref(), page_request);
        assert_eq!(rx.output(), expected_data);
    }

    #[fuchsia::test]
    fn test_process_mapping_command_encrypted() {
        struct NoRegisterBlobHandler;
        impl DeliveryHandler for NoRegisterBlobHandler {
            type Request = TestVecBuffer;
            type BlobRegistration = ();
            fn get_page_request(self: &Arc<Self>, _key: u64, range: Range<u64>) -> Self::Request {
                TestVecBuffer::new_with_range(range).0
            }
            fn prepare_register_blob(
                &self,
                _key: u64,
                _max_leaf_bytes: usize,
            ) -> Result<Self::BlobRegistration, Error> {
                panic!("prepare_register_blob should not be called for encrypted files");
            }
        }

        let block_count = 2;
        let mut plaintext = vec![0u8; (block_count as u64 * BLOCK_SIZE) as usize];
        for (i, byte) in plaintext.iter_mut().enumerate() {
            *byte = (i % 251) as u8;
        }

        let raw_key = test_raw_key(0x5a);
        let key = UnwrappedKey::new(raw_key.to_vec());
        let cipher = FxfsCipher::new(&key);

        let mut ciphertext = plaintext.clone();
        cipher.encrypt(0, 0, 0, 0, MutPtrByteSlice::from(&mut ciphertext[..])).unwrap();

        let service = Arc::new(FakeBlockService::new(ciphertext));
        let files =
            Arc::new(Files::new(service.clone(), NoRegisterBlobHandler, zx::Port::create()));

        let data_extents =
            Extents::try_new([Extent::new(0..(block_count as u64 * BLOCK_SIZE), Some(0))], 0)
                .unwrap();

        let vmo = zx::Vmo::create(65536).unwrap();
        let mut sender = vmo_fifo::SyncSender::<crate::RawMappingCommand>::new(
            vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
            vmo_fifo::Alignment::SIZE_1KIB,
            16,
        )
        .unwrap();
        MappingPayload::Encrypted {
            stored_size: block_count as u64 * BLOCK_SIZE,
            data_extents: data_extents.as_ref(),
            raw_key: RawEncryptionKey::new(raw_key),
        }
        .send_sync(&mut sender, 101)
        .unwrap();

        // Identical 32-byte XTS halves must be rejected by key validation.
        MappingPayload::Encrypted {
            stored_size: block_count as u64 * BLOCK_SIZE,
            data_extents: data_extents.as_ref(),
            raw_key: RawEncryptionKey::new([0x11; ENCRYPTION_KEY_SIZE]),
        }
        .send_sync(&mut sender, 102)
        .unwrap();

        let receiver = Arc::new(
            vmo_fifo::Receiver::<crate::RawMappingCommand>::new(
                vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
                16,
            )
            .unwrap(),
        );

        let msg = receiver.claim().unwrap();
        let payload_vmo_offset = (msg.payload_region_offset() + msg.offset as usize) as u64;
        let payload_len = msg.length as usize;
        let mut before_scrub = vec![0u8; payload_len];
        vmo.read(&mut before_scrub, payload_vmo_offset).unwrap();
        assert!(before_scrub.windows(ENCRYPTION_KEY_SIZE).any(|w| w == raw_key));
        process_mapping_command(msg, &receiver, &files).unwrap();

        let mut scrubbed = vec![0xFFu8; payload_len];
        vmo.read(&mut scrubbed, payload_vmo_offset).unwrap();
        assert!(scrubbed[1..1 + ENCRYPTION_KEY_SIZE].iter().all(|&b| b == 0));
        assert!(!scrubbed.windows(ENCRYPTION_KEY_SIZE).any(|w| w == raw_key));

        let invalid_msg = receiver.claim().unwrap();
        assert!(process_mapping_command(invalid_msg, &receiver, &files).is_err());

        let file = files.get_file(101).expect("File should be loaded immediately");
        assert!(matches!(file.transform(), Transform::Encrypted(_)));

        let (page_request, rx) =
            TestVecBuffer::new_with_range(0..(block_count as u64 * BLOCK_SIZE));
        file.read_range(service.as_ref(), page_request);
        assert_eq!(rx.output(), plaintext);
    }

    #[fuchsia::test]
    fn test_queued_page_request_does_not_deadlock_single_completion_thread() {
        // 128 KiB of blob data (> 64 KiB buffer pool) + 1 block (4 KiB) of metadata.
        let data_size = TARGET_READ_AHEAD_SIZE as usize;
        let encoded_metadata = serialize_metadata(&BlobMetadata {
            merkle_leaves: MerkleLeaves::new(),
            format: BlobFormat::Uncompressed,
        });
        let mut device_data = vec![0xabu8; data_size + BLOCK_SIZE as usize];
        device_data[data_size..data_size + encoded_metadata.len()]
            .copy_from_slice(&encoded_metadata);

        // 64 KiB buffer pool (< 128 KiB TARGET_READ_AHEAD_SIZE).
        let block_service = DelayedBlockService::new_with_pool_capacity(device_data, 64 * 1024);

        let (page_request, rx) = TestVecBuffer::new_with_range(0..4096);
        let page_request = Mutex::new(Some(page_request));
        let files = Arc::new(Files::new(
            block_service.clone(),
            TestDeliveryHandler(move |_key, _range| page_request.lock().take().unwrap()),
            zx::Port::create(),
        ));
        let _pager_thread = files.spawn_pager_thread("pager");

        let data_extents =
            Extents::try_new([Extent::new(0..TARGET_READ_AHEAD_SIZE, Some(0))], 0).unwrap();
        let meta_extents =
            Extents::try_new([Extent::new(0..BLOCK_SIZE, Some(TARGET_READ_AHEAD_SIZE))], 0)
                .unwrap();

        let blob_key = 200;

        // Start metadata read (txn 0: 4 KiB). Allocates 4 KiB from the 64 KiB pool and queues txn 0
        // in `block_service.pending`.
        files.begin_loading(blob_key);
        let files_clone = files.clone();
        read_blob_metadata(
            block_service.as_ref(),
            &meta_extents,
            TARGET_READ_AHEAD_SIZE,
            TARGET_READ_AHEAD_SIZE,
            move |result| {
                let metadata = result.expect("metadata read should succeed");
                let file = Arc::new(File::new(
                    data_extents,
                    TARGET_READ_AHEAD_SIZE,
                    metadata.compression_info.into(),
                ));
                files_clone.insert(blob_key, file);
            },
        );

        // Queue a page request while txn 0 is still pending. Because `File::read_range` expands
        // page requests to `TARGET_READ_AHEAD_SIZE` (128 KiB) and the buffer pool is 64 KiB,
        // servicing this request requires two sequential 64 KiB buffer allocations (txn 1 and
        // txn 2).
        files.handle_page_request(blob_key, 0..4096);

        // Complete txn 0 (metadata) followed by txn 1 and txn 2 (the two 64 KiB data chunks) on a
        // single completion thread. Completing txn 0 inserts the file, which must not block the
        // completion thread while servicing the queued page request.
        let block_completion_thread = std::thread::spawn({
            let block_service = block_service.clone();
            move || {
                for _ in 0..3 {
                    block_service.wait_and_trigger_sync();
                }
            }
        });

        block_completion_thread.join().unwrap();

        // Verify that the 128 KiB readahead was split into two 64 KiB block reads (matching the
        // 64 KiB pool capacity) and both chunks were committed to the pager.
        assert_eq!(rx.wait_for_commits(2), vec![(0, 65536), (65536, 65536)]);
        // Verify that the full 128 KiB of blob data was copied into the page request's buffer.
        assert_eq!(rx.output(), vec![0xabu8; data_size]);
    }

    #[fuchsia::test]
    fn test_pager_thread_lifecycle() {
        let port = zx::Port::create();
        let service = Arc::new(FakeBlockService::new(vec![0u8; 4096]));
        let files = Arc::new(Files::new(
            service,
            TestDeliveryHandler(|_key, _range| TestVecBuffer::new(4096).0),
            port,
        ));
        let thread = files.spawn_pager_thread("pager");
        drop(thread);
    }

    #[fuchsia::test]
    fn test_pager_packet() {
        let port = zx::Port::create();
        let pager = zx::Pager::create(zx::PagerOptions::empty()).expect("create pager");
        let vmo = pager.create_vmo(zx::VmoOptions::empty(), &port, 1234, 4096).expect("create vmo");

        let vmo_clone = vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("duplicate vmo");
        let _reader_thread = std::thread::spawn(move || {
            let mut b = [0u8; 1];
            let _ = vmo_clone.read(&mut b, 0);
        });

        let packet = port.wait(zx::MonotonicInstant::INFINITE).expect("wait packet");
        assert_eq!(packet.key(), 1234);
        if let zx::PacketContents::Pager(pager_packet) = packet.contents() {
            assert_eq!(pager_packet.command(), ZX_PAGER_VMO_READ);
            assert_eq!(pager_packet.range(), 0..4096);
        } else {
            panic!("Expected pager packet");
        }
    }

    #[fuchsia::test]
    fn test_files_record_profile() {
        let total_size = TARGET_READ_AHEAD_SIZE * 2;
        let uncompressed_data = vec![0x55u8; total_size as usize];

        // Compress a 192 KiB file with 48 KiB chunks so its `read_ahead_size` is 96 KiB
        // (`128 KiB / 48 KiB * 48 KiB = 96 KiB`), distinct from `TARGET_READ_AHEAD_SIZE` (128 KiB).
        let compressed_uncompressed_size = 192 * 1024;
        let chunk_size = 48 * 1024;
        let options = ChunkedArchiveOptions::V2 {
            minimum_chunk_size: chunk_size,
            chunk_alignment: chunk_size,
            compression_level: 1,
        };
        let archive = delivery_blob::compression::ChunkedArchive::new(
            &uncompressed_data[..compressed_uncompressed_size],
            options,
        )
        .expect("ChunkedArchive::new failed");
        let mut compressed_offsets = vec![0];
        let mut compressed_bytes = Vec::new();
        for chunk in archive.chunks() {
            compressed_bytes.extend_from_slice(&chunk.compressed_data);
            compressed_offsets.push(compressed_bytes.len() as u64);
        }
        compressed_offsets.pop();
        let compressed_stored_size = compressed_bytes.len() as u64;
        let compressed_stored_aligned = compressed_stored_size.next_multiple_of(BLOCK_SIZE);

        let mut device_data = vec![0x55u8; (total_size + compressed_stored_aligned) as usize];
        device_data[total_size as usize..total_size as usize + compressed_bytes.len()]
            .copy_from_slice(&compressed_bytes);
        let service = Arc::new(FakeBlockService::new(device_data));

        let files = Arc::new(Files::new(
            service,
            TestDeliveryHandler(|_key, range| TestVecBuffer::new_with_range(range).0),
            zx::Port::create(),
        ));

        let extents1 = Extents::try_new([Extent::new(0..total_size, Some(0))], 0)
            .expect("Extents::try_new failed");
        let file1 = Arc::new(File::new(extents1, total_size, Transform::None));
        files.insert(10, file1);

        let extents2 =
            Extents::try_new([Extent::new(0..compressed_stored_aligned, Some(total_size))], 0)
                .expect("Extents::try_new failed");
        let compression_info = CompressionInfo::new(
            chunk_size as u64,
            compressed_stored_size,
            &compressed_offsets,
            CompressionAlgorithm::Zstd,
        )
        .expect("CompressionInfo::new failed");
        let file2 = Arc::new(File::new(
            extents2,
            compressed_uncompressed_size as u64,
            compression_info.into(),
        ));
        let compressed_read_ahead = file2.read_ahead_size();
        assert_eq!(compressed_read_ahead, 96 * 1024);
        files.insert(20, file2);

        // Stopping when no recording is active should return BAD_STATE.
        assert_eq!(
            files.stop_recording().expect_err("stop_recording succeeded without active recording"),
            zx::Status::BAD_STATE
        );

        // Page requests before recording starts should not be recorded.
        files.handle_page_request(10, 0..4096);

        files.start_recording().expect("start_recording failed");
        assert_eq!(
            files.start_recording().expect_err("duplicate start_recording succeeded"),
            zx::Status::BAD_STATE
        );

        // Fault in first readahead window of key 10 (offset 4096 -> window 0).
        files.handle_page_request(10, 4096..8192);
        // Fault in second 96 KiB readahead window of compressed key 20 (offset 100 KiB -> 96 KiB).
        files.handle_page_request(20, 100 * 1024..104 * 1024);
        // Fault spanning both 128 KiB readahead windows of key 10 (0..256 KiB -> 0 and 128 KiB).
        files.handle_page_request(10, 0..total_size);

        let vmo = files.stop_recording().expect("stop_recording failed");
        let entries: Vec<_> = FileMessage::decode_from_vmo(vmo, BLOCK_SIZE as usize)
            .expect("decode_from_vmo failed")
            .collect();
        assert_eq!(
            entries,
            vec![
                FileMessage { id: 10, offset: 0 },
                FileMessage { id: 20, offset: compressed_read_ahead },
                FileMessage { id: 10, offset: 0 },
                FileMessage { id: 10, offset: TARGET_READ_AHEAD_SIZE },
            ]
        );

        // Faults after stop_recording should not be recorded, and a subsequent recording starts
        // clean.
        files.handle_page_request(20, 0..4096);
        files.start_recording().expect("second start_recording failed");
        let empty_vmo = files.stop_recording().expect("second stop_recording failed");
        assert_eq!(
            FileMessage::decode_from_vmo(empty_vmo, BLOCK_SIZE as usize)
                .expect("decode_from_vmo failed")
                .collect::<Vec<_>>(),
            Vec::<FileMessage>::new()
        );
    }

    #[fuchsia::test]
    fn test_files_record_profile_deferred_loading() {
        let total_size = TARGET_READ_AHEAD_SIZE;
        let device_data = vec![0x77u8; total_size as usize];
        let service = Arc::new(FakeBlockService::new(device_data));

        let (page_request, rx) = TestVecBuffer::new_with_range(4096..8192);
        let page_request = Mutex::new(Some(page_request));
        let files = Arc::new(Files::new(
            service,
            TestDeliveryHandler(move |_key, _range| {
                page_request.lock().take().expect("page_request already taken")
            }),
            zx::Port::create(),
        ));
        let _pager_thread = files.spawn_pager_thread("pager");

        files.start_recording().expect("start_recording failed");

        // Queue a page request for key 55 before its mapping is inserted.
        files.handle_page_request(55, 4096..8192);
        assert!(files.has_queued_page_requests(55));

        let extents = Extents::try_new([Extent::new(0..total_size, Some(0))], 0)
            .expect("Extents::try_new failed");
        let file = Arc::new(File::new(extents, total_size, Transform::None));
        files.insert(55, file);

        assert_eq!(rx.wait_for_commits(1), vec![(0, total_size as usize)]);

        let vmo = files.stop_recording().expect("stop_recording failed");
        let entries: Vec<_> = FileMessage::decode_from_vmo(vmo, BLOCK_SIZE as usize)
            .expect("decode_from_vmo failed")
            .collect();
        assert_eq!(entries, vec![FileMessage { id: 55, offset: 0 }]);
    }

    #[test]
    fn test_child_range_and_inline_tail() {
        #[derive(Debug, PartialEq)]
        enum RecordedEvent {
            InlineTail {
                parent_byte_offset: u64,
                child_key: u64,
                child_target_offset: u64,
                tail_length: u32,
            },
            ChildPageRequest {
                child_key: u64,
                child_target_offset: u64,
                parent_byte_range: Range<u64>,
            },
        }

        struct RecordingChildHandler {
            events: Mutex<Vec<RecordedEvent>>,
        }
        impl DeliveryHandler for RecordingChildHandler {
            type Request = TestVecBuffer;
            type BlobRegistration = ();
            fn get_page_request(self: &Arc<Self>, _key: u64, range: Range<u64>) -> Self::Request {
                TestVecBuffer::new_with_range(range).0
            }
            fn prepare_register_blob(
                &self,
                _key: u64,
                _max_leaf_bytes: usize,
            ) -> Result<Self::BlobRegistration, Error> {
                Ok(())
            }
            fn get_child_page_request(
                self: &Arc<Self>,
                child_key: u64,
                child_target_offset: u64,
                parent_byte_range: Range<u64>,
            ) -> Self::Request {
                self.events.lock().push(RecordedEvent::ChildPageRequest {
                    child_key,
                    child_target_offset,
                    parent_byte_range: parent_byte_range.clone(),
                });
                TestVecBuffer::new_with_range(parent_byte_range).0
            }
            fn deliver_child_inline_tail(
                self: &Arc<Self>,
                parent_byte_offset: u64,
                child_key: u64,
                child_target_offset: u64,
                tail_length: u32,
                _trace_flow_id: u64,
            ) {
                self.events.lock().push(RecordedEvent::InlineTail {
                    parent_byte_offset,
                    child_key,
                    child_target_offset,
                    tail_length,
                });
            }
        }

        let data_size = (TARGET_READ_AHEAD_SIZE * 2) as usize;
        let mut expected_data = vec![0u8; data_size];
        for (i, byte) in expected_data.iter_mut().enumerate() {
            *byte = ((i * 31 + 7) % 251) as u8;
        }
        let service = FakeBlockService::new(expected_data);
        let parent_extents =
            Extents::try_new([Extent::new(0..(data_size as u64), Some(0))], 0).unwrap();
        let parent_file = Arc::new(File::new(parent_extents, data_size as u64, Transform::None));

        // Create a 2-page FlatInline child file whose first page (0..4096) is at parent block
        // 16384..20480 and whose inline tail (4096..8192) is at unaligned parent offset 4128.
        let child_extents = Extents::try_new(
            [
                Extent::new(0..4096, Some(16384)),
                Extent::new(4096..8192, crate::DeviceExtent::InlineTail(4128)),
            ],
            0,
        )
        .unwrap();
        let child_file = Arc::new(File::new(child_extents, 4608, Transform::None));

        let handler = Arc::new(RecordingChildHandler { events: Mutex::new(Vec::new()) });
        let started_async =
            child_file.read_child_range(10, 0..4096, 0, &parent_file, &service, &handler);
        assert!(started_async, "Expected Block extent to perform one aligned parent read");
        assert_eq!(service.read_count(), 1, "InlineTail must not perform any block I/O");

        let events = handler.events.lock();
        assert_eq!(
            &*events,
            &[
                RecordedEvent::ChildPageRequest {
                    child_key: 10,
                    child_target_offset: 0,
                    parent_byte_range: 16384..20480,
                },
                RecordedEvent::InlineTail {
                    parent_byte_offset: 4128,
                    child_key: 10,
                    child_target_offset: 4096,
                    tail_length: 512,
                },
            ]
        );
    }

    #[fuchsia::test]
    fn test_read_range_runs_precommit_only_when_io_is_in_flight() {
        use crate::PagePrecommit;

        struct VmarBackedRequest {
            range: Range<u64>,
            vaddr: usize,
            len: usize,
            keep_alive: Arc<()>,
        }

        impl DataBuffer for VmarBackedRequest {
            fn range(&self) -> Range<u64> {
                self.range.clone()
            }
            fn mut_ptr_slice(&mut self) -> MutPtrByteSlice<'_> {
                unsafe {
                    MutPtrByteSlice::new(std::ptr::slice_from_raw_parts_mut(
                        self.vaddr as *mut u8,
                        self.len,
                    ))
                }
            }
            fn commit(&mut self, size: usize) -> Result<(), ChunkedArchiveError> {
                self.vaddr += size;
                self.len -= size;
                Ok(())
            }
        }

        impl PageRequest for VmarBackedRequest {
            fn prepare(
                &mut self,
                read_range: Range<u64>,
                _delivery_alignment: DeliveryAlignment,
            ) -> Result<(), ChunkedArchiveError> {
                self.range = read_range;
                Ok(())
            }
            fn split_at(&mut self, _mid: u64) -> Self {
                unreachable!()
            }
            fn precommit(&self) -> PagePrecommit {
                PagePrecommit::new(self.vaddr, self.len, self.keep_alive.clone())
            }
        }

        let page_size = zx::system_get_page_size() as usize;
        let vmo = zx::Vmo::create((2 * page_size) as u64).expect("Vmo::create");
        let vaddr = fuchsia_runtime::vmar_root_self()
            .map(0, &vmo, 0, 2 * page_size, zx::VmarFlags::PERM_READ | zx::VmarFlags::PERM_WRITE)
            .expect("vmar map");

        let extents = Extents::try_new([Extent::new(0..(2 * page_size as u64), Some(0))], 0)
            .expect("extents");
        let file = Arc::new(File::new(extents, (2 * page_size) as u64, Transform::None));

        // With `DelayedBlockService`, the read is in flight when `read_range` returns, so
        // `PagePrecommit::run` must have already committed both pages in `vmo` before the read
        // completes!
        let delayed = DelayedBlockService::new(vec![0x5Au8; 2 * page_size]);
        let req = VmarBackedRequest {
            range: 0..(page_size as u64),
            vaddr,
            len: 2 * page_size,
            keep_alive: Arc::new(()),
        };
        file.read_range(&*delayed, req);
        assert_eq!(
            vmo.info().expect("vmo info").committed_bytes,
            (2 * page_size) as u64,
            "PagePrecommit must commit VMO pages while async I/O is in flight"
        );
        delayed.wait_and_trigger_sync();

        unsafe {
            let _ = fuchsia_runtime::vmar_root_self().unmap(vaddr, 2 * page_size);
        }
    }

    #[fuchsia::test]
    fn test_files_splits_large_page_request_into_1mib_windows() {
        struct RecordingRequest {
            range: Range<u64>,
            buf: Vec<u8>,
            prepared_ranges: Arc<Mutex<Vec<Range<u64>>>>,
        }

        impl DataBuffer for RecordingRequest {
            fn range(&self) -> Range<u64> {
                self.range.clone()
            }
            fn mut_ptr_slice(&mut self) -> MutPtrByteSlice<'_> {
                MutPtrByteSlice::from(&mut self.buf[..])
            }
            fn commit(&mut self, _size: usize) -> Result<(), ChunkedArchiveError> {
                Ok(())
            }
        }

        impl PageRequest for RecordingRequest {
            fn prepare(
                &mut self,
                read_range: Range<u64>,
                _delivery_alignment: DeliveryAlignment,
            ) -> Result<(), ChunkedArchiveError> {
                let len = (read_range.end - read_range.start) as usize;
                assert!(len <= MAX_READ_BUFFER_SIZE, "prepared range {len} > 1 MiB");
                self.buf = vec![0u8; len];
                self.prepared_ranges.lock().push(read_range);
                Ok(())
            }

            fn split_at(&mut self, mid: u64) -> Self {
                let head_range = self.range.start..mid;
                self.range.start = mid;
                Self {
                    range: head_range,
                    buf: Vec::new(),
                    prepared_ranges: self.prepared_ranges.clone(),
                }
            }
        }

        let file_size = (2 * MAX_READ_BUFFER_SIZE + 256 * 1024) as u64;
        let service = Arc::new(FakeBlockService::new(vec![0xABu8; file_size as usize]));
        let prepared = Arc::new(Mutex::new(Vec::new()));
        let prepared_clone = prepared.clone();
        let files = Arc::new(Files::new(
            service,
            TestDeliveryHandler(move |_k, range| RecordingRequest {
                range,
                buf: Vec::new(),
                prepared_ranges: prepared_clone.clone(),
            }),
            zx::Port::create(),
        ));

        let extents = Extents::try_new([Extent::new(0..file_size, Some(0))], 0).expect("extents");
        let file = Arc::new(File::new(extents, file_size, Transform::None));
        files.insert(77, file);

        files.handle_page_request(77, 0..file_size);
        let ranges = prepared.lock().clone();
        let mib = MAX_READ_BUFFER_SIZE as u64;
        assert_eq!(ranges, vec![0..mib, mib..2 * mib, 2 * mib..file_size]);
    }

    #[fuchsia::test]
    fn test_read_range_encrypted_sparse_hole() {
        let stored_size = 10000u64;
        let aligned_size = 3 * BLOCK_SIZE;
        let mut expected_plaintext = vec![0u8; aligned_size as usize];
        expected_plaintext[0..4096].fill(0xA5);

        // Block 1 (4096..8192) is a sparse hole and must read back as zeros.
        expected_plaintext[8192..10000].fill(0x5A);

        let key = test_key(0x42);
        let cipher: Arc<dyn Cipher> = Arc::new(FxfsCipher::new(&key));

        let mut device_data = vec![0u8; (2 * BLOCK_SIZE) as usize];
        device_data[0..4096].copy_from_slice(&expected_plaintext[0..4096]);
        cipher
            .encrypt(0, DATA_ATTRIBUTE_ID, 0, 0, MutPtrByteSlice::from(&mut device_data[0..4096]))
            .unwrap();
        device_data[4096..8192].copy_from_slice(&expected_plaintext[8192..12288]);

        // Non-zero bytes past `stored_size` before encryption verify post-EOF zeroing.
        device_data[4096 + (10000 - 8192)..8192].fill(0xEE);
        cipher
            .encrypt(
                0,
                DATA_ATTRIBUTE_ID,
                4096,
                8192,
                MutPtrByteSlice::from(&mut device_data[4096..8192]),
            )
            .unwrap();

        let extents = Extents::try_new(
            [
                Extent::new(0..4096, Some(0)),
                Extent::new(4096..8192, None),
                Extent::new(8192..12288, Some(4096)),
            ],
            0,
        )
        .unwrap();
        let file = Arc::new(File::new(extents, stored_size, cipher.into()));
        let service = FakeBlockService::new(device_data);
        let (page_request, rx) = TestVecBuffer::new_with_range(0..aligned_size);
        file.read_range(&service, page_request);
        assert_eq!(rx.output(), expected_plaintext);
    }

    #[fuchsia::test]
    fn test_remove_drops_queued_page_requests_before_unregistering_file() {
        struct OrderCheckingRequest {
            range: Range<u64>,
            unregistered: Arc<AtomicBool>,
            dropped_while_registered: Arc<AtomicBool>,
        }
        impl Drop for OrderCheckingRequest {
            fn drop(&mut self) {
                if !self.unregistered.load(Ordering::SeqCst) {
                    self.dropped_while_registered.store(true, Ordering::SeqCst);
                }
            }
        }
        impl DataBuffer for OrderCheckingRequest {
            fn range(&self) -> Range<u64> {
                self.range.clone()
            }
            fn mut_ptr_slice(&mut self) -> MutPtrByteSlice<'_> {
                MutPtrByteSlice::from(&mut [][..])
            }
            fn commit(&mut self, _size: usize) -> Result<(), ChunkedArchiveError> {
                Ok(())
            }
        }
        impl PageRequest for OrderCheckingRequest {
            fn prepare(
                &mut self,
                _read_range: Range<u64>,
                _delivery_alignment: DeliveryAlignment,
            ) -> Result<(), ChunkedArchiveError> {
                Ok(())
            }
            fn split_at(&mut self, _mid: u64) -> Self {
                unreachable!()
            }
        }

        struct OrderCheckingHandler {
            unregistered: Arc<AtomicBool>,
            dropped_while_registered: Arc<AtomicBool>,
        }
        impl DeliveryHandler for OrderCheckingHandler {
            type Request = OrderCheckingRequest;
            type BlobRegistration = ();
            fn get_page_request(
                self: &Arc<Self>,
                _key: u64,
                range: Range<u64>,
            ) -> OrderCheckingRequest {
                OrderCheckingRequest {
                    range,
                    unregistered: self.unregistered.clone(),
                    dropped_while_registered: self.dropped_while_registered.clone(),
                }
            }
            fn prepare_register_blob(
                &self,
                _key: u64,
                _max_leaf_bytes: usize,
            ) -> Result<(), Error> {
                Ok(())
            }
            fn unregister_file(&self, _key: u64) {
                self.unregistered.store(true, Ordering::SeqCst);
            }
        }

        let unregistered = Arc::new(AtomicBool::new(false));
        let dropped_while_registered = Arc::new(AtomicBool::new(false));
        let handler = Arc::new(OrderCheckingHandler {
            unregistered: unregistered.clone(),
            dropped_while_registered: dropped_while_registered.clone(),
        });
        let files = Arc::new(Files::new_with_shared_handler(
            Arc::new(FakeBlockService::new(vec![0u8; 4096])),
            handler,
            zx::Port::create(),
        ));

        let key = 97u64;
        files.handle_page_request(key, 0..4096);
        assert!(files.has_queued_page_requests(key));

        files.remove(key);
        assert!(
            dropped_while_registered.load(Ordering::SeqCst),
            "Queued PageRequest must be dropped before unregister_file runs"
        );
        assert!(unregistered.load(Ordering::SeqCst));
    }

    #[fuchsia::test]
    fn test_child_files_splits_large_page_requests_and_handles_deferred_loading() {
        #[derive(Clone, Debug, PartialEq)]
        struct RecordedChildSlice {
            child_key: u64,
            child_target_offset: u64,
            parent_byte_range: Range<u64>,
            prepared_parent_range: Range<u64>,
        }

        struct ChildRecordingRequest {
            range: Range<u64>,
            buf: Vec<u8>,
            child_meta: Option<(u64, u64, Range<u64>)>,
            recorded: Arc<Mutex<Vec<RecordedChildSlice>>>,
            on_record: Arc<fuchsia_sync::Condvar>,
        }

        impl DataBuffer for ChildRecordingRequest {
            fn range(&self) -> Range<u64> {
                self.range.clone()
            }
            fn mut_ptr_slice(&mut self) -> MutPtrByteSlice<'_> {
                MutPtrByteSlice::from(&mut self.buf[..])
            }
            fn commit(&mut self, _size: usize) -> Result<(), ChunkedArchiveError> {
                Ok(())
            }
        }

        impl PageRequest for ChildRecordingRequest {
            fn prepare(
                &mut self,
                read_range: Range<u64>,
                _delivery_alignment: DeliveryAlignment,
            ) -> Result<(), ChunkedArchiveError> {
                let len = (read_range.end - read_range.start) as usize;
                assert!(len <= MAX_READ_BUFFER_SIZE, "prepared child parent range {len} > 1 MiB");
                self.buf = vec![0u8; len];
                let (child_key, child_target_offset, parent_byte_range) = self
                    .child_meta
                    .take()
                    .expect("root get_page_request should not be prepared for child session");
                self.recorded.lock().push(RecordedChildSlice {
                    child_key,
                    child_target_offset,
                    parent_byte_range,
                    prepared_parent_range: read_range,
                });
                self.on_record.notify_all();
                Ok(())
            }

            fn split_at(&mut self, mid: u64) -> Self {
                let head_range = self.range.start..mid;
                let head_meta =
                    self.child_meta.as_mut().map(|(child_key, child_offset, parent_range)| {
                        let head = (*child_key, *child_offset, head_range.clone());
                        *child_offset += mid - head_range.start;
                        parent_range.start = mid;
                        head
                    });
                self.range.start = mid;
                Self {
                    range: head_range,
                    buf: Vec::new(),
                    child_meta: head_meta,
                    recorded: self.recorded.clone(),
                    on_record: self.on_record.clone(),
                }
            }
        }

        struct ChildRecordingHandler {
            recorded: Arc<Mutex<Vec<RecordedChildSlice>>>,
            on_record: Arc<fuchsia_sync::Condvar>,
        }

        impl DeliveryHandler for ChildRecordingHandler {
            type Request = ChildRecordingRequest;
            type BlobRegistration = ();

            fn get_page_request(self: &Arc<Self>, _key: u64, range: Range<u64>) -> Self::Request {
                ChildRecordingRequest {
                    range,
                    buf: Vec::new(),
                    child_meta: None,
                    recorded: self.recorded.clone(),
                    on_record: self.on_record.clone(),
                }
            }

            fn prepare_register_blob(
                &self,
                _key: u64,
                _max_leaf_bytes: usize,
            ) -> Result<Self::BlobRegistration, Error> {
                Ok(())
            }

            fn get_child_page_request(
                self: &Arc<Self>,
                child_key: u64,
                child_target_offset: u64,
                parent_byte_range: Range<u64>,
            ) -> Self::Request {
                ChildRecordingRequest {
                    range: parent_byte_range.clone(),
                    buf: Vec::new(),
                    child_meta: Some((child_key, child_target_offset, parent_byte_range)),
                    recorded: self.recorded.clone(),
                    on_record: self.on_record.clone(),
                }
            }
        }

        let mib = MAX_READ_BUFFER_SIZE as u64;
        let parent_size = 2 * mib + 256 * 1024;
        let child_size = 2 * mib;
        let service = Arc::new(FakeBlockService::new(vec![0xCDu8; parent_size as usize]));

        let parent_extents =
            Extents::try_new([Extent::new(0..parent_size, Some(0))], 0).expect("parent extents");
        let parent_file = Arc::new(File::new(parent_extents, parent_size, Transform::None));

        // Map the 2 MiB child file starting at an unaligned 4 KiB block offset in the parent so a
        // 2 MiB child read (`0..2 MiB` -> `4 KiB..2 MiB + 4 KiB` in parent) crosses two 1 MiB
        // parent window boundaries (`1 MiB` and `2 MiB`).
        let dev_offset = 4096u64;
        let child_extents =
            Extents::try_new([Extent::new(0..child_size, Some(dev_offset))], 0).expect("extents");
        let child_file = Arc::new(File::new_child(child_extents, child_size, 1));

        let recorded = Arc::new(Mutex::new(Vec::new()));
        let on_record = Arc::new(fuchsia_sync::Condvar::new());
        let handler = Arc::new(ChildRecordingHandler {
            recorded: recorded.clone(),
            on_record: on_record.clone(),
        });
        let parent_files =
            Arc::new(Files::new_with_shared_handler(service.clone(), handler, zx::Port::create()));
        parent_files.insert(1, parent_file);
        let child_files = Files::new_child(service, zx::Port::create(), parent_files);
        let _pager_thread = child_files.spawn_pager_thread("child-pager");

        // 1. Queue a 4 KiB child page request while the child file is not yet loaded, then insert
        // the child file so `PagerThread` dispatches it through `dispatch_page_request` ->
        // `dispatch_page_range` -> `read_child_range`.
        child_files.handle_page_request(88, 0..4096);
        assert!(child_files.has_queued_page_requests(88));
        child_files.insert(88, child_file);

        {
            let mut guard = recorded.lock();
            while guard.is_empty() {
                on_record.wait(&mut guard);
            }
            assert_eq!(
                &*guard,
                &[RecordedChildSlice {
                    child_key: 88,
                    child_target_offset: 0,
                    parent_byte_range: dev_offset..(dev_offset + TARGET_READ_AHEAD_SIZE),
                    prepared_parent_range: 0..(TARGET_READ_AHEAD_SIZE
                        + DEFAULT_VERIFICATION_ALIGNMENT),
                }]
            );
            guard.clear();
        }

        // 2. Dispatch a 2 MiB request on the loaded child file and verify it is split at the 1 MiB
        // and 2 MiB parent boundaries so each prepared parent range is <= 1 MiB.
        child_files.handle_page_request(88, 0..child_size);
        let slices = recorded.lock().clone();
        assert_eq!(
            slices,
            vec![
                RecordedChildSlice {
                    child_key: 88,
                    child_target_offset: 0,
                    parent_byte_range: dev_offset..mib,
                    prepared_parent_range: 0..mib,
                },
                RecordedChildSlice {
                    child_key: 88,
                    child_target_offset: mib - dev_offset,
                    parent_byte_range: mib..(2 * mib),
                    prepared_parent_range: mib..(2 * mib),
                },
                RecordedChildSlice {
                    child_key: 88,
                    child_target_offset: 2 * mib - dev_offset,
                    parent_byte_range: (2 * mib)..(2 * mib + dev_offset),
                    prepared_parent_range: (2 * mib)..(2 * mib + DEFAULT_VERIFICATION_ALIGNMENT),
                },
            ]
        );
    }

    #[fuchsia::test]
    fn test_lz4_raw_chunks_direct_read() {
        const CHUNK_SIZE: usize = 32768;
        const WINDOW: usize = TARGET_READ_AHEAD_SIZE as usize;
        const BLOB_LEN: usize = WINDOW * 2 + 5000;

        // Only chunk 0 is compressible, so windows 1 and 2 are made up of raw chunks.
        let mut data = vec![0xAAu8; CHUNK_SIZE];
        // Generate pseudo-random incompressible bytes with a linear congruential generator.
        let mut rng_state = 1u64;
        data.extend((CHUNK_SIZE..BLOB_LEN).map(|_| {
            rng_state = rng_state.wrapping_mul(6364136223846793005).wrapping_add(1);
            (rng_state >> 32) as u8
        }));

        let options =
            ChunkedArchiveOptions::V3 { compression_algorithm: CompressionAlgorithm::Lz4 };
        let archive = ChunkedArchive::new(&data, options).unwrap();

        let mut compressed_offsets = Vec::new();
        let mut compressed_data = Vec::new();
        for (padding, chunk) in archive.chunks_with_padding() {
            compressed_offsets.push(compressed_data.len() as u64);
            compressed_data.extend_from_slice(padding);
            compressed_data.extend_from_slice(&chunk.compressed_data);
        }
        assert_eq!(compressed_offsets, archive.compressed_offsets());

        let stored_size = compressed_data.len() as u64;
        let stored_aligned = stored_size.next_multiple_of(BLOCK_SIZE);
        compressed_data.resize(stored_aligned as usize, 0);

        let extents = Extents::try_new([Extent::new(0..stored_aligned, Some(0))], 0).unwrap();
        let compression_info = CompressionInfo::new_lz4_with_raw_chunks(
            CHUNK_SIZE as u64,
            BLOB_LEN as u64,
            stored_size,
            &compressed_offsets,
        )
        .unwrap();
        let file = Arc::new(File::new(extents, BLOB_LEN as u64, compression_info.into()));
        let service = FakeBlockService::new(compressed_data);

        let read_window = |window: usize| {
            let start = (window * WINDOW) as u64;
            let (req, rx) = TestVecBuffer::new_with_range(start..start + 4096);
            file.read_range(&service, req);
            rx
        };

        // Window 0 has a compressed chunk so it's decompressed a chunk at a time.
        let rx = read_window(0);
        assert_eq!(&rx.output()[..], &data[..WINDOW]);
        assert_eq!(rx.commits().len(), 4);

        // Window 1 only has raw chunks so it's read directly.
        let rx = read_window(1);
        assert_eq!(&rx.output()[..], &data[WINDOW..WINDOW * 2]);
        assert_eq!(rx.commits(), vec![(WINDOW as u64, WINDOW)]);

        // Window 2 is a raw partial chunk, which is read directly and zero filled to a page.
        let rx = read_window(2);
        let mut expected = data[WINDOW * 2..].to_vec();
        expected.resize(8192, 0);
        assert_eq!(rx.output(), expected);
        assert_eq!(rx.commits(), vec![((WINDOW * 2) as u64, 8192)]);

        // When page_size > BLOCK_SIZE (e.g. 16 KiB pages), read_range.end exceeds the
        // BLOCK_SIZE-padded EOF extents (8 KiB), so ReadMode::Raw clamps disk reads to the
        // block-padded extents and zero-fills the remaining tail pages in a single commit.
        let (req, rx) =
            TestVecBuffer::new_with_range((WINDOW * 2) as u64..(WINDOW * 2 + 4096) as u64);
        file.read_single_window_for_page_size(
            WINDOW as u64,
            BlockSize::SIZE_16KIB,
            &service,
            req,
            &|_| {},
        );
        let mut expected = data[WINDOW * 2..].to_vec();
        expected.resize(16384, 0);
        assert_eq!(rx.output(), expected);
        assert_eq!(rx.commits(), vec![((WINDOW * 2) as u64, 16384)]);

        // Also test ReadMode::Raw extent clamping with an uncompressed file.
        let uncompressed_len = 5000usize;
        let uncompressed_bytes: Vec<u8> = (0..uncompressed_len).map(|i| (i % 251) as u8).collect();
        let stored_blocks_len = (uncompressed_len as u64).next_multiple_of(BLOCK_SIZE);
        let mut raw_device_data = vec![0xFFu8; stored_blocks_len as usize];
        raw_device_data[..uncompressed_len].copy_from_slice(&uncompressed_bytes);
        let raw_extents =
            Extents::try_new([Extent::new(0..stored_blocks_len, Some(0))], 0).unwrap();
        let raw_file = Arc::new(File::new(raw_extents, uncompressed_len as u64, Transform::None));
        let raw_service = FakeBlockService::new(raw_device_data);
        let (req, rx) = TestVecBuffer::new_with_range(0..4096);
        raw_file.read_single_window_for_page_size(
            16384,
            BlockSize::SIZE_16KIB,
            &raw_service,
            req,
            &|_| {},
        );
        let mut expected_raw = uncompressed_bytes;
        expected_raw.resize(16384, 0);
        assert_eq!(rx.output(), expected_raw);
        assert_eq!(rx.commits(), vec![(0, 16384)]);
    }

    #[fuchsia::test]
    fn test_read_single_window_decompress_16k_page_size_with_8k_chunks() {
        const PAGE_SIZE: BlockSize = BlockSize::SIZE_16KIB;
        const CHUNK_SIZE: usize = 8192;
        const UNCOMPRESSED_LEN: usize = 12000;
        let data: Vec<u8> = (0..UNCOMPRESSED_LEN).map(|i| (i % 251) as u8).collect();
        let options = ChunkedArchiveOptions::V2 {
            minimum_chunk_size: CHUNK_SIZE,
            chunk_alignment: CHUNK_SIZE,
            compression_level: 1,
        };
        let archive = ChunkedArchive::new(&data, options).unwrap();

        let mut compressed_offsets = vec![0];
        let mut compressed_data = Vec::new();
        for chunk in archive.chunks() {
            compressed_data.extend_from_slice(&chunk.compressed_data);
            compressed_offsets.push(compressed_data.len() as u64);
        }
        compressed_offsets.pop();

        let stored_size = compressed_data.len() as u64;
        let stored_aligned = stored_size.next_multiple_of(BLOCK_SIZE);
        compressed_data.resize(stored_aligned as usize, 0);

        let extents = Extents::try_new([Extent::new(0..stored_aligned, Some(0))], 0).unwrap();
        let compression_info = CompressionInfo::new(
            CHUNK_SIZE as u64,
            stored_size,
            &compressed_offsets,
            CompressionAlgorithm::Zstd,
        )
        .unwrap();
        let file = Arc::new(File::new(extents, UNCOMPRESSED_LEN as u64, compression_info.into()));
        let service = FakeBlockService::new(compressed_data.clone());

        let (req, rx) = TestVecBuffer::new_with_range(0..4096);
        file.read_single_window_for_page_size(PAGE_SIZE.get(), PAGE_SIZE, &service, req, &|_| {});
        let mut expected = data;
        expected.resize(PAGE_SIZE.get() as usize, 0);
        assert_eq!(rx.output(), expected);
        assert_eq!(rx.commits(), vec![(0, CHUNK_SIZE), (CHUNK_SIZE as u64, CHUNK_SIZE)]);

        // When a window starts at or past `uncompressed_size` (e.g. a 16 KiB page tail on a
        // 24 KiB window alignment), `read_single_window_for_page_size` zero-fills and commits the
        // tail pages instead of dropping `page_request`.
        let exact_chunk_data = vec![0x42u8; CHUNK_SIZE];
        let single_archive = ChunkedArchive::new(&exact_chunk_data, options).unwrap();
        let single_compressed = single_archive.chunks()[0].compressed_data.clone();
        let single_stored_size = single_compressed.len() as u64;
        let single_stored_aligned = single_stored_size.next_multiple_of(BLOCK_SIZE);
        let mut single_device_data = single_compressed;
        single_device_data.resize(single_stored_aligned as usize, 0);

        let single_extents =
            Extents::try_new([Extent::new(0..single_stored_aligned, Some(0))], 0).unwrap();
        let single_info = CompressionInfo::new(
            CHUNK_SIZE as u64,
            single_stored_size,
            &[0],
            CompressionAlgorithm::Zstd,
        )
        .unwrap();
        let single_file =
            Arc::new(File::new(single_extents, CHUNK_SIZE as u64, single_info.into()));
        let single_service = FakeBlockService::new(single_device_data);
        let (req, rx) = TestVecBuffer::new_with_range(CHUNK_SIZE as u64..PAGE_SIZE.get());
        single_file.read_single_window_for_page_size(
            CHUNK_SIZE as u64,
            PAGE_SIZE,
            &single_service,
            req,
            &|_| {},
        );
        assert_eq!(rx.output(), vec![0u8; CHUNK_SIZE]);
        assert_eq!(rx.commits(), vec![(CHUNK_SIZE as u64, CHUNK_SIZE)]);
    }

    #[fuchsia::test]
    fn test_process_mapping_command_orders_registration_before_metadata_buffer_and_drops_buffer_before_commit()
     {
        #[derive(Debug, PartialEq)]
        enum Step {
            PrepareRegisterBlob { key: u64, max_leaf_bytes: usize },
            AllocateMetadataBuffer { max_len: usize },
            CommitRegisterBlob { key: u64, leaf_count: usize, buffer_freed_before_commit: bool },
        }

        const ALLOCATOR_CAPACITY: usize = 4096;

        struct OrderingBlockService {
            allocator: Arc<BufferAllocator>,
            data: Vec<u8>,
            steps: Arc<Mutex<Vec<Step>>>,
        }

        impl BlockService for OrderingBlockService {
            fn allocate_buffer(&self, max_len: usize) -> Result<OwnedBuffer, Error> {
                self.steps.lock().push(Step::AllocateMetadataBuffer { max_len });
                Ok(self.allocator.allocate_buffer_sync_owned(max_len))
            }

            fn read_blocks(
                &self,
                device_offset: u64,
                mut dest_buffer: OwnedBuffer,
                on_complete: Box<dyn FnOnce(Result<OwnedBuffer, Error>) + Send>,
            ) -> Result<(), Error> {
                let start = device_offset as usize;
                let end = start + dest_buffer.len();
                dest_buffer.as_mut_ptr_slice().copy_from_slice(&self.data[start..end]);
                on_complete(Ok(dest_buffer));
                Ok(())
            }
        }

        struct OrderingRegistration {
            key: u64,
            allocator: Arc<BufferAllocator>,
            steps: Arc<Mutex<Vec<Step>>>,
        }

        impl BlobRegistration for OrderingRegistration {
            fn commit(
                self,
                merkle_leaves: &[[u8; 32]],
                _read_alignment: usize,
            ) -> Result<(), Error> {
                // The 4096-byte pool only has room for 1 block, so `try_allocate_buffer(4096)`
                // succeeds if and only if `read_blob_metadata` already dropped its `OwnedBuffer`
                // before invoking the registration commit callback.
                let buffer_freed_before_commit =
                    self.allocator.try_allocate_buffer(ALLOCATOR_CAPACITY).is_ok();
                self.steps.lock().push(Step::CommitRegisterBlob {
                    key: self.key,
                    leaf_count: merkle_leaves.len(),
                    buffer_freed_before_commit,
                });
                Ok(())
            }
        }

        struct OrderingDeliveryHandler {
            allocator: Arc<BufferAllocator>,
            steps: Arc<Mutex<Vec<Step>>>,
        }

        impl DeliveryHandler for OrderingDeliveryHandler {
            type Request = TestVecBuffer;
            type BlobRegistration = OrderingRegistration;

            fn get_page_request(self: &Arc<Self>, _key: u64, range: Range<u64>) -> Self::Request {
                TestVecBuffer::new_with_range(range).0
            }

            fn prepare_register_blob(
                &self,
                key: u64,
                max_leaf_bytes: usize,
            ) -> Result<Self::BlobRegistration, Error> {
                self.steps.lock().push(Step::PrepareRegisterBlob { key, max_leaf_bytes });
                Ok(OrderingRegistration {
                    key,
                    allocator: self.allocator.clone(),
                    steps: self.steps.clone(),
                })
            }
        }

        let metadata = BlobMetadata {
            merkle_leaves: vec![[0xAAu8; 32], [0xBBu8; 32]],
            format: BlobFormat::Uncompressed,
        };
        let encoded_metadata = serialize_metadata(&metadata);
        let mut device_data = vec![0u8; (2 * BLOCK_SIZE) as usize];
        device_data[BLOCK_SIZE as usize..BLOCK_SIZE as usize + encoded_metadata.len()]
            .copy_from_slice(&encoded_metadata);

        let steps = Arc::new(Mutex::new(Vec::new()));
        let allocator = Arc::new(BufferAllocator::new(
            const { BlockSize::new(BLOCK_SIZE).unwrap() },
            BufferSource::new(ALLOCATOR_CAPACITY),
        ));
        let service = Arc::new(OrderingBlockService {
            allocator: allocator.clone(),
            data: device_data,
            steps: steps.clone(),
        });
        let handler = OrderingDeliveryHandler { allocator, steps: steps.clone() };
        let files = Arc::new(Files::new(service, handler, zx::Port::create()));

        let data_extents = Extents::try_new([Extent::new(0..BLOCK_SIZE, Some(0))], 0).unwrap();
        let meta_extents =
            Extents::try_new([Extent::new(0..BLOCK_SIZE, Some(BLOCK_SIZE))], 0).unwrap();

        let vmo = zx::Vmo::create(65536).unwrap();
        let mut sender = vmo_fifo::SyncSender::<crate::RawMappingCommand>::new(
            vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
            vmo_fifo::Alignment::SIZE_1KIB,
            16,
        )
        .unwrap();
        MappingPayload::Blob {
            stored_size: 16384,
            uncompressed_size: 16384,
            data_extents: data_extents.as_ref(),
            metadata_extents: meta_extents.as_ref(),
        }
        .send_sync(&mut sender, 77)
        .unwrap();
        let receiver =
            Arc::new(vmo_fifo::Receiver::<crate::RawMappingCommand>::new(vmo, 16).unwrap());
        let msg = receiver.claim().unwrap();
        process_mapping_command(msg, &receiver, &files).unwrap();

        assert_eq!(
            &*steps.lock(),
            &[
                Step::PrepareRegisterBlob {
                    key: 77,
                    max_leaf_bytes: expected_merkle_leaf_bytes(16384) as usize,
                },
                Step::AllocateMetadataBuffer { max_len: BLOCK_SIZE as usize },
                Step::CommitRegisterBlob {
                    key: 77,
                    leaf_count: 2,
                    buffer_freed_before_commit: true,
                },
            ]
        );

        // 2. Verify empty `metadata_extents` on a root session (`!files.has_parent()`):
        // `prepare_register_blob(key, 0)` and synchronous `commit` with zero metadata buffer
        // allocations.
        steps.lock().clear();
        MappingPayload::Blob {
            stored_size: 4096,
            uncompressed_size: 4096,
            data_extents: data_extents.as_ref(),
            metadata_extents: ExtentsRef::EMPTY,
        }
        .send_sync(&mut sender, 78)
        .unwrap();
        let msg_78 = receiver.claim().unwrap();
        process_mapping_command(msg_78, &receiver, &files).unwrap();
        assert!(files.is_loaded(78));
        assert_eq!(
            &*steps.lock(),
            &[
                Step::PrepareRegisterBlob { key: 78, max_leaf_bytes: 0 },
                Step::CommitRegisterBlob {
                    key: 78,
                    leaf_count: 0,
                    buffer_freed_before_commit: true,
                },
            ]
        );
    }

    #[fuchsia::test]
    fn test_process_mapping_command_failed_or_corrupt_metadata_drops_registration() {
        use std::sync::atomic::{AtomicBool, Ordering};

        struct SingleSlotRegistration {
            key: u64,
            slot_in_use: Arc<AtomicBool>,
            committed_keys: Arc<Mutex<Vec<u64>>>,
        }

        impl BlobRegistration for SingleSlotRegistration {
            fn commit(
                self,
                _merkle_leaves: &[[u8; 32]],
                _read_alignment: usize,
            ) -> Result<(), Error> {
                self.committed_keys.lock().push(self.key);
                Ok(())
            }
        }

        impl Drop for SingleSlotRegistration {
            fn drop(&mut self) {
                assert!(
                    self.slot_in_use.swap(false, Ordering::SeqCst),
                    "SingleSlotRegistration dropped when slot was not marked in use"
                );
            }
        }

        struct SingleSlotDeliveryHandler {
            slot_in_use: Arc<AtomicBool>,
            committed_keys: Arc<Mutex<Vec<u64>>>,
        }

        impl DeliveryHandler for SingleSlotDeliveryHandler {
            type Request = TestVecBuffer;
            type BlobRegistration = SingleSlotRegistration;

            fn get_page_request(self: &Arc<Self>, _key: u64, range: Range<u64>) -> Self::Request {
                TestVecBuffer::new_with_range(range).0
            }

            fn prepare_register_blob(
                &self,
                key: u64,
                _max_leaf_bytes: usize,
            ) -> Result<Self::BlobRegistration, Error> {
                if self.slot_in_use.swap(true, Ordering::SeqCst) {
                    bail!("delivery_vmo registration slot was not freed by previous failed read");
                }
                Ok(SingleSlotRegistration {
                    key,
                    slot_in_use: self.slot_in_use.clone(),
                    committed_keys: self.committed_keys.clone(),
                })
            }
        }

        struct ConfigurableMetadataBlockService {
            allocator: Arc<BufferAllocator>,
            corrupt_data: Vec<u8>,
            valid_data: Vec<u8>,
            mode: Mutex<u8>, // 0 = I/O error, 1 = corrupt bincode, 2 = valid metadata
            pending: Mutex<Vec<Box<dyn FnOnce() + Send>>>,
        }

        impl BlockService for ConfigurableMetadataBlockService {
            fn allocate_buffer(&self, max_len: usize) -> Result<OwnedBuffer, Error> {
                Ok(self.allocator.allocate_buffer_sync_owned(max_len))
            }

            fn read_blocks(
                &self,
                _device_offset: u64,
                mut dest_buffer: OwnedBuffer,
                on_complete: Box<dyn FnOnce(Result<OwnedBuffer, Error>) + Send>,
            ) -> Result<(), Error> {
                let mode = *self.mode.lock();
                let len = dest_buffer.len();
                match mode {
                    0 => {
                        self.pending.lock().push(Box::new(move || {
                            drop(dest_buffer);
                            on_complete(Err(anyhow!("simulated metadata block read I/O error")));
                        }));
                    }
                    1 => {
                        dest_buffer.as_mut_ptr_slice().copy_from_slice(&self.corrupt_data[..len]);
                        self.pending.lock().push(Box::new(move || {
                            on_complete(Ok(dest_buffer));
                        }));
                    }
                    _ => {
                        dest_buffer.as_mut_ptr_slice().copy_from_slice(&self.valid_data[..len]);
                        self.pending.lock().push(Box::new(move || {
                            on_complete(Ok(dest_buffer));
                        }));
                    }
                }
                Ok(())
            }
        }

        let valid_metadata =
            BlobMetadata { merkle_leaves: MerkleLeaves::new(), format: BlobFormat::Uncompressed };
        let encoded_valid = serialize_metadata(&valid_metadata);
        let mut valid_data = vec![0u8; BLOCK_SIZE as usize];
        valid_data[..encoded_valid.len()].copy_from_slice(&encoded_valid);
        let corrupt_data = vec![0xFFu8; BLOCK_SIZE as usize];

        let allocator = Arc::new(BufferAllocator::new(
            const { BlockSize::new(BLOCK_SIZE).unwrap() },
            BufferSource::new(BLOCK_SIZE as usize),
        ));
        let service = Arc::new(ConfigurableMetadataBlockService {
            allocator,
            corrupt_data,
            valid_data,
            mode: Mutex::new(0),
            pending: Mutex::new(Vec::new()),
        });
        let slot_in_use = Arc::new(AtomicBool::new(false));
        let committed_keys = Arc::new(Mutex::new(Vec::new()));
        let files = Arc::new(Files::new(
            service.clone(),
            SingleSlotDeliveryHandler {
                slot_in_use: slot_in_use.clone(),
                committed_keys: committed_keys.clone(),
            },
            zx::Port::create(),
        ));

        let data_extents = Extents::try_new([Extent::new(0..BLOCK_SIZE, Some(0))], 0).unwrap();
        let meta_extents =
            Extents::try_new([Extent::new(0..BLOCK_SIZE, Some(BLOCK_SIZE))], 0).unwrap();
        let payload = MappingPayload::Blob {
            stored_size: BLOCK_SIZE,
            uncompressed_size: BLOCK_SIZE,
            data_extents: data_extents.as_ref(),
            metadata_extents: meta_extents.as_ref(),
        };

        let vmo = zx::Vmo::create(65536).unwrap();
        let mut sender = vmo_fifo::SyncSender::<crate::RawMappingCommand>::new(
            vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
            vmo_fifo::Alignment::SIZE_1KIB,
            16,
        )
        .unwrap();
        let receiver =
            Arc::new(vmo_fifo::Receiver::<crate::RawMappingCommand>::new(vmo, 16).unwrap());

        let send_and_process =
            |key: u64,
             sender: &mut vmo_fifo::SyncSender<crate::RawMappingCommand>,
             receiver: &Arc<vmo_fifo::Receiver<crate::RawMappingCommand>>| {
                payload.send_sync(sender, key).unwrap();
                let msg = receiver.claim().unwrap();
                process_mapping_command(msg, receiver, &files).unwrap();
            };

        // 1. Metadata I/O error: `prepare_register_blob` reserves the single slot, and when the
        // block read fails, the captured `BlobRegistration` is dropped and frees the slot.
        *service.mode.lock() = 0;
        send_and_process(80, &mut sender, &receiver);
        assert!(slot_in_use.load(Ordering::SeqCst));
        for cb in std::mem::take(&mut *service.pending.lock()) {
            cb();
        }
        assert!(!slot_in_use.load(Ordering::SeqCst));
        assert!(!files.is_loading(80));
        assert!(!files.is_loaded(80));
        assert!(committed_keys.lock().is_empty());

        // 2. Corrupt bincode deserialization error: `prepare_register_blob` reuses the freed slot,
        // and when deserialization fails, `BlobRegistration` is dropped and frees the slot again.
        *service.mode.lock() = 1;
        send_and_process(81, &mut sender, &receiver);
        assert!(slot_in_use.load(Ordering::SeqCst));
        for cb in std::mem::take(&mut *service.pending.lock()) {
            cb();
        }
        assert!(!slot_in_use.load(Ordering::SeqCst));
        assert!(!files.is_loading(81));
        assert!(!files.is_loaded(81));
        assert!(committed_keys.lock().is_empty());

        // 3. Valid metadata read succeeds using the freed slot and commits registration.
        *service.mode.lock() = 2;
        send_and_process(82, &mut sender, &receiver);
        for cb in std::mem::take(&mut *service.pending.lock()) {
            cb();
        }
        assert!(!slot_in_use.load(Ordering::SeqCst));
        assert!(files.is_loaded(82));
        assert_eq!(&*committed_keys.lock(), &[82]);
    }

    #[fuchsia::test]
    fn test_aligned_read_range_for_page_size_overflow() {
        let extents = Extents::try_new(std::iter::empty::<Extent>(), 0).unwrap();
        let file = File::new(extents, u64::MAX, Transform::None);
        const PAGE_SIZE: BlockSize = BlockSize::SIZE_4KIB;
        assert_eq!(file.aligned_read_range_for_page_size(0..4096, 4096, PAGE_SIZE), None);
    }

    #[fuchsia::test]
    fn test_close_blob_while_metadata_loading_prevents_commit_and_reinsert() {
        struct TrackingRegistration {
            key: u64,
            committed_keys: Arc<Mutex<Vec<u64>>>,
        }
        impl BlobRegistration for TrackingRegistration {
            fn commit(
                self,
                _merkle_leaves: &[[u8; 32]],
                _read_alignment: usize,
            ) -> Result<(), Error> {
                self.committed_keys.lock().push(self.key);
                Ok(())
            }
        }
        struct TrackingDeliveryHandler {
            committed_keys: Arc<Mutex<Vec<u64>>>,
        }
        impl DeliveryHandler for TrackingDeliveryHandler {
            type Request = TestVecBuffer;
            type BlobRegistration = TrackingRegistration;
            fn get_page_request(self: &Arc<Self>, _key: u64, range: Range<u64>) -> Self::Request {
                TestVecBuffer::new_with_range(range).0
            }
            fn prepare_register_blob(
                &self,
                key: u64,
                _max_leaf_bytes: usize,
            ) -> Result<Self::BlobRegistration, Error> {
                Ok(TrackingRegistration { key, committed_keys: self.committed_keys.clone() })
            }
        }

        let metadata =
            BlobMetadata { merkle_leaves: vec![[0x11u8; 32]], format: BlobFormat::Uncompressed };
        let encoded_metadata = serialize_metadata(&metadata);
        let mut device_data = vec![0u8; (2 * BLOCK_SIZE) as usize];
        device_data[BLOCK_SIZE as usize..BLOCK_SIZE as usize + encoded_metadata.len()]
            .copy_from_slice(&encoded_metadata);

        let service = DelayedBlockService::new(device_data);
        let committed_keys = Arc::new(Mutex::new(Vec::new()));
        let files = Arc::new(Files::new(
            service.clone(),
            TrackingDeliveryHandler { committed_keys: committed_keys.clone() },
            zx::Port::create(),
        ));

        // Pre-populate key 20 as already loaded so we also test re-mapping an already-loaded key
        // followed by CloseBlob while the new metadata read is in flight.
        let initial_extents = Extents::try_new([Extent::new(0..BLOCK_SIZE, Some(0))], 0).unwrap();
        files.insert(20, Arc::new(File::new(initial_extents, BLOCK_SIZE, Transform::None)));
        assert!(files.is_loaded(20));

        let data_extents = Extents::try_new([Extent::new(0..BLOCK_SIZE, Some(0))], 0).unwrap();
        let meta_extents =
            Extents::try_new([Extent::new(0..BLOCK_SIZE, Some(BLOCK_SIZE))], 0).unwrap();
        let payload = MappingPayload::Blob {
            stored_size: BLOCK_SIZE,
            uncompressed_size: BLOCK_SIZE,
            data_extents: data_extents.as_ref(),
            metadata_extents: meta_extents.as_ref(),
        };

        let vmo = zx::Vmo::create(65536).unwrap();
        let mut sender = vmo_fifo::SyncSender::<crate::RawMappingCommand>::new(
            vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
            vmo_fifo::Alignment::SIZE_1KIB,
            16,
        )
        .unwrap();
        let receiver =
            Arc::new(vmo_fifo::Receiver::<crate::RawMappingCommand>::new(vmo, 16).unwrap());

        for key in [10u64, 20u64] {
            payload.send_sync(&mut sender, key).unwrap();
            let msg = receiver.claim().unwrap();
            process_mapping_command(msg, &receiver, &files).unwrap();
            if key == 10 {
                assert!(files.is_loading(key));
            } else {
                assert!(files.is_loaded(key));
            }

            // Close the blob before its metadata read completes.
            sender.push(RawMappingCommand::close(key)).unwrap();
            let close_msg = receiver.claim().unwrap();
            process_mapping_command(close_msg, &receiver, &files).unwrap();
            assert!(!files.is_loading(key));
            assert!(!files.is_loaded(key));
        }

        // Complete both pending metadata reads; neither closed key may be registered or
        // re-inserted into `files`.
        service.wait_and_trigger_sync();
        assert!(committed_keys.lock().is_empty());
        assert!(!files.is_loaded(10));
        assert!(!files.is_loaded(20));
    }

    #[fuchsia::test]
    async fn test_remap_same_key_without_close_blob_and_commit_failure() {
        struct ControlledRegistration {
            key: u64,
            fail_commit: Option<Option<zx::Status>>,
            committed: Arc<Mutex<Vec<(u64, Vec<[u8; 32]>)>>>,
        }
        impl BlobRegistration for ControlledRegistration {
            fn commit(
                self,
                merkle_leaves: &[[u8; 32]],
                _read_alignment: usize,
            ) -> Result<(), Error> {
                if let Some(status) = self.fail_commit {
                    let key = self.key;
                    let msg = format!("simulated registration commit failure for key {key}");
                    return match status {
                        Some(status) => Err(Error::from(status).context(msg)),
                        None => Err(anyhow!(msg)),
                    };
                }
                self.committed.lock().push((self.key, merkle_leaves.to_vec()));
                Ok(())
            }
        }
        struct ControlledDeliveryHandler {
            fail_prepare: Mutex<Option<zx::Status>>,
            fail_commit: Mutex<Option<Option<zx::Status>>>,
            committed: Arc<Mutex<Vec<(u64, Vec<[u8; 32]>)>>>,
            failed: Arc<Mutex<Vec<(u64, zx::Status)>>>,
            unregistered: Arc<Mutex<Vec<u64>>>,
        }
        impl DeliveryHandler for ControlledDeliveryHandler {
            type Request = TestVecBuffer;
            type BlobRegistration = ControlledRegistration;
            fn get_page_request(self: &Arc<Self>, _key: u64, range: Range<u64>) -> Self::Request {
                TestVecBuffer::new_with_range(range).0
            }
            fn prepare_register_blob(
                &self,
                key: u64,
                _max_leaf_bytes: usize,
            ) -> Result<Self::BlobRegistration, Error> {
                if let Some(status) = *self.fail_prepare.lock() {
                    return Err(Error::from(status).context(format!(
                        "simulated prepare_register_blob failure for key {key}"
                    )));
                }
                Ok(ControlledRegistration {
                    key,
                    fail_commit: *self.fail_commit.lock(),
                    committed: self.committed.clone(),
                })
            }
            fn fail_blob(&self, key: u64, status: zx::Status) {
                self.failed.lock().push((key, status));
            }
            fn unregister_file(&self, key: u64) {
                self.unregistered.lock().push(key);
            }
        }

        struct PerReadBlockService {
            allocator: Arc<BufferAllocator>,
            data: Vec<u8>,
            pending:
                Mutex<Vec<(u64, OwnedBuffer, Box<dyn FnOnce(Result<OwnedBuffer, Error>) + Send>)>>,
        }
        impl BlockService for PerReadBlockService {
            fn allocate_buffer(&self, max_len: usize) -> Result<OwnedBuffer, Error> {
                Ok(self.allocator.allocate_buffer_sync_owned(max_len))
            }
            fn read_blocks(
                &self,
                device_offset: u64,
                dest_buffer: OwnedBuffer,
                on_complete: Box<dyn FnOnce(Result<OwnedBuffer, Error>) + Send>,
            ) -> Result<(), Error> {
                self.pending.lock().push((device_offset, dest_buffer, on_complete));
                Ok(())
            }
        }
        impl PerReadBlockService {
            fn complete_at(&self, index: usize, ok: bool) {
                let (device_offset, mut buf, cb) = self.pending.lock().remove(index);
                if ok {
                    let start = device_offset as usize;
                    let len = buf.len();
                    buf.as_mut_ptr_slice().copy_from_slice(&self.data[start..start + len]);
                    cb(Ok(buf));
                } else {
                    drop(buf);
                    cb(Err(anyhow!("simulated metadata read failure")));
                }
            }
        }

        let meta_1 =
            BlobMetadata { merkle_leaves: vec![[0xAAu8; 32]], format: BlobFormat::Uncompressed };
        let meta_2 =
            BlobMetadata { merkle_leaves: vec![[0xBBu8; 32]], format: BlobFormat::Uncompressed };
        let encoded_1 = serialize_metadata(&meta_1);
        let encoded_2 = serialize_metadata(&meta_2);
        let mut device_data = vec![0u8; (4 * BLOCK_SIZE) as usize];
        device_data[BLOCK_SIZE as usize..BLOCK_SIZE as usize + encoded_1.len()]
            .copy_from_slice(&encoded_1);
        device_data[(2 * BLOCK_SIZE) as usize..(2 * BLOCK_SIZE) as usize + encoded_2.len()]
            .copy_from_slice(&encoded_2);

        let allocator = Arc::new(BufferAllocator::new(
            const { BlockSize::new(BLOCK_SIZE).unwrap() },
            BufferSource::new((8 * BLOCK_SIZE) as usize),
        ));
        let service = Arc::new(PerReadBlockService {
            allocator,
            data: device_data,
            pending: Mutex::new(Vec::new()),
        });
        let committed = Arc::new(Mutex::new(Vec::new()));
        let failed = Arc::new(Mutex::new(Vec::new()));
        let unregistered = Arc::new(Mutex::new(Vec::new()));
        let files = Arc::new(Files::new(
            service.clone(),
            ControlledDeliveryHandler {
                fail_prepare: Mutex::new(None),
                fail_commit: Mutex::new(None),
                committed: committed.clone(),
                failed: failed.clone(),
                unregistered: unregistered.clone(),
            },
            zx::Port::create(),
        ));

        let vmo = zx::Vmo::create(65536).unwrap();
        let mut sender = vmo_fifo::SyncSender::<crate::RawMappingCommand>::new(
            vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
            vmo_fifo::Alignment::SIZE_1KIB,
            16,
        )
        .unwrap();
        let receiver =
            Arc::new(vmo_fifo::Receiver::<crate::RawMappingCommand>::new(vmo, 16).unwrap());

        let send_mapping = |key: u64,
                            meta_block: u64,
                            stored_size: u64,
                            sender: &mut vmo_fifo::SyncSender<crate::RawMappingCommand>,
                            receiver: &Arc<vmo_fifo::Receiver<crate::RawMappingCommand>>|
         -> Result<(), Error> {
            let data_extents = Extents::try_new([Extent::new(0..BLOCK_SIZE, Some(0))], 0).unwrap();
            let meta_extents =
                Extents::try_new([Extent::new(0..BLOCK_SIZE, Some(meta_block * BLOCK_SIZE))], 0)
                    .unwrap();
            MappingPayload::Blob {
                stored_size,
                uncompressed_size: stored_size,
                data_extents: data_extents.as_ref(),
                metadata_extents: meta_extents.as_ref(),
            }
            .send_sync(sender, key)
            .unwrap();
            let msg = receiver.claim().unwrap();
            process_mapping_command(msg, receiver, &files)
        };

        // 1. Re-mapping `Mappings #1 -> Mappings #2` on key 100 without `CloseBlob`, where `#1`
        // completes before `#2`: `#1` must be ignored and queued page requests + `wait_for_file`
        // waiters must remain attached until `#2` completes.
        send_mapping(100, 1, 3 * BLOCK_SIZE, &mut sender, &receiver).unwrap();
        files.handle_page_request(100, 0..BLOCK_SIZE);
        let mut waiter_100 = std::pin::pin!(files.wait_for_file(100));
        assert!(futures::poll!(&mut waiter_100).is_pending());
        send_mapping(100, 2, 4 * BLOCK_SIZE, &mut sender, &receiver).unwrap();
        assert_eq!(service.pending.lock().len(), 2);

        // Complete `#1` first; it must not commit or resolve the waiter.
        service.complete_at(0, true);
        assert!(committed.lock().is_empty());
        assert!(files.is_loading(100));
        assert!(files.has_queued_page_requests(100));
        assert!(futures::poll!(&mut waiter_100).is_pending());

        // Complete `#2`; it must commit `meta_2`, move the queued page request to
        // `deferred_page_requests`, and resolve the waiter with `2 * BLOCK_SIZE`.
        service.complete_at(0, true);
        assert!(files.is_loaded(100));
        assert_eq!(&*committed.lock(), &[(100, vec![[0xBBu8; 32]])]);
        assert_eq!(files.deferred_page_requests.lock().len(), 1);
        files.deferred_page_requests.lock().clear();
        let loaded_100 = waiter_100.await.unwrap();
        assert_eq!(loaded_100.uncompressed_size(), 4 * BLOCK_SIZE);

        // 2. Re-mapping `Mappings #1 -> Mappings #2` on key 101 without `CloseBlob`, where `#1`
        // fails while `#2` is in flight, and also where `#2` completes before `#1`:
        committed.lock().clear();
        send_mapping(101, 1, 3 * BLOCK_SIZE, &mut sender, &receiver).unwrap();
        send_mapping(101, 2, 4 * BLOCK_SIZE, &mut sender, &receiver).unwrap();
        // Fail `#1` while `#2` is still loading; `#2` must remain loading without failing or
        // unregistering.
        service.complete_at(0, false);
        assert!(files.is_loading(101));
        assert!(unregistered.lock().is_empty());
        assert!(failed.lock().is_empty());
        // Complete `#2`.
        service.complete_at(0, true);
        assert!(files.is_loaded(101));
        assert_eq!(files.get_file(101).unwrap().uncompressed_size(), 4 * BLOCK_SIZE);

        // Now test `#2` completing BEFORE `#1` on key 102:
        committed.lock().clear();
        send_mapping(102, 1, 3 * BLOCK_SIZE, &mut sender, &receiver).unwrap();
        send_mapping(102, 2, 4 * BLOCK_SIZE, &mut sender, &receiver).unwrap();
        // Complete `#2` (index 1) first, then complete `#1` (index 0): `#1` must not overwrite `#2`.
        service.complete_at(1, true);
        assert_eq!(files.get_file(102).unwrap().uncompressed_size(), 4 * BLOCK_SIZE);
        service.complete_at(0, true);
        assert_eq!(files.get_file(102).unwrap().uncompressed_size(), 4 * BLOCK_SIZE);
        assert_eq!(&*committed.lock(), &[(102, vec![[0xBBu8; 32]])]);

        // 3. `prepare_register_blob` failing on an unmapped/loading key must transition `key` to
        // `FileState::Failed` and call `fail_blob`, while overwriting already-loaded key 102 skips
        // `prepare_register_blob`.
        *files.delivery_handler().fail_prepare.lock() = Some(zx::Status::NO_MEMORY);
        assert!(send_mapping(104, 1, 3 * BLOCK_SIZE, &mut sender, &receiver).is_err());
        assert!(!files.is_loading(104));
        assert!(!files.is_loaded(104));
        assert_eq!(files.failed_status(104), Some(zx::Status::NO_MEMORY));
        assert_eq!(&*failed.lock(), &[(104, zx::Status::NO_MEMORY)]);
        let err_104 = files.wait_for_file(104).await.err().expect("wait_for_file should fail");
        assert_eq!(err_104.downcast_ref::<zx::Status>(), Some(&zx::Status::NO_MEMORY));
        send_mapping(102, 1, 3 * BLOCK_SIZE, &mut sender, &receiver).unwrap();
        service.complete_at(0, true);
        *files.delivery_handler().fail_prepare.lock() = None;
        assert!(files.is_loaded(102));
        assert_eq!(files.get_file(102).unwrap().uncompressed_size(), 3 * BLOCK_SIZE);

        // `CANCELED` from `prepare_register_blob` drops the guard (`abort_loading`) instead of
        // marking `key` failed or pushing `FailBlob` during shutdown.
        failed.lock().clear();
        *files.delivery_handler().fail_prepare.lock() = Some(zx::Status::CANCELED);
        assert!(send_mapping(105, 1, 3 * BLOCK_SIZE, &mut sender, &receiver).is_err());
        *files.delivery_handler().fail_prepare.lock() = None;
        assert!(!files.is_loading(105));
        assert_eq!(files.failed_status(105), None);
        assert!(failed.lock().is_empty());
        assert_eq!(&*unregistered.lock(), &[105]);
        unregistered.lock().clear();

        // 4. `registration.commit` failing in `commit_loading` on key 103 must transition `key` to
        // `FileState::Failed`, fail `wait_for_file`, and call `fail_blob(103, BAD_STATE)` for
        // untyped errors, while preserving explicit wrapped `zx::Status` values.
        failed.lock().clear();
        *files.delivery_handler().fail_commit.lock() = Some(None);
        send_mapping(103, 1, 3 * BLOCK_SIZE, &mut sender, &receiver).expect("send_mapping failed");
        let mut waiter_103 = std::pin::pin!(files.wait_for_file(103));
        assert!(futures::poll!(&mut waiter_103).is_pending());
        service.complete_at(0, true);
        *files.delivery_handler().fail_commit.lock() = None;
        assert!(!files.is_loading(103));
        assert!(!files.is_loaded(103));
        assert_eq!(files.failed_status(103), Some(zx::Status::BAD_STATE));
        assert!(unregistered.lock().is_empty());
        assert_eq!(&*failed.lock(), &[(103, zx::Status::BAD_STATE)]);
        let err_103 = waiter_103.await.err().expect("wait_for_file should fail on commit error");
        assert_eq!(err_103.downcast_ref::<zx::Status>(), Some(&zx::Status::BAD_STATE));
        let subsequent_err = files
            .wait_for_file(103)
            .await
            .err()
            .expect("subsequent wait_for_file must fail immediately");
        assert_eq!(subsequent_err.downcast_ref::<zx::Status>(), Some(&zx::Status::BAD_STATE));

        failed.lock().clear();
        *files.delivery_handler().fail_commit.lock() = Some(Some(zx::Status::NO_SPACE));
        send_mapping(106, 1, 3 * BLOCK_SIZE, &mut sender, &receiver).expect("send_mapping failed");
        service.complete_at(0, true);
        *files.delivery_handler().fail_commit.lock() = None;
        assert_eq!(files.failed_status(106), Some(zx::Status::NO_SPACE));
        assert_eq!(&*failed.lock(), &[(106, zx::Status::NO_SPACE)]);

        // `CANCELED` from `registration.commit` calls `abort_loading` instead of recording
        // `Failed` or pushing `FailBlob` onto a shutting-down FIFO.
        failed.lock().clear();
        unregistered.lock().clear();
        *files.delivery_handler().fail_commit.lock() = Some(Some(zx::Status::CANCELED));
        send_mapping(107, 1, 3 * BLOCK_SIZE, &mut sender, &receiver).expect("send_mapping failed");
        service.complete_at(0, true);
        *files.delivery_handler().fail_commit.lock() = None;
        assert!(!files.is_loading(107));
        assert_eq!(files.failed_status(107), None);
        assert!(failed.lock().is_empty());
        assert_eq!(&*unregistered.lock(), &[107]);
    }

    struct TrackingRegistration {
        registered_alignments: Arc<Mutex<Vec<usize>>>,
        lifecycle_events: Arc<Mutex<Vec<&'static str>>>,
        fail_commit: bool,
    }

    impl BlobRegistration for TrackingRegistration {
        fn commit(self, _merkle_leaves: &[[u8; 32]], read_alignment: usize) -> Result<(), Error> {
            if self.fail_commit {
                bail!("Simulated registration commit failure");
            }
            self.registered_alignments.lock().push(read_alignment);
            Ok(())
        }
    }

    impl Drop for TrackingRegistration {
        fn drop(&mut self) {
            self.lifecycle_events.lock().push("drop_registration");
        }
    }

    #[derive(Default)]
    struct TrackingDeliveryHandler {
        registered_alignments: Arc<Mutex<Vec<usize>>>,
        lifecycle_events: Arc<Mutex<Vec<&'static str>>>,
        prepared_registrations: AtomicUsize,
        fail_next_registration_commit: AtomicBool,
        unregister_count: AtomicUsize,
        failed_blobs: Mutex<Vec<(u64, zx::Status)>>,
        on_fail_blob: Mutex<Option<Box<dyn FnMut(u64, zx::Status) + Send>>>,
        unknown_keys: Mutex<std::collections::HashSet<u64>>,
        page_requests: Mutex<VecDeque<TestVecBuffer>>,
        child_page_requests: Mutex<VecDeque<TestVecBuffer>>,
    }

    impl DeliveryHandler for TrackingDeliveryHandler {
        type Request = TestVecBuffer;
        type BlobRegistration = TrackingRegistration;

        fn get_page_request(self: &Arc<Self>, _key: u64, range: Range<u64>) -> Self::Request {
            self.page_requests
                .lock()
                .pop_front()
                .unwrap_or_else(|| TestVecBuffer::new_with_range(range).0)
        }

        fn get_child_page_request(
            self: &Arc<Self>,
            _child_key: u64,
            _child_target_offset: u64,
            parent_byte_range: Range<u64>,
        ) -> Self::Request {
            self.child_page_requests
                .lock()
                .pop_front()
                .unwrap_or_else(|| TestVecBuffer::new_with_range(parent_byte_range).0)
        }

        fn prepare_register_blob(
            &self,
            _key: u64,
            _max_leaf_bytes: usize,
        ) -> Result<Self::BlobRegistration, Error> {
            self.prepared_registrations.fetch_add(1, Ordering::SeqCst);
            Ok(TrackingRegistration {
                registered_alignments: Arc::clone(&self.registered_alignments),
                lifecycle_events: Arc::clone(&self.lifecycle_events),
                fail_commit: self.fail_next_registration_commit.swap(false, Ordering::SeqCst),
            })
        }

        fn fail_blob(&self, key: u64, status: zx::Status) {
            self.failed_blobs.lock().push((key, status));
            if let Some(cb) = self.on_fail_blob.lock().as_mut() {
                cb(key, status);
            }
        }

        fn is_known_key(&self, key: u64) -> bool {
            !self.unknown_keys.lock().contains(&key)
        }

        fn unregister_file(&self, _key: u64) {
            self.lifecycle_events.lock().push("unregister_file");
            self.unregister_count.fetch_add(1, Ordering::SeqCst);
        }
    }

    struct TestMappingFifo {
        sender: vmo_fifo::AsyncSender<crate::RawMappingCommand>,
        receiver: Arc<vmo_fifo::Receiver<crate::RawMappingCommand>>,
    }

    impl TestMappingFifo {
        fn new() -> Self {
            let vmo = zx::Vmo::create(65536).expect("create VMO failed");
            let sender = vmo_fifo::AsyncSender::<crate::RawMappingCommand>::new(
                vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("duplicate VMO failed"),
                vmo_fifo::Alignment::SIZE_1KIB,
                16,
            )
            .expect("create AsyncSender failed");
            let receiver = Arc::new(
                vmo_fifo::Receiver::<crate::RawMappingCommand>::new(vmo, 16)
                    .expect("create Receiver failed"),
            );
            Self { sender, receiver }
        }

        async fn push_extents_mapping(
            &mut self,
            key: u64,
            data_extents: &Extents,
            meta_extents: &Extents,
            stored_size: u64,
        ) -> u64 {
            MappingPayload::Blob {
                stored_size,
                uncompressed_size: stored_size,
                data_extents: data_extents.as_ref(),
                metadata_extents: meta_extents.as_ref(),
            }
            .send_async(&mut self.sender, key)
            .await
            .expect("send_async failed")
        }

        async fn push_mapping(
            &mut self,
            key: u64,
            data_block: u64,
            meta_block: u64,
            stored_size: u64,
        ) -> u64 {
            let data_extents =
                Extents::try_new([Extent::new(0..BLOCK_SIZE, Some(data_block * BLOCK_SIZE))], 0)
                    .expect("data extents");
            let meta_extents =
                Extents::try_new([Extent::new(0..BLOCK_SIZE, Some(meta_block * BLOCK_SIZE))], 0)
                    .expect("meta extents");
            self.push_extents_mapping(key, &data_extents, &meta_extents, stored_size).await
        }

        async fn push_close(&mut self, key: u64) -> u64 {
            self.sender.push(RawMappingCommand::close(key)).await.expect("push CloseBlob failed")
        }

        async fn push_child_mapping(
            &mut self,
            key: u64,
            parent_key: u64,
            parent_offset: u64,
            stored_size: u64,
        ) -> u64 {
            let extents = Extents::try_new([Extent::new(0..stored_size, Some(parent_offset))], 0)
                .expect("child extents");
            MappingPayload::Child { parent_key, stored_size, data_extents: extents.as_ref() }
                .send_async(&mut self.sender, key)
                .await
                .expect("send_async Child failed")
        }

        fn try_process_next<S, D>(&self, files: &Arc<Files<S, D>>) -> Result<(), Error>
        where
            S: BlockService + ?Sized + 'static,
            D: DeliveryHandler,
        {
            let msg = self.receiver.claim().expect("claim failed");
            process_mapping_command(msg, &self.receiver, files)
        }

        fn process_next<S, D>(&self, files: &Arc<Files<S, D>>)
        where
            S: BlockService + ?Sized + 'static,
            D: DeliveryHandler,
        {
            self.try_process_next(files).expect("process_mapping_command failed");
        }
    }

    #[fuchsia::test]
    async fn test_overwrite_keeps_old_file_and_retires_slot_after_in_flight_read() {
        let blob_key = 55;
        let old_data = vec![0xAAu8; BLOCK_SIZE as usize];
        let new_data = vec![0xBBu8; BLOCK_SIZE as usize];

        let metadata =
            BlobMetadata { merkle_leaves: MerkleLeaves::new(), format: BlobFormat::Uncompressed };
        let encoded_metadata = serialize_metadata(&metadata);

        // Layout on mock device:
        // Block 0: old data (0xAA), Block 1: old metadata
        // Block 2: new data (0xBB), Block 3: new metadata
        let mut device_data = vec![0u8; (4 * BLOCK_SIZE) as usize];
        device_data[..BLOCK_SIZE as usize].copy_from_slice(&old_data);
        device_data[BLOCK_SIZE as usize..BLOCK_SIZE as usize + encoded_metadata.len()]
            .copy_from_slice(&encoded_metadata);
        device_data[(2 * BLOCK_SIZE) as usize..(3 * BLOCK_SIZE) as usize]
            .copy_from_slice(&new_data);
        device_data[(3 * BLOCK_SIZE) as usize..(3 * BLOCK_SIZE) as usize + encoded_metadata.len()]
            .copy_from_slice(&encoded_metadata);

        let service = DelayedBlockService::new(device_data);
        let (req1, rx1) = TestVecBuffer::new_with_range(0..BLOCK_SIZE);
        let (req2, rx2) = TestVecBuffer::new_with_range(0..BLOCK_SIZE);
        let (req3, rx3) = TestVecBuffer::new_with_range(0..BLOCK_SIZE);

        let handler = TrackingDeliveryHandler {
            page_requests: Mutex::new(VecDeque::from([req1, req2, req3])),
            ..Default::default()
        };
        let files = Arc::new(Files::new(service.clone(), handler, zx::Port::create()));
        let _pager_thread = files.spawn_pager_thread("pager");
        let mut fifo = TestMappingFifo::new();

        // Load the initial mapping (blocks 0 and 1).
        let slot0 = fifo.push_mapping(blob_key, 0, 1, BLOCK_SIZE).await;
        let mut wait_slot0 = pin!(fifo.sender.wait_until_popped(slot0));
        fifo.process_next(&files);
        assert!(futures::poll!(&mut wait_slot0).is_pending());
        service.wait_and_trigger_sync();
        wait_slot0.await.expect("initial mapping slot should pop once loaded");
        assert_eq!(
            *files.delivery_handler.registered_alignments.lock(),
            vec![DEFAULT_VERIFICATION_ALIGNMENT as usize]
        );

        // Start an in-flight block read on `old_file` without completing it yet.
        files.handle_page_request(blob_key, 0..BLOCK_SIZE);
        assert_eq!(service.pending.lock().len(), 1);

        // Push and process the overwrite mapping (blocks 2 and 3) synchronously: `old_file` must
        // remain `Loaded` while the overwrite's metadata read is in flight, and `slot1` must stay
        // unpopped.
        let slot1 = fifo.push_mapping(blob_key, 2, 3, BLOCK_SIZE).await;
        let mut wait_slot1 = pin!(fifo.sender.wait_until_popped(slot1));
        fifo.process_next(&files);
        assert!(files.is_loaded(blob_key));
        assert!(futures::poll!(&mut wait_slot1).is_pending());
        assert_eq!(service.pending.lock().len(), 2);

        // A page request arriving while the overwrite's metadata read is in flight is served
        // immediately by `old_file` without blocking in a loading queue.
        files.handle_page_request(blob_key, 0..BLOCK_SIZE);
        assert_eq!(service.pending.lock().len(), 3);

        // Complete the overwrite's metadata read (index 1 in `service.pending`) while leaving both
        // data reads on `old_file` (indices 0 and 2) in flight.
        {
            let cb = service.pending.lock().remove(1);
            cb();
        }
        // `new_file` is now installed, `prepare_register_blob` / `commit` were not called a second
        // time, and `slot1` is still unpopped because `old_file` has two in-flight data reads.
        assert_eq!(files.delivery_handler.prepared_registrations.load(Ordering::SeqCst), 1);
        assert_eq!(
            *files.delivery_handler.registered_alignments.lock(),
            vec![DEFAULT_VERIFICATION_ALIGNMENT as usize]
        );
        assert_eq!(files.delivery_handler.unregister_count.load(Ordering::SeqCst), 0);
        assert!(futures::poll!(&mut wait_slot1).is_pending());

        // Complete the two in-flight data reads on `old_file`; once both finish, `old_file` drops
        // and retires `slot1`.
        service.wait_and_trigger_sync();
        assert_eq!(rx1.output(), old_data);
        assert_eq!(rx2.output(), old_data);
        wait_slot1.await.expect("overwrite slot should pop once in-flight reads on old_file end");

        // Subsequent page requests read from `new_file`.
        files.handle_page_request(blob_key, 0..BLOCK_SIZE);
        service.wait_and_trigger_sync();
        assert_eq!(rx3.wait_for_commits(1), vec![(0, BLOCK_SIZE as usize)]);
        assert_eq!(rx3.output(), new_data);
    }

    #[fuchsia::test]
    async fn test_overwrite_during_in_flight_metadata_read_carries_over_requests() {
        let blob_key = 77;
        let old_data = vec![0x11u8; BLOCK_SIZE as usize];
        let new_data = vec![0x22u8; BLOCK_SIZE as usize];

        let metadata =
            BlobMetadata { merkle_leaves: MerkleLeaves::new(), format: BlobFormat::Uncompressed };
        let encoded_metadata = serialize_metadata(&metadata);

        // Block 0: old data (0x11), Block 1: old metadata
        // Block 2: new data (0x22), Block 3: new metadata
        let mut device_data = vec![0u8; (4 * BLOCK_SIZE) as usize];
        device_data[..BLOCK_SIZE as usize].copy_from_slice(&old_data);
        device_data[BLOCK_SIZE as usize..BLOCK_SIZE as usize + encoded_metadata.len()]
            .copy_from_slice(&encoded_metadata);
        device_data[(2 * BLOCK_SIZE) as usize..(3 * BLOCK_SIZE) as usize]
            .copy_from_slice(&new_data);
        device_data[(3 * BLOCK_SIZE) as usize..(3 * BLOCK_SIZE) as usize + encoded_metadata.len()]
            .copy_from_slice(&encoded_metadata);

        let service = DelayedBlockService::new(device_data);
        let (req1, rx1) = TestVecBuffer::new_with_range(0..BLOCK_SIZE);
        let (req2, rx2) = TestVecBuffer::new_with_range(0..BLOCK_SIZE);

        let handler = TrackingDeliveryHandler {
            page_requests: Mutex::new(VecDeque::from([req1, req2])),
            ..Default::default()
        };
        let files = Arc::new(Files::new(service.clone(), handler, zx::Port::create()));
        let _pager_thread = files.spawn_pager_thread("pager");
        let mut fifo = TestMappingFifo::new();

        // Start the initial mapping (blocks 0 and 1) and queue a page request while its metadata
        // read is still in flight.
        let slot0 = fifo.push_mapping(blob_key, 0, 1, BLOCK_SIZE).await;
        fifo.process_next(&files);
        files.handle_page_request(blob_key, 0..BLOCK_SIZE);

        // Push and process the overwrite mapping (blocks 2 and 3) while the first metadata read is
        // still in flight, then queue a second page request.
        let slot1 = fifo.push_mapping(blob_key, 2, 3, BLOCK_SIZE).await;
        fifo.process_next(&files);
        files.handle_page_request(blob_key, 0..BLOCK_SIZE);
        assert_eq!(service.pending.lock().len(), 2);

        // Complete the first metadata read; because its generation was superseded, it must skip
        // `register_blob` and `commit` and retire `slot0`.
        {
            let cb = service.pending.lock().remove(0);
            cb();
        }
        fifo.sender.wait_until_popped(slot0).await.expect("slot0 should pop");
        assert!(files.delivery_handler.registered_alignments.lock().is_empty());

        // Complete the second metadata read (`register_blob` is now committed once for the
        // replacement file while `prepare_register_blob` ran twice across both `Loading` opens),
        // then wait for `PagerThread` to submit both data reads and complete them.
        service.wait_and_trigger_sync();
        fifo.sender.wait_until_popped(slot1).await.expect("slot1 should pop");
        assert_eq!(files.delivery_handler.prepared_registrations.load(Ordering::SeqCst), 2);
        assert_eq!(
            *files.delivery_handler.registered_alignments.lock(),
            vec![DEFAULT_VERIFICATION_ALIGNMENT as usize]
        );
        service.wait_for_pending(2);
        service.wait_and_trigger_sync();

        assert_eq!(rx1.wait_for_commits(1), vec![(0, BLOCK_SIZE as usize)]);
        assert_eq!(rx1.output(), new_data);
        assert_eq!(rx2.wait_for_commits(1), vec![(0, BLOCK_SIZE as usize)]);
        assert_eq!(rx2.output(), new_data);
    }

    #[fuchsia::test]
    async fn test_close_blob_cancels_in_flight_metadata_read_and_waits_for_in_flight_reads() {
        let blob_key = 78;
        let data = vec![0xCCu8; BLOCK_SIZE as usize];
        let metadata =
            BlobMetadata { merkle_leaves: MerkleLeaves::new(), format: BlobFormat::Uncompressed };
        let encoded_metadata = serialize_metadata(&metadata);
        let mut device_data = vec![0u8; (2 * BLOCK_SIZE) as usize];
        device_data[..BLOCK_SIZE as usize].copy_from_slice(&data);
        device_data[BLOCK_SIZE as usize..BLOCK_SIZE as usize + encoded_metadata.len()]
            .copy_from_slice(&encoded_metadata);

        let service = DelayedBlockService::new(device_data);
        let (req1, rx1) = TestVecBuffer::new_with_range(0..BLOCK_SIZE);
        let handler = TrackingDeliveryHandler {
            page_requests: Mutex::new(VecDeque::from([req1])),
            ..Default::default()
        };
        let files = Arc::new(Files::new(service.clone(), handler, zx::Port::create()));
        let mut fifo = TestMappingFifo::new();

        // 1. Start an initial mapping; its metadata read is now pending on disk.
        let _ = fifo.push_mapping(blob_key, 0, 1, BLOCK_SIZE).await;
        fifo.process_next(&files);
        assert!(files.is_loading(blob_key));

        // Process `CloseBlob` while the metadata read is in flight. Because the initial `Mappings`
        // command's `SlotGuard` is held by `LoadingFileGuard` until the in-flight metadata read
        // finishes, `close_slot1` remains unpopped until the metadata read completes.
        let close_slot1 = fifo.push_close(blob_key).await;
        let mut wait_close1 = pin!(fifo.sender.wait_until_popped(close_slot1));
        fifo.process_next(&files);
        assert!(!files.is_loading(blob_key));
        assert!(futures::poll!(&mut wait_close1).is_pending());

        // Complete the metadata read; `commit` must not re-insert the closed file, and both slots
        // now retire.
        service.wait_and_trigger_sync();
        assert!(!files.is_loading(blob_key));
        assert!(!files.is_loaded(blob_key));
        wait_close1
            .await
            .expect("close_slot1 should pop once the in-flight metadata read completes");

        // 2. Load the blob, start an in-flight data read, and verify `CloseBlob`'s slot stays
        // unpopped until the in-flight data read finishes.
        let _ = fifo.push_mapping(blob_key, 0, 1, BLOCK_SIZE).await;
        fifo.process_next(&files);
        service.wait_and_trigger_sync();
        assert!(files.is_loaded(blob_key));

        files.handle_page_request(blob_key, 0..BLOCK_SIZE);
        assert_eq!(service.pending.lock().len(), 1);

        let close_slot2 = fifo.push_close(blob_key).await;
        let mut wait_close2 = pin!(fifo.sender.wait_until_popped(close_slot2));
        fifo.process_next(&files);
        assert!(!files.is_loaded(blob_key));
        assert!(futures::poll!(&mut wait_close2).is_pending());

        service.wait_and_trigger_sync();
        assert_eq!(rx1.output(), data);
        wait_close2.await.expect("close_slot2 should pop once in-flight read completes");
    }

    #[fuchsia::test]
    async fn test_superseded_or_failed_overwrite_holds_slot_until_old_file_read_completes() {
        let blob_key = 79;
        let old_data = vec![0xAAu8; BLOCK_SIZE as usize];
        let new_data = vec![0xBBu8; BLOCK_SIZE as usize];
        let metadata =
            BlobMetadata { merkle_leaves: MerkleLeaves::new(), format: BlobFormat::Uncompressed };
        let encoded_metadata = serialize_metadata(&metadata);

        // Block 0: old data, Block 1: valid metadata, Block 2: new data, Block 3: valid metadata,
        // Block 4: corrupt metadata (0xFF bytes).
        let mut device_data = vec![0u8; (5 * BLOCK_SIZE) as usize];
        device_data[..BLOCK_SIZE as usize].copy_from_slice(&old_data);
        device_data[BLOCK_SIZE as usize..BLOCK_SIZE as usize + encoded_metadata.len()]
            .copy_from_slice(&encoded_metadata);
        device_data[(2 * BLOCK_SIZE) as usize..(3 * BLOCK_SIZE) as usize]
            .copy_from_slice(&new_data);
        device_data[(3 * BLOCK_SIZE) as usize..(3 * BLOCK_SIZE) as usize + encoded_metadata.len()]
            .copy_from_slice(&encoded_metadata);
        device_data[(4 * BLOCK_SIZE) as usize..].fill(0xFF);

        let service = DelayedBlockService::new(device_data);
        let (req1, rx1) = TestVecBuffer::new_with_range(0..BLOCK_SIZE);
        let (req2, rx2) = TestVecBuffer::new_with_range(0..BLOCK_SIZE);
        let handler = TrackingDeliveryHandler {
            page_requests: Mutex::new(VecDeque::from([req1, req2])),
            ..Default::default()
        };
        let files = Arc::new(Files::new(service.clone(), handler, zx::Port::create()));
        let mut fifo = TestMappingFifo::new();

        // Case 1: Overwrite superseded by `CloseBlob` while `old_file` still has an in-flight read.
        let _ = fifo.push_mapping(blob_key, 0, 1, BLOCK_SIZE).await;
        fifo.process_next(&files);
        service.wait_and_trigger_sync();
        assert!(files.is_loaded(blob_key));

        // Start an in-flight data read on `old_file` (pending index 0).
        files.handle_page_request(blob_key, 0..BLOCK_SIZE);
        assert_eq!(service.pending.lock().len(), 1);

        // Push Overwrite 1 (pending index 1 = metadata read for Overwrite 1), then supersede it
        // with `CloseBlob`.
        let overwrite_slot1 = fifo.push_mapping(blob_key, 2, 3, BLOCK_SIZE).await;
        fifo.process_next(&files);
        assert_eq!(service.pending.lock().len(), 2);

        let close_slot = fifo.push_close(blob_key).await;
        fifo.process_next(&files);
        assert!(!files.is_loaded(blob_key));

        // Complete Overwrite 1's superseded metadata read BEFORE `old_file`'s data read finishes.
        // `overwrite_slot1` must remain unpopped until `old_file`'s data read completes!
        {
            let metadata_cb = service.pending.lock().remove(1);
            metadata_cb();
        }
        let mut wait_overwrite1 = pin!(fifo.sender.wait_until_popped(overwrite_slot1));
        let mut wait_close = pin!(fifo.sender.wait_until_popped(close_slot));
        assert!(futures::poll!(&mut wait_overwrite1).is_pending());
        assert!(futures::poll!(&mut wait_close).is_pending());

        // Now complete `old_file`'s in-flight data read; both slots retire.
        service.wait_and_trigger_sync();
        assert_eq!(rx1.output(), old_data);
        wait_overwrite1.await.expect("overwrite_slot1 should pop after old_file read finishes");
        wait_close.await.expect("close_slot should pop after old_file read finishes");

        // Case 2: Overwrite metadata read fails (corrupt Block 4) while `old_file` has an in-flight
        // data read. `old_file` must be removed from `files` and `overwrite_slot2` must stay
        // unpopped until `old_file`'s in-flight data read completes.
        let _ = fifo.push_mapping(blob_key, 0, 1, BLOCK_SIZE).await;
        fifo.process_next(&files);
        service.wait_and_trigger_sync();
        assert!(files.is_loaded(blob_key));

        files.handle_page_request(blob_key, 0..BLOCK_SIZE);
        assert_eq!(service.pending.lock().len(), 1);

        let overwrite_slot2 = fifo.push_mapping(blob_key, 2, 4, BLOCK_SIZE).await;
        fifo.process_next(&files);
        assert_eq!(service.pending.lock().len(), 2);

        // Complete the corrupt metadata read first.
        {
            let bad_metadata_cb = service.pending.lock().remove(1);
            bad_metadata_cb();
        }
        assert!(!files.is_loaded(blob_key));
        let mut wait_overwrite2 = pin!(fifo.sender.wait_until_popped(overwrite_slot2));
        assert!(futures::poll!(&mut wait_overwrite2).is_pending());

        // Complete `old_file`'s data read; `overwrite_slot2` now pops cleanly.
        service.wait_and_trigger_sync();
        assert_eq!(rx2.output(), old_data);
        wait_overwrite2.await.expect("overwrite_slot2 should pop after old_file read finishes");
    }

    #[fuchsia::test]
    async fn test_child_files_resolves_overwritten_parent_and_holds_parent_slot() {
        let parent_key = 90;
        let child_key = 1;
        let old_data = vec![0xAAu8; BLOCK_SIZE as usize];
        let new_data = vec![0xBBu8; BLOCK_SIZE as usize];
        let metadata =
            BlobMetadata { merkle_leaves: MerkleLeaves::new(), format: BlobFormat::Uncompressed };
        let encoded_metadata = serialize_metadata(&metadata);

        // Block 0: old parent data, Block 1: metadata, Block 2: new parent data, Block 3: metadata.
        let mut device_data = vec![0u8; (4 * BLOCK_SIZE) as usize];
        device_data[..BLOCK_SIZE as usize].copy_from_slice(&old_data);
        device_data[BLOCK_SIZE as usize..BLOCK_SIZE as usize + encoded_metadata.len()]
            .copy_from_slice(&encoded_metadata);
        device_data[(2 * BLOCK_SIZE) as usize..(3 * BLOCK_SIZE) as usize]
            .copy_from_slice(&new_data);
        device_data[(3 * BLOCK_SIZE) as usize..(3 * BLOCK_SIZE) as usize + encoded_metadata.len()]
            .copy_from_slice(&encoded_metadata);

        let service = DelayedBlockService::new(device_data);
        let (req1, rx1) = TestVecBuffer::new_with_range(0..BLOCK_SIZE);
        let (req2, rx2) = TestVecBuffer::new_with_range(0..BLOCK_SIZE);
        let shared_handler = Arc::new(TrackingDeliveryHandler {
            child_page_requests: Mutex::new(VecDeque::from([req1, req2])),
            ..Default::default()
        });
        let parent_files = Arc::new(Files::new_with_shared_handler(
            service.clone(),
            shared_handler,
            zx::Port::create(),
        ));
        let child_files =
            Files::new_child(service.clone(), zx::Port::create(), parent_files.clone());
        let mut parent_fifo = TestMappingFifo::new();

        // Map `parent_key` in `parent_files` and `child_key` (mapping logical 0..BLOCK_SIZE ->
        // parent offset 0) in `child_files`.
        let _ = parent_fifo.push_mapping(parent_key, 0, 1, BLOCK_SIZE).await;
        parent_fifo.process_next(&parent_files);
        service.wait_and_trigger_sync();
        assert!(parent_files.is_loaded(parent_key));

        let child_extents =
            Extents::try_new([Extent::new(0..BLOCK_SIZE, Some(0))], 0).expect("child extents");
        child_files
            .insert(child_key, Arc::new(File::new_child(child_extents, BLOCK_SIZE, parent_key)));

        // Start a child page request so an asynchronous block read is in flight on `old_parent`.
        child_files.handle_page_request(child_key, 0..BLOCK_SIZE);
        assert_eq!(service.pending.lock().len(), 1);

        // Overwrite `parent_key` in `parent_files` and complete the overwrite's metadata read while
        // the child read on `old_parent` is still in flight.
        let overwrite_slot = parent_fifo.push_mapping(parent_key, 2, 3, BLOCK_SIZE).await;
        let mut wait_overwrite = pin!(parent_fifo.sender.wait_until_popped(overwrite_slot));
        parent_fifo.process_next(&parent_files);
        assert_eq!(service.pending.lock().len(), 2);
        {
            let metadata_cb = service.pending.lock().remove(1);
            metadata_cb();
        }
        assert!(
            futures::poll!(&mut wait_overwrite).is_pending(),
            "parent overwrite slot must wait for in-flight child read on old parent File"
        );

        // Complete the child read on `old_parent`; `overwrite_slot` now pops.
        service.wait_and_trigger_sync();
        assert_eq!(rx1.output(), old_data);
        wait_overwrite.await.expect("overwrite_slot should pop once child read completes");

        // Subsequent child page requests dynamically resolve the overwritten parent `File`.
        child_files.handle_page_request(child_key, 0..BLOCK_SIZE);
        service.wait_and_trigger_sync();
        assert_eq!(rx2.output(), new_data);
    }

    #[fuchsia::test]
    async fn test_multi_extent_partial_error_holds_slot_until_all_in_flight_reads_finish() {
        let blob_key = 95;
        let metadata =
            BlobMetadata { merkle_leaves: MerkleLeaves::new(), format: BlobFormat::Uncompressed };
        let encoded_metadata = serialize_metadata(&metadata);

        // Layout on mock device (6 blocks):
        // Block 0: data extent 0, Block 2: data extent 1 (non-contiguous so `SplittableBuffer`
        // splits a 2-block read into two `read_blocks` calls), Block 1: valid 1-block metadata,
        // Block 3 + Block 5: 2-extent metadata for Case 3.
        let mut device_data = vec![0xDDu8; (6 * BLOCK_SIZE) as usize];
        device_data[BLOCK_SIZE as usize..BLOCK_SIZE as usize + encoded_metadata.len()]
            .copy_from_slice(&encoded_metadata);
        device_data[(3 * BLOCK_SIZE) as usize..(3 * BLOCK_SIZE) as usize + encoded_metadata.len()]
            .copy_from_slice(&encoded_metadata);

        let service = DelayedBlockService::new(device_data);
        let (req1, _rx1) = TestVecBuffer::new_with_range(0..2 * BLOCK_SIZE);
        let handler = TrackingDeliveryHandler {
            page_requests: Mutex::new(VecDeque::from([req1])),
            ..Default::default()
        };
        let files = Arc::new(Files::new(service.clone(), handler, zx::Port::create()));
        let mut fifo = TestMappingFifo::new();

        let two_block_data_extents = Extents::try_new(
            [
                Extent::new(0..BLOCK_SIZE, Some(0)),
                Extent::new(BLOCK_SIZE..2 * BLOCK_SIZE, Some(2 * BLOCK_SIZE)),
            ],
            0,
        )
        .expect("data extents failed");
        let one_block_meta_extents =
            Extents::try_new([Extent::new(0..BLOCK_SIZE, Some(BLOCK_SIZE))], 0)
                .expect("meta extents failed");

        // 1. Multi-extent data read where extent 0 fails while extent 1 is still in flight:
        // `SplittableBuffer` / `ReadContext` drop the outer completion callback immediately on
        // extent 0's error, yet `CloseBlob`'s slot must stay unpopped until extent 1 finishes.
        let _ = fifo
            .push_extents_mapping(
                blob_key,
                &two_block_data_extents,
                &one_block_meta_extents,
                2 * BLOCK_SIZE,
            )
            .await;
        fifo.process_next(&files);
        service.wait_and_trigger_sync();
        assert!(files.is_loaded(blob_key));

        service.fail_at_offset(0);
        files.handle_page_request(blob_key, 0..2 * BLOCK_SIZE);
        assert_eq!(service.pending.lock().len(), 2);

        let close_slot1 = fifo.push_close(blob_key).await;
        let mut wait_close1 = pin!(fifo.sender.wait_until_popped(close_slot1));
        fifo.process_next(&files);

        // Complete extent 0 (which fails and drops the outer read callback), leaving extent 1 in
        // flight.
        {
            let fail_cb = service.pending.lock().remove(0);
            fail_cb();
        }
        assert!(
            futures::poll!(&mut wait_close1).is_pending(),
            "CloseBlob slot must wait for remaining in-flight extent after sibling extent error"
        );

        service.wait_and_trigger_sync();
        wait_close1.await.expect("close_slot1 failed to pop after remaining extent finished");

        // 2. Multi-extent `ChildBlockService::read_blocks` where extent 0 fails while extent 1 is
        // still in flight on the parent file.
        let _ = fifo
            .push_extents_mapping(
                blob_key,
                &two_block_data_extents,
                &one_block_meta_extents,
                2 * BLOCK_SIZE,
            )
            .await;
        fifo.process_next(&files);
        service.wait_and_trigger_sync();

        let child_service = crate::ChildBlockService::new(service.clone(), files.clone(), blob_key);
        service.fail_at_offset(0);
        let child_buf = child_service.allocate_buffer((2 * BLOCK_SIZE) as usize).unwrap();
        child_service
            .read_blocks(0, child_buf, Box::new(|res| assert!(res.is_err())))
            .expect("child read_blocks failed");
        assert_eq!(service.pending.lock().len(), 2);

        let close_slot2 = fifo.push_close(blob_key).await;
        let mut wait_close2 = pin!(fifo.sender.wait_until_popped(close_slot2));
        fifo.process_next(&files);

        {
            let fail_cb = service.pending.lock().remove(0);
            fail_cb();
        }
        assert!(
            futures::poll!(&mut wait_close2).is_pending(),
            "parent CloseBlob slot must wait for remaining ChildBlockService extent"
        );

        service.wait_and_trigger_sync();
        wait_close2.await.expect("close_slot2 failed to pop after remaining child extent finished");

        // 3. Multi-extent metadata read where extent 0 fails while extent 1 is still in flight.
        let two_block_meta_extents = Extents::try_new(
            [
                Extent::new(0..BLOCK_SIZE, Some(3 * BLOCK_SIZE)),
                Extent::new(BLOCK_SIZE..2 * BLOCK_SIZE, Some(5 * BLOCK_SIZE)),
            ],
            0,
        )
        .expect("two-block meta extents failed");
        service.fail_at_offset(3 * BLOCK_SIZE);
        let meta_slot = fifo
            .push_extents_mapping(
                blob_key,
                &two_block_data_extents,
                &two_block_meta_extents,
                2 * BLOCK_SIZE,
            )
            .await;
        let mut wait_meta = pin!(fifo.sender.wait_until_popped(meta_slot));
        fifo.process_next(&files);
        assert_eq!(service.pending.lock().len(), 2);

        {
            let fail_cb = service.pending.lock().remove(0);
            fail_cb();
        }
        assert!(!files.is_loading(blob_key));
        assert!(
            futures::poll!(&mut wait_meta).is_pending(),
            "Mappings slot must wait for remaining metadata extent after sibling extent error"
        );

        service.wait_and_trigger_sync();
        wait_meta.await.expect("meta_slot failed to pop after remaining metadata extent finished");
    }

    #[fuchsia::test]
    async fn test_failed_registration_commit_marks_entry_failed_and_retires_slot() {
        let blob_key = 96;
        let metadata =
            BlobMetadata { merkle_leaves: MerkleLeaves::new(), format: BlobFormat::Uncompressed };
        let encoded_metadata = serialize_metadata(&metadata);
        let mut device_data = vec![0u8; (2 * BLOCK_SIZE) as usize];
        device_data[BLOCK_SIZE as usize..BLOCK_SIZE as usize + encoded_metadata.len()]
            .copy_from_slice(&encoded_metadata);

        let service = DelayedBlockService::new(device_data);
        let handler = TrackingDeliveryHandler {
            fail_next_registration_commit: AtomicBool::new(true),
            ..Default::default()
        };
        let files = Arc::new(Files::new(service.clone(), handler, zx::Port::create()));
        let mut fifo = TestMappingFifo::new();

        let slot = fifo.push_mapping(blob_key, 0, 1, BLOCK_SIZE).await;
        let mut wait_slot = pin!(fifo.sender.wait_until_popped(slot));
        fifo.process_next(&files);
        assert!(files.is_loading(blob_key));
        assert!(futures::poll!(&mut wait_slot).is_pending());

        service.wait_and_trigger_sync();
        wait_slot.await.expect("slot failed to pop after registration commit failure");
        assert!(!files.is_loading(blob_key));
        assert!(!files.is_loaded(blob_key));
        assert_eq!(files.failed_status(blob_key), Some(zx::Status::BAD_STATE));
        assert_eq!(files.delivery_handler.prepared_registrations.load(Ordering::SeqCst), 1);
        assert!(files.delivery_handler.registered_alignments.lock().is_empty());
        assert_eq!(files.delivery_handler.unregister_count.load(Ordering::SeqCst), 0);
        assert_eq!(
            &*files.delivery_handler.failed_blobs.lock(),
            &[(blob_key, zx::Status::BAD_STATE)]
        );
    }

    #[fuchsia::test]
    fn test_read_range_flush_alignment_only_for_lz4() {
        struct FlushAlignmentRecorder {
            range: Range<u64>,
            buf: Vec<u8>,
            delivery_alignment: Arc<Mutex<Option<DeliveryAlignment>>>,
        }

        impl DataBuffer for FlushAlignmentRecorder {
            fn range(&self) -> Range<u64> {
                self.range.clone()
            }
            fn mut_ptr_slice(&mut self) -> MutPtrByteSlice<'_> {
                MutPtrByteSlice::from(&mut self.buf[..])
            }
            fn commit(&mut self, _size: usize) -> Result<(), ChunkedArchiveError> {
                Ok(())
            }
        }

        impl PageRequest for FlushAlignmentRecorder {
            fn prepare(
                &mut self,
                read_range: Range<u64>,
                delivery_alignment: DeliveryAlignment,
            ) -> Result<(), ChunkedArchiveError> {
                self.buf = vec![0u8; (read_range.end - read_range.start) as usize];
                self.range = read_range;
                *self.delivery_alignment.lock() = Some(delivery_alignment);
                Ok(())
            }
            fn split_at(&mut self, _mid: u64) -> Self {
                unreachable!()
            }
        }

        let uncompressed = vec![0x42u8; 65536];
        let check_transform = |transform: Transform, data: &[u8]| {
            let aligned_len = data.len().next_multiple_of(BLOCK_SIZE as usize);
            let mut disk = vec![0u8; aligned_len];
            disk[..data.len()].copy_from_slice(data);
            let service = FakeBlockService::new(disk);
            let extents = Extents::try_new([Extent::new(0..(aligned_len as u64), Some(0))], 0)
                .expect("extents");
            let file = Arc::new(File::new(extents, uncompressed.len() as u64, transform));
            let recorded = Arc::new(Mutex::new(None));
            file.read_range(
                &service,
                FlushAlignmentRecorder {
                    range: 0..4096,
                    buf: Vec::new(),
                    delivery_alignment: recorded.clone(),
                },
            );
            recorded.lock().expect("prepare was not called")
        };

        assert_eq!(
            check_transform(Transform::None, &uncompressed),
            DeliveryAlignment::OnFailureOnly(
                NonZero::new(DEFAULT_VERIFICATION_ALIGNMENT as usize).unwrap()
            )
        );

        // Raw LZ4 chunks (`ReadMode::Raw`) perform no decompression and should only flush
        // complete chunks on failure rather than incrementally.
        let raw_lz4 =
            CompressionInfo::new_lz4_with_raw_chunks(32768, 65536, 65536, &[0, 32768]).unwrap();
        assert_eq!(
            check_transform(Transform::Compressed(raw_lz4), &uncompressed),
            DeliveryAlignment::OnFailureOnly(NonZero::new(32768).unwrap())
        );

        for (alg, expected) in [
            (
                CompressionAlgorithm::Zstd,
                DeliveryAlignment::OnFailureOnly(NonZero::new(32768).unwrap()),
            ),
            (
                CompressionAlgorithm::Lz4,
                DeliveryAlignment::Incremental(NonZero::new(32768).unwrap()),
            ),
        ] {
            let archive = ChunkedArchive::new(
                &uncompressed,
                ChunkedArchiveOptions::V3 { compression_algorithm: alg },
            )
            .expect("archive");
            let chunk_size = archive.chunk_size() as u64;
            let mut compressed = Vec::new();
            let mut offsets = Vec::new();
            for chunk in archive.chunks() {
                offsets.push(compressed.len() as u64);
                compressed.extend_from_slice(&chunk.compressed_data);
            }
            let info =
                CompressionInfo::new(chunk_size, compressed.len() as u64, &offsets, alg).unwrap();
            assert_eq!(check_transform(Transform::Compressed(info), &compressed), expected);
        }
    }

    #[fuchsia::test]
    async fn test_child_mappings_waits_for_unloaded_parent() {
        let parent_key = 77;
        let child_key = 177;
        let expected = vec![0xCDu8; BLOCK_SIZE as usize];
        let metadata =
            BlobMetadata { merkle_leaves: MerkleLeaves::new(), format: BlobFormat::Uncompressed };
        let encoded_metadata = serialize_metadata(&metadata);

        let mut device_data = vec![0u8; (2 * BLOCK_SIZE) as usize];
        device_data[..BLOCK_SIZE as usize].copy_from_slice(&expected);
        device_data[BLOCK_SIZE as usize..BLOCK_SIZE as usize + encoded_metadata.len()]
            .copy_from_slice(&encoded_metadata);

        let service = DelayedBlockService::new(device_data);
        let (req, rx) = TestVecBuffer::new_with_range(0..BLOCK_SIZE);
        let shared_handler = Arc::new(TrackingDeliveryHandler {
            child_page_requests: Mutex::new(VecDeque::from([req])),
            ..Default::default()
        });
        let parent_files = Arc::new(Files::new_with_shared_handler(
            service.clone(),
            shared_handler,
            zx::Port::create(),
        ));
        let child_files =
            Files::new_child(service.clone(), zx::Port::create(), parent_files.clone());
        let _child_pager = child_files.spawn_pager_thread("child-pager");

        let mut parent_fifo = TestMappingFifo::new();
        let mut child_fifo = TestMappingFifo::new();

        // Queue a child page request and process `ChildMappings` before `parent_key` has been
        // mapped on `parent_files`; `child_slot` retires immediately while `child_key` stays in
        // `Loading` until `parent_key` finishes loading.
        child_files.handle_page_request(child_key, 0..BLOCK_SIZE);
        assert!(child_files.has_queued_page_requests(child_key));

        let child_slot = child_fifo.push_child_mapping(child_key, parent_key, 0, BLOCK_SIZE).await;
        child_fifo.process_next(&child_files);
        child_fifo.sender.wait_until_popped(child_slot).await.expect("child_slot should pop");
        assert!(child_files.is_loading(child_key));
        assert!(!parent_files.is_loading(parent_key));

        let _ = parent_fifo.push_mapping(parent_key, 0, 1, BLOCK_SIZE).await;
        parent_fifo.process_next(&parent_files);
        assert!(child_files.is_loading(child_key));

        // Complete the parent metadata read; `parent_key` transitions to `Loaded`, which commits
        // `child_key` and dispatches the queued child page request.
        service.wait_and_trigger_sync();
        assert!(parent_files.is_loaded(parent_key));
        assert!(child_files.is_loaded(child_key));

        service.wait_and_trigger_sync();
        assert_eq!(rx.wait_for_commits(1), vec![(0, BLOCK_SIZE as usize)]);
        assert_eq!(rx.output(), expected);
    }

    #[fuchsia::test]
    async fn test_child_close_before_deferred_dispatch_and_vmo_complete() {
        let parent_key = 78;
        let child_key = 178;
        let stale_key = 179;
        let metadata =
            BlobMetadata { merkle_leaves: MerkleLeaves::new(), format: BlobFormat::Uncompressed };
        let encoded_metadata = serialize_metadata(&metadata);
        let mut device_data = vec![0u8; (2 * BLOCK_SIZE) as usize];
        device_data[BLOCK_SIZE as usize..BLOCK_SIZE as usize + encoded_metadata.len()]
            .copy_from_slice(&encoded_metadata);

        let service = DelayedBlockService::new(device_data);
        let shared_handler = Arc::new(TrackingDeliveryHandler::default());
        let parent_files = Arc::new(Files::new_with_shared_handler(
            service.clone(),
            shared_handler,
            zx::Port::create(),
        ));
        let child_port = zx::Port::create();
        let child_files = Files::new_child(
            service.clone(),
            child_port.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("dup child_port"),
            parent_files.clone(),
        );

        let mut parent_fifo = TestMappingFifo::new();
        let mut child_fifo = TestMappingFifo::new();

        let _ = parent_fifo.push_mapping(parent_key, 0, 1, BLOCK_SIZE).await;
        parent_fifo.process_next(&parent_files);
        service.wait_and_trigger_sync();
        assert!(parent_files.is_loaded(parent_key));

        // 1. A child page request arrives before `ChildMappings`, `ChildMappings` queues it on
        // `deferred_page_requests`, and `CloseBlob` removes `child_key` before `"child-pager"`
        // processes `PAGER_WAKE_KEY`; no disk read should be issued.
        child_files.handle_page_request(child_key, 0..BLOCK_SIZE);
        let _ = child_fifo.push_child_mapping(child_key, parent_key, 0, BLOCK_SIZE).await;
        child_fifo.process_next(&child_files);
        let _ = child_fifo.push_close(child_key).await;
        child_fifo.process_next(&child_files);

        let _child_pager = child_files.spawn_pager_thread("child-pager");

        // 2. If an in-flight `ZX_PAGER_VMO_READ` arrives after `CloseBlob` (queuing a
        // `generation == 0` `Loading` entry), `ZX_PAGER_VMO_COMPLETE` upon `detach_vmo` removes it.
        let pager = zx::Pager::create(zx::PagerOptions::empty()).expect("create pager");
        let vmo = pager
            .create_vmo(zx::VmoOptions::empty(), &child_port, stale_key, BLOCK_SIZE)
            .expect("create_vmo");
        let vmo_for_fault = vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("dup vmo");
        let reader_thread = std::thread::spawn(move || {
            let mut buf = [0u8; 64];
            vmo_for_fault.read(&mut buf, 0)
        });
        while !child_files.is_loading(stale_key) {
            fasync::Timer::new(std::time::Duration::from_millis(5)).await;
        }
        pager.detach_vmo(&vmo).expect("detach_vmo");
        assert_eq!(reader_thread.join().unwrap(), Err(zx::Status::BAD_STATE));
        while child_files.is_loading(stale_key) {
            fasync::Timer::new(std::time::Duration::from_millis(5)).await;
        }
        assert!(!child_files.is_loaded(stale_key));
        assert!(service.pending.lock().is_empty());
    }

    #[fuchsia::test]
    async fn test_child_session_drop_and_closed_parent_do_not_leak() {
        let parent_key = 80;
        let never_loaded_parent_key = 81;
        let child_key = 180;
        let metadata =
            BlobMetadata { merkle_leaves: MerkleLeaves::new(), format: BlobFormat::Uncompressed };
        let encoded_metadata = serialize_metadata(&metadata);
        let mut device_data = vec![0u8; (2 * BLOCK_SIZE) as usize];
        device_data[BLOCK_SIZE as usize..BLOCK_SIZE as usize + encoded_metadata.len()]
            .copy_from_slice(&encoded_metadata);

        // 1. Dropping `child_files` while waiting on an unloaded parent releases `child_files` and
        // allows `parent_files` to drop cleanly (no strong reference cycles).
        {
            let service = DelayedBlockService::new(device_data.clone());
            let shared_handler = Arc::new(TrackingDeliveryHandler::default());
            let parent_files = Arc::new(Files::new_with_shared_handler(
                service.clone(),
                shared_handler,
                zx::Port::create(),
            ));
            let weak_parent = Arc::downgrade(&parent_files);
            let child_files = Files::new_child(service, zx::Port::create(), parent_files.clone());
            let weak_child = Arc::downgrade(&child_files);
            let mut child_fifo = TestMappingFifo::new();

            let _ = child_fifo
                .push_child_mapping(child_key, never_loaded_parent_key, 0, BLOCK_SIZE)
                .await;
            child_fifo.process_next(&child_files);
            assert!(child_files.is_loading(child_key));

            drop(child_files);
            assert!(weak_child.upgrade().is_none());
            assert!(parent_files.children.lock().is_empty());
            drop(parent_files);
            assert!(weak_parent.upgrade().is_none());
        }

        // 2. Closing `parent_key` before a child page fault drops the request without inserting a
        // `Loading` entry into `parent_files`, and removing a pending `parent_key` before loading
        // completes aborts waiting child entries.
        let service = DelayedBlockService::new(device_data);
        let shared_handler = Arc::new(TrackingDeliveryHandler::default());
        let parent_files = Arc::new(Files::new_with_shared_handler(
            service.clone(),
            shared_handler,
            zx::Port::create(),
        ));
        let child_files =
            Files::new_child(service.clone(), zx::Port::create(), parent_files.clone());
        let mut parent_fifo = TestMappingFifo::new();
        let mut child_fifo = TestMappingFifo::new();

        let _ = parent_fifo.push_mapping(parent_key, 0, 1, BLOCK_SIZE).await;
        parent_fifo.process_next(&parent_files);
        service.wait_and_trigger_sync();
        assert!(parent_files.is_loaded(parent_key));

        let _ = child_fifo.push_child_mapping(child_key, parent_key, 0, BLOCK_SIZE).await;
        child_fifo.process_next(&child_files);
        assert!(child_files.is_loaded(child_key));

        parent_files.remove(parent_key);
        assert!(!parent_files.is_loaded(parent_key));
        assert!(!parent_files.is_loading(parent_key));

        child_files.handle_page_request(child_key, 0..BLOCK_SIZE);
        assert!(!parent_files.is_loading(parent_key));
        assert!(service.pending.lock().is_empty());

        let aborted_child_key = 181;
        let _ = parent_fifo.push_mapping(never_loaded_parent_key, 0, 1, BLOCK_SIZE).await;
        parent_fifo.process_next(&parent_files);
        assert!(parent_files.is_loading(never_loaded_parent_key));

        let _ = child_fifo
            .push_child_mapping(aborted_child_key, never_loaded_parent_key, 0, BLOCK_SIZE)
            .await;
        child_fifo.process_next(&child_files);
        assert!(child_files.is_loading(aborted_child_key));

        parent_files.remove(never_loaded_parent_key);
        let _ = service.pending.lock().pop();
        assert!(!child_files.is_loading(aborted_child_key));
        assert!(!child_files.is_loaded(aborted_child_key));
        assert!(child_files.state.lock().pending_children.is_empty());

        // 3. If `CloseBlob(parent_key)` has already run on `parent_files` before `ChildMappings`
        // arrives on `child_files`, `parent_files` is never mutated and `CloseBlob(child_key)`
        // removes the pending child cleanly (including when combined with an in-flight parent page
        // request and `ZX_PAGER_VMO_COMPLETE` in either order).
        let already_closed_parent_1 = 82;
        let late_child_1 = 182;
        let _ = child_fifo
            .push_child_mapping(late_child_1, already_closed_parent_1, 0, BLOCK_SIZE)
            .await;
        child_fifo.process_next(&child_files);
        assert!(!parent_files.is_loading(already_closed_parent_1));
        assert!(child_files.is_loading(late_child_1));

        let _ = child_fifo.push_close(late_child_1).await;
        child_fifo.process_next(&child_files);
        assert!(!child_files.is_loading(late_child_1));
        assert!(child_files.state.lock().pending_children.is_empty());

        // 3a. `CloseBlob(child)` first, then `ZX_PAGER_VMO_COMPLETE(parent)`.
        let already_closed_parent_2 = 83;
        let late_child_2 = 183;
        parent_files.handle_page_request(already_closed_parent_2, 0..BLOCK_SIZE);
        let _ = child_fifo
            .push_child_mapping(late_child_2, already_closed_parent_2, 0, BLOCK_SIZE)
            .await;
        child_fifo.process_next(&child_files);
        let _ = child_fifo.push_close(late_child_2).await;
        child_fifo.process_next(&child_files);
        assert!(parent_files.is_loading(already_closed_parent_2));
        parent_files.handle_vmo_complete(already_closed_parent_2);
        assert!(!parent_files.is_loading(already_closed_parent_2));
        assert!(child_files.state.lock().pending_children.is_empty());

        // 3b. `ZX_PAGER_VMO_COMPLETE(parent)` first, then `CloseBlob(child)`.
        let already_closed_parent_3 = 84;
        let late_child_3 = 184;
        parent_files.handle_page_request(already_closed_parent_3, 0..BLOCK_SIZE);
        let _ = child_fifo
            .push_child_mapping(late_child_3, already_closed_parent_3, 0, BLOCK_SIZE)
            .await;
        child_fifo.process_next(&child_files);
        parent_files.handle_vmo_complete(already_closed_parent_3);
        assert!(!parent_files.is_loading(already_closed_parent_3));
        let _ = child_fifo.push_close(late_child_3).await;
        child_fifo.process_next(&child_files);
        assert!(!child_files.is_loading(late_child_3));
        assert!(child_files.state.lock().pending_children.is_empty());

        // 4. Reject `ChildMappings` on root sessions and `Mappings` on child sessions.
        let _ = parent_fifo.push_child_mapping(190, parent_key, 0, BLOCK_SIZE).await;
        assert!(parent_fifo.try_process_next(&parent_files).is_err());

        let _ = child_fifo.push_mapping(192, 0, 1, BLOCK_SIZE).await;
        assert!(child_fifo.try_process_next(&child_files).is_err());
    }

    #[fuchsia::test]
    async fn test_failed_metadata_load_propagates_status_and_recovers_on_overwrite() {
        let valid_meta =
            BlobMetadata { merkle_leaves: MerkleLeaves::new(), format: BlobFormat::Uncompressed };
        let encoded_valid = serialize_metadata(&valid_meta);
        // Block 0: data, Block 1: corrupt metadata, Block 2: valid metadata.
        let mut device_data = vec![0u8; (3 * BLOCK_SIZE) as usize];
        device_data[BLOCK_SIZE as usize..(2 * BLOCK_SIZE) as usize].fill(0xFF);
        device_data[(2 * BLOCK_SIZE) as usize..(2 * BLOCK_SIZE) as usize + encoded_valid.len()]
            .copy_from_slice(&encoded_valid);

        let service = DelayedBlockService::new(device_data);
        let handler = Arc::new(TrackingDeliveryHandler::default());
        let files = Arc::new(Files::new_with_shared_handler(
            service.clone(),
            handler.clone(),
            zx::Port::create(),
        ));
        let mut fifo = TestMappingFifo::new();

        let key = 77;
        let _ = fifo.push_mapping(key, 0, 1, BLOCK_SIZE).await;
        fifo.process_next(&files);
        assert!(files.is_loading(key));

        let mut waiter = std::pin::pin!(files.wait_for_file(key));
        assert!(futures::poll!(&mut waiter).is_pending());

        // Complete the corrupt metadata read.
        service.wait_and_trigger_sync();
        assert_eq!(files.failed_status(key), Some(zx::Status::IO_DATA_INTEGRITY));
        assert_eq!(&*handler.failed_blobs.lock(), &[(key, zx::Status::IO_DATA_INTEGRITY)]);
        let waiter_err =
            waiter.await.err().expect("wait_for_file should fail with metadata status");
        assert_eq!(waiter_err.downcast_ref::<zx::Status>(), Some(&zx::Status::IO_DATA_INTEGRITY));

        // Subsequent `wait_for_file` and `handle_page_request` must fail immediately instead of
        // re-entering `Loading`.
        let subsequent_err =
            files.wait_for_file(key).await.err().expect("subsequent wait_for_file should fail");
        assert_eq!(
            subsequent_err.downcast_ref::<zx::Status>(),
            Some(&zx::Status::IO_DATA_INTEGRITY)
        );
        files.handle_page_request(key, 0..BLOCK_SIZE);
        assert_eq!(files.failed_status(key), Some(zx::Status::IO_DATA_INTEGRITY));
        assert_eq!(
            &*handler.failed_blobs.lock(),
            &[(key, zx::Status::IO_DATA_INTEGRITY), (key, zx::Status::IO_DATA_INTEGRITY)]
        );

        // Overwriting `key` with valid metadata recovers from `Failed` to `Loaded`.
        let _ = fifo.push_mapping(key, 0, 2, BLOCK_SIZE).await;
        fifo.process_next(&files);
        assert!(files.is_loading(key));
        service.wait_and_trigger_sync();
        assert!(files.is_loaded(key));
        assert_eq!(files.failed_status(key), None);
        assert_eq!(handler.prepared_registrations.load(Ordering::SeqCst), 2);
        assert_eq!(handler.registered_alignments.lock().len(), 1);

        // An overlapping overwrite arriving while a prior overwrite is still in flight advances
        // `generation` before `prepare_register_blob`, immediately superseding the prior overwrite
        // so neither overwrite needs a registration and the stale failure does not flip `key` to
        // `Failed` or call `fail_blob`.
        let failed_before_overlap = handler.failed_blobs.lock().len();
        let _ = fifo.push_mapping(key, 0, 1, BLOCK_SIZE).await;
        fifo.process_next(&files);
        let _ = fifo.push_mapping(key, 0, 2, BLOCK_SIZE).await;
        fifo.process_next(&files);
        assert_eq!(handler.prepared_registrations.load(Ordering::SeqCst), 2);
        assert_eq!(service.pending.lock().len(), 2);

        // Completing the stale corrupt overwrite first must leave `key` `Loaded` and not notify
        // `fail_blob` while the superseding overwrite is still in flight.
        let stale_cb = service.pending.lock().remove(0);
        stale_cb();
        assert!(files.is_loaded(key));
        assert_eq!(files.failed_status(key), None);
        assert_eq!(handler.failed_blobs.lock().len(), failed_before_overlap);

        // Completing the superseding overwrite leaves `key` `Loaded`.
        service.wait_and_trigger_sync();
        assert!(files.is_loaded(key));
        assert_eq!(files.failed_status(key), None);
        assert_eq!(handler.failed_blobs.lock().len(), failed_before_overlap);

        // A failed entry is cleaned up by `CloseBlob` and by `ZX_PAGER_VMO_COMPLETE`.
        let key2 = 78;
        let _ = fifo.push_mapping(key2, 0, 1, BLOCK_SIZE).await;
        fifo.process_next(&files);
        service.wait_and_trigger_sync();
        assert_eq!(files.failed_status(key2), Some(zx::Status::IO_DATA_INTEGRITY));
        let _ = fifo.push_close(key2).await;
        fifo.process_next(&files);
        assert_eq!(files.failed_status(key2), None);

        let key3 = 79;
        let _ = fifo.push_mapping(key3, 0, 1, BLOCK_SIZE).await;
        fifo.process_next(&files);
        service.wait_and_trigger_sync();
        assert_eq!(files.failed_status(key3), Some(zx::Status::IO_DATA_INTEGRITY));
        files.handle_vmo_complete(key3);
        assert_eq!(files.failed_status(key3), None);
    }

    #[fuchsia::test]
    async fn test_child_session_propagates_parent_metadata_failure() {
        // Block 0: data, Block 1: corrupt metadata.
        let mut device_data = vec![0u8; (2 * BLOCK_SIZE) as usize];
        device_data[BLOCK_SIZE as usize..].fill(0xFF);

        let service = DelayedBlockService::new(device_data);
        let handler = Arc::new(TrackingDeliveryHandler::default());
        let parent_files = Arc::new(Files::new_with_shared_handler(
            service.clone(),
            handler.clone(),
            zx::Port::create(),
        ));
        let child_files =
            Files::new_child(service.clone(), zx::Port::create(), parent_files.clone());
        let mut parent_fifo = TestMappingFifo::new();
        let mut child_fifo = TestMappingFifo::new();

        // Pending child whose parent fails metadata loading must transition to `Failed`, wake
        // waiters, and clear `pending_children` without pushing a per-child `fail_blob` (the
        // parent's `fail_blob` covers dependent child VMOs in the verifier).
        let parent_key = 50;
        let pending_child_key = 150;
        let _ = parent_fifo.push_mapping(parent_key, 0, 1, BLOCK_SIZE).await;
        parent_fifo.process_next(&parent_files);
        let _ = child_fifo.push_child_mapping(pending_child_key, parent_key, 0, BLOCK_SIZE).await;
        child_fifo.process_next(&child_files);
        assert!(child_files.is_loading(pending_child_key));
        let mut child_waiter = pin!(child_files.wait_for_file(pending_child_key));
        assert!(futures::poll!(&mut child_waiter).is_pending());

        // Verify `on_parent_failed` transitions pending children to `Failed` *before*
        // `fail_blob_transition(parent_key)` is invoked so a child fault arriving after
        // `FailBlob(parent_key)` cannot queue into `Loading` and hang.
        let child_files_for_hook = child_files.clone();
        let saw_child_failed_first = Arc::new(AtomicBool::new(false));
        let saw_child_failed_first_hook = saw_child_failed_first.clone();
        *handler.on_fail_blob.lock() = Some(Box::new(move |failed_key, status| {
            if failed_key == parent_key {
                assert_eq!(child_files_for_hook.failed_status(pending_child_key), Some(status));
                assert!(child_files_for_hook.state.lock().pending_children.is_empty());
                saw_child_failed_first_hook.store(true, Ordering::SeqCst);
            }
        }));

        service.wait_and_trigger_sync();
        *handler.on_fail_blob.lock() = None;
        assert!(saw_child_failed_first.load(Ordering::SeqCst));
        assert_eq!(parent_files.failed_status(parent_key), Some(zx::Status::IO_DATA_INTEGRITY));
        assert_eq!(
            child_files.failed_status(pending_child_key),
            Some(zx::Status::IO_DATA_INTEGRITY)
        );
        assert!(child_files.state.lock().pending_children.is_empty());
        let child_err = child_waiter.await.err().expect("pending child waiter should fail");
        assert_eq!(child_err.downcast_ref::<zx::Status>(), Some(&zx::Status::IO_DATA_INTEGRITY));
        assert_eq!(&*handler.failed_blobs.lock(), &[(parent_key, zx::Status::IO_DATA_INTEGRITY)]);

        // A subsequent page fault on the failed child notifies `fail_blob` for the child key.
        child_files.handle_page_request(pending_child_key, 0..BLOCK_SIZE);
        assert_eq!(
            handler.failed_blobs.lock().last().copied(),
            Some((pending_child_key, zx::Status::IO_DATA_INTEGRITY))
        );

        // Child mapped after its parent already failed must fail immediately too.
        let late_child_key = 151;
        let _ = child_fifo.push_child_mapping(late_child_key, parent_key, 0, BLOCK_SIZE).await;
        child_fifo.process_next(&child_files);
        assert_eq!(child_files.failed_status(late_child_key), Some(zx::Status::IO_DATA_INTEGRITY));
        assert_eq!(
            handler.failed_blobs.lock().last().copied(),
            Some((late_child_key, zx::Status::IO_DATA_INTEGRITY))
        );
    }

    #[fuchsia::test]
    async fn test_loaded_child_fails_page_request_when_parent_overwrite_fails() {
        let valid_meta =
            BlobMetadata { merkle_leaves: MerkleLeaves::new(), format: BlobFormat::Uncompressed };
        let encoded_valid = serialize_metadata(&valid_meta);
        // Block 0: data, Block 1: valid metadata, Block 2: corrupt metadata.
        let mut device_data = vec![0x42u8; (3 * BLOCK_SIZE) as usize];
        device_data[BLOCK_SIZE as usize..BLOCK_SIZE as usize + encoded_valid.len()]
            .copy_from_slice(&encoded_valid);
        device_data[(2 * BLOCK_SIZE) as usize..].fill(0xFF);

        let service = DelayedBlockService::new(device_data);
        let (req1, rx1) = TestVecBuffer::new_with_range(0..BLOCK_SIZE);
        let handler = Arc::new(TrackingDeliveryHandler {
            child_page_requests: Mutex::new(VecDeque::from([req1])),
            ..Default::default()
        });
        let parent_files = Arc::new(Files::new_with_shared_handler(
            service.clone(),
            handler.clone(),
            zx::Port::create(),
        ));
        let child_files =
            Files::new_child(service.clone(), zx::Port::create(), parent_files.clone());
        let mut parent_fifo = TestMappingFifo::new();
        let mut child_fifo = TestMappingFifo::new();

        let parent_key = 60;
        let child_key = 160;
        let _ = parent_fifo.push_mapping(parent_key, 0, 1, BLOCK_SIZE).await;
        parent_fifo.process_next(&parent_files);
        service.wait_and_trigger_sync();
        assert!(parent_files.is_loaded(parent_key));

        let _ = child_fifo.push_child_mapping(child_key, parent_key, 0, BLOCK_SIZE).await;
        child_fifo.process_next(&child_files);
        assert!(child_files.is_loaded(child_key));

        // Start an in-flight read on the loaded child (which holds `old_parent`).
        child_files.handle_page_request(child_key, 0..BLOCK_SIZE);
        assert_eq!(service.pending.lock().len(), 1);

        // Overwrite `parent_key` with corrupt metadata and fail its metadata read while the child
        // read is still in flight.
        let overwrite_slot = parent_fifo.push_mapping(parent_key, 0, 2, BLOCK_SIZE).await;
        let mut wait_overwrite = pin!(parent_fifo.sender.wait_until_popped(overwrite_slot));
        parent_fifo.process_next(&parent_files);
        assert_eq!(service.pending.lock().len(), 2);
        {
            let bad_meta_cb = service.pending.lock().remove(1);
            bad_meta_cb();
        }
        assert_eq!(parent_files.failed_status(parent_key), Some(zx::Status::IO_DATA_INTEGRITY));
        assert!(
            futures::poll!(&mut wait_overwrite).is_pending(),
            "parent overwrite slot must wait for in-flight child read on old parent File"
        );

        // A new page request on the already-loaded child must report `fail_blob` instead of
        // silently dropping the request and hanging the reader.
        handler.failed_blobs.lock().clear();
        child_files.handle_page_request(child_key, 0..BLOCK_SIZE);
        assert_eq!(&*handler.failed_blobs.lock(), &[(child_key, zx::Status::IO_DATA_INTEGRITY)]);

        // Complete the in-flight read on `old_parent`; `overwrite_slot` now pops.
        service.wait_and_trigger_sync();
        assert_eq!(rx1.output(), vec![0x42u8; BLOCK_SIZE as usize]);
        wait_overwrite.await.expect("overwrite_slot should pop once in-flight child read finishes");
    }

    #[fuchsia::test]
    async fn test_process_mapping_command_early_validation_failure_marks_key_failed() {
        let metadata =
            BlobMetadata { merkle_leaves: MerkleLeaves::new(), format: BlobFormat::Uncompressed };
        let encoded_metadata = serialize_metadata(&metadata);
        let mut device_data = vec![0x55u8; (2 * BLOCK_SIZE) as usize];
        device_data[BLOCK_SIZE as usize..BLOCK_SIZE as usize + encoded_metadata.len()]
            .copy_from_slice(&encoded_metadata);

        let service = DelayedBlockService::new(device_data);
        let (req1, rx1) = TestVecBuffer::new_with_range(0..BLOCK_SIZE);
        let handler = Arc::new(TrackingDeliveryHandler {
            page_requests: Mutex::new(VecDeque::from([req1])),
            ..Default::default()
        });
        let parent_files = Arc::new(Files::new_with_shared_handler(
            service.clone(),
            handler.clone(),
            zx::Port::create(),
        ));
        let child_files =
            Files::new_child(service.clone(), zx::Port::create(), parent_files.clone());
        let mut parent_fifo = TestMappingFifo::new();
        let mut child_fifo = TestMappingFifo::new();

        // 1. Validation failure (out-of-bounds payload offset) on a root key with a queued waiter
        // must transition `key` to `FileState::Failed(INVALID_ARGS)`, wake the waiter, and notify
        // `fail_blob` so subsequent reads do not hang.
        let bad_key = 70;
        let mut waiter = pin!(parent_files.wait_for_file(bad_key));
        assert!(futures::poll!(&mut waiter).is_pending());
        let bad_slot = parent_fifo
            .sender
            .push(RawMappingCommand::payload(bad_key, u32::MAX, 8))
            .await
            .expect("push bad mapping failed");
        let wait_bad_slot = parent_fifo.sender.wait_until_popped(bad_slot);
        assert!(parent_fifo.try_process_next(&parent_files).is_err());
        wait_bad_slot.await.expect("bad_slot should retire immediately");
        assert_eq!(parent_files.failed_status(bad_key), Some(zx::Status::INVALID_ARGS));
        assert_eq!(&*handler.failed_blobs.lock(), &[(bad_key, zx::Status::INVALID_ARGS)]);
        let err = waiter.await.err().expect("wait_for_file should fail");
        assert_eq!(err.downcast_ref::<zx::Status>(), Some(&zx::Status::INVALID_ARGS));
        let subsequent = parent_files
            .wait_for_file(bad_key)
            .await
            .err()
            .expect("subsequent wait_for_file should fail immediately");
        assert_eq!(subsequent.downcast_ref::<zx::Status>(), Some(&zx::Status::INVALID_ARGS));

        // 2. Validation failure on an already-loaded key with an in-flight read must transition the
        // key to `Failed` while holding the failed command's `SlotGuard` until the read finishes.
        handler.failed_blobs.lock().clear();
        let loaded_key = 71;
        let _ = parent_fifo.push_mapping(loaded_key, 0, 1, BLOCK_SIZE).await;
        parent_fifo.process_next(&parent_files);
        service.wait_and_trigger_sync();
        assert!(parent_files.is_loaded(loaded_key));

        parent_files.handle_page_request(loaded_key, 0..BLOCK_SIZE);
        assert_eq!(service.pending.lock().len(), 1);

        let bad_overwrite_slot = parent_fifo
            .sender
            .push(RawMappingCommand::payload(loaded_key, u32::MAX, 8))
            .await
            .expect("push bad overwrite failed");
        let mut wait_overwrite_slot =
            pin!(parent_fifo.sender.wait_until_popped(bad_overwrite_slot));
        assert!(parent_fifo.try_process_next(&parent_files).is_err());
        assert_eq!(parent_files.failed_status(loaded_key), Some(zx::Status::INVALID_ARGS));
        assert_eq!(&*handler.failed_blobs.lock(), &[(loaded_key, zx::Status::INVALID_ARGS)]);
        assert!(
            futures::poll!(&mut wait_overwrite_slot).is_pending(),
            "failed overwrite slot must wait for in-flight read on old File"
        );
        service.wait_and_trigger_sync();
        assert_eq!(rx1.output(), vec![0x55u8; BLOCK_SIZE as usize]);
        wait_overwrite_slot
            .await
            .expect("failed overwrite slot should retire once in-flight read finishes");

        // 3. Validation failure on `ChildMappings` must mark the child key `Failed` and call
        // `fail_blob`.
        handler.failed_blobs.lock().clear();
        let bad_child_key = 170;
        let mut child_waiter = pin!(child_files.wait_for_file(bad_child_key));
        assert!(futures::poll!(&mut child_waiter).is_pending());
        let _ = child_fifo
            .sender
            .push(RawMappingCommand::payload(bad_child_key, u32::MAX, 8))
            .await
            .expect("push bad child mapping failed");
        assert!(child_fifo.try_process_next(&child_files).is_err());
        assert_eq!(child_files.failed_status(bad_child_key), Some(zx::Status::INVALID_ARGS));
        assert_eq!(&*handler.failed_blobs.lock(), &[(bad_child_key, zx::Status::INVALID_ARGS)]);
        let child_err = child_waiter.await.err().expect("child wait_for_file should fail");
        assert_eq!(child_err.downcast_ref::<zx::Status>(), Some(&zx::Status::INVALID_ARGS));
    }

    #[fuchsia::test]
    async fn test_cancelled_metadata_read_aborts_loading_and_pending_children() {
        let service = DelayedBlockService::new(vec![0u8; (2 * BLOCK_SIZE) as usize]);
        service.fail_at_offset_with_status(BLOCK_SIZE, zx::Status::CANCELED);
        let handler = Arc::new(TrackingDeliveryHandler::default());
        let parent_files = Arc::new(Files::new_with_shared_handler(
            service.clone(),
            handler.clone(),
            zx::Port::create(),
        ));
        let child_files =
            Files::new_child(service.clone(), zx::Port::create(), parent_files.clone());
        let mut parent_fifo = TestMappingFifo::new();
        let mut child_fifo = TestMappingFifo::new();

        let parent_key = 80;
        let child_key = 180;
        let _ = parent_fifo.push_mapping(parent_key, 0, 1, BLOCK_SIZE).await;
        parent_fifo.process_next(&parent_files);
        let _ = child_fifo.push_child_mapping(child_key, parent_key, 0, BLOCK_SIZE).await;
        child_fifo.process_next(&child_files);
        let mut waiter = pin!(parent_files.wait_for_file(parent_key));
        assert!(futures::poll!(&mut waiter).is_pending());

        // Triggering `CANCELED` drops `LoadingFileGuard` without calling `fail`, running
        // `abort_loading` instead of transitioning to `Failed` or emitting `fail_blob`.
        service.wait_and_trigger_sync();
        assert!(!parent_files.is_loading(parent_key));
        assert_eq!(parent_files.failed_status(parent_key), None);
        assert!(handler.failed_blobs.lock().is_empty());
        assert_eq!(handler.unregister_count.load(Ordering::SeqCst), 1);
        assert_eq!(*handler.lifecycle_events.lock(), vec!["drop_registration", "unregister_file"]);
        assert!(!child_files.is_loading(child_key));
        assert_eq!(child_files.failed_status(child_key), None);
        assert!(child_files.state.lock().pending_children.is_empty());
        let err = waiter.await.err().expect("waiter should fail when loading is aborted");
        assert!(err.downcast_ref::<zx::Status>().is_none());
    }

    #[fuchsia::test]
    async fn test_zero_metadata_commit_failure_and_recovery_from_failed() {
        let service = DelayedBlockService::new(vec![0u8; BLOCK_SIZE as usize]);
        let handler = Arc::new(TrackingDeliveryHandler::default());
        let files =
            Arc::new(Files::new_with_shared_handler(service, handler.clone(), zx::Port::create()));
        let mut fifo = TestMappingFifo::new();

        let data_extents = Extents::try_new([Extent::new(0..BLOCK_SIZE, Some(0))], 0)
            .expect("data Extents::try_new failed");
        let empty_meta = Extents::try_new(std::iter::empty::<Extent>(), 0)
            .expect("empty Extents::try_new failed");

        let key = 81;
        handler.fail_next_registration_commit.store(true, Ordering::SeqCst);
        let _ = fifo.push_extents_mapping(key, &data_extents, &empty_meta, BLOCK_SIZE).await;
        fifo.process_next(&files);
        assert_eq!(files.failed_status(key), Some(zx::Status::BAD_STATE));
        assert_eq!(&*handler.failed_blobs.lock(), &[(key, zx::Status::BAD_STATE)]);

        // A subsequent `max_leaf_bytes == 0` mapping recovers from `Failed` to `Loaded`.
        let _ = fifo.push_extents_mapping(key, &data_extents, &empty_meta, BLOCK_SIZE).await;
        fifo.process_next(&files);
        assert!(files.is_loaded(key));
        assert_eq!(files.failed_status(key), None);
        assert_eq!(handler.prepared_registrations.load(Ordering::SeqCst), 2);
        assert_eq!(handler.registered_alignments.lock().len(), 1);
    }

    #[fuchsia::test]
    async fn test_unknown_key_skips_failed_tombstone_and_fail_loading_clears_pending_child() {
        let mut device_data = vec![0u8; (2 * BLOCK_SIZE) as usize];
        device_data[BLOCK_SIZE as usize..].fill(0xFF);
        let service = DelayedBlockService::new(device_data);
        let handler = Arc::new(TrackingDeliveryHandler::default());
        let parent_files = Arc::new(Files::new_with_shared_handler(
            service.clone(),
            handler.clone(),
            zx::Port::create(),
        ));
        let child_files =
            Files::new_child(service.clone(), zx::Port::create(), parent_files.clone());
        let mut parent_fifo = TestMappingFifo::new();
        let mut child_fifo = TestMappingFifo::new();

        // 1. Early decode error for an unknown key must not retain a `Failed` tombstone.
        let bogus_key = 82;
        handler.unknown_keys.lock().insert(bogus_key);
        let _ = parent_fifo
            .sender
            .push(RawMappingCommand::payload(bogus_key, u32::MAX, 8))
            .await
            .expect("push bad mapping failed");
        assert!(parent_fifo.try_process_next(&parent_files).is_err());
        assert_eq!(parent_files.failed_status(bogus_key), None);
        assert!(!parent_files.state.lock().map.contains_key(&bogus_key));
        assert!(handler.failed_blobs.lock().is_empty());

        // 2. Metadata load failing after `key` becomes unknown (e.g. `CloseVmo` during `Loading`)
        // removes the entry without retaining a tombstone, while still waking waiters.
        let closed_key = 83;
        let _ = parent_fifo.push_mapping(closed_key, 0, 1, BLOCK_SIZE).await;
        parent_fifo.process_next(&parent_files);
        let mut waiter = pin!(parent_files.wait_for_file(closed_key));
        assert!(futures::poll!(&mut waiter).is_pending());
        handler.unknown_keys.lock().insert(closed_key);
        service.wait_and_trigger_sync();
        assert!(!parent_files.state.lock().map.contains_key(&closed_key));
        assert!(handler.failed_blobs.lock().is_empty());
        let err = waiter.await.err().expect("waiter should wake with failure status");
        assert_eq!(err.downcast_ref::<zx::Status>(), Some(&zx::Status::IO_DATA_INTEGRITY));

        // 3. `fail_loading` directly on a pending child key clears `pending_children`.
        let pending_parent = 84;
        let pending_child = 184;
        let _ = child_fifo.push_child_mapping(pending_child, pending_parent, 0, BLOCK_SIZE).await;
        child_fifo.process_next(&child_files);
        let child_gen = child_files.state.lock().pending_children[&pending_child].0;
        child_files.fail_loading(pending_child, child_gen, zx::Status::IO);
        assert_eq!(child_files.failed_status(pending_child), Some(zx::Status::IO));
        assert!(child_files.state.lock().pending_children.is_empty());
    }

    #[fuchsia::test]
    async fn test_prune_failed_if_unknown_removes_tombstone_and_preserves_newer_generation() {
        struct ScriptedKnownKeyHandler {
            responses: Mutex<VecDeque<(bool, Option<Box<dyn FnOnce() + Send>>)>>,
            failed_blobs: Mutex<Vec<(u64, zx::Status)>>,
        }

        impl DeliveryHandler for ScriptedKnownKeyHandler {
            type Request = NullPageRequest;
            type BlobRegistration = ();

            fn get_page_request(self: &Arc<Self>, _key: u64, _range: Range<u64>) -> Self::Request {
                NullPageRequest
            }

            fn prepare_register_blob(
                &self,
                _key: u64,
                _max_leaf_bytes: usize,
            ) -> Result<(), Error> {
                Ok(())
            }

            fn fail_blob(&self, key: u64, status: zx::Status) {
                self.failed_blobs.lock().push((key, status));
            }

            fn is_known_key(&self, _key: u64) -> bool {
                let (known, hook) =
                    self.responses.lock().pop_front().expect("unexpected is_known_key call");
                if let Some(hook) = hook {
                    hook();
                }
                known
            }
        }

        let mut device_data = vec![0u8; (2 * BLOCK_SIZE) as usize];
        device_data[BLOCK_SIZE as usize..].fill(0xFF);
        let service = DelayedBlockService::new(device_data);
        let handler = Arc::new(ScriptedKnownKeyHandler {
            responses: Mutex::new(VecDeque::new()),
            failed_blobs: Mutex::new(Vec::new()),
        });
        let files = Arc::new(Files::new_with_shared_handler(
            service.clone(),
            handler.clone(),
            zx::Port::create(),
        ));
        let mut fifo = TestMappingFifo::new();

        // 1. `fail_loading`: `is_known_key` flips `true -> false` between pre-lock and post-lock
        // (`prune_failed_if_unknown`), removing the tombstone, skipping `fail_blob_transition`,
        // and still waking queued waiters.
        let key1 = 90;
        let _ = fifo.push_mapping(key1, 0, 1, BLOCK_SIZE).await;
        fifo.process_next(&files);
        let mut waiter = pin!(files.wait_for_file(key1));
        assert!(futures::poll!(&mut waiter).is_pending());
        handler.responses.lock().extend([(true, None), (false, None)]);
        service.wait_and_trigger_sync();
        assert!(!files.state.lock().map.contains_key(&key1));
        assert!(handler.failed_blobs.lock().is_empty());
        assert!(handler.responses.lock().is_empty());
        let err = waiter.await.err().expect("waiter should wake with failure status");
        assert_eq!(err.downcast_ref::<zx::Status>(), Some(&zx::Status::IO_DATA_INTEGRITY));

        // 2. `fail_with_slot_guard`: `is_known_key` flips `true -> false` -> tombstone pruned and
        // `fail_blob_transition` skipped.
        let key2 = 91;
        handler.responses.lock().extend([(true, None), (false, None)]);
        files.fail_with_slot_guard(key2, zx::Status::INVALID_ARGS, None);
        assert!(!files.state.lock().map.contains_key(&key2));
        assert!(handler.failed_blobs.lock().is_empty());
        assert!(handler.responses.lock().is_empty());

        // 3. When a newer generation replaces the `Failed` entry before `prune_failed_if_unknown`
        // re-locks `Files::state`, pruning must leave the newer generation intact.
        let key3 = 92;
        let _ = fifo.push_mapping(key3, 0, 1, BLOCK_SIZE).await;
        fifo.process_next(&files);
        let files_for_hook = files.clone();
        let hook: Box<dyn FnOnce() + Send> = Box::new(move || {
            files_for_hook.begin_loading(key3);
        });
        handler.responses.lock().extend([(true, None), (false, Some(hook))]);
        service.wait_and_trigger_sync();
        assert!(files.is_loading(key3));
        assert!(handler.failed_blobs.lock().is_empty());
        assert!(handler.responses.lock().is_empty());
    }

    #[fuchsia::test]
    async fn test_registration_lock_serializes_recovery_and_guards_stale_on_parent_failed() {
        #[derive(Debug, PartialEq, Eq)]
        enum Event {
            Register(u64),
            Fail(u64, zx::Status),
            FailPageRequest(u64, zx::Status),
        }

        struct BlockingRegistration {
            key: u64,
            events: Arc<Mutex<Vec<Event>>>,
            on_commit: Option<Box<dyn FnOnce() + Send>>,
        }

        impl BlobRegistration for BlockingRegistration {
            fn commit(
                self,
                _merkle_leaves: &[[u8; 32]],
                _read_alignment: usize,
            ) -> Result<(), Error> {
                if let Some(hook) = self.on_commit {
                    hook();
                }
                self.events.lock().push(Event::Register(self.key));
                Ok(())
            }
        }

        struct OrderedDeliveryHandler {
            events: Arc<Mutex<Vec<Event>>>,
            next_commit_hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
            next_prepare_hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
            next_fail_hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
        }

        impl DeliveryHandler for OrderedDeliveryHandler {
            type Request = TestVecBuffer;
            type BlobRegistration = BlockingRegistration;

            fn get_page_request(self: &Arc<Self>, _key: u64, range: Range<u64>) -> Self::Request {
                TestVecBuffer::new_with_range(range).0
            }

            fn prepare_register_blob(
                &self,
                key: u64,
                _max_leaf_bytes: usize,
            ) -> Result<Self::BlobRegistration, Error> {
                if let Some(hook) = self.next_prepare_hook.lock().take() {
                    hook();
                }
                Ok(BlockingRegistration {
                    key,
                    events: self.events.clone(),
                    on_commit: self.next_commit_hook.lock().take(),
                })
            }

            fn fail_blob(&self, key: u64, status: zx::Status) {
                if let Some(hook) = self.next_fail_hook.lock().take() {
                    hook();
                }
                self.events.lock().push(Event::Fail(key, status));
            }

            fn fail_page_request(&self, key: u64, status: zx::Status, _range: Range<u64>) {
                self.events.lock().push(Event::FailPageRequest(key, status));
            }
        }

        let valid_meta =
            BlobMetadata { merkle_leaves: MerkleLeaves::new(), format: BlobFormat::Uncompressed };
        let encoded_valid = serialize_metadata(&valid_meta);
        // Block 0: data, Block 1: valid metadata, Block 2: corrupt metadata.
        let mut device_data = vec![0x33u8; (3 * BLOCK_SIZE) as usize];
        device_data[BLOCK_SIZE as usize..BLOCK_SIZE as usize + encoded_valid.len()]
            .copy_from_slice(&encoded_valid);
        device_data[(2 * BLOCK_SIZE) as usize..].fill(0xFF);

        let service = DelayedBlockService::new(device_data);
        let events = Arc::new(Mutex::new(Vec::new()));
        let handler = Arc::new(OrderedDeliveryHandler {
            events: events.clone(),
            next_commit_hook: Mutex::new(None),
            next_prepare_hook: Mutex::new(None),
            next_fail_hook: Mutex::new(None),
        });
        let parent_files = Arc::new(Files::new_with_shared_handler(
            service.clone(),
            handler.clone(),
            zx::Port::create(),
        ));
        let child_files =
            Files::new_child(service.clone(), zx::Port::create(), parent_files.clone());
        let mut parent_fifo = TestMappingFifo::new();
        let mut child_fifo = TestMappingFifo::new();

        // 1. Stale `RegisterBlob(G1)` vs superseding `FailBlob(G2)`: while G1 holds
        // `registration_lock` inside `commit`, superseding G2 fails and blocks until G1 finishes,
        // preserving `[Register(G1), Fail(G2)]` order and final `Failed` state.
        let key1 = 95;
        let (entered_commit_tx, entered_commit_rx) = std::sync::mpsc::channel();
        let (release_commit_tx, release_commit_rx) = std::sync::mpsc::channel();
        *handler.next_commit_hook.lock() = Some(Box::new(move || {
            entered_commit_tx.send(()).expect("signal commit entered");
            release_commit_rx.recv().expect("wait for commit release");
        }));
        let _ = parent_fifo.push_mapping(key1, 0, 1, BLOCK_SIZE).await;
        parent_fifo.process_next(&parent_files);
        let g1_cb = service.pending.lock().remove(0);
        let t1 = std::thread::spawn(g1_cb);
        entered_commit_rx.recv().expect("wait for G1 commit");

        let _ = parent_fifo.push_mapping(key1, 0, 2, BLOCK_SIZE).await;
        parent_fifo.process_next(&parent_files);
        let g2_cb = service.pending.lock().remove(0);
        let (t2_started_tx, t2_started_rx) = std::sync::mpsc::channel();
        let t2 = std::thread::spawn(move || {
            t2_started_tx.send(()).expect("signal t2 started");
            g2_cb();
        });
        t2_started_rx.recv().expect("wait for t2 start");
        std::thread::sleep(std::time::Duration::from_millis(5));
        assert!(events.lock().is_empty(), "G2 must block on registration_lock while G1 commits");
        assert!(parent_files.is_loading(key1));
        release_commit_tx.send(()).expect("release G1 commit");
        t1.join().expect("t1 panicked");
        t2.join().expect("t2 panicked");
        assert_eq!(
            &*events.lock(),
            &[Event::Register(key1), Event::Fail(key1, zx::Status::IO_DATA_INTEGRITY)]
        );
        assert_eq!(parent_files.failed_status(key1), Some(zx::Status::IO_DATA_INTEGRITY));

        // 2. `FailBlob(G1)` vs recovery `RegisterBlob(G2)`: while G1 holds `registration_lock`
        // inside `fail_blob`, recovery G2 (`max_leaf_bytes == 0`) blocks in `commit_loading`,
        // preserving `[Fail(G1), Register(G2)]` order and final `Loaded` state.
        events.lock().clear();
        let key2 = 96;
        let (entered_fail_tx, entered_fail_rx) = std::sync::mpsc::channel();
        let (release_fail_tx, release_fail_rx) = std::sync::mpsc::channel();
        *handler.next_fail_hook.lock() = Some(Box::new(move || {
            entered_fail_tx.send(()).expect("signal fail entered");
            release_fail_rx.recv().expect("wait for fail release");
        }));
        let _ = parent_fifo.push_mapping(key2, 0, 2, BLOCK_SIZE).await;
        parent_fifo.process_next(&parent_files);
        let fail_cb = service.pending.lock().remove(0);
        let t_fail = std::thread::spawn(fail_cb);
        entered_fail_rx.recv().expect("wait for G1 fail");

        let (prepared_tx, prepared_rx) = std::sync::mpsc::channel();
        *handler.next_prepare_hook.lock() = Some(Box::new(move || {
            prepared_tx.send(()).expect("signal recovery prepared");
        }));
        let data_extents = Extents::try_new([Extent::new(0..BLOCK_SIZE, Some(0))], 0)
            .expect("data Extents::try_new failed");
        let empty_meta = Extents::try_new(std::iter::empty::<Extent>(), 0)
            .expect("empty Extents::try_new failed");
        let _ =
            parent_fifo.push_extents_mapping(key2, &data_extents, &empty_meta, BLOCK_SIZE).await;
        let receiver_clone = parent_fifo.receiver.clone();
        let files_clone = parent_files.clone();
        let t_recover = std::thread::spawn(move || {
            let msg = receiver_clone.claim().expect("claim recovery mapping");
            process_mapping_command(msg, &receiver_clone, &files_clone)
                .expect("process recovery mapping");
        });
        prepared_rx.recv().expect("wait for recovery prepare_register_blob");
        std::thread::sleep(std::time::Duration::from_millis(5));
        assert!(events.lock().is_empty(), "G2 must block on registration_lock while G1 fails");
        assert!(parent_files.is_loading(key2));
        release_fail_tx.send(()).expect("release G1 fail");
        t_fail.join().expect("t_fail panicked");
        t_recover.join().expect("t_recover panicked");
        assert_eq!(
            &*events.lock(),
            &[Event::Fail(key2, zx::Status::IO_DATA_INTEGRITY), Event::Register(key2)]
        );
        assert!(parent_files.is_loaded(key2));

        // 3. `handle_page_request` observing `FileState::Failed` re-checks under
        // `registration_lock`; if the entry recovered to `Loaded` before acquiring the lock, it
        // dispatches the read instead of pushing a stale `FailBlob`.
        events.lock().clear();
        let key3 = 97;
        parent_files.fail_with_slot_guard(key3, zx::Status::IO_DATA_INTEGRITY, None);
        events.lock().clear();
        let reg_guard = parent_files.registration_lock(key3);
        // Keys on different stripes must not contend with `key3`.
        drop(parent_files.registration_lock(key3 + 1));
        let files_for_fault = parent_files.clone();
        let (fault_started_tx, fault_started_rx) = std::sync::mpsc::channel();
        let t_fault = std::thread::spawn(move || {
            fault_started_tx.send(()).expect("signal fault thread started");
            files_for_fault.handle_page_request(key3, 0..BLOCK_SIZE);
        });
        fault_started_rx.recv().expect("wait for fault thread start");
        std::thread::sleep(std::time::Duration::from_millis(5));
        assert!(events.lock().is_empty(), "Failed fault must block on registration_lock");
        let recovered_file = Arc::new(File::new(data_extents.clone(), BLOCK_SIZE, Transform::None));
        parent_files.insert(key3, recovered_file);
        drop(reg_guard);
        t_fault.join().expect("t_fault panicked");
        assert!(events.lock().is_empty(), "recovered entry must not emit stale FailPageRequest");
        assert_eq!(service.pending.lock().len(), 1);
        service.wait_and_trigger_sync();

        // 4. Stale `on_parent_failed(parent_key, g1)` must not steal a child mapped during a
        // subsequent recovery `G2`, and a `Loaded` child faulting while its parent is recovering
        // (`Failed -> Loading`) must fail the page request instead of hanging.
        let parent_key = 98;
        let child_key = 198;
        let _ = parent_fifo.push_mapping(parent_key, 0, 2, BLOCK_SIZE).await;
        parent_fifo.process_next(&parent_files);
        service.wait_and_trigger_sync();
        let failed_gen = parent_files.state.lock().map[&parent_key].generation;
        assert_eq!(parent_files.failed_status(parent_key), Some(zx::Status::IO_DATA_INTEGRITY));

        let _ = parent_fifo.push_mapping(parent_key, 0, 1, BLOCK_SIZE).await;
        parent_fifo.process_next(&parent_files);
        assert!(parent_files.is_loading(parent_key));

        let _ = child_fifo.push_child_mapping(child_key, parent_key, 0, BLOCK_SIZE).await;
        child_fifo.process_next(&child_files);
        assert!(child_files.is_loading(child_key));

        child_files.on_parent_failed(parent_key, failed_gen, zx::Status::IO_DATA_INTEGRITY);
        assert!(child_files.is_loading(child_key));
        assert!(child_files.state.lock().pending_children.contains_key(&child_key));

        service.wait_and_trigger_sync();
        assert!(parent_files.is_loaded(parent_key));
        assert!(child_files.is_loaded(child_key));

        // Overwrite `parent_key` to `Failed`, then start recovery (`Loading`): a fault on the
        // already-`Loaded` child must call `fail_page_request` with `BAD_STATE` rather than
        // dropping the request silently.
        let _ = parent_fifo.push_mapping(parent_key, 0, 2, BLOCK_SIZE).await;
        parent_fifo.process_next(&parent_files);
        service.wait_and_trigger_sync();
        assert_eq!(parent_files.failed_status(parent_key), Some(zx::Status::IO_DATA_INTEGRITY));

        let _ = parent_fifo.push_mapping(parent_key, 0, 1, BLOCK_SIZE).await;
        parent_fifo.process_next(&parent_files);
        assert!(parent_files.is_loading(parent_key));
        events.lock().clear();
        child_files.handle_page_request(child_key, 0..BLOCK_SIZE);
        assert_eq!(&*events.lock(), &[Event::FailPageRequest(child_key, zx::Status::BAD_STATE)]);
        service.wait_and_trigger_sync();
    }

    #[fuchsia::test]
    fn test_vmo_complete_packet_removes_closed_file_and_skips_deferred() {
        let receivers = Arc::new(Mutex::new(Vec::<TestVecBufferReceiver>::new()));
        let receivers_clone = receivers.clone();
        let handler = TestDeliveryHandler(move |_key, range| {
            let (buf, rx) = TestVecBuffer::new_with_range(range);
            receivers_clone.lock().push(rx);
            buf
        });

        let pager = zx::Pager::create(zx::PagerOptions::empty()).expect("Pager::create failed");
        let port = zx::Port::create();
        let port_for_vmo = port.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("dup port failed");
        let files = Arc::new(Files::new(
            Arc::new(FakeBlockService::new(vec![0xABu8; 4096])),
            handler,
            port,
        ));

        let key = 130u64;
        let vmo = pager
            .create_vmo(zx::VmoOptions::empty(), &port_for_vmo, key, 4096)
            .expect("create_vmo failed");

        // Queue a deferred request and then remove `key` before `PagerThread` wakes up; when
        // `PagerThread` processes `PAGER_WAKE_KEY`, it must skip dispatching the removed key.
        files.handle_page_request(key, 0..4096);
        let extents = Extents::try_new([Extent::new(0..4096, Some(0))], 0).unwrap();
        let file = Arc::new(File::new(extents, 4096, Transform::None));
        files.insert(key, file);
        files.remove(key);

        // Simulate a pre-detach `ZX_PAGER_VMO_READ` that created a `Loading` entry before
        // `ZX_PAGER_VMO_COMPLETE` was processed on `PagerThread`, then detach the VMO so the
        // kernel queues `ZX_PAGER_VMO_COMPLETE`.
        files.handle_page_request(key, 0..4096);
        assert!(files.is_loading(key));
        pager.detach_vmo(&vmo).expect("detach_vmo failed");

        // Drive `run_pager_loop` synchronously rather than via `spawn_pager_thread`, because
        // `PagerThread` detaches on drop and would not guarantee queued packets are drained first.
        let packet = zx::Packet::from_user_packet(
            PAGER_SHUTDOWN_KEY,
            0,
            zx::UserPacket::from_u8_array([0; 32]),
        );
        files.port.queue(&packet).expect("queue shutdown packet failed");
        files.run_pager_loop();

        assert!(!files.is_loading(key));
        assert!(!files.is_loaded(key));
        for rx in receivers.lock().iter() {
            assert!(rx.commits().is_empty());
        }
    }
    #[fuchsia::test]
    fn test_session_command_validation() {
        let service = Arc::new(FakeBlockService::new(vec![0u8; 4096]));
        let parent_files =
            Arc::new(Files::new(service.clone(), NoopDeliveryHandler, zx::Port::create()));
        let child_files = Files::new_child(service, zx::Port::create(), parent_files.clone());

        let vmo = zx::Vmo::create(65536).expect("Vmo::create failed");
        let vmo_rx = vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("dup vmo failed");
        let mut sender =
            SyncSender::<RawMappingCommand>::new(vmo, vmo_fifo::Alignment::SIZE_8B, 16)
                .expect("SyncSender failed");
        let receiver =
            Arc::new(Receiver::<RawMappingCommand>::new(vmo_rx, 16).expect("Receiver failed"));

        // Child sessions must reject root payloads (`Blob`, `Encrypted`, and `Fsverity`).
        MappingPayload::Blob {
            stored_size: 4096,
            uncompressed_size: 4096,
            data_extents: ExtentsRef::EMPTY,
            metadata_extents: ExtentsRef::EMPTY,
        }
        .send_sync(&mut sender, 201)
        .expect("send root Blob failed");
        let msg = receiver.claim().expect("claim failed");
        assert!(process_mapping_command(msg, &receiver, &child_files).is_err());
        assert!(child_files.get_file(201).is_none());
        assert!(matches!(
            child_files.get_file_or_status(201),
            FileLookup::Failed(zx::Status::INVALID_ARGS)
        ));

        let meta_extents = Extents::try_new([Extent::new(0..BLOCK_SIZE, Some(0))], 0).unwrap();
        MappingPayload::Fsverity {
            raw_key: None,
            stored_size: 4096,
            data_extents: ExtentsRef::EMPTY,
            metadata_extents: meta_extents.as_ref(),
        }
        .send_sync(&mut sender, 202)
        .expect("send root Fsverity failed");
        let msg = receiver.claim().expect("claim failed");
        assert!(process_mapping_command(msg, &receiver, &child_files).is_err());
        assert!(child_files.get_file(202).is_none());
        assert!(matches!(
            child_files.get_file_or_status(202),
            FileLookup::Failed(zx::Status::INVALID_ARGS)
        ));

        // Root sessions must reject `Child` and `ChildCompressed` payloads.
        MappingPayload::Child { parent_key: 1, stored_size: 4096, data_extents: ExtentsRef::EMPTY }
            .send_sync(&mut sender, 203)
            .expect("send Child failed");
        let msg = receiver.claim().expect("claim failed");
        assert!(process_mapping_command(msg, &receiver, &parent_files).is_err());
        assert!(parent_files.get_file(203).is_none());
        assert!(matches!(
            parent_files.get_file_or_status(203),
            FileLookup::Failed(zx::Status::INVALID_ARGS)
        ));

        MappingPayload::<Extents>::ChildCompressed {
            parent_key: 1,
            stored_size: 4096,
            image_offset: 0,
            zmap_offset: 4096,
            zmap_length: 8,
            block_size: 4096,
            layout: erofs_zmap::ZmapLayout::Full as u8,
            zero_padding: true,
        }
        .send_sync(&mut sender, 205)
        .expect("send ChildCompressed failed");
        let msg = receiver.claim().expect("claim failed");
        assert!(process_mapping_command(msg, &receiver, &parent_files).is_err());
        assert!(parent_files.get_file(205).is_none());
        assert!(matches!(
            parent_files.get_file_or_status(205),
            FileLookup::Failed(zx::Status::INVALID_ARGS)
        ));

        // Child sessions must reject `Child` payloads whose `data_extents` has a non-zero
        // `base_device_offset`.
        let nonzero_child_extents =
            Extents::try_new([Extent::new(0..BLOCK_SIZE, Some(BLOCK_SIZE))], BLOCK_SIZE).unwrap();
        MappingPayload::Child {
            parent_key: 1,
            stored_size: 4096,
            data_extents: nonzero_child_extents.as_ref(),
        }
        .send_sync(&mut sender, 204)
        .expect("send nonzero-base Child failed");
        let msg = receiver.claim().expect("claim failed");
        assert!(process_mapping_command(msg, &receiver, &child_files).is_err());
        assert!(child_files.get_file(204).is_none());
        assert!(matches!(
            child_files.get_file_or_status(204),
            FileLookup::Failed(zx::Status::INVALID_ARGS)
        ));
    }

    #[fuchsia::test]
    fn test_child_compressed_mappings_registration() {
        let service = Arc::new(FakeBlockService::new(vec![0u8; 64 * 1024]));
        let parent_files =
            Arc::new(Files::new(service.clone(), NoopDeliveryHandler, zx::Port::create()));
        let child_files =
            Files::new_child(service.clone(), zx::Port::create(), parent_files.clone());

        // Insert a parent file and register a valid `ChildCompressed` payload.
        let parent_extents = Extents::try_new(&[Extent::new(0..65536, Some(0))], 0).unwrap();
        parent_files.insert(1, Arc::new(File::new(parent_extents.clone(), 65536, Transform::None)));

        let map_vmo = zx::Vmo::create(65536).unwrap();
        let map_vmo_rx = map_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
        let mut sender =
            SyncSender::<RawMappingCommand>::new(map_vmo, vmo_fifo::Alignment::SIZE_8B, 16)
                .unwrap();
        let receiver = Arc::new(Receiver::<RawMappingCommand>::new(map_vmo_rx, 16).unwrap());

        let spec = erofs_zmap::ErofsZmapSpec {
            image_offset: 0,
            zmap_offset: 4096,
            zmap_length: 8,
            file_size: 4096,
            block_size: 4096,
            layout: erofs_zmap::ZmapLayout::Full,
            zero_padding: true,
        };
        MappingPayload::child_compressed(1, &spec).send_sync(&mut sender, 50).unwrap();
        let msg = receiver.claim().unwrap();
        process_mapping_command(msg, &receiver, &child_files).expect("process valid compressed");
        let child_file = child_files.get_file(50).expect("child file should be loaded");
        assert_eq!(child_file.parent_key(), Some(1));
        assert_eq!(child_file.compressed_spec(), Some(&spec));

        // Invalid spec (wrong zmap_length) must fail and record `INVALID_ARGS`.
        let mut bad_spec = spec.clone();
        bad_spec.zmap_length = 999;
        MappingPayload::child_compressed(1, &bad_spec).send_sync(&mut sender, 51).unwrap();
        let msg = receiver.claim().unwrap();
        assert!(process_mapping_command(msg, &receiver, &child_files).is_err());
        assert!(child_files.get_file(51).is_none());
        assert_eq!(child_files.failed_status(51), Some(zx::Status::INVALID_ARGS));

        // Invalid layout discriminant must fail and record `INVALID_ARGS`.
        MappingPayload::<Extents>::ChildCompressed {
            parent_key: 1,
            stored_size: spec.file_size,
            image_offset: spec.image_offset,
            zmap_offset: spec.zmap_offset,
            zmap_length: spec.zmap_length,
            block_size: spec.block_size,
            layout: 99,
            zero_padding: spec.zero_padding,
        }
        .send_sync(&mut sender, 54)
        .unwrap();
        let msg = receiver.claim().unwrap();
        assert!(process_mapping_command(msg, &receiver, &child_files).is_err());
        assert!(child_files.get_file(54).is_none());
        assert_eq!(child_files.failed_status(54), Some(zx::Status::INVALID_ARGS));

        // Out-of-bounds / truncated payload slice must fail with `INVALID_ARGS`.
        sender.push(RawMappingCommand::payload(52, u32::MAX - 8, 16)).unwrap();
        let msg = receiver.claim().unwrap();
        assert!(process_mapping_command(msg, &receiver, &child_files).is_err());
        assert!(child_files.get_file(52).is_none());
        assert_eq!(child_files.failed_status(52), Some(zx::Status::INVALID_ARGS));

        // Compressed child arriving before its parent finishes loading stays `Loading` until the
        // parent is inserted, then transitions to `Loaded`.
        MappingPayload::child_compressed(2, &spec).send_sync(&mut sender, 53).unwrap();
        let msg = receiver.claim().unwrap();
        process_mapping_command(msg, &receiver, &child_files).expect("process pending compressed");
        assert!(child_files.is_loading(53));
        assert!(child_files.get_file(53).is_none());
        parent_files.insert(2, Arc::new(File::new(parent_extents, 65536, Transform::None)));
        let pending_loaded = child_files.get_file(53).expect("pending child should now be loaded");
        assert_eq!(pending_loaded.parent_key(), Some(2));
        assert_eq!(pending_loaded.compressed_spec(), Some(&spec));
    }

    #[fuchsia::test]
    fn test_read_child_compressed_range_paths_and_errors() {
        // Verify checked power-of-two LCM alignment math directly, including 16 KiB pages with
        // odd multiples of 8 KiB, non-page-aligned chunk sizes, non-multiple `requested_align`,
        // and overflow rejection.
        assert_eq!(File::compute_parent_align(152 * 1024, 152 * 1024, 16 * 1024), Some(304 * 1024));
        assert_eq!(File::compute_parent_align(6000, 4096, 4096), Some(1_536_000));
        assert_eq!(File::compute_parent_align(32 * 1024, 40 * 1024, 4096), Some(64 * 1024));
        assert_eq!(File::compute_parent_align(0, 4096, 4096), None);
        assert_eq!(File::compute_parent_align(u64::MAX, 4096, 4096), None);
        assert_eq!(File::compute_parent_align(4096, u64::MAX, 4096), None);

        struct RecordingCompressedHandler {
            sparse_ranges: Mutex<Vec<(u64, u64, u64)>>,
            failed_ranges: Mutex<Vec<(u64, Range<u64>, zx::Status)>>,
            failed_page_requests: Mutex<Vec<(u64, Range<u64>, zx::Status)>>,
            begun_ranges: Mutex<Vec<(u64, Range<u64>, Vec<Range<u64>>)>>,
            fail_begin_status: Mutex<Option<zx::Status>>,
            fail_sparse_status: Mutex<Option<zx::Status>>,
            begin_attempts: Mutex<usize>,
            sparse_attempts: Mutex<usize>,
            parent_align_override: Option<u64>,
            vmos: Mutex<HashMap<u64, Arc<zx::Vmo>>>,
        }

        struct ArmedTestRequest {
            key: u64,
            range: Range<u64>,
            armed: bool,
            armed_drops: Arc<Mutex<Vec<(u64, Range<u64>)>>>,
            data: Vec<u8>,
            committed: usize,
        }

        impl Drop for ArmedTestRequest {
            fn drop(&mut self) {
                if self.armed {
                    self.armed_drops.lock().push((self.key, self.range.clone()));
                }
            }
        }

        impl DataBuffer for ArmedTestRequest {
            fn range(&self) -> Range<u64> {
                self.range.clone()
            }
            fn mut_ptr_slice(&mut self) -> MutPtrByteSlice<'_> {
                MutPtrByteSlice::from(&mut self.data[self.committed..])
            }
            fn commit(&mut self, size: usize) -> Result<(), ChunkedArchiveError> {
                self.committed += size;
                Ok(())
            }
        }

        impl PageRequest for ArmedTestRequest {
            fn prepare(
                &mut self,
                read_range: Range<u64>,
                _delivery_alignment: DeliveryAlignment,
            ) -> Result<(), ChunkedArchiveError> {
                let len = (read_range.end - read_range.start) as usize;
                self.range = read_range;
                self.data.resize(len, 0);
                self.committed = 0;
                Ok(())
            }
            fn split_at(&mut self, mid: u64) -> Self {
                let head = self.range.start..mid;
                self.range.start = mid;
                Self {
                    key: self.key,
                    range: head,
                    armed: self.armed,
                    armed_drops: self.armed_drops.clone(),
                    data: Vec::new(),
                    committed: 0,
                }
            }
            fn disarm(mut self) {
                self.armed = false;
            }
        }

        impl RecordingCompressedHandler {
            fn new(parent_align_override: Option<u64>) -> Arc<Self> {
                Arc::new(Self {
                    sparse_ranges: Mutex::new(Vec::new()),
                    failed_ranges: Mutex::new(Vec::new()),
                    failed_page_requests: Mutex::new(Vec::new()),
                    begun_ranges: Mutex::new(Vec::new()),
                    fail_begin_status: Mutex::new(None),
                    fail_sparse_status: Mutex::new(None),
                    begin_attempts: Mutex::new(0),
                    sparse_attempts: Mutex::new(0),
                    parent_align_override,
                    vmos: Mutex::new(HashMap::new()),
                })
            }
        }

        impl DeliveryHandler for RecordingCompressedHandler {
            type Request = ArmedTestRequest;
            type BlobRegistration = ();

            fn get_vmo(&self, key: u64) -> Option<Arc<zx::Vmo>> {
                self.vmos.lock().get(&key).cloned()
            }

            fn get_page_request(self: &Arc<Self>, key: u64, range: Range<u64>) -> Self::Request {
                ArmedTestRequest {
                    key,
                    range,
                    armed: true,
                    armed_drops: Arc::new(Mutex::new(Vec::new())),
                    data: Vec::new(),
                    committed: 0,
                }
            }

            fn prepare_register_blob(
                &self,
                _key: u64,
                _max_leaf_bytes: usize,
            ) -> Result<(), Error> {
                Ok(())
            }

            fn deliver_child_sparse(
                &self,
                child_key: u64,
                child_target_offset: u64,
                child_length: u64,
                _trace_flow_id: u64,
            ) -> Result<(), Error> {
                *self.sparse_attempts.lock() += 1;
                if let Some(status) = *self.fail_sparse_status.lock() {
                    return Err(Error::from(status));
                }
                self.sparse_ranges.lock().push((child_key, child_target_offset, child_length));
                Ok(())
            }

            fn child_parent_alignment(&self, parent_file: &File) -> u64 {
                self.parent_align_override.unwrap_or_else(|| parent_file.verification_alignment())
            }

            fn begin_child_compressed_delivery(
                self: &Arc<Self>,
                child_key: u64,
                child_range: Range<u64>,
                _header: erofs_zmap::CompressedWindowHeader,
                runs: &[erofs_zmap::RawParentRun],
                _extents: erofs_zmap::PlannedWindowExtents,
                _child_file_size: u64,
                _trace_flow_id: u64,
                mut on_request: impl FnMut(Self::Request),
            ) -> Result<(), Error> {
                *self.begin_attempts.lock() += 1;
                if let Some(status) = *self.fail_begin_status.lock() {
                    return Err(Error::from(status));
                }
                let run_ranges: Vec<Range<u64>> = runs
                    .iter()
                    .map(|r| r.parent_offset()..r.parent_offset() + u64::from(r.length()))
                    .collect();
                self.begun_ranges.lock().push((child_key, child_range, run_ranges));
                for run in runs {
                    on_request(ArmedTestRequest {
                        key: child_key,
                        range: run.parent_offset()..run.parent_offset() + u64::from(run.length()),
                        armed: false,
                        armed_drops: Arc::new(Mutex::new(Vec::new())),
                        data: Vec::new(),
                        committed: 0,
                    });
                }
                Ok(())
            }

            fn fail_child_compressed_range(
                &self,
                child_key: u64,
                child_range: Range<u64>,
                status: zx::Status,
                _trace_flow_id: u64,
            ) {
                self.failed_ranges.lock().push((child_key, child_range, status));
            }

            fn fail_page_request(&self, key: u64, status: zx::Status, range: Range<u64>) {
                self.failed_page_requests.lock().push((key, range, status));
            }
        }

        let parent_size = 64 * 1024u64;
        let service = Arc::new(FakeBlockService::new(vec![0u8; parent_size as usize]));
        let parent_extents = Extents::try_new(&[Extent::new(0..parent_size, Some(0))], 0).unwrap();
        let parent_file = Arc::new(File::new(parent_extents, parent_size, Transform::None));

        // 1. Large multi-megabyte sparse compressed file verifies MAX_READ_BUFFER_SIZE chunking
        // and sparse sub-window delivery.
        let large_file_size = (MAX_READ_BUFFER_SIZE as u64) * 2 + 4096;
        let zmap_offset = 4096u64;
        let total_lclusters = large_file_size / 4096;
        let zmap_length = (total_lclusters * 8) as u32;
        let mut parent_image = vec![0u8; parent_size as usize];
        // lcn 0: Sparse Head (Plain with blkaddr 0), lcn 1..: NonHead with delta0 = 1.
        let sparse_head = erofs_zmap::LClusterIndex {
            advisory_flags: 0u16.into(),
            extent_start_offset: 0u16.into(),
            data_union: 0u32.to_le_bytes(),
        };
        parent_image[zmap_offset as usize..zmap_offset as usize + 8]
            .copy_from_slice(sparse_head.as_bytes());
        for lcn in 1..total_lclusters as usize {
            let delta = (lcn as u16).to_le_bytes();
            let non_head = erofs_zmap::LClusterIndex {
                advisory_flags: 2u16.into(),
                extent_start_offset: 0u16.into(),
                data_union: [delta[0], delta[1], 0, 0],
            };
            let off = zmap_offset as usize + lcn * 8;
            parent_image[off..off + 8].copy_from_slice(non_head.as_bytes());
        }
        let parent_vmo = zx::Vmo::create(parent_size).unwrap();
        parent_vmo.write(&parent_image, 0).unwrap();

        let large_spec = erofs_zmap::ErofsZmapSpec {
            image_offset: 0,
            zmap_offset,
            zmap_length,
            file_size: large_file_size,
            block_size: 4096,
            layout: erofs_zmap::ZmapLayout::Full,
            zero_padding: true,
        };
        let large_child = Arc::new(File::new_child_compressed(1, large_spec));
        let handler = RecordingCompressedHandler::new(Some(4096));
        let started = large_child.read_child_compressed_range(
            70,
            0..large_file_size,
            0,
            &parent_file,
            &parent_vmo,
            service.as_ref(),
            &handler,
        );
        assert!(!started);
        assert_eq!(
            *handler.sparse_ranges.lock(),
            vec![
                (70, 0, MAX_READ_BUFFER_SIZE as u64),
                (70, MAX_READ_BUFFER_SIZE as u64, MAX_READ_BUFFER_SIZE as u64),
                (70, (MAX_READ_BUFFER_SIZE as u64) * 2, 4096),
            ]
        );

        // 2. Corrupt zmap entry -> IO_DATA_INTEGRITY via `fail_child_compressed_range`.
        let corrupt_vmo = zx::Vmo::create(parent_size).unwrap();
        let corrupt_entry = erofs_zmap::LClusterIndex {
            advisory_flags: 2u16.into(), // NonHead at lcn 0 -> ExpectedHeadLCluster
            extent_start_offset: 0u16.into(),
            data_union: [0, 0, 0, 0],
        };
        corrupt_vmo.write(corrupt_entry.as_bytes(), zmap_offset).unwrap();
        let small_spec = erofs_zmap::ErofsZmapSpec {
            image_offset: 0,
            zmap_offset,
            zmap_length: 8,
            file_size: 4096,
            block_size: 4096,
            layout: erofs_zmap::ZmapLayout::Full,
            zero_padding: true,
        };
        let small_child = Arc::new(File::new_child_compressed(1, small_spec));
        handler.failed_ranges.lock().clear();
        let _ = small_child.read_child_compressed_range(
            71,
            0..4096,
            0,
            &parent_file,
            &corrupt_vmo,
            service.as_ref(),
            &handler,
        );
        assert_eq!(
            *handler.failed_ranges.lock(),
            vec![(71, 0..4096, zx::Status::IO_DATA_INTEGRITY)]
        );

        // 3. Zmap VMO read error (parent VMO too small) -> propagates zx::Status::OUT_OF_RANGE.
        let tiny_vmo = zx::Vmo::create(4096).unwrap();
        handler.failed_ranges.lock().clear();
        let _ = small_child.read_child_compressed_range(
            72,
            0..4096,
            0,
            &parent_file,
            &tiny_vmo,
            service.as_ref(),
            &handler,
        );
        assert_eq!(*handler.failed_ranges.lock(), vec![(72, 0..4096, zx::Status::OUT_OF_RANGE)]);

        // 4. `begin_child_compressed_delivery` and `deliver_child_sparse` error handling:
        // non-cancellation statuses are preserved; `CANCELED` suppresses failure reporting.
        let valid_plain = erofs_zmap::LClusterIndex {
            advisory_flags: 0u16.into(),
            extent_start_offset: 0u16.into(),
            data_union: 2u32.to_le_bytes(),
        };
        let valid_vmo = zx::Vmo::create(parent_size).unwrap();
        valid_vmo.write(valid_plain.as_bytes(), zmap_offset).unwrap();
        *handler.fail_begin_status.lock() = Some(zx::Status::NO_MEMORY);
        handler.failed_ranges.lock().clear();
        let _ = small_child.read_child_compressed_range(
            73,
            0..4096,
            0,
            &parent_file,
            &valid_vmo,
            service.as_ref(),
            &handler,
        );
        assert_eq!(*handler.failed_ranges.lock(), vec![(73, 0..4096, zx::Status::NO_MEMORY)]);

        *handler.fail_begin_status.lock() = Some(zx::Status::CANCELED);
        handler.failed_ranges.lock().clear();
        let _ = small_child.read_child_compressed_range(
            73,
            0..4096,
            0,
            &parent_file,
            &valid_vmo,
            service.as_ref(),
            &handler,
        );
        assert!(handler.failed_ranges.lock().is_empty());
        *handler.fail_begin_status.lock() = None;

        // `deliver_child_sparse` errors preserve status and suppress `CANCELED`.
        *handler.fail_sparse_status.lock() = Some(zx::Status::BAD_STATE);
        handler.failed_ranges.lock().clear();
        let _ = large_child.read_child_compressed_range(
            70,
            0..4096,
            0,
            &parent_file,
            &parent_vmo,
            service.as_ref(),
            &handler,
        );
        assert_eq!(
            *handler.failed_ranges.lock(),
            vec![(70, 0..large_child.read_ahead_size(), zx::Status::BAD_STATE)]
        );
        *handler.fail_sparse_status.lock() = Some(zx::Status::CANCELED);
        handler.failed_ranges.lock().clear();
        let _ = large_child.read_child_compressed_range(
            70,
            0..4096,
            0,
            &parent_file,
            &parent_vmo,
            service.as_ref(),
            &handler,
        );
        assert!(handler.failed_ranges.lock().is_empty());
        *handler.fail_sparse_status.lock() = None;

        // 5. Non-sparse happy path: starts async I/O, records `begun_ranges`, and clamps
        // `parent_align` to at least `max(BLOCK_SIZE, page_size)` even when the handler requests
        // a sub-page alignment (512 B).
        let clamp_handler = RecordingCompressedHandler::new(Some(512));
        let expected_align = max(BLOCK_SIZE, page_size().get());
        let reads_before = service.read_count();
        let started_non_sparse = small_child.read_child_compressed_range(
            76,
            0..4096,
            0,
            &parent_file,
            &valid_vmo,
            service.as_ref(),
            &clamp_handler,
        );
        assert!(started_non_sparse);
        assert!(service.read_count() > reads_before);
        let expected_run_start = (2 * 4096u64) / expected_align * expected_align;
        assert_eq!(
            *clamp_handler.begun_ranges.lock(),
            vec![(76, 0..4096, vec![expected_run_start..expected_run_start + expected_align])]
        );

        // 6. Multi-chunk `plan_compressed_windows` failing on the second `MAX_READ_BUFFER_SIZE`
        // chunk returns `started_async_io == true` and fails only
        // `chunk_start..child_read_range.end`, while `CANCELED` on chunk 0 returns early without
        // processing chunk 1.
        let two_chunk_size = (MAX_READ_BUFFER_SIZE as u64) + 4096;
        let two_chunk_lclusters = two_chunk_size / 4096;
        let mut two_chunk_image = vec![0u8; parent_size as usize];
        // Chunk 0 (lcn 0..256): lcn 0 is a valid 4 KiB plain extent at parent block 2 (starting
        // async I/O), followed by sparse lcn 1..256 so the entire chunk fits within `parent_size`.
        two_chunk_image[zmap_offset as usize..zmap_offset as usize + 8]
            .copy_from_slice(valid_plain.as_bytes());
        two_chunk_image[zmap_offset as usize + 8..zmap_offset as usize + 16]
            .copy_from_slice(sparse_head.as_bytes());
        for lcn in 2..(MAX_READ_BUFFER_SIZE / 4096) {
            let delta = ((lcn - 1) as u16).to_le_bytes();
            let non_head = erofs_zmap::LClusterIndex {
                advisory_flags: 2u16.into(),
                extent_start_offset: 0u16.into(),
                data_union: [delta[0], delta[1], 0, 0],
            };
            let off = zmap_offset as usize + lcn * 8;
            two_chunk_image[off..off + 8].copy_from_slice(non_head.as_bytes());
        }
        // Chunk 1 (lcn 256): corrupt NonHead with delta0 = 0 -> fails `plan_compressed_windows`.
        let corrupt_chunk1_off = zmap_offset as usize + (MAX_READ_BUFFER_SIZE / 4096) * 8;
        two_chunk_image[corrupt_chunk1_off..corrupt_chunk1_off + 8]
            .copy_from_slice(corrupt_entry.as_bytes());
        let two_chunk_vmo = zx::Vmo::create(parent_size).unwrap();
        two_chunk_vmo.write(&two_chunk_image, 0).unwrap();
        let two_chunk_spec = erofs_zmap::ErofsZmapSpec {
            image_offset: 0,
            zmap_offset,
            zmap_length: (two_chunk_lclusters * 8) as u32,
            file_size: two_chunk_size,
            block_size: 4096,
            layout: erofs_zmap::ZmapLayout::Full,
            zero_padding: true,
        };
        let two_chunk_child = Arc::new(File::new_child_compressed(1, two_chunk_spec));
        let chunk_err_handler = RecordingCompressedHandler::new(Some(4096));
        let started_partial = two_chunk_child.read_child_compressed_range(
            79,
            0..two_chunk_size,
            0,
            &parent_file,
            &two_chunk_vmo,
            service.as_ref(),
            &chunk_err_handler,
        );
        assert!(started_partial);
        assert_eq!(
            *chunk_err_handler.failed_ranges.lock(),
            vec![(79, MAX_READ_BUFFER_SIZE as u64..two_chunk_size, zx::Status::IO_DATA_INTEGRITY)]
        );

        // `CANCELED` on chunk 0 returns early without invoking subsequent sub-windows or chunks.
        let cancel_handler = RecordingCompressedHandler::new(Some(4096));
        *cancel_handler.fail_sparse_status.lock() = Some(zx::Status::CANCELED);
        let _ = large_child.read_child_compressed_range(
            70,
            0..large_file_size,
            0,
            &parent_file,
            &parent_vmo,
            service.as_ref(),
            &cancel_handler,
        );
        assert_eq!(*cancel_handler.sparse_attempts.lock(), 1);
        assert!(cancel_handler.failed_ranges.lock().is_empty());

        *cancel_handler.fail_sparse_status.lock() = None;
        *cancel_handler.sparse_attempts.lock() = 0;
        *cancel_handler.fail_begin_status.lock() = Some(zx::Status::CANCELED);
        let _ = two_chunk_child.read_child_compressed_range(
            79,
            0..two_chunk_size,
            0,
            &parent_file,
            &two_chunk_vmo,
            service.as_ref(),
            &cancel_handler,
        );
        assert_eq!(*cancel_handler.begin_attempts.lock(), 1);
        assert_eq!(*cancel_handler.sparse_attempts.lock(), 0);
        assert!(cancel_handler.failed_ranges.lock().is_empty());

        // 7. `parent_align` with a `Transform::Compressed` parent, a non-multiple
        // `requested_align > min_align`, and overflowing alignment failing with
        // `IO_DATA_INTEGRITY`.
        let (compressed_parent, compressed_data) = make_compressed_test_file(false);
        let compressed_service = FakeBlockService::new(compressed_data);
        let compressed_chunk_size = compressed_parent.compression_info().unwrap().chunk_size();
        // Request a non-multiple alignment slightly above `compressed_chunk_size` so it must
        // round up to `2 * compressed_chunk_size`.
        let non_multiple_align = compressed_chunk_size + 4096;
        let expected_rounded_align = compressed_chunk_size * 2;
        let align_handler = RecordingCompressedHandler::new(Some(non_multiple_align));
        let started_comp = small_child.read_child_compressed_range(
            80,
            0..4096,
            0,
            &compressed_parent,
            &valid_vmo,
            &compressed_service,
            &align_handler,
        );
        assert!(started_comp);
        assert_eq!(
            *align_handler.begun_ranges.lock(),
            vec![(80, 0..4096, vec![0..expected_rounded_align])]
        );

        let overflow_handler = RecordingCompressedHandler::new(Some(u64::MAX));
        let started_overflow = small_child.read_child_compressed_range(
            81,
            0..4096,
            0,
            &compressed_parent,
            &valid_vmo,
            &compressed_service,
            &overflow_handler,
        );
        assert!(!started_overflow);
        assert_eq!(
            *overflow_handler.failed_ranges.lock(),
            vec![(81, 0..4096, zx::Status::IO_DATA_INTEGRITY)]
        );

        // 8. `dispatch_page_request` keeps `req` armed when parent is `FileLookup::Missing` or
        // when the fault is out of range, disarms `req` and calls `fail_page_request` on
        // `FileLookup::Loading` and `FileLookup::Failed`, fails with `BAD_STATE` when `parent_vmo`
        // is unregistered, dispatches end-to-end once registered, and skips parent profile
        // recording.
        let dispatch_handler = RecordingCompressedHandler {
            sparse_ranges: Mutex::new(Vec::new()),
            failed_ranges: Mutex::new(Vec::new()),
            failed_page_requests: Mutex::new(Vec::new()),
            begun_ranges: Mutex::new(Vec::new()),
            fail_begin_status: Mutex::new(None),
            fail_sparse_status: Mutex::new(None),
            begin_attempts: Mutex::new(0),
            sparse_attempts: Mutex::new(0),
            parent_align_override: Some(4096),
            vmos: Mutex::new(HashMap::new()),
        };
        let parent_files =
            Arc::new(Files::new(service.clone(), dispatch_handler, zx::Port::create()));
        let child_files = Files::new_child(service, zx::Port::create(), parent_files.clone());
        let armed_drops = Arc::new(Mutex::new(Vec::new()));
        let req_missing = ArmedTestRequest {
            key: 74,
            range: 0..4096,
            armed: true,
            armed_drops: armed_drops.clone(),
            data: Vec::new(),
            committed: 0,
        };
        child_files.dispatch_page_request(74, &small_child, req_missing);
        assert_eq!(*armed_drops.lock(), vec![(74, 0..4096)]);

        // `FileLookup::Loading` -> disarms `req` and calls `fail_page_request(BAD_STATE)`.
        parent_files.begin_loading(1);
        armed_drops.lock().clear();
        parent_files.delivery_handler().failed_page_requests.lock().clear();
        let req_loading = ArmedTestRequest {
            key: 74,
            range: 0..4096,
            armed: true,
            armed_drops: armed_drops.clone(),
            data: Vec::new(),
            committed: 0,
        };
        child_files.dispatch_page_request(74, &small_child, req_loading);
        assert!(armed_drops.lock().is_empty());
        assert_eq!(
            *parent_files.delivery_handler().failed_page_requests.lock(),
            vec![(74, 0..4096, zx::Status::BAD_STATE)]
        );

        // `FileLookup::Failed` -> disarms `req` and calls `fail_page_request(parent_status)`.
        parent_files.fail_with_slot_guard(1, zx::Status::IO_DATA_INTEGRITY, None);
        armed_drops.lock().clear();
        parent_files.delivery_handler().failed_page_requests.lock().clear();
        let req_failed = ArmedTestRequest {
            key: 74,
            range: 0..4096,
            armed: true,
            armed_drops: armed_drops.clone(),
            data: Vec::new(),
            committed: 0,
        };
        child_files.dispatch_page_request(74, &small_child, req_failed);
        assert!(armed_drops.lock().is_empty());
        assert_eq!(
            *parent_files.delivery_handler().failed_page_requests.lock(),
            vec![(74, 0..4096, zx::Status::IO_DATA_INTEGRITY)]
        );

        // Insert parent file without registering `parent_vmo` -> `fail_child_compressed_range`
        // called with `BAD_STATE` and `req` disarmed.
        parent_files.insert(1, parent_file);
        armed_drops.lock().clear();
        let req_no_vmo = ArmedTestRequest {
            key: 75,
            range: 0..4096,
            armed: true,
            armed_drops: armed_drops.clone(),
            data: Vec::new(),
            committed: 0,
        };
        child_files.dispatch_page_request(75, &small_child, req_no_vmo);
        assert!(armed_drops.lock().is_empty());
        assert_eq!(
            *parent_files.delivery_handler().failed_ranges.lock(),
            vec![(75, 0..4096, zx::Status::BAD_STATE)]
        );

        // Expose `parent_vmo` via `DeliveryHandler::get_vmo` -> out-of-range fault leaves `req`
        // armed so direct pagers do not hang, while in-range fault disarms `req`, starts
        // compressed delivery, and skips parent profile recording.
        parent_files.delivery_handler().vmos.lock().insert(1, Arc::new(valid_vmo));
        parent_files.start_recording().unwrap();
        armed_drops.lock().clear();
        let req_oob = ArmedTestRequest {
            key: 77,
            range: 4096..8192,
            armed: true,
            armed_drops: armed_drops.clone(),
            data: Vec::new(),
            committed: 0,
        };
        child_files.dispatch_page_request(77, &small_child, req_oob);
        assert_eq!(*armed_drops.lock(), vec![(77, 4096..8192)]);

        armed_drops.lock().clear();
        parent_files.delivery_handler().begun_ranges.lock().clear();
        let req_ok = ArmedTestRequest {
            key: 78,
            range: 0..4096,
            armed: true,
            armed_drops: armed_drops.clone(),
            data: Vec::new(),
            committed: 0,
        };
        child_files.dispatch_page_request(78, &small_child, req_ok);
        assert!(armed_drops.lock().is_empty());
        assert_eq!(
            *parent_files.delivery_handler().begun_ranges.lock(),
            vec![(78, 0..4096, vec![expected_run_start..expected_run_start + expected_align])]
        );
        let profile_vmo = parent_files.stop_recording().unwrap();
        assert_eq!(profile_vmo.get_size().unwrap(), 0);
    }

    fn make_compressed_test_file(corrupt_first_byte: bool) -> (Arc<File>, Vec<u8>) {
        const BLOB_LEN: usize = 64 * 1024;
        let data: Vec<u8> = (0..BLOB_LEN).map(|i| ((i / 64) % 251) as u8).collect();
        let archive = ChunkedArchive::new(
            &data,
            ChunkedArchiveOptions::V3 { compression_algorithm: CompressionAlgorithm::Lz4 },
        )
        .unwrap();

        let mut compressed_offsets = Vec::new();
        let mut compressed_data = Vec::new();
        for (padding, chunk) in archive.chunks_with_padding() {
            compressed_offsets.push(compressed_data.len() as u64);
            compressed_data.extend_from_slice(padding);
            compressed_data.extend_from_slice(&chunk.compressed_data);
        }
        let stored_size = compressed_data.len() as u64;
        let stored_aligned = stored_size.next_multiple_of(BLOCK_SIZE);
        compressed_data.resize(stored_aligned as usize, 0);
        if corrupt_first_byte {
            compressed_data[0] ^= 0xff;
        }

        let extents = Extents::try_new([Extent::new(0..stored_aligned, Some(0))], 0).unwrap();
        let compression_info = CompressionInfo::new_lz4_with_raw_chunks(
            archive.chunk_size() as u64,
            BLOB_LEN as u64,
            stored_size,
            &compressed_offsets,
        )
        .unwrap();
        let file = Arc::new(File::new(extents, BLOB_LEN as u64, compression_info.into()));
        (file, compressed_data)
    }

    #[fuchsia::test]
    fn test_read_compressed_corruption_sets_io_data_integrity() {
        let (file, compressed_data) = make_compressed_test_file(true);
        let service = FakeBlockService::new(compressed_data);

        let (req, rx) = TestVecBuffer::new_with_range(0..4096);
        file.read_range(&service, req);
        assert_eq!(rx.failure_status(), Some(zx::Status::IO_DATA_INTEGRITY));
    }

    #[fuchsia::test]
    fn test_read_compressed_block_error_sets_io() {
        let (file, compressed_data) = make_compressed_test_file(false);
        let service = DelayedBlockService::new(compressed_data);
        service.fail_at_offset_with_status(0, zx::Status::NO_SPACE);

        let (req, rx) = TestVecBuffer::new_with_range(0..4096);
        file.read_range(&*service, req);
        service.wait_and_trigger_sync();
        assert_eq!(rx.failure_status(), Some(zx::Status::IO));
    }

    #[fuchsia::test]
    fn test_read_canceled_leaves_failure_status_none() {
        let raw_extents = Extents::try_new([Extent::new(0..BLOCK_SIZE, Some(0))], 0).unwrap();
        let raw_file = Arc::new(File::new(raw_extents, BLOCK_SIZE, Transform::None));
        let raw_service = DelayedBlockService::new(vec![0u8; BLOCK_SIZE as usize]);
        raw_service.fail_at_offset_with_status(0, zx::Status::CANCELED);
        let (raw_req, raw_rx) = TestVecBuffer::new_with_range(0..BLOCK_SIZE);
        raw_file.read_range(&*raw_service, raw_req);
        raw_service.wait_and_trigger_sync();
        assert_eq!(raw_rx.failure_status(), None);

        let (compressed_file, compressed_data) = make_compressed_test_file(false);
        let compressed_service = DelayedBlockService::new(compressed_data);
        compressed_service.fail_at_offset_with_status(0, zx::Status::CANCELED);
        let (compressed_req, compressed_rx) = TestVecBuffer::new_with_range(0..4096);
        compressed_file.read_range(&*compressed_service, compressed_req);
        compressed_service.wait_and_trigger_sync();
        assert_eq!(compressed_rx.failure_status(), None);
    }

    #[fuchsia::test]
    fn test_read_compressed_commit_error_preserves_failure_status() {
        struct FailingCommitRequest {
            inner: TestVecBuffer,
            commit_status: Option<zx::Status>,
        }

        impl DataBuffer for FailingCommitRequest {
            fn range(&self) -> Range<u64> {
                self.inner.range()
            }
            fn mut_ptr_slice(&mut self) -> MutPtrByteSlice<'_> {
                self.inner.mut_ptr_slice()
            }
            fn commit(&mut self, _size: usize) -> Result<(), ChunkedArchiveError> {
                if let Some(status) = self.commit_status {
                    self.inner.set_failure_status(status);
                }
                Err(ChunkedArchiveError::CommitError)
            }
        }

        impl PageRequest for FailingCommitRequest {
            fn prepare(
                &mut self,
                read_range: Range<u64>,
                delivery_alignment: DeliveryAlignment,
            ) -> Result<(), ChunkedArchiveError> {
                self.inner.prepare(read_range, delivery_alignment)
            }
            fn split_at(&mut self, mid: u64) -> Self {
                Self { inner: self.inner.split_at(mid), commit_status: self.commit_status }
            }
            fn set_failure_status(&mut self, status: zx::Status) {
                self.inner.set_failure_status(status);
            }
        }

        let (file, compressed_data) = make_compressed_test_file(false);
        let service = FakeBlockService::new(compressed_data);

        for commit_status in [Some(zx::Status::NO_MEMORY), None] {
            let (inner, rx) = TestVecBuffer::new_with_range(0..4096);
            let req = FailingCommitRequest { inner, commit_status };
            file.read_range(&service, req);
            assert_eq!(rx.failure_status(), commit_status);
        }
    }
}
