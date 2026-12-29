// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Direct-pager delivery and in-driver LZ4 decompression for compressed EROFS child files.
//!
//! # Why direct mode stages and decompresses inside `block_server`
//!
//! Unlike external-verifier sessions (which forward raw parent runs over `delivery_vmo` so
//! `blob_pager_and_verifier` can Merkle-verify them before decompressing), [`DirectPager`]
//! sessions serve EROFS images stored on non-blob volumes (which typically use fsverity rather
//! than `blob_pager_and_verifier` Merkle blobs). Here `DirectPager` owns the `zx::Pager` directly
//! and handles any parent decryption or fsverity verification inside the parent read pipeline, so
//! decompressing EROFS windows directly inside `block_server` avoids an extra IPC hop and
//! double-paging through the filesystem.
//!
//! # Buffer architecture and deadlock avoidance
//!
//! Each compressed child page fault requires up to three buffers with distinct roles:
//!
//! 1. **Transfer output (`transfer: OwnedBuffer` from `DirectPager::transfer_allocator`):**
//!    Decompressed child pages are written directly into `transfer` and handed to the kernel via
//!    `zx_pager_supply_pages`. `transfer_allocator` uses `BufferSource::new_trusted` (which strips
//!    `ZX_RIGHT_TRANSFER` so no other process can mutate the VMO), allowing `decompress_window` to
//!    write through `&mut [u8]` without an intermediate bounce copy.
//!
//!    `transfer` is pre-allocated on the pager thread in [`begin_delivery`] *before* submitting
//!    parent block reads. Block completion callbacks run on the async executor / driver completion
//!    path, so blocking on `transfer_allocator` inside `finalize_delivery` could deadlock if all
//!    pool slots were held by in-flight reads waiting on that same executor.
//!
//! 2. **Parent-run staging (`OwnedBuffer::split` / `SplittableBuffer` from a lazily initialized
//!    trusted `BufferAllocator`):**
//!    A single compressed child window can reference multiple non-contiguous, deduplicated, or
//!    out-of-order parent runs, and compressed extents expand during LZ4 decoding, so parent bytes
//!    cannot be read directly into `transfer`. Staging uses its own lazily initialized trusted VMO
//!    pool (`COMPRESSED_STAGING_POOL_SIZE` = 4 MiB VA, allocated in fixed `transfer -> staging`
//!    order on the pager thread so concurrent faults cannot deadlock against `transfer_allocator`).
//!
//!    [`OwnedBuffer::split`] (`storage_device::SplittableBuffer`) carves each parent run (and any
//!    later [`DirectCompressedRunTarget::split_at`] sub-window) into disjoint child `OwnedBuffer`
//!    + `SubHandle` pairs with zero `unsafe` in this module, reconstructs the full staging buffer
//!    once every run completes, and propagates the first failure immediately. Each run exposes a
//!    `PagePrecommit` handle so `VmarOp::COMMIT` overlaps with parent block DMA, and
//!    `finalize_delivery` decommits the staging range immediately after decompression so idle
//!    driver RAM returns to 0 bytes.
//!
//! 3. **LZ4 boundary scratch (`Vec<u8>` from [`CompressedChildResources`]):**
//!    `erofs_zmap::decompress_window` decompresses full interior pclusters directly into
//!    `transfer` without touching scratch, and only requests scratch when a compressed pcluster
//!    straddles the start or end of the faulting logical window. Small scratch buffers (up to
//!    [`COMPRESSED_SCRATCH_MAX_RETAINED_BYTES`], at most [`COMPRESSED_SCRATCH_MAX_ENTRIES`]) are
//!    reused to avoid repeated allocator churn while keeping idle RSS bounded, always dropping
//!    evicted or oversized buffers outside the pool mutex.

use super::{DirectPageRequest, DirectPager, end_page_fault_flow};
use anyhow::Error;
use delivery_blob::compression::ChunkedArchiveError;
use fuchsia_sync::Mutex;
use mapping::PagePrecommit;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use storage_device::SubHandle;
use storage_device::buffer::OwnedBuffer;
use storage_device::buffer_allocator::{BufferAllocator, BufferSource};
use storage_ptr_slice::MutPtrByteSlice;
use storage_units::page_size;

