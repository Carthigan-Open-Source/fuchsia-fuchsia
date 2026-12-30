// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use anyhow::{Error, anyhow, bail};
use fuchsia_sync::Mutex;
use mapping::{DeliveryCommand, RawDeliveryCommand, pager_fail_status};
use std::collections::HashMap;
use std::sync::Arc;
use storage_ptr_slice::PtrByteSlice;
use storage_units::page_size;
use zx;

pub use crate::compressed_child::{ChildCompressedData, CompressedWorkerState};

pub fn is_payload_in_bounds(payload_size: usize, offset: u32, length: u32) -> bool {
    (offset as usize).checked_add(length as usize).is_some_and(|end| end <= payload_size)
}

// The sender is expected to push non-empty, page-aligned payloads. If a payload is the final chunk
// of a blob and does not end on a page boundary, the sender extends `length` to the next page
// boundary and zero-pads the trailing bytes, as required by `fuchsia-merkle`'s `verify_aligned`.
fn is_valid_payload_chunk(payload_size: usize, blob_offset: u64, offset: u32, length: u32) -> bool {
    let page_size = page_size();
    length > 0
        && page_size.is_aligned(blob_offset | (offset as u64) | (length as u64))
        && is_payload_in_bounds(payload_size, offset, length)
}

#[derive(Copy, Clone)]
struct PayloadTail {
    payload_size: usize,
    blob_offset: u64,
    offset: u32,
    total_length: u32,
}

impl PayloadTail {
    fn is_valid_continuation(
        &self,
        next_blob_offset: u64,
        next_offset: u32,
        next_length: u32,
    ) -> bool {
        self.blob_offset.checked_add(self.total_length as u64) == Some(next_blob_offset)
            && self.offset.checked_add(self.total_length) == Some(next_offset)
            && self.total_length.checked_add(next_length).is_some()
            && is_valid_payload_chunk(self.payload_size, next_blob_offset, next_offset, next_length)
    }
}

// Owns the initial FIFO `Message` (and any contiguous continuation slots claimed via
// `Message::try_claim_next`) and yields unverified sub-slices while accumulating the total
// coalesced range for a single `zx::Pager::supply_pages` call. Dropping `CoalescedPayload` retires
// all claimed FIFO slots together.
struct CoalescedPayload<'a> {
    raw_msg: vmo_fifo::Message<'a, RawDeliveryCommand>,
    blob_offset: u64,
    offset: u32,
    verified_length: u32,
    total_length: u32,
}

impl<'a> CoalescedPayload<'a> {
    fn new(
        raw_msg: vmo_fifo::Message<'a, RawDeliveryCommand>,
        blob_offset: u64,
        offset: u32,
        length: u32,
    ) -> Self {
        // `CoalescedPayload` is constructed and extended while `deliver_pages` or
        // `deliver_child_pages` is the active duration slice, which is the final async stage of
        // servicing a page fault.
        let trace_flow_id = raw_msg.trace_flow_id;
        if trace_flow_id != 0 {
            storage_trace::flow_end!("storage", "page_fault", trace_flow_id.into());
        }
        Self { raw_msg, blob_offset, offset, verified_length: 0, total_length: length }
    }

    fn validate(&self) -> Result<(), Error> {
        if !is_valid_payload_chunk(
            self.raw_msg.payload_size(),
            self.blob_offset,
            self.offset,
            self.total_length,
        ) {
            bail!(
                "Invalid delivery payload chunk: blob_offset={}, offset={}, length={}",
                self.blob_offset,
                self.offset,
                self.total_length,
            );
        }
        Ok(())
    }

    fn delivery_offset(&self) -> u64 {
        self.raw_msg.payload_region_offset() as u64 + self.offset as u64
    }

    fn try_claim_continuation<R>(
        &mut self,
        match_next: impl FnOnce(PayloadTail, &RawDeliveryCommand) -> Option<(u32, R)>,
    ) -> Option<R> {
        let tail = PayloadTail {
            payload_size: self.raw_msg.payload_size(),
            blob_offset: self.blob_offset,
            offset: self.offset,
            total_length: self.total_length,
        };
        let mut trace_flow_id = 0;
        let (len, extra) = self.raw_msg.try_claim_next(|next_raw| {
            let res = match_next(tail, next_raw)?;
            trace_flow_id = next_raw.trace_flow_id;
            Some(res)
        })?;

        // The driver flushes intermediate 32 KiB chunks with `trace_flow_id == 0` and attaches the
        // page fault's `trace_flow_id` only to the final chunk of a request, so a claimed
        // continuation slot (or a coalesced adjacent fault) may carry its own distinct flow ID that
        // terminates in this `deliver_pages` / `deliver_child_pages` slice.
        if trace_flow_id != 0 {
            storage_trace::flow_end!("storage", "page_fault", trace_flow_id.into());
        }
        self.total_length += len;
        Some(extra)
    }

    fn take_unverified_chunk(&mut self) -> Result<Option<(u64, PtrByteSlice<'_>)>, Error> {
        let len = self.total_length - self.verified_length;
        if len == 0 {
            return Ok(None);
        }
        let chunk_blob_offset = self.blob_offset + self.verified_length as u64;
        let chunk_offset = self.offset + self.verified_length;
        let Some(slice) = self.raw_msg.try_payload_slice(chunk_offset, len) else {
            bail!("Delivery payload slice out of bounds: offset={chunk_offset}, len={len}");
        };
        self.verified_length = self.total_length;
        Ok(Some((chunk_blob_offset, slice)))
    }
}

