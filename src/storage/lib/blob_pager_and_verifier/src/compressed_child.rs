// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Verifier-side staging, Merkle verification, and LZ4 decompression for compressed EROFS child
//! VMOs.
//!
//! # Architecture (verifier side)
//! While the block driver (`mapping` and `block_server::verifier::compressed_child`) resolves
//! EROFS zmap extents from the parent VMO and reads the needed verification-aligned parent runs,
//! decompression runs here in `blob_pager_and_verifier` so that untrusted compressed blocks are
//! only fed to LZ4 *after* Merkle verification succeeds against the parent blob's
//! [`fuchsia_merkle::ReadSizedMerkleVerifier`].
//!
//! # Per-worker private trusted VMO (zero idle RAM, zero-copy TOCTOU-free staging)
//! Each delivery worker thread lazily initializes one private trusted VMO
//! ([`CompressedWorkerState`], backed by [`BufferSource::new_trusted`] with `ZX_RIGHT_TRANSFER`
//! stripped so no other process can mutate it, partitioned into three disjoint [`OwnedBuffer`]
//! regions via [`BufferAllocator`] for safe `&[u8]` / `&mut [u8]` slice access without `unsafe`).
//! Keeping the VMO per-worker removes heap allocations, idle heap retention, and cross-worker
//! allocator mutex contention:
//!
//! ```text
//! [0 .. 16 MiB)         [16 MiB .. 18 MiB)            [18 MiB .. 19 MiB)
//! +---------------------+-----------------------------+---------------------------+
//! |   staging region    |   on-demand LZ4 scratch     |  decompression transfer   |
//! |   (right-aligned)   |   (VmoScratch)              |  (CompressedTransfer)     |
//! +---------------------+-----------------------------+---------------------------+
//!         ^--- payload_len ---^--- scratch_committed ---^
//!         |________ single VmoOp::DECOMMIT on drop _____|
//! ```
//!
//! 1. **Zero-copy staging and immediate FIFO release:**
//!    [`ChildCompressedData::stage_payload_and_release`] moves the incoming parent runs plus
//!    trailing 4 KiB window metadata page out of the shared `delivery_vmo` via
//!    `zx_vmo_transfer_data` directly into the staging region, then immediately drops `raw_msg`.
//!    This eliminates shared-memory TOCTOU during verification/decompression, avoids `memcpy` and a
//!    separate `delivery_vmo` decommit, and frees the FIFO slot before CPU-bound work begins.
//! 2. **Single-syscall reclamation:** Staging payloads are placed flush against
//!    `STAGING_END_OFFSET` (`16 MiB`, matching `DELIVERY_VMO_SIZE` so large compressed parent
//!    chunks never hit a tighter staging cap), immediately adjacent to `SCRATCH_START_OFFSET`
//!    (`16 MiB`). When a compressed extent partially overlaps the window boundary, [`VmoScratch`]
//!    commits only the needed pages in `[16 MiB .. 18 MiB)`. Dropping [`StagedCompressedPayload`]
//!    reclaims both staging and any committed scratch pages in one contiguous `VmoOp::DECOMMIT`
//!    syscall.
//! 3. **Transfer region & chunking:** [`CompressedTransfer::decompress_chunk`] pre-commits each
//!    output chunk (bounded to [`MAX_COMPRESSED_CHILD_WINDOW_BYTES`] = 1 MiB so highly-compressible
//!    windows > 1 MiB stream safely) in one `VmoOp::COMMIT` syscall and supplies it to the child
//!    VMO via `zx_pager_supply_pages`, which transfers the physical pages out automatically. Any
//!    unsupplied transfer pages on error paths are decommitted on drop, leaving 0 bytes committed
//!    when idle.
//!
//! # Failure handling
//! During delivery, [`ChildCompressedPagesDelivery`] tracks `supplied_end` and guarantees via
//! `Drop` that any unsupplied suffix of `child_range` is failed with `ZX_PAGER_OP_FAIL` on
//! driver-reported errors, Merkle mismatches, or corrupt wire/LZ4 payloads.