// 4 MiB virtual address pool (0 bytes committed when idle; lazily initialized on first compressed
// child fault) fits two max-sized (~2 MiB) compressed parent-run windows concurrently.
const COMPRESSED_STAGING_POOL_SIZE: usize = 4 * 1024 * 1024;
const COMPRESSED_SCRATCH_MAX_ENTRIES: usize = 4;
const COMPRESSED_SCRATCH_MAX_RETAINED_BYTES: usize = 256 * 1024;

const _: () = {
    assert!(COMPRESSED_STAGING_POOL_SIZE.is_power_of_two());
    assert!(COMPRESSED_STAGING_POOL_SIZE >= erofs_zmap::MAX_COMPRESSED_WINDOW_PARENT_BYTES);
};

/// Lazily initialized staging allocator and bounded LZ4 boundary scratch pool shared across
/// compressed child deliveries on a [`DirectPager`].
#[derive(Default)]
pub struct CompressedChildResources {
    staging_allocator: OnceLock<Arc<BufferAllocator>>,
    scratch_pool: Mutex<Vec<Vec<u8>>>,
}

impl CompressedChildResources {
    /// Returns the lazily initialized trusted `BufferAllocator` used for compressed parent-run
    /// staging so `DirectPager` sessions without compressed child files allocate no staging VMO.
    fn staging_allocator(&self) -> &Arc<BufferAllocator> {
        self.staging_allocator.get_or_init(|| {
            let source = BufferSource::new_trusted(COMPRESSED_STAGING_POOL_SIZE);
            let _ = source.vmo().set_name(&zx::Name::new_lossy("erofs-direct-staging"));
            Arc::new(BufferAllocator::new(page_size().into(), source))
        })
    }

    /// Checks out a reusable LZ4 boundary scratch `Vec<u8>`, returning an empty `Vec` on a miss
    /// so windows without partial boundary pclusters never allocate scratch memory at all.
    fn take_scratch(&self) -> Vec<u8> {
        self.scratch_pool.lock().pop().unwrap_or_default()
    }

    /// Returns a scratch `Vec<u8>` to the bounded reuse pool, dropping empty, oversized, or
    /// excess buffers outside the pool lock so heap deallocation never blocks concurrent faults.
    fn recycle_scratch(&self, scratch: Vec<u8>) {
        if scratch.capacity() == 0 || scratch.capacity() > COMPRESSED_SCRATCH_MAX_RETAINED_BYTES {
            return;
        }
        let evicted = {
            let mut pool = self.scratch_pool.lock();
            if pool.len() < COMPRESSED_SCRATCH_MAX_ENTRIES {
                pool.push(scratch);
                None
            } else {
                Some(scratch)
            }
        };
        drop(evicted);
    }

    #[cfg(test)]
    pub fn staging_committed_bytes(&self) -> u64 {
        self.staging_allocator
            .get()
            .map_or(0, |alloc| alloc.buffer_source().vmo().info().unwrap().committed_bytes)
    }
}

/// Decommits physical pages in `range` from `vmo` so idle staging/transfer pools retain 0 bytes.
fn decommit_range(vmo: &zx::Vmo, range: Range<usize>) {
    let _ = vmo.op_range(zx::VmoOp::DECOMMIT, range.start as u64, range.len() as u64);
}

/// Decommits a compressed delivery's staging range on error once the very last run handle finishes.
///
/// Every [`DirectCompressedRunTarget`] drops its `Arc<StagingCleanup>` *after* finishing writes to
/// its slice and *before* dropping its child `OwnedBuffer` (`self.buf`), guaranteeing that on an
/// error path `Drop` runs after all sibling writes cease while `self.buf` still keeps `range`
/// allocated in `staging_allocator` (preventing concurrent reallocation races).
struct StagingCleanup {
    staging_allocator: Arc<BufferAllocator>,
    range: Range<usize>,
    failed: AtomicBool,
}

impl Drop for StagingCleanup {
    fn drop(&mut self) {
        if self.failed.load(Ordering::Acquire) {
            decommit_range(self.staging_allocator.buffer_source().vmo(), self.range.clone());
        }
    }
}