/// Unverified data pages delivered from the driver to be verified, supporting coalescing of
/// contiguous continuation chunks across a single [`zx::Pager::supply_pages`] call.
pub struct UnverifiedPages<'a> {
    payload: CoalescedPayload<'a>,
    key: u64,
}

impl<'a> UnverifiedPages<'a> {
    pub fn new(
        raw_msg: vmo_fifo::Message<'a, RawDeliveryCommand>,
        key: u64,
        target_offset: u64,
        offset: u32,
        length: u32,
    ) -> Result<Self, Error> {
        let payload = CoalescedPayload::new(raw_msg, target_offset, offset, length);
        payload.validate()?;
        Ok(Self { payload, key })
    }

    pub fn key(&self) -> u64 {
        self.key
    }

    pub fn target_offset(&self) -> u64 {
        self.payload.blob_offset
    }

    pub fn len_in_bytes(&self) -> usize {
        self.payload.total_length as usize
    }

    pub fn delivery_offset(&self) -> u64 {
        self.payload.delivery_offset()
    }

    // Claims all currently queued contiguous `Data` continuations for `self.key` and returns
    // `(target_offset, slice)` for the unverified portion, or `None` once caught up.
    pub fn next_chunk(&mut self) -> Result<Option<(u64, PtrByteSlice<'_>)>, Error> {
        let expected_key = self.key;
        while self
            .payload
            .try_claim_continuation(|tail, next_raw| {
                let Ok(DeliveryCommand::Data { key, target_offset, length, offset }) =
                    DeliveryCommand::try_from(*next_raw)
                else {
                    return None;
                };
                (key == expected_key && tail.is_valid_continuation(target_offset, offset, length))
                    .then_some((length, ()))
            })
            .is_some()
        {}
        self.payload.take_unverified_chunk()
    }
}

/// Parameters for delivering verified parent blob data (or sparse zeroes) into a child VMO.
pub struct ChildData<'a> {
    payload: CoalescedPayload<'a>,
    pub child_key: u64,
    pub child_target_offset: u64,
    pub in_chunk_offset: u32,
    pub child_length: u32,
}

impl<'a> ChildData<'a> {
    pub fn new(
        raw_msg: vmo_fifo::Message<'a, RawDeliveryCommand>,
        parent_offset: u64,
        offset: u32,
        length: u32,
        child_key: u64,
        child_target_offset: u64,
        in_chunk_offset: u32,
        child_length: u32,
    ) -> Self {
        Self {
            payload: CoalescedPayload::new(raw_msg, parent_offset, offset, length),
            child_key,
            child_target_offset,
            in_chunk_offset,
            child_length,
        }
    }

    pub fn validate(&self) -> Result<(), Error> {
        self.payload.validate()
    }

    pub fn length(&self) -> u32 {
        self.payload.total_length
    }

    pub fn delivery_offset(&self) -> u64 {
        self.payload.delivery_offset()
    }

    pub fn zero_payload_range(&self, range: std::ops::Range<u32>) -> Result<(), Error> {
        if range.start > range.end || range.end > self.payload.total_length {
            bail!(
                "Child payload zero range out of bounds: {range:?} (len={})",
                self.payload.total_length
            );
        }
        let vmo_offset = self
            .payload
            .offset
            .checked_add(range.start)
            .ok_or_else(|| anyhow!("Child payload zero offset overflow"))?;
        self.payload
            .raw_msg
            .zero_payload_range(vmo_offset, range.end - range.start)
            .map_err(|status| anyhow!("Child payload zero failed: {status}"))
    }

    // Claims all currently queued contiguous `ChildData` continuations for `self.child_key` and
    // returns `(parent_offset, slice)` for the unverified parent portion, or `None` once caught up.
    pub fn next_chunk(&mut self) -> Result<Option<(u64, PtrByteSlice<'_>)>, Error> {
        let expected_child_key = self.child_key;
        let page_size = page_size();
        // To coalesce two `ChildData` chunks into a single `supply_pages` call on `delivery_vmo`,
        // the child slice of the previous chunk(s) must reach the exact end of the parent payload
        // (`in_chunk_offset + child_length == total_length`), and the next chunk's child slice
        // must start at offset 0 of the next parent chunk (`next_in_chunk_offset == 0`).
        while self.in_chunk_offset.checked_add(self.child_length) == Some(self.payload.total_length)
        {
            let Some(expected_child_target) =
                self.child_target_offset.checked_add(self.child_length as u64)
            else {
                break;
            };
            let total_child_length = self.child_length;
            let Some(next_child_len) = self.payload.try_claim_continuation(|tail, next_raw| {
                let Ok(DeliveryCommand::ChildData {
                    parent_offset,
                    offset,
                    length,
                    child_key,
                    child_target_offset,
                    in_chunk_offset,
                    child_length,
                }) = DeliveryCommand::try_from(*next_raw)
                else {
                    return None;
                };
                (child_key == expected_child_key
                    && tail.is_valid_continuation(parent_offset, offset, length)
                    && child_target_offset == expected_child_target
                    && in_chunk_offset == 0
                    && child_length > 0
                    && child_length <= length
                    && page_size.is_aligned(child_length as u64)
                    && total_child_length.checked_add(child_length).is_some())
                .then_some((length, child_length))
            }) else {
                break;
            };
            self.child_length += next_child_len;
        }
        self.payload.take_unverified_chunk()
    }
}