use crate::delivery::is_payload_in_bounds;
use crate::{Cache, ChildVmo, DeliveryBlob, status_from_error};
use anyhow::{Error, bail};
use fidl_fuchsia_storage_mapping as fmapping;
use mapping::{DELIVERY_VMO_SIZE, RawDeliveryCommand};
use std::ops::Range;
use std::sync::Arc;
use storage_device::buffer::OwnedBuffer;
use storage_device::buffer_allocator::{BufferAllocator, BufferSource};
use storage_ptr_slice::PtrByteSlice;
use storage_units::page_size;
use zx;

pub const MAX_COMPRESSED_CHILD_WINDOW_BYTES: usize = 1024 * 1024;
/// Matches `DELIVERY_VMO_SIZE` (16 MiB VA, 0 bytes committed when idle) so any valid payload that
/// fits in `delivery_vmo` (including single-page windows on large-chunk Type1/Type2 parent blobs)
/// can be staged zero-copy without an artificial smaller ceiling.
pub const MAX_COMPRESSED_STAGING_BYTES: usize = DELIVERY_VMO_SIZE as usize;
const MAX_COMPRESSED_SCRATCH_BYTES: usize = erofs_zmap::MAX_COMPRESSED_EXTENT_LOGICAL_LEN as usize;

const STAGING_END_OFFSET: usize = MAX_COMPRESSED_STAGING_BYTES;
const SCRATCH_START_OFFSET: usize = STAGING_END_OFFSET;
const TRANSFER_START_OFFSET: usize = SCRATCH_START_OFFSET + MAX_COMPRESSED_SCRATCH_BYTES;
const WORKER_VMO_SIZE: usize = TRANSFER_START_OFFSET + MAX_COMPRESSED_CHILD_WINDOW_BYTES;

const _: () = {
    assert!(
        MAX_COMPRESSED_STAGING_BYTES
            >= erofs_zmap::MAX_COMPRESSED_WINDOW_PARENT_BYTES + erofs_zmap::METADATA_PAGE_SIZE
    );
};

struct WorkerBuffers {
    staging: OwnedBuffer,
    scratch: OwnedBuffer,
    transfer: OwnedBuffer,
    allocator: Arc<BufferAllocator>,
}

/// Lazily initialized private trusted VMO backing zero-copy staging, on-demand LZ4 boundary
/// scratch, and decompression output for a single delivery worker thread.
///
/// See the module-level documentation for the `[staging | scratch | transfer]` layout and zero
/// idle committed-RAM invariants.
#[derive(Default)]
pub struct CompressedWorkerState {
    buffers: Option<WorkerBuffers>,
}

impl CompressedWorkerState {
    pub fn new() -> Self {
        Self::default()
    }

    fn get_or_init_buffers(&mut self) -> &mut WorkerBuffers {
        self.buffers.get_or_insert_with(|| {
            let source = BufferSource::new_trusted(WORKER_VMO_SIZE);
            let _ = source.vmo().set_name(&zx::Name::new_lossy("erofs-decomp-worker"));
            let allocator = Arc::new(BufferAllocator::new(page_size().into(), source));
            let staging = allocator.allocate_buffer_sync_owned(MAX_COMPRESSED_STAGING_BYTES);
            let scratch = allocator.allocate_buffer_sync_owned(MAX_COMPRESSED_SCRATCH_BYTES);
            let transfer = allocator.allocate_buffer_sync_owned(MAX_COMPRESSED_CHILD_WINDOW_BYTES);
            // `BuddyAllocator` packs allocations lowest-offset-first; assert contiguity so
            // `StagedCompressedPayload::drop` can reclaim staging + scratch in one syscall.
            assert_eq!(staging.range(), 0..STAGING_END_OFFSET);
            assert_eq!(scratch.range(), SCRATCH_START_OFFSET..TRANSFER_START_OFFSET);
            assert_eq!(transfer.range(), TRANSFER_START_OFFSET..WORKER_VMO_SIZE);
            WorkerBuffers { staging, scratch, transfer, allocator }
        })
    }

    #[cfg(test)]
    pub fn committed_bytes(&self) -> u64 {
        self.buffers
            .as_ref()
            .map_or(0, |b| b.allocator.buffer_source().vmo().info().unwrap().committed_bytes)
    }
}