/// Runs once from `OwnedBuffer::split`'s completion callback to either decompress and supply
/// `child_range` or fail it with the latched error status.
///
/// The staging buffer is decommitted and dropped *before* `supply_pages` so concurrent compressed
/// faults can immediately reuse the staging slot without waiting on the pager syscall and idle
/// staging RAM returns to 0 bytes. On any error after pre-committing `transfer`, `transfer_range`
/// is explicitly decommitted because `zx_pager_supply_pages` did not move the physical pages out
/// of `transfer_allocator`.
fn finalize_delivery(
    pager: &Arc<DirectPager>,
    staging_allocator: &Arc<BufferAllocator>,
    child_key: u64,
    child_range: Range<u64>,
    header: erofs_zmap::CompressedWindowHeader,
    extents: erofs_zmap::PlannedWindowExtents,
    child_file_size: u64,
    trace_flow_id: u64,
    mut transfer: OwnedBuffer,
    staging_res: Result<OwnedBuffer, Error>,
) {
    let staging_buf = match staging_res {
        Ok(buf) => buf,
        Err(err) => {
            let status = err.downcast_ref::<zx::Status>().copied().unwrap_or(zx::Status::IO);
            if let Some(paged_vmo) = pager.get_paged_vmo(child_key) {
                pager.fail_paged_vmo(&paged_vmo, child_range, status);
            }
            end_page_fault_flow(trace_flow_id);
            return;
        }
    };

    let staging_range = staging_buf.range();
    let Some(paged_vmo) = pager.get_paged_vmo(child_key) else {
        decommit_range(staging_allocator.buffer_source().vmo(), staging_range);
        drop(staging_buf);
        end_page_fault_flow(trace_flow_id);
        return;
    };

    let child_len = (child_range.end - child_range.start) as usize;
    let transfer_source = pager.transfer_allocator.buffer_source();
    let transfer_range = transfer.range();
    // Pre-commit the transfer slice and install writable PTEs in one syscall instead of taking
    // synchronous write page faults for every page decompressed into a recycled transfer range.
    let _ = transfer_source.commit_range(transfer_range.clone());

    let mut scratch = pager.compressed_resources.take_scratch();
    let decompress_res = {
        let src = staging_buf
            .try_as_slice()
            .expect("DirectPager compressed staging_allocator must be trusted");
        let dest = &mut transfer
            .try_as_mut_slice()
            .expect("DirectPager transfer_allocator must be trusted")[..child_len];
        erofs_zmap::decompress_window(
            &header,
            &extents,
            src,
            child_range.clone(),
            child_file_size,
            dest,
            &mut scratch,
        )
    };
    pager.compressed_resources.recycle_scratch(scratch);
    decommit_range(staging_allocator.buffer_source().vmo(), staging_range);
    drop(staging_buf);

    match decompress_res {
        Ok(()) => {
            let transfer_vmo = transfer_source.vmo();
            if let Err(status) = pager.pager.supply_pages(
                &paged_vmo.vmo,
                child_range.clone(),
                transfer_vmo,
                transfer_range.start as u64,
            ) {
                decommit_range(transfer_vmo, transfer_range);
                log::error!(
                    status:?,
                    child_key;
                    "DirectPager compressed delivery: supply_pages failed"
                );
                pager.fail_paged_vmo(&paged_vmo, child_range, status);
            }
        }
        Err(error) => {
            decommit_range(transfer_source.vmo(), transfer_range);
            log::warn!(
                error:?,
                child_key;
                "DirectPager compressed delivery: decompress_window failed"
            );
            pager.fail_paged_vmo(&paged_vmo, child_range, zx::Status::IO_DATA_INTEGRITY);
        }
    }
    end_page_fault_flow(trace_flow_id);
}

/// Per-run compressed-child state held inside a [`DirectPageRequest`].
///
/// Wraps a child `OwnedBuffer` and [`SubHandle`] carved from the window's `SplittableBuffer`.
pub struct DirectCompressedRunTarget {
    staging_allocator: Arc<BufferAllocator>,
    cleanup: Option<Arc<StagingCleanup>>,
    buf: Option<OwnedBuffer>,
    sub: Option<SubHandle>,
    expected_len: usize,
    prepared: bool,
}