/// Parameters for delivering an EROFS inline tail directly from the parent blob's VMO in
/// `pkg-cache`.
#[derive(Copy, Clone, Debug)]
pub struct ChildInlineTail {
    pub parent_byte_offset: u64,
    pub child_key: u64,
    pub child_target_offset: u64,
    pub tail_length: u32,
    pub trace_flow_id: u64,
}

/// Trait providing data delivery and blob metadata registration for incoming delivery commands.
pub trait DeliveryQueueProvider: Send + Sync + 'static {
    /// Delivers data directly from the delivery VMO into the target blob.
    fn deliver_pages(&self, unverified_pages: UnverifiedPages<'_>) -> Result<(), Error>;

    /// Handles a RegisterBlob command using a pointer slice to shared memory.
    fn register_blob(
        &self,
        key: u64,
        leaf_data: PtrByteSlice<'_>,
        read_alignment: usize,
    ) -> Result<(), Error> {
        let _ = (key, leaf_data, read_alignment);
        Ok(())
    }

    /// Handles a FailBlob command reporting that metadata loading for `key` failed with `status`.
    fn fail_blob(&self, key: u64, status: zx::Status) -> Result<(), Error>;

    /// Handles a FailRange command reporting that reading `[target_offset .. target_offset +
    /// length)` for `key` failed with `status`.
    fn fail_range(
        &self,
        key: u64,
        target_offset: u64,
        length: u32,
        status: zx::Status,
    ) -> Result<(), Error>;

    /// Verifies a parent blob chunk (when `data.length > 0`), applies file-tail zeroing in-place
    /// in the delivery queue VMO, and supplies the resulting pages to the child VMO.
    fn deliver_child_pages(&self, _data: ChildData<'_>) -> Result<(), Error> {
        unreachable!()
    }

    /// Supplies an EROFS inline tail page by reading directly from the parent blob's VMO.
    fn deliver_child_inline_tail(
        &self,
        _data: ChildInlineTail,
        _receiver: &vmo_fifo::Receiver<RawDeliveryCommand>,
    ) -> Result<(), Error> {
        unreachable!()
    }

    /// Verifies compressed EROFS parent runs against the parent blob's Merkle tree, decompresses
    /// the logical window into `worker`'s pre-mapped transfer VMO, and supplies the resulting
    /// pages to the child VMO.
    fn deliver_child_compressed_pages(
        &self,
        _data: ChildCompressedData<'_>,
        _worker: &mut CompressedWorkerState,
    ) -> Result<(), Error> {
        unreachable!()
    }
}

/// A simple in-memory `DeliveryQueueProvider` for testing delivery without Merkle verification.
pub struct TestVmoProvider {
    pager: Arc<zx::Pager>,
    delivery_vmo: zx::Vmo,
    vmos: Mutex<HashMap<u64, zx::Vmo>>,
}

impl TestVmoProvider {
    pub fn new(pager: Arc<zx::Pager>, delivery_vmo: zx::Vmo) -> Self {
        Self { pager, delivery_vmo, vmos: Mutex::new(HashMap::new()) }
    }

    pub fn delivery_vmo(&self) -> &zx::Vmo {
        &self.delivery_vmo
    }

    pub fn register_vmo(&self, key: u64, vmo: zx::Vmo) {
        self.vmos.lock().insert(key, vmo);
    }

    pub fn unregister_vmo(&self, key: u64) {
        self.vmos.lock().remove(&key);
    }
}

impl DeliveryQueueProvider for TestVmoProvider {
    fn deliver_pages(&self, mut unverified_pages: UnverifiedPages<'_>) -> Result<(), Error> {
        while unverified_pages.next_chunk()?.is_some() {}
        let key = unverified_pages.key();
        let target_offset = unverified_pages.target_offset();
        let vmos = self.vmos.lock();
        if let Some(target_vmo) = vmos.get(&key) {
            let length = unverified_pages.len_in_bytes() as u64;
            self.pager.supply_pages(
                target_vmo,
                target_offset..target_offset + length,
                &self.delivery_vmo,
                unverified_pages.delivery_offset(),
            )?;
            Ok(())
        } else {
            bail!("Unknown or expired key {key} in deliver_pages");
        }
    }

    fn fail_blob(&self, key: u64, status: zx::Status) -> Result<(), Error> {
        let vmos = self.vmos.lock();
        if let Some(target_vmo) = vmos.get(&key) {
            let size = target_vmo.get_size()?;
            if size > 0 {
                self.pager.op_range(
                    zx::PagerOp::Fail(pager_fail_status(status)),
                    target_vmo,
                    0..size,
                )?;
            }
            Ok(())
        } else {
            bail!("Unknown or expired key {key} in fail_blob");
        }
    }

