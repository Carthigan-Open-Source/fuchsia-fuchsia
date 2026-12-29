// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! External-verifier delivery for compressed EROFS child files.
//!
//! # Why compressed children use a dedicated delivery path
//!
//! For uncompressed child files (`DeliveryCommand::ChildData`), each parent read chunk maps
//! linearly to a child slice that the external verifier (`blob_pager_and_verifier`) can Merkle-
//! verify and supply directly from `delivery_vmo`. Compressed EROFS child files break that 1:1
//! relationship:
//!
//! - The verifier must cryptographically verify every parent blob chunk *before* LZ4 decompression
//!   so untrusted disk bytes never enter the decompressor. The block driver does not hold the
//!   parent blob's Merkle tree, so it cannot decompress in-process.
//! - A single faulting logical window can span multiple non-contiguous, deduplicated, or
//!   out-of-order parent runs, and the verifier needs both the concatenated raw parent runs and
//!   the window's EROFS extent descriptors before it can verify and decompress the window.
//!
//! # `delivery_vmo` layout and lock ordering
//!
//! [`begin_erofs_delivery`] reserves a single contiguous slice of `delivery_vmo` upfront with
//! layout:
//!
//! ```text
//! [ run_0 | run_1 | ... | run_n | 4 KiB window metadata page ]
//! ```
//!
//! Reserving the entire `delivery_vmo` slice *before* submitting any parent block reads preserves
//! the global `delivery_vmo -> BufferAllocator` acquisition order across the driver, preventing
//! deadlocks where in-flight block reads hold `BufferAllocator` slices while waiting for a full
//! `delivery_vmo` ring to drain.
//!
//! The serialized window metadata (`CompressedWindowHeader | RawParentRun[] | RawWindowExtent[]`)
//! is written directly into the trailing 4 KiB page upfront, and one [`Buffer`] per parent run is
//! emitted so the parent read pipeline populates each run's disjoint sub-slice in parallel.
//!
//! # Single-run fast path vs. shared collector
//!
//! - **Single-run fast path ([`SingleRun`]):** Most windows coalesce into one parent run. Storing
//!   the [`OwnedPayloadBuffer`] directly inside the sole [`Buffer`] avoids heap-allocating an
//!   `Arc<ErofsCompressedDeliveryCollector>`. If the parent read pipeline later splits the request
//!   via `PageRequest::split_at`, [`ErofsCompressedChildBuffer::split_at`] lazily promotes it into
//!   a shared collector.
//! - **Multi-run / split path ([`SharedRun`] + [`ErofsCompressedDeliveryCollector`]):** All sibling
//!   [`Buffer`] handles share an `Arc<ErofsCompressedDeliveryCollector>` and write into strictly
//!   disjoint byte ranges of the single `delivery_vmo` reservation. When each handle finishes
//!   committing or drops early, it releases its `Arc` via `Arc::into_inner`; the final surviving
//!   handle runs [`ErofsCompressedDeliveryCollector::finalize`] exactly once, synchronized by
//!   `Arc::into_inner`'s Release/Acquire barrier.
//!
//! # Failure handling
//!
//! If any run handle fails or drops uncommitted, the first non-OK status is latched atomically.
//! The remaining sibling handles are allowed to finish writing into their disjoint slices so
//! `delivery_vmo` memory stays live until every handle drops; `finalize` then drops the
//! [`OwnedPayloadBuffer`] *before* pushing a header-only [`DeliveryCommand::FailRange`] command so
//! the delivery ring space is returned immediately and cannot deadlock against a full ring.

use super::{Buffer, Verifier};
use delivery_blob::compression::ChunkedArchiveError;
use mapping::{DeliveryCommand, PagePrecommit, RawDeliveryCommand};
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use storage_ptr_slice::MutPtrByteSlice;
use vmo_fifo::OwnedPayloadBuffer;

/// Identifies the faulting child VMO range and total `delivery_vmo` payload length (`runs + 4 KiB
/// metadata page`) for a [`DeliveryCommand::ChildCompressedData`] delivery.
#[derive(Debug, Clone, Copy)]
struct ErofsCompressedWindowDelivery {
    child_target_offset: u64,
    child_length: u32,
    total_payload_len: u32,
}

impl ErofsCompressedWindowDelivery {
    fn child_range(self) -> Range<u64> {
        self.child_target_offset..self.child_target_offset + u64::from(self.child_length)
    }
}

/// Shared coordinator for a multi-run (or split) compressed EROFS child delivery.
///
/// Owns the single `delivery_vmo` reservation until every participating [`Buffer`] has either
/// committed or dropped, ensuring the mapping remains valid for concurrent sibling writes and that
/// exactly one delivery (`ChildCompressedData` on success, `FailRange` on failure) is emitted for
/// the window.
#[derive(Debug)]
struct ErofsCompressedDeliveryCollector {
    verifier: Arc<Verifier>,
    child_key: u64,
    window: ErofsCompressedWindowDelivery,
    trace_flow_id: u64,
    payload: OwnedPayloadBuffer<RawDeliveryCommand>,
    // `ZX_OK` while no sibling reported an explicit error; latches the first non-OK status so
    // explicit errors take precedence over cancellation. Synchronized with `finalize(self)` by
    // `Arc::into_inner`.
    failure_status: AtomicI32,
    // Set when any sibling run handle drops uncommitted without an explicit `failure_status`
    // (mapper teardown / read cancellation). Pure cancellations drop `payload` without emitting a
    // `FailRange` or `ChildCompressedData` command.
    cancelled: AtomicBool,
}

impl ErofsCompressedDeliveryCollector {
    fn new(
        verifier: Arc<Verifier>,
        child_key: u64,
        window: ErofsCompressedWindowDelivery,
        trace_flow_id: u64,
        payload: OwnedPayloadBuffer<RawDeliveryCommand>,
    ) -> Self {
        Self {
            verifier,
            child_key,
            window,
            trace_flow_id,
            payload,
            failure_status: AtomicI32::new(zx::sys::ZX_OK),
            cancelled: AtomicBool::new(false),
        }
    }