impl DirectCompressedRunTarget {
    /// Validates that the parent read pipeline's `read_range` matches `expected_range` verbatim
    /// and marks this run ready for DMA writes.
    ///
    /// Parent run boundaries are pre-computed by `erofs_zmap::plan_compressed_windows` to match
    /// the staging buffer layout; a mismatch would corrupt extent `data_offset`s and latches
    /// `ZX_ERR_IO_DATA_INTEGRITY` in `failure_status`.
    pub fn prepare(
        &mut self,
        expected_range: &Range<u64>,
        read_range: &Range<u64>,
        failure_status: &mut zx::Status,
    ) -> Result<(), ChunkedArchiveError> {
        assert!(!self.prepared, "prepare must only be called once");
        if read_range != expected_range {
            log::warn!(
                expected_range:?,
                read_range:?;
                "DirectPager compressed delivery: run prepare range mismatch"
            );
            *failure_status = zx::Status::IO_DATA_INTEGRITY;
            return Err(ChunkedArchiveError::IntegrityError);
        }
        self.prepared = true;
        Ok(())
    }

    /// Returns a [`PagePrecommit`] covering this run's staging buffer slice while still
    /// uncommitted, or [`PagePrecommit::default`] once released.
    pub fn precommit(&self) -> PagePrecommit {
        match &self.buf {
            Some(buf) => PagePrecommit::new(
                buf.as_ptr() as usize,
                buf.len(),
                Arc::clone(&self.staging_allocator) as Arc<dyn Send + Sync>,
            ),
            None => PagePrecommit::default(),
        }
    }

    /// Returns the remaining uncommitted destination slice (`committed_len..expected_len`) inside
    /// this run's staging buffer.
    ///
    /// Panics if [`Self::prepare`] has not been called yet.
    pub fn mut_ptr_slice(&mut self, committed_len: usize) -> MutPtrByteSlice<'_> {
        assert!(self.prepared, "prepare must be called before accessing mut_ptr_slice");
        match &mut self.buf {
            Some(buf) => buf.as_mut_ptr_slice().subslice_mut(committed_len..self.expected_len),
            None => {
                assert_eq!(committed_len, self.expected_len);
                MutPtrByteSlice::from(&mut [][..])
            }
        }
    }

    /// Records `size` newly populated bytes in this run's staging slice and merges this run's
    /// [`SubHandle`] once complete so the final run triggers decompression and `supply_pages`.
    ///
    /// Callers commit incrementally up to `expected_len` (already zero-padding any parent-EOF
    /// tail); advancing strictly by `size` preserves multi-step sub-page commits.
    pub fn commit(
        &mut self,
        committed_len: &mut usize,
        size: usize,
        failure_status: &mut zx::Status,
    ) -> Result<(), ChunkedArchiveError> {
        assert!(self.prepared, "prepare must be called before commit");
        if size == 0 {
            return Ok(());
        }
        let remaining = self.expected_len.saturating_sub(*committed_len);
        if size > remaining {
            log::warn!(
                size,
                remaining;
                "DirectPager compressed delivery: run commit overflow"
            );
            *failure_status = zx::Status::IO_DATA_INTEGRITY;
            return Err(ChunkedArchiveError::IntegrityError);
        }
        *committed_len += size;
        if *committed_len == self.expected_len {
            // Drop `cleanup` *before* `self.buf` so if a sibling run already failed and this is the
            // final run handle, `StagingCleanup::drop` decommits the staging range while `self.buf`
            // still keeps it allocated. Then drop `self.buf` before merging `SubHandle` so
            // `SplittableBufferInner` reconstructs the full staging buffer on the happy path.
            drop(self.cleanup.take());
            drop(self.buf.take());
            if let Some(sub) = self.sub.take() {
                sub.merge(|| Ok(()));
            }
        }
        Ok(())
    }

    /// Splits this run at `head_len` bytes before `prepare()`, using a nested
    /// [`OwnedBuffer::split`] so both sub-windows write disjoint slices and merge back into the
    /// parent `SubHandle`.
    pub fn split_at(&mut self, head_len: usize) -> Self {
        assert!(!self.prepared, "split_at must be called before prepare");
        assert!(head_len > 0 && head_len < self.expected_len);
        let tail_len = self.expected_len - head_len;
        let run_buf = self.buf.take().expect("staging buffer must be live before split");
        let parent_sub = self.sub.take().expect("sub handle must be live before split");
        let ((head_buf, head_sub), (tail_buf, tail_sub)) = run_buf
            .split(
                |splittable| {
                    let head = splittable.take_prefix(head_len);
                    let tail = splittable.take_prefix(tail_len);
                    Ok((head, tail))
                },
                move |res| {
                    parent_sub.merge(|| res.map(|_| ()));
                },
            )
            .expect("split closure is infallible");
        let head_cleanup = self.cleanup.as_ref().map(Arc::clone);
        self.buf = Some(tail_buf);
        self.sub = Some(tail_sub);
        self.expected_len = tail_len;
        Self {
            staging_allocator: Arc::clone(&self.staging_allocator),
            cleanup: head_cleanup,
            buf: Some(head_buf),
            sub: Some(head_sub),
            expected_len: head_len,
            prepared: false,
        }
    }

    /// Handles [`Drop`] on a compressed-child [`DirectPageRequest`], failing the parent
    /// `SplittableBuffer` with `failure_status` if this run dropped before completing its commit.
    pub fn on_drop(&mut self, failure_status: zx::Status) {
        if let Some(sub) = self.sub.take() {
            if let Some(cleanup) = &self.cleanup {
                cleanup.failed.store(true, Ordering::Release);
            }
            sub.merge(|| Err(Error::from(failure_status)));
        }
        // Drop `cleanup` *before* `self.buf` so if this is the final run handle on an error path,
        // `StagingCleanup::drop` decommits the staging range while `self.buf` still keeps the range
        // allocated in `staging_allocator`.
        drop(self.cleanup.take());
        drop(self.buf.take());
    }
}