    fn fail_range(
        &self,
        key: u64,
        target_offset: u64,
        length: u32,
        status: zx::Status,
    ) -> Result<(), Error> {
        let ps = page_size();
        if !ps.is_aligned(target_offset) || !ps.is_aligned(length as u64) {
            bail!("FailRange offset {target_offset} and length {length} must be page-aligned");
        }
        let vmos = self.vmos.lock();
        let Some(target_vmo) = vmos.get(&key) else {
            bail!("Unknown or expired key {key} in fail_range");
        };
        let size = target_vmo.get_size()?;
        let bounded_len = std::cmp::min(length as u64, size.saturating_sub(target_offset));
        if bounded_len > 0 {
            self.pager.op_range(
                zx::PagerOp::Fail(pager_fail_status(status)),
                target_vmo,
                target_offset..target_offset + bounded_len,
            )?;
        }
        Ok(())
    }
}

const NUM_DELIVERY_THREADS: usize = 2;
const DELIVERY_THREAD_ROLE: &str = "fuchsia.storage.blob.delivery";

pub struct DeliveryQueueProcessor {
    delivery_vmo: zx::Vmo,
    delivery_threads: Vec<std::thread::JoinHandle<()>>,
}

impl DeliveryQueueProcessor {
    pub fn spawn(
        receiver: vmo_fifo::Receiver<RawDeliveryCommand>,
        provider: Arc<dyn DeliveryQueueProvider>,
        delivery_vmo: zx::Vmo,
    ) -> Result<Self, Error> {
        let receiver = Arc::new(receiver);
        let mut delivery_threads = Vec::with_capacity(NUM_DELIVERY_THREADS);

        for _ in 0..NUM_DELIVERY_THREADS {
            let receiver = receiver.clone();
            let provider = provider.clone();
            let thread =
                std::thread::Builder::new().name("blob-delivery".to_string()).spawn(move || {
                    Self::worker_loop(receiver, provider);
                })?;
            delivery_threads.push(thread);
        }

        Ok(Self { delivery_vmo, delivery_threads })
    }

    pub fn delivery_vmo(&self) -> &zx::Vmo {
        &self.delivery_vmo
    }

    fn worker_loop(
        receiver: Arc<vmo_fifo::Receiver<RawDeliveryCommand>>,
        provider: Arc<dyn DeliveryQueueProvider>,
    ) {
        if let Err(error) = fuchsia_scheduler::set_role_for_this_thread(DELIVERY_THREAD_ROLE) {
            log::warn!(error:?; "Failed to set delivery thread role");
        }
        let mut compressed_worker = CompressedWorkerState::new();
        while let Ok((msg, maybe_cmd)) = receiver.claim_with(|msg| {
            match DeliveryCommand::try_from(**msg) {
                // Process `RegisterBlob` and `FailBlob` transitions (including synchronous
                // `ZX_PAGER_OP_FAIL` calls) before releasing the claim lock so subsequent commands
                // for this blob claimed by other worker threads cannot overtake them.
                Ok(DeliveryCommand::RegisterBlob { key, offset, length, read_alignment }) => {
                    if let Some(leaf_data) = msg.try_payload_slice(offset, length) {
                        if let Err(error) =
                            provider.register_blob(key, leaf_data, read_alignment as usize)
                        {
                            log::warn!(error:?; "Failed to handle RegisterBlob command");
                        }
                    } else {
                        log::warn!(key, offset, length; "RegisterBlob payload out of bounds");
                    }
                    None
                }
                Ok(DeliveryCommand::FailBlob { key, status }) => {
                    if let Err(error) = provider.fail_blob(key, status) {
                        log::warn!(error:?, key, status:?; "Failed to handle FailBlob command");
                    }
                    None
                }
                Ok(cmd) => Some(cmd),
                Err(error) => {
                    log::warn!(error:?; "Invalid delivery command opcode");
                    None
                }
            }
        }) {
            if let Some(cmd) = maybe_cmd
                && let Err(error) =
                    Self::handle_delivery(cmd, msg, &receiver, &*provider, &mut compressed_worker)
            {
                log::warn!(error:?; "Failed to handle delivery command");
            }
        }
    }