    /// Latches the first non-OK failure `status` reported by any sibling run handle.
    ///
    /// Only the first failure wins (via `ZX_OK -> status` CAS) so [`Self::finalize`] reports a
    /// deterministic status once every sibling handle has dropped.
    fn record_failure(&self, status: zx::Status) {
        let _ = self.failure_status.compare_exchange(
            zx::sys::ZX_OK,
            status.into_raw(),
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }

    /// Records that a sibling run handle dropped due to cancellation (`failure_status: None`).
    fn record_cancelled(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    /// Completes the shared compressed delivery once the final sibling `Arc` is unwrapped via
    /// `Arc::into_inner`.
    ///
    /// Explicit failures take precedence over cancellation and drop `self.payload` *before* pushing
    /// `DeliveryCommand::FailRange` so the `delivery_vmo` ring reservation is returned immediately
    /// and cannot deadlock a full ring. Pure cancellations drop `self.payload` silently without
    /// emitting any delivery command.
    fn finalize(self) {
        if let Some(status) = zx::Status::try_from_raw(self.failure_status.into_inner()) {
            drop(self.payload);
            self.verifier.fail_range_with_trace(
                self.child_key,
                self.window.child_range(),
                status,
                self.trace_flow_id,
            );
            return;
        }
        if self.cancelled.into_inner() {
            drop(self.payload);
            end_page_fault_flow(self.trace_flow_id);
            return;
        }
        commit_payload(self.child_key, self.window, self.trace_flow_id, self.payload);
    }
}

/// Fast-path state for a single-run compressed EROFS child delivery that owns its `delivery_vmo`
/// reservation directly without allocating an [`ErofsCompressedDeliveryCollector`].
#[derive(Debug)]
struct SingleRun {
    payload: Option<OwnedPayloadBuffer<RawDeliveryCommand>>,
    window: ErofsCompressedWindowDelivery,
    expected_len: usize,
    trace_flow_id: u64,
    prepared: bool,
}

impl SingleRun {
    /// Returns a mutable pointer slice for `rel_range` within this run's `delivery_vmo` payload.
    fn payload_subslice(&mut self, rel_range: Range<usize>) -> MutPtrByteSlice<'_> {
        assert!(rel_range.start <= rel_range.end && rel_range.end <= self.expected_len);
        if rel_range.is_empty() {
            return MutPtrByteSlice::from(&mut [][..]);
        }
        let payload = self.payload.as_mut().expect("payload must be live while uncommitted");
        payload.data_mut().subslice_mut(rel_range)
    }
}

/// Per-run state for a [`Buffer`] participating in a shared [`ErofsCompressedDeliveryCollector`].
#[derive(Debug)]
struct SharedRun {
    // `Some` while this run handle still owns an uncommitted portion of its slice; taken on final
    // commit or drop so `Arc::into_inner` invokes `finalize()` exactly once on the last handle.
    collector: Option<Arc<ErofsCompressedDeliveryCollector>>,
    payload_slice_offset: usize,
    expected_len: usize,
    prepared: bool,
}

impl SharedRun {
    /// Returns a mutable pointer slice for `rel_range` within this run's disjoint region of the
    /// shared `delivery_vmo` reservation.
    fn payload_subslice(&mut self, rel_range: Range<usize>) -> MutPtrByteSlice<'_> {
        assert!(rel_range.start <= rel_range.end && rel_range.end <= self.expected_len);
        let len = rel_range.end - rel_range.start;
        if len == 0 {
            return MutPtrByteSlice::from(&mut [][..]);
        }
        let collector = self.collector.as_ref().expect("collector must be live while uncommitted");
        let ptr =
            (collector.payload.vaddr() + self.payload_slice_offset + rel_range.start) as *mut u8;
        // SAFETY: `collector` keeps the `OwnedPayloadBuffer` (and its VMAR mapping) alive until
        // every sibling `Arc` drops, every `SharedRun` owns a strictly disjoint sub-slice of
        // `[0..total_runs_bytes)`, and `rel_range` was bounds-checked against `expected_len`.
        unsafe { MutPtrByteSlice::new(std::ptr::slice_from_raw_parts_mut(ptr, len)) }
    }
}

#[derive(Debug)]
enum ErofsCompressedChildState {
    Single(SingleRun),
    Shared(SharedRun),
}

/// Encapsulates all compressed EROFS child state held inside a [`Buffer`].
#[derive(Debug)]
pub struct ErofsCompressedChildBuffer(ErofsCompressedChildState);

impl ErofsCompressedChildBuffer {
    fn single(run: SingleRun) -> Self {
        Self(ErofsCompressedChildState::Single(run))
    }

    fn shared(run: SharedRun) -> Self {
        Self(ErofsCompressedChildState::Shared(run))
    }

    fn expected_len(&self) -> usize {
        match &self.0 {
            ErofsCompressedChildState::Single(run) => run.expected_len,
            ErofsCompressedChildState::Shared(run) => run.expected_len,
        }
    }

    fn is_prepared(&self) -> bool {
        match &self.0 {
            ErofsCompressedChildState::Single(run) => run.prepared,
            ErofsCompressedChildState::Shared(run) => run.prepared,
        }
    }

    /// Returns a mutable pointer slice for `rel_range` within this run's `delivery_vmo` slice.
    fn payload_subslice(&mut self, rel_range: Range<usize>) -> MutPtrByteSlice<'_> {
        match &mut self.0 {
            ErofsCompressedChildState::Single(run) => run.payload_subslice(rel_range),
            ErofsCompressedChildState::Shared(run) => run.payload_subslice(rel_range),
        }
    }

    /// Validates that the parent read pipeline's `read_range` matches `expected_range` verbatim
    /// and marks this run ready for DMA writes.
    ///
    /// Compressed run slices and offsets are pre-reserved and encoded into the trailing metadata
    /// page upfront, so any range mismatch would corrupt or overflow the reservation and returns
    /// [`ChunkedArchiveError::IntegrityError`].
    pub fn prepare(
        &mut self,
        child_key: u64,
        expected_range: &Range<u64>,
        read_range: &Range<u64>,
    ) -> Result<(), ChunkedArchiveError> {
        let prepared = match &mut self.0 {
            ErofsCompressedChildState::Single(run) => &mut run.prepared,
            ErofsCompressedChildState::Shared(run) => &mut run.prepared,
        };
        assert!(!*prepared, "prepare must only be called once");
        if read_range != expected_range {
            log::error!(
                child_key,
                expected_range:?,
                read_range:?;
                "Compressed EROFS child run prepare range mismatch"
            );
            return Err(ChunkedArchiveError::IntegrityError);
        }
        *prepared = true;
        Ok(())
    }

    /// Returns the remaining uncommitted destination slice (`committed_len..expected_len`) inside
    /// this run's `delivery_vmo` reservation.
    ///
    /// Panics if [`Self::prepare`] has not been called yet.
    pub fn mut_ptr_slice(&mut self, committed_len: usize) -> MutPtrByteSlice<'_> {
        assert!(self.is_prepared(), "prepare must be called before accessing mut_ptr_slice");
        let expected_len = self.expected_len();
        let start = committed_len.min(expected_len);
        self.payload_subslice(start..expected_len)
    }

    /// Records `size` newly populated bytes in this run and commits the window to the verifier
    /// once all runs finish.
    ///
    /// Callers commit incrementally up to `expected_len` (already zero-padding any parent-EOF
    /// tail); advancing strictly by `size` preserves multi-step sub-page commits. In single-run
    /// mode, reaching `expected_len` immediately commits the `OwnedPayloadBuffer`; in shared mode
    /// it releases this handle's collector `Arc` so the final completing handle runs `finalize()`.
    pub fn commit(
        &mut self,
        committed_len: &mut usize,
        size: usize,
        child_key: u64,
    ) -> Result<(), ChunkedArchiveError> {
        assert!(self.is_prepared(), "prepare must be called before commit");
        if size == 0 {
            return Ok(());
        }
        let expected_len = self.expected_len();
        let remaining = expected_len.saturating_sub(*committed_len);
        if size > remaining {
            log::error!(
                child_key,
                committed_len = *committed_len,
                expected_len,
                size;
                "Compressed EROFS child run commit overflow"
            );
            return Err(ChunkedArchiveError::IntegrityError);
        }
        *committed_len += size;
        if *committed_len == expected_len {
            match &mut self.0 {
                ErofsCompressedChildState::Single(run) => {
                    if let Some(payload) = run.payload.take() {
                        let trace_flow_id = std::mem::take(&mut run.trace_flow_id);
                        commit_payload(child_key, run.window, trace_flow_id, payload);
                    }
                }
                ErofsCompressedChildState::Shared(run) => {
                    if let Some(collector) = run.collector.take().and_then(Arc::into_inner) {
                        collector.finalize();
                    }
                }
            }
        }
        Ok(())
    }

    /// Returns a [`PagePrecommit`] covering this run's disjoint `delivery_vmo` slice once prepared
    /// and still uncommitted, or [`PagePrecommit::default`] otherwise.
    pub fn precommit(&self) -> PagePrecommit {
        match &self.0 {
            ErofsCompressedChildState::Single(run) => match (&run.payload, run.prepared) {
                (Some(payload), true) => PagePrecommit::new(
                    payload.vaddr(),
                    run.expected_len,
                    Arc::clone(payload.sender()) as Arc<dyn Send + Sync>,
                ),
                _ => PagePrecommit::default(),
            },
            ErofsCompressedChildState::Shared(run) => match (&run.collector, run.prepared) {
                (Some(collector), true) => PagePrecommit::new(
                    collector.payload.vaddr() + run.payload_slice_offset,
                    run.expected_len,
                    Arc::clone(&collector.verifier.sender) as Arc<dyn Send + Sync>,
                ),
                _ => PagePrecommit::default(),
            },
        }
    }

    /// Splits this run at `head_len` bytes before `prepare()`, lazily promoting a single-run
    /// buffer into a shared [`ErofsCompressedDeliveryCollector`] so both halves complete
    /// concurrently.
    pub fn split_at(&mut self, verifier: Arc<Verifier>, child_key: u64, head_len: usize) -> Self {
        match &mut self.0 {
            ErofsCompressedChildState::Single(run) => {
                assert!(!run.prepared, "split_at must be called before prepare");
                let payload = run.payload.take().expect("single compressed payload must be live");
                let expected_len = run.expected_len;
                let window = run.window;
                let trace_flow_id = std::mem::take(&mut run.trace_flow_id);
                let collector = Arc::new(ErofsCompressedDeliveryCollector::new(
                    verifier,
                    child_key,
                    window,
                    trace_flow_id,
                    payload,
                ));
                let head_run = SharedRun {
                    collector: Some(Arc::clone(&collector)),
                    payload_slice_offset: 0,
                    expected_len: head_len,
                    prepared: false,
                };
                self.0 = ErofsCompressedChildState::Shared(SharedRun {
                    collector: Some(collector),
                    payload_slice_offset: head_len,
                    expected_len: expected_len - head_len,
                    prepared: false,
                });
                Self::shared(head_run)
            }
            ErofsCompressedChildState::Shared(run) => {
                assert!(!run.prepared, "split_at must be called before prepare");
                let collector =
                    run.collector.as_ref().expect("collector must be live before split");
                let head_run = SharedRun {
                    collector: Some(Arc::clone(collector)),
                    payload_slice_offset: run.payload_slice_offset,
                    expected_len: head_len,
                    prepared: false,
                };
                run.payload_slice_offset += head_len;
                run.expected_len -= head_len;
                Self::shared(head_run)
            }
        }
    }

    /// Handles [`Drop`] on a compressed EROFS child [`Buffer`].
    ///
    /// When `failure_status` is `Some(status)`, reports that explicit error via `FailRange` once
    /// all sibling runs have finished. When `failure_status` is `None` (read cancelled on mapper
    /// teardown), records cancellation without overriding any sibling's explicit error and drops
    /// the payload without emitting a command.
    pub fn on_drop(
        &mut self,
        verifier: &Verifier,
        child_key: u64,
        failure_status: Option<zx::Status>,
    ) {
        match &mut self.0 {
            ErofsCompressedChildState::Single(run) => {
                if let Some(payload) = run.payload.take() {
                    // Release the `delivery_vmo` reservation before pushing `FailRange` so ring
                    // space is freed immediately.
                    drop(payload);
                    let trace_flow_id = std::mem::take(&mut run.trace_flow_id);
                    if let Some(status) = failure_status {
                        verifier.fail_range_with_trace(
                            child_key,
                            run.window.child_range(),
                            status,
                            trace_flow_id,
                        );
                    } else {
                        end_page_fault_flow(trace_flow_id);
                    }
                }
            }
            ErofsCompressedChildState::Shared(run) => {
                if let Some(collector) = run.collector.take() {
                    if let Some(status) = failure_status {
                        collector.record_failure(status);
                    } else {
                        collector.record_cancelled();
                    }
                    if let Some(collector) = Arc::into_inner(collector) {
                        collector.finalize();
                    }
                }
            }
        }
    }
}