struct VmoScratch<'a> {
    source: &'a BufferSource,
    scratch: &'a mut OwnedBuffer,
    committed_len: &'a mut usize,
}

impl erofs_zmap::DecompressScratch for VmoScratch<'_> {
    fn as_mut_slice(&mut self, len: usize) -> Result<&mut [u8], erofs_zmap::ZmapError> {
        if len > self.scratch.len() {
            return Err(erofs_zmap::ZmapError::InvalidWireFormat(
                "compressed extent exceeds scratch buffer",
            ));
        }
        if len > *self.committed_len {
            let new_committed =
                page_size().align_up(len as u64).ok_or(erofs_zmap::ZmapError::Overflow)? as usize;
            debug_assert!(new_committed <= self.scratch.len());
            let scratch_start = self.scratch.range().start;
            let _ = self
                .source
                .commit_range(scratch_start + *self.committed_len..scratch_start + new_committed);
            *self.committed_len = new_committed;
        }
        let slice = self.scratch.try_as_mut_slice().expect("worker scratch buffer must be trusted");
        Ok(&mut slice[..len])
    }
}

/// Mutable view of the scratch and transfer regions of a [`StagedCompressedPayload`], disjoint
/// from its immutable staged runs and metadata slices.
pub struct CompressedTransfer<'a> {
    source: &'a BufferSource,
    scratch: &'a mut OwnedBuffer,
    transfer: &'a mut OwnedBuffer,
    scratch_committed_len: &'a mut usize,
    transfer_committed_len: &'a mut usize,
}

impl CompressedTransfer<'_> {
    /// Pre-commits `chunk_range.len()` bytes in the transfer region and decompresses
    /// `chunk_range` directly into it using on-demand VMO-backed scratch.
    pub fn decompress_chunk(
        &mut self,
        header: &erofs_zmap::CompressedWindowHeader,
        extents: &[erofs_zmap::RawWindowExtent],
        verified_runs: &[u8],
        chunk_range: Range<u64>,
        file_size: u64,
    ) -> Result<(), erofs_zmap::ZmapError> {
        let chunk_len = usize::try_from(
            chunk_range
                .end
                .checked_sub(chunk_range.start)
                .ok_or(erofs_zmap::ZmapError::InvalidWireFormat("inverted chunk_range"))?,
        )
        .map_err(|_| erofs_zmap::ZmapError::Overflow)?;
        assert!(chunk_len <= self.transfer.len());
        let aligned_chunk_len =
            page_size().align_up(chunk_len as u64).ok_or(erofs_zmap::ZmapError::Overflow)? as usize;
        // Pre-commit the transfer slice and install writable PTEs in one syscall instead of taking
        // synchronous write page faults for every page decompressed into a recycled transfer range
        // after `zx_pager_supply_pages`.
        let transfer_start = self.transfer.range().start;
        let _ = self.source.commit_range(transfer_start..transfer_start + aligned_chunk_len);
        *self.transfer_committed_len = aligned_chunk_len;

        let dest =
            &mut self.transfer.try_as_mut_slice().expect("worker transfer buffer must be trusted")
                [..chunk_len];
        let mut scratch = VmoScratch {
            source: self.source,
            scratch: self.scratch,
            committed_len: self.scratch_committed_len,
        };
        erofs_zmap::decompress_window(
            header,
            extents,
            verified_runs,
            chunk_range,
            file_size,
            dest,
            &mut scratch,
        )
    }

    /// Supplies the previously decompressed chunk from the transfer region into `child_vmo`.
    pub fn supply_chunk(
        &mut self,
        pager: &zx::Pager,
        child_vmo: &zx::Vmo,
        chunk_range: Range<u64>,
    ) -> Result<(), zx::Status> {
        let chunk_len = chunk_range.end - chunk_range.start;
        debug_assert_eq!(*self.transfer_committed_len as u64, chunk_len);
        pager.supply_pages(
            child_vmo,
            chunk_range,
            self.source.vmo(),
            self.transfer.range().start as u64,
        )?;
        *self.transfer_committed_len = 0;
        Ok(())
    }
}