    fn handle_delivery(
        cmd: DeliveryCommand,
        raw_msg: vmo_fifo::Message<'_, RawDeliveryCommand>,
        receiver: &vmo_fifo::Receiver<RawDeliveryCommand>,
        provider: &dyn DeliveryQueueProvider,
        compressed_worker: &mut CompressedWorkerState,
    ) -> Result<(), Error> {
        match cmd {
            DeliveryCommand::Data { key, target_offset, length, offset } => {
                storage_trace::duration!(
                    "storage",
                    "deliver_pages",
                    "key" => key,
                    "offset" => target_offset,
                    "len" => length
                );
                provider.deliver_pages(UnverifiedPages::new(
                    raw_msg,
                    key,
                    target_offset,
                    offset,
                    length,
                )?)
            }
            DeliveryCommand::RegisterBlob { .. } => {
                unreachable!("RegisterBlob is handled inside claim_with")
            }
            DeliveryCommand::FailBlob { .. } => {
                unreachable!("FailBlob is handled inside claim_with")
            }
            DeliveryCommand::FailRange { key, target_offset, length, status } => {
                let trace_flow_id = raw_msg.trace_flow_id;
                drop(raw_msg);
                if trace_flow_id != 0 {
                    storage_trace::flow_end!("storage", "page_fault", trace_flow_id.into());
                }
                provider.fail_range(key, target_offset, length, status)
            }
            DeliveryCommand::ChildData {
                parent_offset,
                offset,
                length,
                child_key,
                child_target_offset,
                in_chunk_offset,
                child_length,
            } => {
                storage_trace::duration!(
                    "storage",
                    "deliver_child_pages",
                    "key" => child_key,
                    "offset" => child_target_offset,
                    "len" => child_length
                );
                provider.deliver_child_pages(ChildData::new(
                    raw_msg,
                    parent_offset,
                    offset,
                    length,
                    child_key,
                    child_target_offset,
                    in_chunk_offset,
                    child_length,
                ))
            }
            DeliveryCommand::ChildInlineTail {
                parent_byte_offset,
                child_key,
                child_target_offset,
                tail_length,
            } => {
                let trace_flow_id = raw_msg.trace_flow_id;

                // Pop the header-only command from the FIFO before reading from the parent blob's
                // VMO so `read_head` can advance even if the parent VMO read faults on an evicted
                // or not-yet-supplied parent page.
                drop(raw_msg);
                provider.deliver_child_inline_tail(
                    ChildInlineTail {
                        parent_byte_offset,
                        child_key,
                        child_target_offset,
                        tail_length,
                        trace_flow_id,
                    },
                    receiver,
                )
            }
            DeliveryCommand::ChildCompressedData {
                child_key,
                offset,
                length,
                child_target_offset,
                child_length,
            } => {
                storage_trace::duration!(
                    "storage",
                    "deliver_child_compressed_pages",
                    "key" => child_key,
                    "offset" => child_target_offset,
                    "len" => child_length
                );
                provider.deliver_child_compressed_pages(
                    ChildCompressedData::new(
                        raw_msg,
                        child_key,
                        offset,
                        length,
                        child_target_offset,
                        child_length,
                    ),
                    compressed_worker,
                )
            }
        }
    }
}