/// Sets up a direct-mode compressed EROFS child delivery for `child_range`.
///
/// Pre-allocates `transfer` and `staging` in fixed `transfer -> staging` order on the pager thread
/// (avoiding allocator deadlocks on block completion threads), splits `staging` across `runs` via
/// [`OwnedBuffer::split`], and emits one [`DirectPageRequest`] per run via `on_request`.
pub fn begin_delivery(
    pager: &Arc<DirectPager>,
    child_key: u64,
    child_range: Range<u64>,
    header: erofs_zmap::CompressedWindowHeader,
    runs: &[erofs_zmap::RawParentRun],
    extents: erofs_zmap::PlannedWindowExtents,
    child_file_size: u64,
    trace_flow_id: u64,
    mut on_request: impl FnMut(DirectPageRequest),
) -> Result<(), Error> {
    anyhow::ensure!(!runs.is_empty(), "compressed delivery requires at least one parent run");
    anyhow::ensure!(
        child_range.start < child_range.end,
        "compressed delivery requires a non-empty child_range"
    );
    let page_size = page_size();
    anyhow::ensure!(
        page_size.is_aligned(child_range.start) && page_size.is_aligned(child_range.end),
        "compressed delivery requires a page-aligned child_range"
    );
    let child_len = usize::try_from(child_range.end - child_range.start)?;
    anyhow::ensure!(
        child_len <= pager.transfer_allocator.buffer_source().size(),
        "compressed child window exceeds transfer pool size"
    );

    let mut total_runs_bytes = 0usize;
    for run in runs {
        anyhow::ensure!(run.length() > 0, "compressed parent run must be non-empty");
        anyhow::ensure!(
            page_size.is_aligned(u64::from(run.length())),
            "compressed parent run length must be page-aligned"
        );
        run.parent_offset()
            .checked_add(u64::from(run.length()))
            .ok_or_else(|| anyhow::anyhow!("compressed parent run range overflow"))?;
        total_runs_bytes = total_runs_bytes
            .checked_add(run.length() as usize)
            .ok_or_else(|| anyhow::anyhow!("compressed parent runs overflow"))?;
    }

    let staging_allocator = pager.compressed_resources.staging_allocator();
    anyhow::ensure!(
        total_runs_bytes <= staging_allocator.buffer_source().size(),
        "compressed parent runs exceed staging pool size"
    );

    // Pre-allocate both buffers on the pager thread in fixed `transfer -> staging` order BEFORE
    // submitting parent reads so block completion callbacks never block on either allocator.
    let transfer = pager.transfer_allocator.allocate_buffer_sync_owned(child_len);
    let staging = staging_allocator.allocate_buffer_sync_owned(total_runs_bytes);
    let mut cleanup = Some(Arc::new(StagingCleanup {
        staging_allocator: Arc::clone(staging_allocator),
        range: staging.range(),
        failed: AtomicBool::new(false),
    }));

    let finalize_pager = Arc::clone(pager);
    let finalize_staging_alloc = Arc::clone(staging_allocator);
    let last_idx = runs.len() - 1;
    staging.split(
        |splittable| {
            for (idx, run) in runs.iter().enumerate() {
                let run_len = run.length() as usize;
                let run_range = run.parent_offset()..run.parent_offset() + u64::from(run.length());
                let (run_buf, sub) = splittable.take_prefix(run_len);
                // Move the original `Arc` into the last handle so `begin_delivery` never outlives
                // a synchronously failing `on_request` and `StagingCleanup::drop` always runs
                // before the final child `OwnedBuffer` frees `staging`'s range.
                let run_cleanup =
                    if idx == last_idx { cleanup.take() } else { cleanup.as_ref().map(Arc::clone) };
                on_request(DirectPageRequest::new_compressed_run(
                    Arc::clone(pager),
                    child_key,
                    run_range,
                    DirectCompressedRunTarget {
                        staging_allocator: Arc::clone(staging_allocator),
                        cleanup: run_cleanup,
                        buf: Some(run_buf),
                        sub: Some(sub),
                        expected_len: run_len,
                        prepared: false,
                    },
                ));
            }
            Ok(())
        },
        move |staging_res| {
            finalize_delivery(
                &finalize_pager,
                &finalize_staging_alloc,
                child_key,
                child_range,
                header,
                extents,
                child_file_size,
                trace_flow_id,
                transfer,
                staging_res,
            );
        },
    )?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use delivery_blob::compression::DataBuffer as _;
    use fidl_fuchsia_storage_block as fblock;
    use fuchsia_async as fasync;
    use mapping::{DeliveryAlignment, DeliveryHandler as _, PageRequest as _};

    #[fuchsia::test]
    async fn test_direct_pager_child_compressed_errors_zeroes_and_split() {
        let zx_pager =
            Arc::new(zx::Pager::create(zx::PagerOptions::empty()).expect("Pager::create"));
        let port = zx::Port::create();
        let pager = Arc::new(DirectPager::new(
            zx_pager,
            port.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("duplicate port"),
        ));

        // 1. Corrupt LZ4 payload -> IO_DATA_INTEGRITY on normal VMO.
        let (key_corrupt, vmo_corrupt) = pager
            .create_vmo_on_port(&port, 4096, fblock::CreateVmoOptions::empty())
            .expect("create vmo_corrupt");
        let vmo_corrupt_reader = vmo_corrupt.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
        let reader_corrupt =
            fasync::unblock(move || vmo_corrupt_reader.read_to_vec::<u8>(0, 4096).unwrap_err());
        let _ = port.wait(zx::MonotonicInstant::INFINITE).unwrap();

        let runs = [erofs_zmap::RawParentRun::new(0, 4096)];
        let extents = erofs_zmap::PlannedWindowExtents::from_slice(&[
            erofs_zmap::RawWindowExtent::compressed_lz4(4096, 0, 16),
        ]);
        let header = erofs_zmap::CompressedWindowHeader::new(1, 1, true, 0);
        let mut reqs = Vec::new();
        pager
            .begin_child_compressed_delivery(
                key_corrupt,
                0..4096,
                header,
                &runs,
                extents,
                4096,
                0,
                |req| reqs.push(req),
            )
            .expect("begin_child_compressed_delivery");
        let mut req = reqs.pop().unwrap();
        req.prepare(0..4096, DeliveryAlignment::None).unwrap();
        req.mut_ptr_slice().fill(0xFF);
        req.commit(4096).unwrap();
        // Calling `mut_ptr_slice` after final commit safely returns empty slice.
        assert_eq!(req.mut_ptr_slice().len(), 0);
        drop(req);
        assert_eq!(reader_corrupt.await, zx::Status::IO_DATA_INTEGRITY);

        // 2. Parent I/O failure with `SUPPLY_ZEROES_ON_ERROR` -> supplies zeroes, sets USER_0,
        //    and decommits committed staging pages once all sibling runs drop.
        let (key_zeroes, vmo_zeroes) = pager
            .create_vmo_on_port(&port, 4096, fblock::CreateVmoOptions::SUPPLY_ZEROES_ON_ERROR)
            .expect("create vmo_zeroes");
        let vmo_zeroes_reader = vmo_zeroes.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
        let reader_zeroes = fasync::unblock(move || {
            vmo_zeroes_reader.read_to_vec::<u8>(0, 4096).expect("zeroes read")
        });
        let _ = port.wait(zx::MonotonicInstant::INFINITE).unwrap();

        let runs =
            [erofs_zmap::RawParentRun::new(0, 4096), erofs_zmap::RawParentRun::new(32768, 4096)];
        let extents =
            erofs_zmap::PlannedWindowExtents::from_slice(&[erofs_zmap::RawWindowExtent::plain(
                4096, 0,
            )]);
        let header = erofs_zmap::CompressedWindowHeader::new(2, 1, true, 0);
        pager
            .begin_child_compressed_delivery(
                key_zeroes,
                0..4096,
                header,
                &runs,
                extents,
                4096,
                0,
                |req| reqs.push(req),
            )
            .expect("begin_child_compressed_delivery");
        let mut req1 = reqs.pop().unwrap();
        let mut req0 = reqs.pop().unwrap();
        // Commit run 0 (committing physical pages into `erofs-direct-staging`), then fail run 1
        // after writing to it too; staging must return to 0 committed bytes after both drop.
        req0.prepare(0..4096, DeliveryAlignment::None).unwrap();
        req0.mut_ptr_slice().fill(0xAA);
        req0.commit(4096).unwrap();
        drop(req0);
        assert!(pager.compressed_resources.staging_committed_bytes() > 0);
        req1.prepare(32768..36864, DeliveryAlignment::None).unwrap();
        req1.mut_ptr_slice().fill(0xBB);
        req1.set_failure_status(zx::Status::IO);
        drop(req1);
        assert_eq!(reader_zeroes.await, vec![0u8; 4096]);
        assert!(
            vmo_zeroes
                .wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE_PAST)
                .to_result()
                .is_ok()
        );
        assert_eq!(pager.compressed_resources.staging_committed_bytes(), 0);

        // 2b. Reverse interleaving: `req1` is prepared and written while `req0` fails and drops
        // first. `reader_zeroes_rev` must resolve immediately, staging pages must stay committed
        // while `req1` is still live (no decommit under an active sibling), and staging must
        // return to 0 committed bytes once `req1` finishes committing (covering `commit()`'s
        // `drop(self.cleanup.take())`).
        let (key_zeroes_rev, vmo_zeroes_rev) = pager
            .create_vmo_on_port(&port, 4096, fblock::CreateVmoOptions::SUPPLY_ZEROES_ON_ERROR)
            .expect("create vmo_zeroes_rev");
        let vmo_zeroes_rev_reader =
            vmo_zeroes_rev.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
        let reader_zeroes_rev = fasync::unblock(move || {
            vmo_zeroes_rev_reader.read_to_vec::<u8>(0, 4096).expect("zeroes_rev read")
        });
        let _ = port.wait(zx::MonotonicInstant::INFINITE).unwrap();

        let extents_rev =
            erofs_zmap::PlannedWindowExtents::from_slice(&[erofs_zmap::RawWindowExtent::plain(
                4096, 0,
            )]);
        pager
            .begin_child_compressed_delivery(
                key_zeroes_rev,
                0..4096,
                header,
                &runs,
                extents_rev,
                4096,
                0,
                |req| reqs.push(req),
            )
            .expect("begin_child_compressed_delivery reverse");
        let mut req1 = reqs.pop().unwrap();
        let mut req0 = reqs.pop().unwrap();
        req1.prepare(32768..36864, DeliveryAlignment::None).unwrap();
        req1.mut_ptr_slice().fill(0xCC);
        req0.set_failure_status(zx::Status::IO);
        drop(req0);
        assert_eq!(reader_zeroes_rev.await, vec![0u8; 4096]);
        assert!(
            vmo_zeroes_rev
                .wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE_PAST)
                .to_result()
                .is_ok()
        );
        assert!(pager.compressed_resources.staging_committed_bytes() > 0);
        req1.commit(4096).unwrap();
        assert_eq!(pager.compressed_resources.staging_committed_bytes(), 0);
        drop(req1);

        // 3. `split_at` on a multi-page compressed run populates both halves cleanly, including
        // multi-step sub-page incremental commits on `head`.
        let (key_split, vmo_split) = pager
            .create_vmo_on_port(&port, 8192, fblock::CreateVmoOptions::empty())
            .expect("create vmo_split");
        let vmo_split_reader = vmo_split.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
        let reader_split = fasync::unblock(move || {
            vmo_split_reader.read_to_vec::<u8>(0, 8192).expect("split read")
        });
        let _ = port.wait(zx::MonotonicInstant::INFINITE).unwrap();

        let runs = [erofs_zmap::RawParentRun::new(0, 8192)];
        let extents =
            erofs_zmap::PlannedWindowExtents::from_slice(&[erofs_zmap::RawWindowExtent::plain(
                8192, 0,
            )]);
        let header = erofs_zmap::CompressedWindowHeader::new(1, 1, true, 0);
        pager
            .begin_child_compressed_delivery(
                key_split,
                0..8192,
                header,
                &runs,
                extents.clone(),
                8192,
                0,
                |req| reqs.push(req),
            )
            .expect("begin_child_compressed_delivery");
        let mut tail = reqs.pop().unwrap();
        let mut head = tail.split_at(4096);
        head.prepare(0..4096, DeliveryAlignment::None).unwrap();
        tail.prepare(4096..8192, DeliveryAlignment::None).unwrap();
        head.mut_ptr_slice().subslice_mut(0..1000).fill(0x11);
        head.commit(1000).unwrap();
        assert_eq!(head.mut_ptr_slice().len(), 3096);
        head.commit(0).unwrap();
        assert_eq!(head.mut_ptr_slice().len(), 3096);
        head.mut_ptr_slice().fill(0x13);
        head.commit(3096).unwrap();
        assert_eq!(head.mut_ptr_slice().len(), 0);
        tail.mut_ptr_slice().fill(0x22);
        tail.commit(4096).unwrap();
        drop(head);
        drop(tail);
        let out = reader_split.await;
        assert_eq!(&out[..1000], &vec![0x11u8; 1000][..]);
        assert_eq!(&out[1000..4096], &vec![0x13u8; 3096][..]);
        assert_eq!(&out[4096..], &vec![0x22u8; 4096][..]);
        // Staging VMO was decommitted on completion, leaving 0 committed bytes when idle.
        assert_eq!(pager.compressed_resources.staging_committed_bytes(), 0);

        // 4. Unaligned `child_range` and unaligned run lengths are rejected upfront before
        // emitting any run requests.
        let mut called = false;
        assert!(
            pager
                .begin_child_compressed_delivery(
                    key_split,
                    0..4000,
                    header,
                    &runs,
                    extents.clone(),
                    4000,
                    0,
                    |_| called = true,
                )
                .is_err()
        );
        assert!(
            pager
                .begin_child_compressed_delivery(
                    key_split,
                    512..4608,
                    header,
                    &runs,
                    extents.clone(),
                    4608,
                    0,
                    |_| called = true,
                )
                .is_err()
        );
        assert!(
            pager
                .begin_child_compressed_delivery(
                    key_split,
                    0..4096,
                    erofs_zmap::CompressedWindowHeader::new(2, 1, true, 0),
                    &[
                        erofs_zmap::RawParentRun::new(0, 2048),
                        erofs_zmap::RawParentRun::new(4096, 2048),
                    ],
                    extents,
                    4096,
                    0,
                    |_| called = true,
                )
                .is_err()
        );
        assert!(!called);
    }

    #[fuchsia::test]
    #[should_panic(expected = "disarm is only supported on direct page requests")]
    fn test_direct_pager_compressed_run_disarm_panics() {
        let zx_pager =
            Arc::new(zx::Pager::create(zx::PagerOptions::empty()).expect("Pager::create"));
        let port = zx::Port::create();
        let pager = Arc::new(DirectPager::new(
            zx_pager,
            port.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("duplicate port"),
        ));
        let (key, _vmo) = pager
            .create_vmo_on_port(&port, 4096, fblock::CreateVmoOptions::empty())
            .expect("create vmo");
        let runs = [erofs_zmap::RawParentRun::new(0, 4096)];
        let extents =
            erofs_zmap::PlannedWindowExtents::from_slice(&[erofs_zmap::RawWindowExtent::plain(
                4096, 0,
            )]);
        let header = erofs_zmap::CompressedWindowHeader::new(1, 1, true, 0);
        let mut reqs = Vec::new();
        pager
            .begin_child_compressed_delivery(key, 0..4096, header, &runs, extents, 4096, 0, |req| {
                reqs.push(req)
            })
            .expect("begin_child_compressed_delivery");
        reqs.pop().unwrap().disarm();
    }
}