/// RAII guard for a `ChildCompressedData` payload transferred into a worker's private trusted VMO.
///
/// On drop, decommits the contiguous staging + scratch range in a single `VmoOp::DECOMMIT`
/// syscall (and any unsupplied transfer range on error paths) so the worker VMO retains 0 bytes of
/// committed physical RAM when idle.
pub struct StagedCompressedPayload<'a> {
    buffers: &'a mut WorkerBuffers,
    staging_start: usize,
    payload_len: usize,
    scratch_committed_len: usize,
    transfer_committed_len: usize,
}

impl StagedCompressedPayload<'_> {
    /// Splits the staged payload into immutable `(verified_runs, meta_bytes)` slices and a mutable
    /// [`CompressedTransfer`] over the disjoint scratch and transfer regions of the worker VMO.
    pub fn split_for_delivery(&mut self) -> (&[u8], &[u8], CompressedTransfer<'_>) {
        let runs_len = self.payload_len - erofs_zmap::METADATA_PAGE_SIZE;
        let staging =
            self.buffers.staging.try_as_slice().expect("worker staging buffer must be trusted");
        let local_start = self.staging_start - self.buffers.staging.range().start;
        let verified_runs = &staging[local_start..local_start + runs_len];
        let meta_bytes = &staging[local_start + runs_len..];
        let transfer = CompressedTransfer {
            source: self.buffers.allocator.buffer_source(),
            scratch: &mut self.buffers.scratch,
            transfer: &mut self.buffers.transfer,
            scratch_committed_len: &mut self.scratch_committed_len,
            transfer_committed_len: &mut self.transfer_committed_len,
        };
        (verified_runs, meta_bytes, transfer)
    }
}

impl Drop for StagedCompressedPayload<'_> {
    fn drop(&mut self) {
        let vmo = self.buffers.allocator.buffer_source().vmo();
        let staging_and_scratch_len = self.payload_len + self.scratch_committed_len;
        if staging_and_scratch_len > 0 {
            let _ = vmo.op_range(
                zx::VmoOp::DECOMMIT,
                self.staging_start as u64,
                staging_and_scratch_len as u64,
            );
        }
        if self.transfer_committed_len > 0 {
            let _ = vmo.op_range(
                zx::VmoOp::DECOMMIT,
                self.buffers.transfer.range().start as u64,
                self.transfer_committed_len as u64,
            );
        }
    }
}

/// Parameters for verifying and decompressing compressed EROFS parent runs delivered via
/// `DeliveryCommand::ChildCompressedData`.
pub struct ChildCompressedData<'a> {
    raw_msg: vmo_fifo::Message<'a, RawDeliveryCommand>,
    pub child_key: u64,
    pub offset: u32,
    pub length: u32,
    pub child_target_offset: u64,
    pub child_length: u32,
}

impl<'a> ChildCompressedData<'a> {
    pub fn new(
        raw_msg: vmo_fifo::Message<'a, RawDeliveryCommand>,
        child_key: u64,
        offset: u32,
        length: u32,
        child_target_offset: u64,
        child_length: u32,
    ) -> Self {
        let trace_flow_id = raw_msg.trace_flow_id;
        if trace_flow_id != 0 {
            storage_trace::flow_end!("storage", "page_fault", trace_flow_id.into());
        }
        Self { raw_msg, child_key, offset, length, child_target_offset, child_length }
    }

    /// Decommits any valid payload pages in `delivery_vmo` and drops `raw_msg` to release the FIFO
    /// slot when a delivery is discarded early (e.g. expired child key or failed parent blob).
    pub fn discard_payload_and_release(self, delivery_vmo: &zx::Vmo) {
        if self.length > 0
            && page_size().is_aligned(u64::from(self.offset) | u64::from(self.length))
            && is_payload_in_bounds(self.raw_msg.payload_size(), self.offset, self.length)
        {
            let vmo_offset = self.raw_msg.payload_region_offset() as u64 + u64::from(self.offset);
            let _ = delivery_vmo.op_range(zx::VmoOp::DECOMMIT, vmo_offset, u64::from(self.length));
        }
        drop(self.raw_msg);
    }