impl Drop for DeliveryQueueProcessor {
    fn drop(&mut self) {
        let _ = self.delivery_vmo.signal(zx::Signals::empty(), vmo_fifo::SIG_SHUTDOWN);
        for thread in self.delivery_threads.drain(..) {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mapping::DELIVERY_VMO_SIZE;
    use vmo_fifo::SyncSender;

    #[fuchsia::test]
    fn test_coalesced_continuations() {
        let chunk_size = 32 * 1024usize;
        let vmo = zx::Vmo::create(512 * 1024).unwrap();
        let mut sender = SyncSender::<RawDeliveryCommand>::new(
            vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
            page_size().into(),
            mapping::PENDING_DELIVERY_COMMANDS_CAPACITY,
        )
        .unwrap();
        let receiver = vmo_fifo::Receiver::<RawDeliveryCommand>::new(
            vmo,
            mapping::PENDING_DELIVERY_COMMANDS_CAPACITY,
        )
        .unwrap();

        // Queue two contiguous `Data` chunks up front, then claim two more (one contiguous, one
        // non-contiguous) mid-flight.
        let mut buf = sender.reserve_payload(4 * chunk_size).unwrap();
        let off0 = buf.offset();
        for i in 0..2 {
            let off = buf.offset();
            buf.commit_prefix(
                chunk_size,
                DeliveryCommand::Data {
                    key: 1,
                    target_offset: (i * chunk_size) as u64,
                    length: chunk_size as u32,
                    offset: off,
                }
                .into(),
            )
            .unwrap();
        }

        let mut pages =
            UnverifiedPages::new(receiver.claim().unwrap(), 1, 0, off0, chunk_size as u32).unwrap();
        let (chunk_off, slice) =
            pages.next_chunk().expect("next_chunk failed").expect("next_chunk returned None");
        assert_eq!((chunk_off, slice.len()), (0, 2 * chunk_size));

        for target_chunk in [2usize, 4] {
            let off = buf.offset();
            buf.commit_prefix(
                chunk_size,
                DeliveryCommand::Data {
                    key: 1,
                    target_offset: (target_chunk * chunk_size) as u64,
                    length: chunk_size as u32,
                    offset: off,
                }
                .into(),
            )
            .unwrap();
        }
        drop(buf);

        let (chunk_off, slice) =
            pages.next_chunk().expect("next_chunk failed").expect("next_chunk returned None");
        assert_eq!((chunk_off, slice.len()), ((2 * chunk_size) as u64, chunk_size));
        assert!(pages.next_chunk().expect("next_chunk failed").is_none());
        assert_eq!(pages.len_in_bytes(), 3 * chunk_size);
        drop(pages);
        // Pop the uncoalesced non-contiguous fourth message.
        receiver.claim().unwrap().pop().unwrap();

        // Verify `ChildData::next_chunk` coalesces contiguous child slices and updates
        // `child_length`.
        let mut cbuf = sender.reserve_payload(2 * chunk_size).unwrap();
        let coff0 = cbuf.offset();
        cbuf.commit_prefix(
            chunk_size,
            DeliveryCommand::ChildData {
                parent_offset: 0,
                offset: coff0,
                length: chunk_size as u32,
                child_key: 7,
                child_target_offset: 0,
                in_chunk_offset: 4096,
                child_length: (chunk_size - 4096) as u32,
            }
            .into(),
        )
        .unwrap();
        let coff1 = cbuf.offset();
        cbuf.commit_prefix(
            chunk_size,
            DeliveryCommand::ChildData {
                parent_offset: chunk_size as u64,
                offset: coff1,
                length: chunk_size as u32,
                child_key: 7,
                child_target_offset: (chunk_size - 4096) as u64,
                in_chunk_offset: 0,
                child_length: chunk_size as u32,
            }
            .into(),
        )
        .unwrap();

        let mut child = ChildData::new(
            receiver.claim().unwrap(),
            0,
            coff0,
            chunk_size as u32,
            7,
            0,
            4096,
            (chunk_size - 4096) as u32,
        );
        child.validate().unwrap();
        let (parent_off, slice) =
            child.next_chunk().expect("next_chunk failed").expect("next_chunk returned None");
        assert_eq!((parent_off, slice.len()), (0, 2 * chunk_size));
        assert_eq!(child.child_length as usize, 2 * chunk_size - 4096);
        assert!(child.next_chunk().expect("next_chunk failed").is_none());
    }

    #[fuchsia::test]
    fn test_payload_bounds_checked_against_actual_vmo_size() {
        // Use a VMO smaller than `DELIVERY_VMO_SIZE` so offsets beyond the actual VMO but below
        // `DELIVERY_VMO_SIZE` verify bounds are checked against the mapped VMO size.
        let vmo_size = 512 * 1024u64;
        assert!(vmo_size < DELIVERY_VMO_SIZE);
        let page = page_size().get() as u32;
        let vmo = zx::Vmo::create(vmo_size).expect("create vmo failed");
        let sender = SyncSender::<RawDeliveryCommand>::new(
            vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("duplicate vmo failed"),
            page_size().into(),
            mapping::PENDING_DELIVERY_COMMANDS_CAPACITY,
        )
        .expect("SyncSender::new failed");
        let receiver = vmo_fifo::Receiver::<RawDeliveryCommand>::new(
            vmo,
            mapping::PENDING_DELIVERY_COMMANDS_CAPACITY,
        )
        .expect("Receiver::new failed");

        let oob_offset = receiver.payload_size() as u32;
        sender
            .push(
                DeliveryCommand::Data {
                    key: 1,
                    target_offset: 0,
                    length: page,
                    offset: oob_offset,
                }
                .into(),
            )
            .expect("push oob Data failed");
        let msg = receiver.claim().expect("claim oob Data failed");
        let err = UnverifiedPages::new(msg, 1, 0, oob_offset, page)
            .err()
            .expect("UnverifiedPages::new should reject out-of-bounds payload");
        assert!(
            err.to_string().contains("Invalid delivery payload chunk"),
            "unexpected err: {err}"
        );

        sender
            .push(
                DeliveryCommand::ChildData {
                    parent_offset: 0,
                    offset: oob_offset,
                    length: page,
                    child_key: 2,
                    child_target_offset: 0,
                    in_chunk_offset: 0,
                    child_length: page,
                }
                .into(),
            )
            .expect("push oob ChildData failed");
        let mut child = ChildData::new(
            receiver.claim().expect("claim oob ChildData failed"),
            0,
            oob_offset,
            page,
            2,
            0,
            0,
            page,
        );
        let err = child.validate().expect_err("ChildData::validate should reject oob payload");
        assert!(
            err.to_string().contains("Invalid delivery payload chunk"),
            "unexpected err: {err}"
        );
        let err = child
            .zero_payload_range(0..page)
            .expect_err("zero_payload_range should reject oob VMO range");
        assert!(
            err.to_string().contains("Child payload zero failed: OUT_OF_RANGE"),
            "unexpected err: {err}"
        );
        let err = child
            .zero_payload_range(0..page + 1)
            .expect_err("zero_payload_range should reject range past chunk");
        assert!(
            err.to_string().contains("Child payload zero range out of bounds"),
            "unexpected err: {err}"
        );
        #[allow(clippy::reversed_empty_ranges)]
        let err = child
            .zero_payload_range(2..1)
            .expect_err("zero_payload_range should reject inverted range");
        assert!(
            err.to_string().contains("Child payload zero range out of bounds"),
            "unexpected err: {err}"
        );
        let err = child
            .next_chunk()
            .err()
            .expect("ChildData::next_chunk should reject out-of-bounds slice");
        assert!(
            err.to_string().contains("Delivery payload slice out of bounds"),
            "unexpected err: {err}"
        );
        drop(child);

        // Verify coalescing stops before a contiguous continuation that crosses the actual VMO
        // payload boundary, leaving the out-of-bounds message unclaimed in the FIFO.
        let last_valid_offset = oob_offset - page;
        sender
            .push(
                DeliveryCommand::Data {
                    key: 1,
                    target_offset: 0,
                    length: page,
                    offset: last_valid_offset,
                }
                .into(),
            )
            .expect("push last valid Data failed");
        sender
            .push(
                DeliveryCommand::Data {
                    key: 1,
                    target_offset: page as u64,
                    length: page,
                    offset: oob_offset,
                }
                .into(),
            )
            .expect("push oob continuation Data failed");
        let mut pages = UnverifiedPages::new(
            receiver.claim().expect("claim last valid Data failed"),
            1,
            0,
            last_valid_offset,
            page,
        )
        .expect("last valid Data should be accepted");
        let (chunk_off, slice) =
            pages.next_chunk().expect("next_chunk failed").expect("next_chunk returned None");
        assert_eq!((chunk_off, slice.len()), (0, page as usize));
        assert!(pages.next_chunk().expect("next_chunk failed").is_none());
        drop(pages);
        // The out-of-bounds continuation must still be queued and fail validation when claimed.
        let oob_msg = receiver.claim().expect("oob Data continuation should remain unclaimed");
        let err = UnverifiedPages::new(oob_msg, 1, page as u64, oob_offset, page)
            .err()
            .expect("UnverifiedPages::new should reject oob continuation");
        assert!(
            err.to_string().contains("Invalid delivery payload chunk"),
            "unexpected err: {err}"
        );

        sender
            .push(
                DeliveryCommand::ChildData {
                    parent_offset: 0,
                    offset: last_valid_offset,
                    length: page,
                    child_key: 2,
                    child_target_offset: 0,
                    in_chunk_offset: 0,
                    child_length: page,
                }
                .into(),
            )
            .expect("push last valid ChildData failed");
        sender
            .push(
                DeliveryCommand::ChildData {
                    parent_offset: page as u64,
                    offset: oob_offset,
                    length: page,
                    child_key: 2,
                    child_target_offset: page as u64,
                    in_chunk_offset: 0,
                    child_length: page,
                }
                .into(),
            )
            .expect("push oob continuation ChildData failed");
        let mut child = ChildData::new(
            receiver.claim().expect("claim last valid ChildData failed"),
            0,
            last_valid_offset,
            page,
            2,
            0,
            0,
            page,
        );
        child.validate().expect("last valid ChildData should be accepted");
        let (parent_off, slice) =
            child.next_chunk().expect("next_chunk failed").expect("next_chunk returned None");
        assert_eq!((parent_off, slice.len()), (0, page as usize));
        assert_eq!(child.child_length, page);
        assert!(child.next_chunk().expect("next_chunk failed").is_none());
        child.zero_payload_range(0..page).expect("in-bounds zero_payload_range failed");
        drop(child);
        let oob_child = ChildData::new(
            receiver.claim().expect("oob ChildData continuation should remain unclaimed"),
            page as u64,
            oob_offset,
            page,
            2,
            page as u64,
            0,
            page,
        );
        let err =
            oob_child.validate().expect_err("ChildData::validate should reject oob continuation");
        assert!(
            err.to_string().contains("Invalid delivery payload chunk"),
            "unexpected err: {err}"
        );
        drop(oob_child);

        // Verify `zero_payload_range` rejects a range exceeding the chunk length even when the
        // VMO has valid space immediately after the chunk, leaving adjacent bytes untouched.
        let adjacent_vmo_offset = receiver.payload_region_offset() as u64 + page as u64;
        let adjacent_pattern = vec![0xAAu8; page as usize];
        receiver.vmo().write(&adjacent_pattern, adjacent_vmo_offset).expect("vmo write failed");
        sender
            .push(
                DeliveryCommand::ChildData {
                    parent_offset: 0,
                    offset: 0,
                    length: page,
                    child_key: 2,
                    child_target_offset: 0,
                    in_chunk_offset: 0,
                    child_length: page,
                }
                .into(),
            )
            .expect("push in-bounds ChildData failed");
        let in_bounds_child = ChildData::new(
            receiver.claim().expect("claim in-bounds ChildData failed"),
            0,
            0,
            page,
            2,
            0,
            0,
            page,
        );
        let err = in_bounds_child
            .zero_payload_range(0..page + 1)
            .expect_err("zero_payload_range should reject range past chunk");
        assert!(
            err.to_string().contains("Child payload zero range out of bounds"),
            "unexpected err: {err}"
        );
        let mut adjacent_after = vec![0u8; page as usize];
        receiver.vmo().read(&mut adjacent_after, adjacent_vmo_offset).expect("vmo read failed");
        assert_eq!(adjacent_after, adjacent_pattern);
    }

    #[fuchsia::test]
    fn test_fail_blob_delivery_command_and_test_vmo_provider() {
        let pager =
            Arc::new(zx::Pager::create(zx::PagerOptions::empty()).expect("Pager::create failed"));
        let port = zx::Port::create();
        let delivery_vmo = zx::Vmo::create(DELIVERY_VMO_SIZE).expect("create delivery_vmo failed");
        let sender = SyncSender::<RawDeliveryCommand>::new(
            delivery_vmo
                .duplicate_handle(zx::Rights::SAME_RIGHTS)
                .expect("duplicate delivery_vmo for sender failed"),
            page_size().into(),
            mapping::PENDING_DELIVERY_COMMANDS_CAPACITY,
        )
        .expect("SyncSender::new failed");
        let receiver = vmo_fifo::Receiver::<RawDeliveryCommand>::new(
            delivery_vmo
                .duplicate_handle(zx::Rights::SAME_RIGHTS)
                .expect("duplicate delivery_vmo for receiver failed"),
            mapping::PENDING_DELIVERY_COMMANDS_CAPACITY,
        )
        .expect("Receiver::new failed");

        let provider = Arc::new(TestVmoProvider::new(
            pager.clone(),
            delivery_vmo
                .duplicate_handle(zx::Rights::SAME_RIGHTS)
                .expect("duplicate delivery_vmo for provider failed"),
        ));
        let _processor = DeliveryQueueProcessor::spawn(receiver, provider.clone(), delivery_vmo)
            .expect("DeliveryQueueProcessor::spawn failed");

        let key = 42u64;
        let vmo = pager
            .create_vmo(zx::VmoOptions::empty(), &port, key, page_size().get())
            .expect("create paged VMO failed");
        provider.register_vmo(
            key,
            vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("duplicate paged VMO failed"),
        );

        let reader_vmo =
            vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("duplicate reader VMO failed");
        let reader = std::thread::spawn(move || {
            let mut buf = [0u8; 64];
            reader_vmo.read(&mut buf, 0)
        });

        let packet = port.wait(zx::MonotonicInstant::INFINITE).expect("port wait failed");
        assert_eq!(packet.key(), key);

        sender
            .push(DeliveryCommand::FailBlob { key, status: zx::Status::FILE_BIG }.into())
            .expect("push FailBlob failed");
        assert_eq!(
            reader.join().expect("reader thread panicked"),
            Err(zx::Status::BUFFER_TOO_SMALL)
        );

        assert!(provider.fail_blob(999, zx::Status::IO).is_err());
        provider.unregister_vmo(key);
    }

    #[fuchsia::test]
    fn test_fail_range_delivery_command_and_test_vmo_provider() {
        let pager =
            Arc::new(zx::Pager::create(zx::PagerOptions::empty()).expect("Pager::create failed"));
        let port = zx::Port::create();
        let delivery_vmo = zx::Vmo::create(DELIVERY_VMO_SIZE).expect("create delivery_vmo failed");
        let sender = SyncSender::<RawDeliveryCommand>::new(
            delivery_vmo
                .duplicate_handle(zx::Rights::SAME_RIGHTS)
                .expect("duplicate delivery_vmo for sender failed"),
            page_size().into(),
            mapping::PENDING_DELIVERY_COMMANDS_CAPACITY,
        )
        .expect("SyncSender::new failed");
        let receiver = vmo_fifo::Receiver::<RawDeliveryCommand>::new(
            delivery_vmo
                .duplicate_handle(zx::Rights::SAME_RIGHTS)
                .expect("duplicate delivery_vmo for receiver failed"),
            mapping::PENDING_DELIVERY_COMMANDS_CAPACITY,
        )
        .expect("Receiver::new failed");

        let provider = Arc::new(TestVmoProvider::new(
            pager.clone(),
            delivery_vmo
                .duplicate_handle(zx::Rights::SAME_RIGHTS)
                .expect("duplicate delivery_vmo for provider failed"),
        ));
        let _processor = DeliveryQueueProcessor::spawn(receiver, provider.clone(), delivery_vmo)
            .expect("DeliveryQueueProcessor::spawn failed");

        let page = page_size().get();
        let key = 43u64;
        let vmo = pager
            .create_vmo(zx::VmoOptions::empty(), &port, key, page * 2)
            .expect("create paged VMO failed");
        provider.register_vmo(
            key,
            vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("duplicate paged VMO failed"),
        );

        let reader0_vmo =
            vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("duplicate reader0 VMO failed");
        let reader0 = std::thread::spawn(move || {
            let mut buf = [0u8; 64];
            reader0_vmo.read(&mut buf, 0)
        });
        let packet0 = port.wait(zx::MonotonicInstant::INFINITE).expect("port wait 0 failed");
        assert_eq!(packet0.key(), key);

        // Failing only page 0 unblocks `reader0` with the mapped error.
        sender
            .push(
                DeliveryCommand::FailRange {
                    key,
                    target_offset: 0,
                    length: page as u32,
                    status: zx::Status::FILE_BIG,
                }
                .into(),
            )
            .expect("push FailRange failed");
        assert_eq!(
            reader0.join().expect("reader0 thread panicked"),
            Err(zx::Status::BUFFER_TOO_SMALL)
        );

        // Page 1 was not failed, so reading page 1 still generates a page fault.
        let reader1_vmo =
            vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("duplicate reader1 VMO failed");
        let reader1 = std::thread::spawn(move || {
            let mut buf = [0u8; 64];
            reader1_vmo.read(&mut buf, page)
        });
        let packet1 = port.wait(zx::MonotonicInstant::INFINITE).expect("port wait 1 failed");
        assert_eq!(packet1.key(), key);
        provider.fail_range(key, page, page as u32, zx::Status::IO).expect("fail_range 1 failed");
        assert_eq!(reader1.join().expect("reader1 thread panicked"), Err(zx::Status::IO));

        assert!(provider.fail_range(999, 0, page as u32, zx::Status::IO).is_err());
        assert!(provider.fail_range(key, 1, page as u32, zx::Status::IO).is_err());
        assert!(provider.fail_range(key, 0, 1, zx::Status::IO).is_err());
        provider.unregister_vmo(key);
    }
}