/// Reserves a single `delivery_vmo` slice for all parent `runs` plus the trailing 4 KiB window
/// metadata page, encodes the metadata directly into the trailing page, and emits one [`Buffer`]
/// per parent run via `on_request`.
pub fn begin_erofs_delivery(
    verifier: &Arc<Verifier>,
    child_key: u64,
    child_range: Range<u64>,
    header: erofs_zmap::CompressedWindowHeader,
    runs: &[erofs_zmap::RawParentRun],
    extents: erofs_zmap::PlannedWindowExtents,
    trace_flow_id: u64,
    mut on_request: impl FnMut(Buffer),
) -> Result<(), anyhow::Error> {
    anyhow::ensure!(!runs.is_empty(), "compressed delivery requires at least one parent run");
    anyhow::ensure!(
        child_range.start < child_range.end,
        "compressed delivery requires a non-empty child_range"
    );
    let child_length = u32::try_from(child_range.end - child_range.start)?;
    let total_runs_bytes = validate_and_sum_parent_runs(runs)?;
    let total_payload_len = total_runs_bytes
        .checked_add(erofs_zmap::METADATA_PAGE_SIZE)
        .ok_or_else(|| anyhow::anyhow!("compressed delivery payload length overflow"))?;
    let window = ErofsCompressedWindowDelivery {
        child_target_offset: child_range.start,
        child_length,
        total_payload_len: u32::try_from(total_payload_len)?,
    };
    // `erofs_zmap::plan_compressed_windows` splits large-run windows so each sub-window's
    // serialized metadata fits within `METADATA_PAGE_SIZE` (4 KiB, up to 255 combined runs and
    // extents). `prepare_window_metadata` enforces that bound upfront before reserving
    // `delivery_vmo`, so `write_metadata` is guaranteed to fit in the trailing page.
    let encoded = erofs_zmap::prepare_window_metadata(
        &header,
        runs,
        &extents,
        erofs_zmap::METADATA_PAGE_SIZE,
    )
    .map_err(|e| anyhow::anyhow!("failed to encode compressed window metadata: {e}"))?;

    let mut payload =
        verifier.sender.reserve_owned_payload(total_payload_len, verifier.headroom)?;
    write_metadata(&mut payload, total_runs_bytes, encoded);

    if runs.len() == 1 {
        let run = runs[0];
        let run_len = run.length() as usize;
        let run_range = run.parent_offset()..run.parent_offset() + u64::from(run.length());
        on_request(Buffer::new_erofs_child_compressed(
            Arc::clone(verifier),
            child_key,
            run_range,
            ErofsCompressedChildBuffer::single(SingleRun {
                payload: Some(payload),
                window,
                expected_len: run_len,
                trace_flow_id,
                prepared: false,
            }),
        ));
        return Ok(());
    }

    let mut collector = Some(Arc::new(ErofsCompressedDeliveryCollector::new(
        Arc::clone(verifier),
        child_key,
        window,
        trace_flow_id,
        payload,
    )));

    let last_idx = runs.len() - 1;
    let mut slice_offset = 0usize;
    for (idx, run) in runs.iter().enumerate() {
        let run_len = run.length() as usize;
        let run_range = run.parent_offset()..run.parent_offset() + u64::from(run.length());
        // Move the original `Arc` into the last handle to avoid one unnecessary clone/drop.
        let run_collector =
            if idx == last_idx { collector.take() } else { collector.as_ref().map(Arc::clone) };
        on_request(Buffer::new_erofs_child_compressed(
            Arc::clone(verifier),
            child_key,
            run_range,
            ErofsCompressedChildBuffer::shared(SharedRun {
                collector: run_collector,
                payload_slice_offset: slice_offset,
                expected_len: run_len,
                prepared: false,
            }),
        ));
        slice_offset += run_len;
    }
    Ok(())
}

/// Commits a completed compressed-window `payload` (`runs + trailing metadata page`) onto the
/// verifier FIFO as a single [`DeliveryCommand::ChildCompressedData`] command.
fn commit_payload(
    child_key: u64,
    window: ErofsCompressedWindowDelivery,
    trace_flow_id: u64,
    payload: OwnedPayloadBuffer<RawDeliveryCommand>,
) {
    let offset = payload.offset();
    let cmd = DeliveryCommand::ChildCompressedData {
        child_key,
        offset,
        length: window.total_payload_len,
        child_target_offset: window.child_target_offset,
        child_length: window.child_length,
    };
    if let Err(error) =
        payload.commit(RawDeliveryCommand::from(cmd).with_trace_flow_id(trace_flow_id))
    {
        // `commit` blocks for FIFO space and cannot fail due to a full queue; this only occurs on
        // teardown (`ZX_ERR_CANCELED`), where dropping the command is harmless.
        log::warn!(error:?, child_key; "Failed to commit ChildCompressedData command");
        end_page_fault_flow(trace_flow_id);
    }
}