    /// Moves the parent runs and trailing 4 KiB window metadata page zero-copy out of shared
    /// `delivery_vmo` into `worker`'s private trusted VMO via `zx_vmo_transfer_data`, then drops
    /// `raw_msg` immediately to release the FIFO slot without pinning `delivery_vmo` pages,
    /// performing heap allocations, or exposing Merkle verification / LZ4 decompression to
    /// shared-memory TOCTOU.
    pub fn stage_payload_and_release<'w>(
        self,
        delivery_vmo: &zx::Vmo,
        worker: &'w mut CompressedWorkerState,
    ) -> Result<StagedCompressedPayload<'w>, Error> {
        let page_size = page_size();
        let meta_size = erofs_zmap::METADATA_PAGE_SIZE as u32;
        let payload_len = self.length as usize;
        if self.length <= meta_size
            || payload_len > MAX_COMPRESSED_STAGING_BYTES
            || !page_size.is_aligned(u64::from(self.offset) | u64::from(self.length))
            || !is_payload_in_bounds(self.raw_msg.payload_size(), self.offset, self.length)
        {
            let offset = self.offset;
            let length = self.length;
            self.discard_payload_and_release(delivery_vmo);
            return Err(Error::from(zx::Status::IO_DATA_INTEGRITY).context(format!(
                "Invalid ChildCompressedData payload: offset={offset}, length={length}"
            )));
        }

        let staging_start = STAGING_END_OFFSET - payload_len;
        let src_offset = self.raw_msg.payload_region_offset() as u64 + u64::from(self.offset);
        let buffers = worker.get_or_init_buffers();
        let source = buffers.allocator.buffer_source();
        if let Err(status) = source.vmo().transfer_data(
            zx::TransferDataOptions::empty(),
            staging_start as u64,
            payload_len as u64,
            delivery_vmo,
            src_offset,
        ) {
            // `zx_vmo_transfer_data` may have moved a subset of pages before failing; decommit
            // both the destination slice and any remaining source pages before releasing the FIFO
            // slot.
            let _ = source.vmo().op_range(
                zx::VmoOp::DECOMMIT,
                staging_start as u64,
                payload_len as u64,
            );
            self.discard_payload_and_release(delivery_vmo);
            return Err(
                Error::from(status).context("Failed to transfer ChildCompressedData payload")
            );
        }

        // All payload pages have been moved out of `delivery_vmo`, so release the FIFO slot
        // immediately before populating PTEs, verifying Merkle hashes, and decompressing.
        drop(self.raw_msg);

        // Populate PTEs for the transferred pages in a single syscall instead of taking per-page
        // read faults during Merkle verification and LZ4 decompression.
        let _ = source.commit_range(staging_start..STAGING_END_OFFSET);
        Ok(StagedCompressedPayload {
            buffers,
            staging_start,
            payload_len,
            scratch_committed_len: 0,
            transfer_committed_len: 0,
        })
    }
}

/// Manages a single `ChildCompressedData` delivery, ensuring `self.child_vmo` is failed on drop
/// unless [`ChildCompressedPagesDelivery::deliver`] succeeds in supplying the decompressed pages.
struct ChildCompressedPagesDelivery<'a> {
    cache: &'a Cache,
    child_vmo: Arc<ChildVmo>,
    parent_blob: Option<DeliveryBlob>,
    child_page_aligned_size: u64,
    child_target_offset: u64,
    child_length: u32,
    supplied_end: u64,
    status: Option<zx::Status>,
}

impl<'a> ChildCompressedPagesDelivery<'a> {
    fn child_range(&self) -> Range<u64> {
        let bounded_len = std::cmp::min(
            u64::from(self.child_length),
            self.child_page_aligned_size.saturating_sub(self.child_target_offset),
        );
        self.child_target_offset..self.child_target_offset + bounded_len
    }