/// Ends a `"storage", "page_fault"` trace flow when non-zero (used when a cancelled or failed
/// delivery drops without forwarding the flow to the external verifier).
fn end_page_fault_flow(trace_flow_id: u64) {
    if trace_flow_id != 0 {
        fuchsia_trace::flow_end!("storage", "page_fault", trace_flow_id.into());
    }
}

/// Validates that every planned parent run has a non-zero length and non-overflowing parent range,
/// returning the total byte length across all runs.
fn validate_and_sum_parent_runs(runs: &[erofs_zmap::RawParentRun]) -> Result<usize, anyhow::Error> {
    let mut total = 0usize;
    for run in runs {
        anyhow::ensure!(run.length() > 0, "compressed parent run must be non-empty");
        run.parent_offset()
            .checked_add(u64::from(run.length()))
            .ok_or_else(|| anyhow::anyhow!("compressed parent run range overflow"))?;
        total = total
            .checked_add(run.length() as usize)
            .ok_or_else(|| anyhow::anyhow!("compressed parent runs overflow"))?;
    }
    Ok(total)
}

/// Writes serialized compressed-window metadata into the trailing `METADATA_PAGE_SIZE` (4 KiB)
/// page of `payload` starting at `runs_bytes`.
///
/// `begin_erofs_delivery` validates via `erofs_zmap::prepare_window_metadata` that `header + runs
/// + extents` fits within `METADATA_PAGE_SIZE` before reserving `payload` (and upstream,
/// `erofs_zmap::plan_compressed_windows` splits windows with too many runs/extents into smaller
/// sub-windows bounded by `max_metadata_bytes = METADATA_PAGE_SIZE`). Trailing bytes past the
/// serialized metadata are left untouched: `decode_window_metadata` ignores them, and the verifier
/// already has read access to the entire `delivery_vmo` ring.
fn write_metadata(
    payload: &mut OwnedPayloadBuffer<RawDeliveryCommand>,
    runs_bytes: usize,
    encoded: erofs_zmap::EncodedWindowMetadata<'_>,
) {
    debug_assert!(
        encoded.header.len() + encoded.runs.len() + encoded.extents.len()
            <= erofs_zmap::METADATA_PAGE_SIZE
    );
    let mut pos = runs_bytes;
    for chunk in [encoded.header, encoded.runs, encoded.extents] {
        if !chunk.is_empty() {
            payload.data_mut().subslice_mut(pos..pos + chunk.len()).copy_from_slice(chunk);
            pos += chunk.len();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::verifier::BufferInner;
    use delivery_blob::compression::DataBuffer as _;
    use mapping::{
        DeliveryAlignment, DeliveryHandler as _, PENDING_DELIVERY_COMMANDS_CAPACITY,
        PageRequest as _,
    };
    use storage_units::page_size;

    fn setup_verifier() -> (Arc<Verifier>, vmo_fifo::Receiver<RawDeliveryCommand>) {
        let delivery_queue = zx::Vmo::create(256 * 1024).expect("create VMO failed");
        let receiver = vmo_fifo::Receiver::<RawDeliveryCommand>::new(
            delivery_queue.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("duplicate_handle"),
            PENDING_DELIVERY_COMMANDS_CAPACITY,
        )
        .expect("Receiver::new failed");
        let verifier = Arc::new(Verifier::new(delivery_queue).expect("Verifier::new failed"));
        (verifier, receiver)
    }

    #[fuchsia::test]
    fn test_verifier_child_compressed_multi_run_and_split_at() {
        let (verifier, receiver) = setup_verifier();
        let runs = erofs_zmap::PlannedParentRuns::from_slice(&[
            erofs_zmap::RawParentRun::new(0, 8192),
            erofs_zmap::RawParentRun::new(65536, 4096),
        ]);
        let extents = erofs_zmap::PlannedWindowExtents::from_slice(&[
            erofs_zmap::RawWindowExtent::compressed_lz4(4096, 0, 4096),
            erofs_zmap::RawWindowExtent::plain(4096, 8192),
        ]);
        let header = erofs_zmap::CompressedWindowHeader::new(2, 2, true, 0);

        let mut reqs = Vec::new();
        verifier
            .begin_child_compressed_delivery(
                77,
                0..8192,
                header,
                &runs,
                extents.clone(),
                8192,
                0x1234,
                |req| reqs.push(req),
            )
            .expect("begin_child_compressed_delivery failed");
        assert_eq!(reqs.len(), 2);

        // Split run 0 in half (simulating a `max_window` boundary split).
        let mut run1 = reqs.pop().unwrap();
        let mut run0_tail = reqs.pop().unwrap();
        let mut run0_head = run0_tail.split_at(4096);
        assert_eq!(run0_head.range(), 0..4096);
        assert_eq!(run0_tail.range(), 4096..8192);
        assert_eq!(run1.range(), 65536..69632);

        // Prepare and commit run0_head and run1 out of order; FIFO must stay empty until run0_tail
        // commits too.
        run0_head.prepare(0..4096, DeliveryAlignment::None).unwrap();
        run0_head.mut_ptr_slice().fill(0x11);
        run0_head.commit(4096).unwrap();
        drop(run0_head);
        assert!(receiver.is_empty());

        // Exercise multi-step incremental sub-page commits on run1 summing to `expected_len`
        // (1000 + 0 + 3096 == 4096).
        run1.prepare(65536..69632, DeliveryAlignment::None).unwrap();
        run1.mut_ptr_slice().subslice_mut(0..1000).fill(0x33);
        run1.commit(1000).unwrap();
        assert_eq!(run1.mut_ptr_slice().len(), 3096);
        run1.commit(0).unwrap();
        assert_eq!(run1.mut_ptr_slice().len(), 3096);
        assert!(receiver.is_empty());
        run1.mut_ptr_slice().fill(0x44);
        run1.commit(3096).unwrap();
        assert_eq!(run1.mut_ptr_slice().len(), 0);
        drop(run1);
        assert!(receiver.is_empty());

        run0_tail.prepare(4096..8192, DeliveryAlignment::None).unwrap();
        run0_tail.mut_ptr_slice().fill(0x22);
        run0_tail.commit(4096).unwrap();
        drop(run0_tail);

        let msg = receiver.claim().expect("ChildCompressedData should be queued");
        assert_eq!(msg.trace_flow_id, 0x1234);
        let cmd = DeliveryCommand::try_from(*msg).expect("decode ChildCompressedData");
        let DeliveryCommand::ChildCompressedData {
            child_key,
            offset,
            length,
            child_target_offset,
            child_length,
        } = cmd
        else {
            panic!("unexpected cmd: {cmd:?}");
        };
        assert_eq!(child_key, 77);
        assert_eq!(child_target_offset, 0);
        assert_eq!(child_length, 8192);
        assert_eq!(length as usize, 8192 + 4096 + erofs_zmap::METADATA_PAGE_SIZE);

        let payload = msg.payload_slice(offset, length);
        let mut buf = vec![0u8; length as usize];
        payload.copy_to_slice(&mut buf);
        assert_eq!(&buf[0..4096], &[0x11u8; 4096]);
        assert_eq!(&buf[4096..8192], &[0x22u8; 4096]);
        assert_eq!(&buf[8192..9192], &[0x33u8; 1000]);
        assert_eq!(&buf[9192..12288], &[0x44u8; 3096]);

        let (dec_header, dec_runs, dec_extents) =
            erofs_zmap::decode_window_metadata(&buf[12288..]).expect("decode metadata page");
        assert_eq!(dec_header, header);
        assert_eq!(dec_runs, runs.as_slice());
        assert_eq!(dec_extents, extents.as_slice());
    }

    #[fuchsia::test]
    fn test_verifier_child_compressed_error_waits_for_all_handles_and_reports_status() {
        let (verifier, receiver) = setup_verifier();
        let runs = erofs_zmap::PlannedParentRuns::from_slice(&[
            erofs_zmap::RawParentRun::new(0, 4096),
            erofs_zmap::RawParentRun::new(32768, 4096),
        ]);
        let extents =
            erofs_zmap::PlannedWindowExtents::from_slice(&[erofs_zmap::RawWindowExtent::plain(
                4096, 0,
            )]);
        let header = erofs_zmap::CompressedWindowHeader::new(2, 1, false, 0);

        let mut reqs = Vec::new();
        verifier
            .begin_child_compressed_delivery(
                88,
                4096..8192,
                header,
                &runs,
                extents,
                8192,
                0x5678,
                |req| reqs.push(req),
            )
            .expect("begin_child_compressed_delivery");
        let mut run1 = reqs.pop().unwrap();
        let mut run0 = reqs.pop().unwrap();

        // Fail and drop run0 BEFORE run1 finishes; payload must remain live until run1 drops,
        // and no FIFO command may be pushed yet.
        run1.prepare(32768..36864, DeliveryAlignment::None).unwrap();
        run0.set_failure_status(zx::Status::IO_DATA_INTEGRITY);
        drop(run0);
        assert!(receiver.is_empty());

        // run1 can still safely write to its disjoint slice and finish.
        run1.mut_ptr_slice().fill(0xAA);
        run1.commit(4096).unwrap();
        drop(run1);

        let msg = receiver.claim().expect("FailRange should be queued");
        assert_eq!(msg.trace_flow_id, 0x5678);
        assert_eq!(
            DeliveryCommand::try_from(*msg).unwrap(),
            DeliveryCommand::FailRange {
                key: 88,
                target_offset: 4096,
                length: 4096,
                status: zx::Status::IO_DATA_INTEGRITY,
            }
        );
        drop(msg);

        // Ranges > 4 GiB must be split into page-aligned `u32` chunks instead of truncating.
        let max_chunk = page_size().align_down(u64::from(u32::MAX));
        let large_end = (1u64 << 32) + page_size().get();
        verifier.fail_child_compressed_range(89, 0..large_end, zx::Status::BAD_STATE, 0x9999);

        let first = receiver.claim().expect("first error chunk");
        assert_eq!(first.trace_flow_id, 0x9999);
        assert_eq!(
            DeliveryCommand::try_from(*first).unwrap(),
            DeliveryCommand::FailRange {
                key: 89,
                target_offset: 0,
                length: max_chunk as u32,
                status: zx::Status::BAD_STATE,
            }
        );
        drop(first);

        let second = receiver.claim().expect("second error chunk");
        assert_eq!(second.trace_flow_id, 0);
        assert_eq!(
            DeliveryCommand::try_from(*second).unwrap(),
            DeliveryCommand::FailRange {
                key: 89,
                target_offset: max_chunk,
                length: (large_end - max_chunk) as u32,
                status: zx::Status::BAD_STATE,
            }
        );
        drop(second);
        assert!(receiver.is_empty());
    }

    #[fuchsia::test]
    fn test_verifier_child_compressed_single_run_fast_path_error_and_split() {
        let (verifier, receiver) = setup_verifier();

        // 1. Single-run multi-step incremental commits summing to `expected_len` (no shared
        // collector allocated).
        let runs = [erofs_zmap::RawParentRun::new(4096, 4096)];
        let extents =
            erofs_zmap::PlannedWindowExtents::from_slice(&[erofs_zmap::RawWindowExtent::plain(
                4096, 0,
            )]);
        let header = erofs_zmap::CompressedWindowHeader::new(1, 1, true, 0);
        let mut reqs = Vec::new();
        verifier
            .begin_child_compressed_delivery(
                90,
                0..4096,
                header,
                &runs,
                extents.clone(),
                4096,
                0xABCD,
                |req| reqs.push(req),
            )
            .expect("single-run begin");
        assert_eq!(reqs.len(), 1);
        let mut req = reqs.pop().unwrap();
        assert!(matches!(
            req.inner,
            BufferInner::ErofsChildCompressed(ErofsCompressedChildBuffer(
                ErofsCompressedChildState::Single(_)
            ))
        ));
        req.prepare(4096..8192, DeliveryAlignment::None).unwrap();
        req.mut_ptr_slice().subslice_mut(0..512).fill(0x5A);
        req.commit(512).unwrap();
        assert_eq!(req.mut_ptr_slice().len(), 3584);
        assert!(receiver.is_empty());

        req.mut_ptr_slice().subslice_mut(0..1536).fill(0x6B);
        req.commit(1536).unwrap();
        assert_eq!(req.mut_ptr_slice().len(), 2048);
        assert!(receiver.is_empty());

        req.mut_ptr_slice().fill(0x7C);
        req.commit(2048).unwrap();
        assert_eq!(req.mut_ptr_slice().len(), 0);
        drop(req);

        let msg = receiver.claim().expect("single-run ChildCompressedData");
        assert_eq!(msg.trace_flow_id, 0xABCD);
        let DeliveryCommand::ChildCompressedData {
            child_key,
            offset,
            length,
            child_target_offset,
            child_length,
        } = DeliveryCommand::try_from(*msg).unwrap()
        else {
            panic!("expected ChildCompressedData");
        };
        assert_eq!(child_key, 90);
        assert_eq!(child_target_offset, 0);
        assert_eq!(child_length, 4096);
        assert_eq!(length as usize, 4096 + erofs_zmap::METADATA_PAGE_SIZE);
        let mut buf = vec![0u8; length as usize];
        msg.payload_slice(offset, length).copy_to_slice(&mut buf);
        assert_eq!(&buf[..512], &[0x5Au8; 512]);
        assert_eq!(&buf[512..2048], &[0x6Bu8; 1536]);
        assert_eq!(&buf[2048..4096], &[0x7Cu8; 2048]);
        let (dec_header, dec_runs, dec_extents) =
            erofs_zmap::decode_window_metadata(&buf[4096..]).expect("decode metadata");
        assert_eq!(dec_header, header);
        assert_eq!(dec_runs, &runs);
        assert_eq!(dec_extents, extents.as_slice());
        drop(msg);

        // 2. Single-run uncommitted drop releases reservation and sends failure command.
        verifier
            .begin_child_compressed_delivery(
                91,
                4096..8192,
                header,
                &runs,
                extents.clone(),
                8192,
                0xBEEF,
                |req| reqs.push(req),
            )
            .expect("single-run error begin");
        let mut req = reqs.pop().unwrap();
        req.set_failure_status(zx::Status::IO_DATA_INTEGRITY);
        drop(req);
        let err_msg = receiver.claim().expect("single-run error cmd");
        assert_eq!(err_msg.trace_flow_id, 0xBEEF);
        assert_eq!(
            DeliveryCommand::try_from(*err_msg).unwrap(),
            DeliveryCommand::FailRange {
                key: 91,
                target_offset: 4096,
                length: 4096,
                status: zx::Status::IO_DATA_INTEGRITY,
            }
        );
        drop(err_msg);

        // 3. `split_at` lazily promotes `Single` to `Shared`.
        let runs_8k = [erofs_zmap::RawParentRun::new(0, 8192)];
        let extents_8k =
            erofs_zmap::PlannedWindowExtents::from_slice(&[erofs_zmap::RawWindowExtent::plain(
                8192, 0,
            )]);
        let header_8k = erofs_zmap::CompressedWindowHeader::new(1, 1, false, 0);
        verifier
            .begin_child_compressed_delivery(
                92,
                0..8192,
                header_8k,
                &runs_8k,
                extents_8k,
                8192,
                0xCAFE,
                |req| reqs.push(req),
            )
            .expect("single-run split begin");
        let mut tail = reqs.pop().unwrap();
        let mut head = tail.split_at(4096);
        assert!(matches!(
            head.inner,
            BufferInner::ErofsChildCompressed(ErofsCompressedChildBuffer(
                ErofsCompressedChildState::Shared(_)
            ))
        ));
        assert!(matches!(
            tail.inner,
            BufferInner::ErofsChildCompressed(ErofsCompressedChildBuffer(
                ErofsCompressedChildState::Shared(_)
            ))
        ));
        assert_eq!(head.range(), 0..4096);
        assert_eq!(tail.range(), 4096..8192);
        tail.prepare(4096..8192, DeliveryAlignment::None).unwrap();
        tail.mut_ptr_slice().fill(0x22);
        tail.commit(4096).unwrap();
        drop(tail);
        assert!(receiver.is_empty());

        head.prepare(0..4096, DeliveryAlignment::None).unwrap();
        head.mut_ptr_slice().fill(0x11);
        head.commit(4096).unwrap();
        drop(head);

        let split_msg = receiver.claim().expect("promoted split ChildCompressedData");
        assert_eq!(split_msg.trace_flow_id, 0xCAFE);
        let DeliveryCommand::ChildCompressedData { offset, length, .. } =
            DeliveryCommand::try_from(*split_msg).unwrap()
        else {
            panic!("expected ChildCompressedData");
        };
        let mut split_buf = vec![0u8; length as usize];
        split_msg.payload_slice(offset, length).copy_to_slice(&mut split_buf);
        assert_eq!(&split_buf[..4096], &[0x11u8; 4096]);
        assert_eq!(&split_buf[4096..8192], &[0x22u8; 4096]);
        drop(split_msg);
        assert!(receiver.is_empty());
    }

    #[fuchsia::test]
    fn test_verifier_child_compressed_cancellation_and_validation() {
        let (verifier, receiver) = setup_verifier();
        let single_run = [erofs_zmap::RawParentRun::new(0, 4096)];
        let extents =
            erofs_zmap::PlannedWindowExtents::from_slice(&[erofs_zmap::RawWindowExtent::plain(
                4096, 0,
            )]);
        let header = erofs_zmap::CompressedWindowHeader::new(1, 1, true, 0);

        // 1. Invalid `begin_erofs_delivery` inputs are rejected before invoking `on_request`.
        let mut called = false;
        assert!(
            verifier
                .begin_child_compressed_delivery(
                    95,
                    0..4096,
                    erofs_zmap::CompressedWindowHeader::new(0, 1, true, 0),
                    &[],
                    extents.clone(),
                    4096,
                    0,
                    |_| called = true,
                )
                .is_err()
        );
        assert!(
            verifier
                .begin_child_compressed_delivery(
                    95,
                    4096..4096,
                    header,
                    &single_run,
                    extents.clone(),
                    4096,
                    0,
                    |_| called = true,
                )
                .is_err()
        );
        assert!(
            verifier
                .begin_child_compressed_delivery(
                    95,
                    0..u64::from(u32::MAX) + 1,
                    header,
                    &single_run,
                    extents.clone(),
                    u64::from(u32::MAX) + 1,
                    0,
                    |_| called = true,
                )
                .is_err()
        );
        assert!(
            verifier
                .begin_child_compressed_delivery(
                    95,
                    0..4096,
                    header,
                    &[erofs_zmap::RawParentRun::new(0, 0)],
                    extents.clone(),
                    4096,
                    0,
                    |_| called = true,
                )
                .is_err()
        );
        assert!(
            verifier
                .begin_child_compressed_delivery(
                    95,
                    0..4096,
                    header,
                    &[erofs_zmap::RawParentRun::new(u64::MAX - 1024, 4096)],
                    extents.clone(),
                    4096,
                    0,
                    |_| called = true,
                )
                .is_err()
        );
        // `total_payload_len > u32::MAX` (both single run + metadata page and multi-run sum).
        assert!(
            verifier
                .begin_child_compressed_delivery(
                    95,
                    0..4096,
                    header,
                    &[erofs_zmap::RawParentRun::new(0, u32::MAX)],
                    extents.clone(),
                    4096,
                    0,
                    |_| called = true,
                )
                .is_err()
        );
        assert!(
            verifier
                .begin_child_compressed_delivery(
                    95,
                    0..4096,
                    erofs_zmap::CompressedWindowHeader::new(2, 1, true, 0),
                    &[
                        erofs_zmap::RawParentRun::new(0, u32::MAX),
                        erofs_zmap::RawParentRun::new(u64::from(u32::MAX), u32::MAX),
                    ],
                    extents.clone(),
                    4096,
                    0,
                    |_| called = true,
                )
                .is_err()
        );
        assert!(!called);
        assert!(receiver.is_empty());

        // 2. Pure cancellation (`failure_status == None`) on single-run drops silently without
        // emitting a `FailRange` or `ChildCompressedData` command.
        let mut reqs = Vec::new();
        verifier
            .begin_child_compressed_delivery(
                96,
                0..4096,
                header,
                &single_run,
                extents.clone(),
                4096,
                0x1111,
                |req| reqs.push(req),
            )
            .expect("single-run cancel begin");
        drop(reqs.pop().unwrap());
        assert!(receiver.is_empty());

        // 3. Pure cancellation on multi-run drops silently without emitting an error command.
        let two_runs =
            [erofs_zmap::RawParentRun::new(0, 4096), erofs_zmap::RawParentRun::new(32768, 4096)];
        let header_two = erofs_zmap::CompressedWindowHeader::new(2, 1, true, 0);
        verifier
            .begin_child_compressed_delivery(
                97,
                0..4096,
                header_two,
                &two_runs,
                extents.clone(),
                4096,
                0x2222,
                |req| reqs.push(req),
            )
            .expect("multi-run cancel begin");
        let run1 = reqs.pop().unwrap();
        let run0 = reqs.pop().unwrap();
        drop(run0);
        drop(run1);
        assert!(receiver.is_empty());

        // 4. A cancelled sibling dropped BEFORE an explicit-error sibling must NOT mask the
        // explicit `ZX_ERR_IO_DATA_INTEGRITY` error.
        verifier
            .begin_child_compressed_delivery(
                98,
                4096..8192,
                header_two,
                &two_runs,
                extents,
                8192,
                0x3333,
                |req| reqs.push(req),
            )
            .expect("cancel + error begin");
        let mut err_run = reqs.pop().unwrap();
        let cancel_run = reqs.pop().unwrap();
        drop(cancel_run);
        assert!(receiver.is_empty());
        err_run.set_failure_status(zx::Status::IO_DATA_INTEGRITY);
        drop(err_run);
        let msg = receiver.claim().expect("explicit error must not be masked by cancellation");
        assert_eq!(msg.trace_flow_id, 0x3333);
        assert_eq!(
            DeliveryCommand::try_from(*msg).unwrap(),
            DeliveryCommand::FailRange {
                key: 98,
                target_offset: 4096,
                length: 4096,
                status: zx::Status::IO_DATA_INTEGRITY,
            }
        );
        drop(msg);
        assert!(receiver.is_empty());
    }

    #[fuchsia::test]
    fn test_verifier_child_compressed_prepare_and_commit_errors() {
        let (verifier, receiver) = setup_verifier();
        let single_run = [erofs_zmap::RawParentRun::new(4096, 4096)];
        let extents =
            erofs_zmap::PlannedWindowExtents::from_slice(&[erofs_zmap::RawWindowExtent::plain(
                4096, 0,
            )]);
        let header = erofs_zmap::CompressedWindowHeader::new(1, 1, true, 0);
        let mut reqs = Vec::new();

        // 1. `prepare()` rejecting a mismatched `read_range` returns `IntegrityError` and emits
        // `FailRange(IO_DATA_INTEGRITY)` on drop.
        verifier
            .begin_child_compressed_delivery(
                100,
                0..4096,
                header,
                &single_run,
                extents.clone(),
                4096,
                0x4001,
                |req| reqs.push(req),
            )
            .expect("prepare mismatch begin");
        let mut req = reqs.pop().unwrap();
        assert!(matches!(
            req.prepare(0..4096, DeliveryAlignment::None),
            Err(ChunkedArchiveError::IntegrityError)
        ));
        assert!(receiver.is_empty());
        drop(req);
        let msg = receiver.claim().expect("prepare mismatch FailRange");
        assert_eq!(msg.trace_flow_id, 0x4001);
        assert_eq!(
            DeliveryCommand::try_from(*msg).unwrap(),
            DeliveryCommand::FailRange {
                key: 100,
                target_offset: 0,
                length: 4096,
                status: zx::Status::IO_DATA_INTEGRITY,
            }
        );
        drop(msg);

        // 2. `commit()` rejecting `size > remaining` on initial commit and after partial commit.
        verifier
            .begin_child_compressed_delivery(
                101,
                4096..8192,
                header,
                &single_run,
                extents.clone(),
                8192,
                0x4002,
                |req| reqs.push(req),
            )
            .expect("commit overflow initial begin");
        let mut req = reqs.pop().unwrap();
        req.prepare(4096..8192, DeliveryAlignment::None).unwrap();
        assert!(matches!(req.commit(4097), Err(ChunkedArchiveError::IntegrityError)));
        assert!(receiver.is_empty());
        drop(req);
        let msg = receiver.claim().expect("commit overflow initial FailRange");
        assert_eq!(msg.trace_flow_id, 0x4002);
        assert_eq!(
            DeliveryCommand::try_from(*msg).unwrap(),
            DeliveryCommand::FailRange {
                key: 101,
                target_offset: 4096,
                length: 4096,
                status: zx::Status::IO_DATA_INTEGRITY,
            }
        );
        drop(msg);

        verifier
            .begin_child_compressed_delivery(
                102,
                8192..12288,
                header,
                &single_run,
                extents.clone(),
                12288,
                0x4003,
                |req| reqs.push(req),
            )
            .expect("commit overflow partial begin");
        let mut req = reqs.pop().unwrap();
        req.prepare(4096..8192, DeliveryAlignment::None).unwrap();
        req.mut_ptr_slice().subslice_mut(0..1024).fill(0xAB);
        req.commit(1024).unwrap();
        assert_eq!(req.mut_ptr_slice().len(), 3072);
        assert!(matches!(req.commit(3073), Err(ChunkedArchiveError::IntegrityError)));
        assert!(receiver.is_empty());
        drop(req);
        let msg = receiver.claim().expect("commit overflow partial FailRange");
        assert_eq!(msg.trace_flow_id, 0x4003);
        assert_eq!(
            DeliveryCommand::try_from(*msg).unwrap(),
            DeliveryCommand::FailRange {
                key: 102,
                target_offset: 8192,
                length: 4096,
                status: zx::Status::IO_DATA_INTEGRITY,
            }
        );
        drop(msg);

        // 3. Shared multi-run sibling commit overflow fails the window once all siblings drop.
        let two_runs =
            [erofs_zmap::RawParentRun::new(0, 4096), erofs_zmap::RawParentRun::new(8192, 4096)];
        let header_two = erofs_zmap::CompressedWindowHeader::new(2, 1, true, 0);
        verifier
            .begin_child_compressed_delivery(
                103,
                0..4096,
                header_two,
                &two_runs,
                extents,
                4096,
                0x4004,
                |req| reqs.push(req),
            )
            .expect("shared commit overflow begin");
        let mut run1 = reqs.pop().unwrap();
        let mut run0 = reqs.pop().unwrap();
        run0.prepare(0..4096, DeliveryAlignment::None).unwrap();
        run0.mut_ptr_slice().fill(0x11);
        run0.commit(4096).unwrap();
        drop(run0);
        assert!(receiver.is_empty());

        run1.prepare(8192..12288, DeliveryAlignment::None).unwrap();
        assert!(matches!(run1.commit(4097), Err(ChunkedArchiveError::IntegrityError)));
        drop(run1);
        let msg = receiver.claim().expect("shared commit overflow FailRange");
        assert_eq!(msg.trace_flow_id, 0x4004);
        assert_eq!(
            DeliveryCommand::try_from(*msg).unwrap(),
            DeliveryCommand::FailRange {
                key: 103,
                target_offset: 0,
                length: 4096,
                status: zx::Status::IO_DATA_INTEGRITY,
            }
        );
        drop(msg);
        assert!(receiver.is_empty());
    }

    #[fuchsia::test]
    fn test_verifier_child_compressed_partial_commit_cancellation_and_error_precedence() {
        let (verifier, receiver) = setup_verifier();
        let two_runs =
            [erofs_zmap::RawParentRun::new(0, 4096), erofs_zmap::RawParentRun::new(32768, 4096)];
        let extents =
            erofs_zmap::PlannedWindowExtents::from_slice(&[erofs_zmap::RawWindowExtent::plain(
                4096, 0,
            )]);
        let header_two = erofs_zmap::CompressedWindowHeader::new(2, 1, true, 0);
        let mut reqs = Vec::new();

        // 1. Multi-run where one sibling commits cleanly and another drops cancelled
        // (`failure_status == None`): must drop payload silently without partial data or error
        // (tested in both drop orders).
        verifier
            .begin_child_compressed_delivery(
                110,
                0..4096,
                header_two,
                &two_runs,
                extents.clone(),
                4096,
                0x5001,
                |req| reqs.push(req),
            )
            .expect("commit-then-cancel begin");
        let cancel_run = reqs.pop().unwrap();
        let mut ok_run = reqs.pop().unwrap();
        ok_run.prepare(0..4096, DeliveryAlignment::None).unwrap();
        ok_run.mut_ptr_slice().fill(0x55);
        ok_run.commit(4096).unwrap();
        drop(ok_run);
        drop(cancel_run);
        assert!(receiver.is_empty());

        verifier
            .begin_child_compressed_delivery(
                111,
                0..4096,
                header_two,
                &two_runs,
                extents.clone(),
                4096,
                0x5002,
                |req| reqs.push(req),
            )
            .expect("cancel-then-commit begin");
        let mut ok_run = reqs.pop().unwrap();
        let cancel_run = reqs.pop().unwrap();
        drop(cancel_run);
        ok_run.prepare(32768..36864, DeliveryAlignment::None).unwrap();
        ok_run.mut_ptr_slice().fill(0x66);
        ok_run.commit(4096).unwrap();
        drop(ok_run);
        assert!(receiver.is_empty());

        // 2. First-failure-wins when multiple siblings fail with distinct statuses.
        verifier
            .begin_child_compressed_delivery(
                112,
                4096..8192,
                header_two,
                &two_runs,
                extents.clone(),
                8192,
                0x5003,
                |req| reqs.push(req),
            )
            .expect("first-failure-wins begin");
        let mut second_err = reqs.pop().unwrap();
        let mut first_err = reqs.pop().unwrap();
        first_err.set_failure_status(zx::Status::IO);
        drop(first_err);
        assert!(receiver.is_empty());
        second_err.set_failure_status(zx::Status::IO_DATA_INTEGRITY);
        drop(second_err);
        let msg = receiver.claim().expect("first-failure-wins FailRange");
        assert_eq!(msg.trace_flow_id, 0x5003);
        assert_eq!(
            DeliveryCommand::try_from(*msg).unwrap(),
            DeliveryCommand::FailRange {
                key: 112,
                target_offset: 4096,
                length: 4096,
                status: zx::Status::IO,
            }
        );
        drop(msg);

        // 3. Explicit-error sibling dropped BEFORE a cancelled sibling must still emit its error.
        verifier
            .begin_child_compressed_delivery(
                113,
                8192..12288,
                header_two,
                &two_runs,
                extents.clone(),
                12288,
                0x5004,
                |req| reqs.push(req),
            )
            .expect("error-then-cancel begin");
        let cancel_run = reqs.pop().unwrap();
        let mut err_run = reqs.pop().unwrap();
        err_run.set_failure_status(zx::Status::IO_DATA_INTEGRITY);
        drop(err_run);
        assert!(receiver.is_empty());
        drop(cancel_run);
        let msg = receiver.claim().expect("error-then-cancel FailRange");
        assert_eq!(msg.trace_flow_id, 0x5004);
        assert_eq!(
            DeliveryCommand::try_from(*msg).unwrap(),
            DeliveryCommand::FailRange {
                key: 113,
                target_offset: 8192,
                length: 4096,
                status: zx::Status::IO_DATA_INTEGRITY,
            }
        );
        drop(msg);

        // 4. Dropping a partially committed run before `expected_len` immediately reclaims
        // `delivery_vmo` capacity without draining `receiver` (tested for both cancellation and
        // explicit error). Use a run larger than half of `payload_capacity` so two reservations
        // cannot coexist in `delivery_vmo`.
        let cap = verifier.sender.payload_capacity();
        let large_run_len = page_size().align_down((cap / 2) as u64) + page_size().get();
        assert!(large_run_len as usize + erofs_zmap::METADATA_PAGE_SIZE <= cap);
        assert!((large_run_len as usize + erofs_zmap::METADATA_PAGE_SIZE) * 2 > cap);
        let large_runs = [erofs_zmap::RawParentRun::new(0, large_run_len as u32)];
        let header_single = erofs_zmap::CompressedWindowHeader::new(1, 1, true, 0);

        // 4a. Partial commit + cancellation reclaims capacity immediately.
        verifier
            .begin_child_compressed_delivery(
                114,
                0..4096,
                header_single,
                &large_runs,
                extents.clone(),
                4096,
                0x5005,
                |req| reqs.push(req),
            )
            .expect("large partial cancel begin");
        let mut req = reqs.pop().unwrap();
        req.prepare(0..large_run_len, DeliveryAlignment::None).unwrap();
        req.mut_ptr_slice().subslice_mut(0..4096).fill(0xAA);
        req.commit(4096).unwrap();
        drop(req);
        assert!(receiver.is_empty());

        // 4b. Partial commit + explicit error drops payload before pushing `FailRange`, so a
        // subsequent large reservation succeeds immediately WITHOUT draining `receiver`.
        verifier
            .begin_child_compressed_delivery(
                115,
                0..4096,
                header_single,
                &large_runs,
                extents.clone(),
                4096,
                0x5006,
                |req| reqs.push(req),
            )
            .expect("large partial error begin");
        let mut req = reqs.pop().unwrap();
        req.prepare(0..large_run_len, DeliveryAlignment::None).unwrap();
        req.mut_ptr_slice().subslice_mut(0..4096).fill(0xBB);
        req.commit(4096).unwrap();
        req.set_failure_status(zx::Status::IO);
        drop(req);

        // Do NOT claim the queued `FailRange` yet; immediately reserve another >50% payload.
        verifier
            .begin_child_compressed_delivery(
                116,
                0..4096,
                header_single,
                &large_runs,
                extents,
                4096,
                0x5007,
                |req| reqs.push(req),
            )
            .expect("second large reservation must succeed while FailRange is still queued");
        drop(reqs.pop().unwrap());

        let msg = receiver.claim().expect("queued FailRange from partial error");
        assert_eq!(msg.trace_flow_id, 0x5006);
        assert_eq!(
            DeliveryCommand::try_from(*msg).unwrap(),
            DeliveryCommand::FailRange {
                key: 115,
                target_offset: 0,
                length: 4096,
                status: zx::Status::IO,
            }
        );
        drop(msg);
        assert!(receiver.is_empty());
    }

    #[fuchsia::test]
    fn test_verifier_child_compressed_precommit_and_buffer_layout() {
        // Keep `Buffer` compact by ensuring `ErofsCompressedChildBuffer` shares storage mutually
        // exclusively with standard delivery fields.
        assert!(
            std::mem::size_of::<Buffer>() <= 184,
            "Buffer grew to {} bytes",
            std::mem::size_of::<Buffer>()
        );

        let (verifier, receiver) = setup_verifier();
        let extents =
            erofs_zmap::PlannedWindowExtents::from_slice(&[erofs_zmap::RawWindowExtent::plain(
                4096, 0,
            )]);
        let mut reqs = Vec::new();

        // 1. Single-run `precommit()` lifecycle + `trace_flow_id()` isolation.
        let single_run = [erofs_zmap::RawParentRun::new(0, 4096)];
        let header_single = erofs_zmap::CompressedWindowHeader::new(1, 1, true, 0);
        verifier
            .begin_child_compressed_delivery(
                120,
                0..4096,
                header_single,
                &single_run,
                extents.clone(),
                4096,
                0x6001,
                |req| reqs.push(req),
            )
            .expect("single precommit begin");
        let mut req = reqs.pop().unwrap().with_trace_flow_id(0);
        assert_eq!(req.trace_flow_id(), 0);
        assert!(req.precommit().is_empty());

        req.prepare(0..4096, DeliveryAlignment::None).unwrap();
        let pre = req.precommit();
        assert!(!pre.is_empty());
        assert!(format!("{pre:?}").contains("len: 4096"));
        pre.run();

        req.mut_ptr_slice().fill(0x99);
        req.commit(4096).unwrap();
        assert!(req.precommit().is_empty());
        drop(req);
        drop(receiver.claim().expect("single precommit ChildCompressedData"));

        // 2. Shared multi-run `precommit()` lifecycle covers each run's disjoint slice.
        let two_runs =
            [erofs_zmap::RawParentRun::new(0, 4096), erofs_zmap::RawParentRun::new(16384, 8192)];
        let header_two = erofs_zmap::CompressedWindowHeader::new(2, 1, true, 0);
        verifier
            .begin_child_compressed_delivery(
                121,
                0..4096,
                header_two,
                &two_runs,
                extents,
                4096,
                0x6002,
                |req| reqs.push(req),
            )
            .expect("shared precommit begin");
        let mut run1 = reqs.pop().unwrap();
        let mut run0 = reqs.pop().unwrap();
        assert_eq!(run0.trace_flow_id(), 0);
        assert_eq!(run1.trace_flow_id(), 0);
        assert!(run0.precommit().is_empty());
        assert!(run1.precommit().is_empty());

        run0.prepare(0..4096, DeliveryAlignment::None).unwrap();
        run1.prepare(16384..24576, DeliveryAlignment::None).unwrap();
        let pre0 = run0.precommit();
        let pre1 = run1.precommit();
        assert!(!pre0.is_empty());
        assert!(!pre1.is_empty());
        assert!(format!("{pre0:?}").contains("len: 4096"));
        assert!(format!("{pre1:?}").contains("len: 8192"));
        pre0.run();
        pre1.run();

        run0.mut_ptr_slice().fill(0x12);
        run0.commit(4096).unwrap();
        assert!(run0.precommit().is_empty());
        assert!(!run1.precommit().is_empty());

        run1.mut_ptr_slice().fill(0x34);
        run1.commit(8192).unwrap();
        assert!(run1.precommit().is_empty());
        drop(run0);
        drop(run1);
        drop(receiver.claim().expect("shared precommit ChildCompressedData"));
        assert!(receiver.is_empty());
    }
}