    fn new(
        cache: &'a Cache,
        child_key: u64,
        child_target_offset: u64,
        child_length: u32,
    ) -> Result<Option<Self>, Error> {
        let Some((child_vmo, parent_blob)) =
            cache.lookup_child_and_parent_for_delivery(child_key)?
        else {
            return Ok(None);
        };

        let page_size = page_size();
        if !page_size.is_aligned(child_target_offset) {
            bail!(
                "ChildCompressedData child_target_offset must be page aligned: \
                 {child_target_offset}"
            );
        }
        if child_length == 0 || !page_size.is_aligned(u64::from(child_length)) {
            bail!(
                "ChildCompressedData child_length must be non-zero and page aligned: {child_length}"
            );
        }

        let child_page_aligned_size = page_size.align_up(child_vmo.len).ok_or_else(|| {
            Error::from(zx::Status::OUT_OF_RANGE).context("child VMO length alignment overflow")
        })?;
        if child_target_offset >= child_page_aligned_size {
            return Ok(None);
        }
        Ok(Some(Self {
            cache,
            child_vmo,
            parent_blob,
            child_page_aligned_size,
            child_target_offset,
            child_length,
            supplied_end: child_target_offset,
            status: Some(zx::Status::BAD_STATE),
        }))
    }

    fn deliver(
        mut self,
        data: ChildCompressedData<'_>,
        worker: &mut CompressedWorkerState,
    ) -> Result<(), Error> {
        let parent_key = self.child_vmo.parent_key;
        let cached_blob = match self.parent_blob.take() {
            Some(DeliveryBlob::Ready(blob)) => blob,
            Some(DeliveryBlob::Failed(_, status)) => {
                data.discard_payload_and_release(&self.cache.delivery_vmo);
                self.status = Some(status);
                return Err(Error::from(status).context(format!(
                    "ChildCompressedData received for failed parent blob {parent_key}"
                )));
            }
            None => {
                data.discard_payload_and_release(&self.cache.delivery_vmo);
                bail!("Unknown or expired parent key {parent_key}");
            }
        };
        let Some(verifier) = cached_blob.merkle_verifier.get() else {
            data.discard_payload_and_release(&self.cache.delivery_vmo);
            self.status = Some(zx::Status::BAD_STATE);
            return Err(Error::from(zx::Status::BAD_STATE).context(format!(
                "ChildCompressedData received for uninitialized parent blob {parent_key}"
            )));
        };

        let mut staged = match data.stage_payload_and_release(&self.cache.delivery_vmo, worker) {
            Ok(staged) => staged,
            Err(err) => {
                self.status = Some(status_from_error(&err));
                return Err(err);
            }
        };

        let result = (|| -> Result<(), Error> {
            let (verified_runs, meta_bytes, mut transfer) = staged.split_for_delivery();
            let (header, runs, extents) =
                erofs_zmap::decode_window_metadata(meta_bytes).map_err(|e| {
                    Error::from(zx::Status::IO_DATA_INTEGRITY)
                        .context(format!("Invalid compressed window metadata: {e}"))
                })?;

            let mut expected_runs_len = 0usize;
            for run in runs {
                expected_runs_len =
                    expected_runs_len.checked_add(run.length() as usize).ok_or_else(|| {
                        Error::from(zx::Status::IO_DATA_INTEGRITY)
                            .context("Parent runs length overflow")
                    })?;
            }
            if expected_runs_len != verified_runs.len() {
                return Err(Error::from(zx::Status::IO_DATA_INTEGRITY).context(format!(
                    "Compressed runs payload length mismatch: expected {expected_runs_len}, got {}",
                    verified_runs.len()
                )));
            }

            let page_size = page_size();
            let mut buffer_offset = 0usize;
            for run in runs {
                let run_offset = run.parent_offset();
                let run_len = run.length() as usize;
                if !page_size.is_aligned(run_offset | (run_len as u64)) {
                    return Err(Error::from(zx::Status::IO_DATA_INTEGRITY).context(format!(
                        "Unaligned compressed parent run: offset={run_offset}, len={run_len}"
                    )));
                }
                let run_slice =
                    PtrByteSlice::from(&verified_runs[buffer_offset..buffer_offset + run_len]);
                Cache::verify_blob_chunk(
                    parent_key,
                    cached_blob.len,
                    verifier,
                    run_offset,
                    run_slice,
                    true,
                )?;
                buffer_offset += run_len;
            }

            // Decompress and supply in chunks bounded by `MAX_COMPRESSED_CHILD_WINDOW_BYTES` so
            // large (> 1 MiB) highly-compressible windows fit in the worker's transfer region.
            let child_range = self.child_range();
            let max_chunk_bytes =
                page_size.align_down(MAX_COMPRESSED_CHILD_WINDOW_BYTES as u64).max(page_size.get());
            let mut chunk_start = child_range.start;
            while chunk_start < child_range.end {
                let chunk_end =
                    std::cmp::min(chunk_start.saturating_add(max_chunk_bytes), child_range.end);
                let chunk_range = chunk_start..chunk_end;
                let chunk_len = (chunk_end - chunk_start) as usize;
                {
                    storage_trace::duration!(
                        "storage",
                        "child-erofs-decompress",
                        "len" => chunk_len
                    );
                    transfer
                        .decompress_chunk(
                            &header,
                            extents,
                            verified_runs,
                            chunk_range.clone(),
                            self.child_vmo.len,
                        )
                        .map_err(|err| {
                            Error::from(zx::Status::IO_DATA_INTEGRITY)
                                .context(format!("Failed to decompress EROFS child window: {err}"))
                        })?;
                }

                transfer
                    .supply_chunk(&self.cache.pager, &self.child_vmo.vmo, chunk_range.clone())
                    .map_err(|status| {
                        Error::from(status)
                            .context("Failed to supply decompressed EROFS child pages")
                    })?;

                self.supplied_end = chunk_end;
                self.cache.record_page_fault_metrics(&self.child_vmo.pages_supplied, chunk_range);
                chunk_start = chunk_end;
            }

            self.status = None;
            Ok(())
        })();

        drop(staged);
        if let Err(err) = result {
            self.status = Some(status_from_error(&err));
            return Err(err);
        }
        Ok(())
    }
}

impl Drop for ChildCompressedPagesDelivery<'_> {
    fn drop(&mut self) {
        if let Some(status) = self.status.take() {
            let full_end = self.child_range().end;
            if self.supplied_end < full_end {
                self.cache.report_pager_failure(
                    &self.child_vmo.vmo,
                    self.supplied_end..full_end,
                    status,
                );
            }
        }
    }
}

/// Verifies incoming compressed EROFS parent runs, decompresses the logical window into `worker`'s
/// private trusted VMO, and supplies the resulting pages to the child VMO.
pub fn deliver_child_compressed_pages(
    cache: &Cache,
    data: ChildCompressedData<'_>,
    worker: &mut CompressedWorkerState,
) -> Result<(), Error> {
    match ChildCompressedPagesDelivery::new(
        cache,
        data.child_key,
        data.child_target_offset,
        data.child_length,
    ) {
        Ok(Some(delivery)) => delivery.deliver(data, worker),
        Ok(None) => {
            data.discard_payload_and_release(&cache.delivery_vmo);
            Ok(())
        }
        Err(err) => {
            data.discard_payload_and_release(&cache.delivery_vmo);
            Err(err)
        }
    }
}

/// Validates an untrusted FIDL [`fmapping::ErofsCompressedSpec`] against `size` and `parent_len`,
/// converting it into an [`erofs_zmap::ErofsZmapSpec`].
pub fn decode_erofs_compressed_spec(
    size: u64,
    parent_len: u64,
    spec: &fmapping::ErofsCompressedSpec,
) -> Result<erofs_zmap::ErofsZmapSpec, zx::Status> {
    let layout = match spec.layout {
        fmapping::ErofsZmapLayout::Full => erofs_zmap::ZmapLayout::Full,
        fmapping::ErofsZmapLayout::Compact4B => erofs_zmap::ZmapLayout::Compact4B,
        fmapping::ErofsZmapLayout::Compact2B => erofs_zmap::ZmapLayout::Compact2B,
        fmapping::ErofsZmapLayoutUnknown!() => return Err(zx::Status::INVALID_ARGS),
    };
    let zmap_spec = erofs_zmap::ErofsZmapSpec {
        image_offset: spec.image_offset,
        zmap_offset: spec.zmap_offset,
        zmap_length: spec.zmap_length,
        file_size: size,
        block_size: spec.block_size,
        layout,
        zero_padding: spec.zero_padding,
    };
    zmap_spec.validate(parent_len).map_err(|_| zx::Status::INVALID_ARGS)?;
    Ok(zmap_spec)
}
