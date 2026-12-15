// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#![allow(dead_code)]

use crate::FunctionFsStats;
use crate::adb_policy::{AdbSessionPolicy, EndpointActivity, RxPolicyAction};
use crate::slot_pool::{
    BULK_PIPELINE_DEPTH, RxSlotPool, TxSlotPool, completion_slot_id, is_shutdown_status,
};
use fidl_fuchsia_hardware_usb_endpoint as fendpoint;
use fidl_fuchsia_hardware_usb_request as frequest;
use starnix_core::task::{WaitQueue, Waiter};
use starnix_core::vfs::{AsyncReadCompleter, AsyncWriteCompleter};
use starnix_logging::{log_info, log_warn};
use starnix_sync::{FunctionFsStateLock, LockDepMutex};
use starnix_uapi::errors::Errno;
use starnix_uapi::{errno, error};
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

const RX_REFILL_BATCH_MIN: usize = 4;

/// Maximum number of queued/in-flight bulk IN write operations admitted per session.
pub(crate) const MAX_PENDING_TX_OPS: usize = 32;

/// Soft byte ceiling for concurrent queued/in-flight bulk IN write payloads.
///
/// A single write larger than this ceiling is still admitted when the pipeline is idle (`ops == 0`)
/// so oversized transfers cannot starve or deadlock.
pub(crate) const MAX_PENDING_TX_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AcquirePermitError {
    Full,
    Closed,
}

#[derive(Default)]
struct TxWriteBudgetInner {
    ops: usize,
    bytes: usize,
    closed: bool,
    waiters: WaitQueue,
}

impl TxWriteBudgetInner {
    fn can_admit(&self, bytes: usize) -> bool {
        self.ops < MAX_PENDING_TX_OPS
            && (self.ops == 0 || self.bytes.saturating_add(bytes) <= MAX_PENDING_TX_BYTES)
    }
}

/// Bounds queued and in-flight bulk IN writes by both operation count and payload bytes.
pub(crate) struct TxWriteBudget {
    inner: LockDepMutex<TxWriteBudgetInner, FunctionFsStateLock>,
}

impl TxWriteBudget {
    pub(crate) fn new() -> Self {
        Self { inner: LockDepMutex::new(TxWriteBudgetInner::default()) }
    }

    pub(crate) fn try_acquire(
        self: &Arc<Self>,
        bytes: usize,
    ) -> Result<TxWritePermit, AcquirePermitError> {
        let mut inner = self.inner.lock();
        if inner.closed {
            return Err(AcquirePermitError::Closed);
        }
        if !inner.can_admit(bytes) {
            return Err(AcquirePermitError::Full);
        }
        inner.ops += 1;
        inner.bytes += bytes;
        Ok(TxWritePermit { budget: Arc::clone(self), bytes })
    }

    pub(crate) fn try_acquire_or_register_waiter(
        self: &Arc<Self>,
        bytes: usize,
        waiter: &Waiter,
    ) -> Result<TxWritePermit, AcquirePermitError> {
        let mut inner = self.inner.lock();
        if inner.closed {
            return Err(AcquirePermitError::Closed);
        }
        if inner.can_admit(bytes) {
            inner.ops += 1;
            inner.bytes += bytes;
            return Ok(TxWritePermit { budget: Arc::clone(self), bytes });
        }
        inner.waiters.wait_async(waiter);
        Err(AcquirePermitError::Full)
    }

    pub(crate) fn close(&self) {
        let mut inner = self.inner.lock();
        inner.closed = true;
        inner.waiters.notify_all();
    }
}

/// RAII reservation against a session's [`TxWriteBudget`].
pub(crate) struct TxWritePermit {
    budget: Arc<TxWriteBudget>,
    bytes: usize,
}

impl TxWritePermit {
    pub(crate) fn update_bytes(&mut self, new_bytes: usize) {
        if new_bytes == self.bytes {
            return;
        }
        let mut inner = self.budget.inner.lock();
        inner.bytes = inner.bytes.saturating_sub(self.bytes).saturating_add(new_bytes);
        let shrank = new_bytes < self.bytes;
        self.bytes = new_bytes;
        if shrank {
            inner.waiters.notify_all();
        }
    }
}

impl Drop for TxWritePermit {
    fn drop(&mut self) {
        let mut inner = self.budget.inner.lock();
        debug_assert!(inner.ops > 0);
        inner.ops = inner.ops.saturating_sub(1);
        inner.bytes = inner.bytes.saturating_sub(self.bytes);
        inner.waiters.notify_all();
    }
}

fn request_slot_id(req: &frequest::Request) -> usize {
    let vmo_id = req
        .data
        .as_ref()
        .and_then(|d| d.first())
        .and_then(|r| r.vmo_id)
        .expect("slot pool request carries vmo_id");
    usize::try_from(vmo_id).expect("slot id fits in usize")
}

/// Outcome of processing a bulk OUT completion batch.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct RxCompletionOutcome {
    pub(crate) reset_session: bool,
    pub(crate) events: Vec<&'static str>,
}

pub(crate) struct ReadRequest {
    pub(crate) max_len: usize,
    pub(crate) completer: Option<AsyncReadCompleter>,
    pub(crate) cancelled: Arc<AtomicBool>,
}

impl ReadRequest {
    pub(crate) fn new(max_len: usize, completer: AsyncReadCompleter) -> (Self, Arc<AtomicBool>) {
        let cancelled = Arc::new(AtomicBool::new(false));
        (Self { max_len, completer: Some(completer), cancelled: Arc::clone(&cancelled) }, cancelled)
    }

    #[cfg(test)]
    pub(crate) fn new_unshared(max_len: usize, completer: AsyncReadCompleter) -> Self {
        Self { max_len, completer: Some(completer), cancelled: Arc::new(AtomicBool::new(false)) }
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    pub(crate) fn take_completer(&mut self) -> Option<AsyncReadCompleter> {
        let mut completer = self.completer.take()?;
        if self.is_cancelled() {
            completer.disarm();
            None
        } else {
            Some(completer)
        }
    }

    pub(crate) fn fail(mut self, err: Errno) -> bool {
        if let Some(completer) = self.take_completer() {
            completer.fail(err);
            true
        } else {
            false
        }
    }

    pub(crate) fn disarm(mut self) {
        if let Some(mut completer) = self.completer.take() {
            completer.disarm();
        }
    }
}

impl Drop for ReadRequest {
    fn drop(&mut self) {
        if self.cancelled.load(Ordering::Acquire) {
            if let Some(mut completer) = self.completer.take() {
                completer.disarm();
            }
        }
    }
}

pub(crate) struct WriteRequest {
    pub(crate) data: Vec<u8>,
    pub(crate) completer: Option<AsyncWriteCompleter>,
    pub(crate) cancelled: Arc<AtomicBool>,
    pub(crate) permit: Option<TxWritePermit>,
}

impl WriteRequest {
    pub(crate) fn new(
        data: Vec<u8>,
        completer: AsyncWriteCompleter,
        permit: Option<TxWritePermit>,
    ) -> (Self, Arc<AtomicBool>) {
        let cancelled = Arc::new(AtomicBool::new(false));
        (
            Self { data, completer: Some(completer), cancelled: Arc::clone(&cancelled), permit },
            cancelled,
        )
    }

    #[cfg(test)]
    pub(crate) fn new_unshared(data: Vec<u8>, completer: AsyncWriteCompleter) -> Self {
        Self {
            data,
            completer: Some(completer),
            cancelled: Arc::new(AtomicBool::new(false)),
            permit: None,
        }
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    pub(crate) fn complete(mut self, res: Result<usize, Errno>) -> bool {
        self.permit = None;
        let Some(mut completer) = self.completer.take() else {
            return false;
        };
        if self.cancelled.load(Ordering::Acquire) {
            completer.disarm();
            false
        } else {
            completer.complete(res);
            true
        }
    }

    pub(crate) fn disarm(mut self) {
        self.permit = None;
        if let Some(mut completer) = self.completer.take() {
            completer.disarm();
        }
    }
}

impl Drop for WriteRequest {
    fn drop(&mut self) {
        if self.cancelled.load(Ordering::Acquire) {
            if let Some(mut completer) = self.completer.take() {
                completer.disarm();
            }
        }
    }
}

#[derive(Clone)]
pub(crate) struct ActorHandle {
    pub(crate) read_tx: async_channel::Sender<ReadRequest>,
    pub(crate) write_tx: async_channel::Sender<WriteRequest>,
    pub(crate) cancel_wake_tx: async_channel::Sender<()>,
    pub(crate) closed_tx: async_channel::Sender<std::convert::Infallible>,
    pub(crate) tx_budget: Arc<TxWriteBudget>,
}

pub(crate) struct ActorReceivers {
    pub(crate) read_rx: async_channel::Receiver<ReadRequest>,
    pub(crate) write_rx: async_channel::Receiver<WriteRequest>,
    pub(crate) cancel_wake_rx: async_channel::Receiver<()>,
    pub(crate) closed_rx: async_channel::Receiver<std::convert::Infallible>,
    pub(crate) tx_budget: Arc<TxWriteBudget>,
}

impl ActorHandle {
    pub(crate) fn new_pair() -> (Self, ActorReceivers) {
        let (read_tx, read_rx) = async_channel::unbounded();
        let (write_tx, write_rx) = async_channel::bounded(MAX_PENDING_TX_OPS);
        let (cancel_wake_tx, cancel_wake_rx) = async_channel::bounded(1);
        let (closed_tx, closed_rx) = async_channel::unbounded();
        let tx_budget = Arc::new(TxWriteBudget::new());
        (
            Self {
                read_tx,
                write_tx,
                cancel_wake_tx,
                closed_tx,
                tx_budget: Arc::clone(&tx_budget),
            },
            ActorReceivers { read_rx, write_rx, cancel_wake_rx, closed_rx, tx_budget },
        )
    }

    pub(crate) fn notify_cancel(&self) {
        let _ = self.cancel_wake_tx.try_send(());
    }

    pub(crate) fn close(&self) {
        self.read_tx.close();
        self.write_tx.close();
        self.cancel_wake_tx.close();
        self.closed_tx.close();
        self.tx_budget.close();
    }
}

struct ReadyRxSlot {
    slot_id: usize,
    pos: usize,
    len: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TxOpDisposition {
    Active,
    Cancelled,
    DroppedStale,
}

struct TxOp {
    id: u64,
    total_len: usize,
    data: Vec<u8>,
    queued_offset: usize,
    unsubmitted_chunks: usize,
    in_flight_chunks: usize,
    disposition: TxOpDisposition,
    error: Option<zx::Status>,
    cancelled: Arc<AtomicBool>,
    completer: Option<AsyncWriteCompleter>,
    permit: Option<TxWritePermit>,
}

impl TxOp {
    fn complete(&mut self, res: Result<usize, Errno>) {
        self.permit = None;
        if let Some(mut completer) = self.completer.take() {
            if self.cancelled.load(Ordering::Acquire) {
                completer.disarm();
            } else {
                completer.complete(res);
            }
        }
    }
}

impl Drop for TxOp {
    fn drop(&mut self) {
        if self.cancelled.load(Ordering::Acquire) {
            if let Some(mut completer) = self.completer.take() {
                completer.disarm();
            }
        }
    }
}

struct RxPipeline {
    pool: RxSlotPool,
    endpoint: fendpoint::EndpointProxy,
    halted: bool,
    slot_epoch: [u64; BULK_PIPELINE_DEPTH],
    in_flight_mask: u16,
    free_slots: Vec<usize>,
    ready: VecDeque<ReadyRxSlot>,
    waiting_readers: VecDeque<ReadRequest>,
    batch: Vec<frequest::Request>,
}

impl RxPipeline {
    fn new(
        pool: RxSlotPool,
        endpoint: fendpoint::EndpointProxy,
        waiting_readers: VecDeque<ReadRequest>,
    ) -> Self {
        Self {
            pool,
            endpoint,
            halted: false,
            slot_epoch: [0; BULK_PIPELINE_DEPTH],
            in_flight_mask: 0,
            free_slots: (0..BULK_PIPELINE_DEPTH).rev().collect(),
            ready: VecDeque::new(),
            waiting_readers,
            batch: Vec::with_capacity(BULK_PIPELINE_DEPTH),
        }
    }

    fn recycle_slot(&mut self, slot_id: usize) {
        debug_assert!(slot_id < BULK_PIPELINE_DEPTH);
        debug_assert!((self.in_flight_mask & (1u16 << slot_id)) == 0);
        debug_assert!(!self.free_slots.contains(&slot_id));
        self.free_slots.push(slot_id);
    }

    fn claim_in_flight_slot(&mut self, completion: &mut fendpoint::Completion) -> Option<usize> {
        let Some(slot_id) = completion_slot_id(completion) else {
            log_warn!("Ignoring RX completion without valid VMO slot id");
            return None;
        };
        let mask = 1u16 << slot_id;
        if (self.in_flight_mask & mask) == 0 {
            log_warn!("Ignoring unexpected completion for non-in-flight RX slot {slot_id}");
            return None;
        }
        self.in_flight_mask &= !mask;
        if let Some(req) = completion.request.take() {
            self.pool.return_request(slot_id, req);
        }
        Some(slot_id)
    }

    fn maybe_refill(&mut self, is_online: bool, online_epoch: u64) {
        if self.halted || !is_online || self.free_slots.is_empty() {
            return;
        }
        if self.free_slots.len() >= RX_REFILL_BATCH_MIN || self.in_flight_mask == 0 {
            self.submit_slots(online_epoch);
        }
    }

    fn submit_slots(&mut self, online_epoch: u64) {
        if self.free_slots.is_empty() {
            return;
        }
        let slot_size = self.pool.slot_size();
        self.batch.clear();
        while let Some(slot_id) = self.free_slots.pop() {
            self.in_flight_mask |= 1u16 << slot_id;
            self.slot_epoch[slot_id] = online_epoch;
            self.batch.push(self.pool.take_request(slot_id, slot_size, false));
        }
        match self.endpoint.queue_requests(&self.batch) {
            Ok(()) => self.batch.clear(),
            Err(err) => {
                if err.is_closed() {
                    log_info!("QueueRequests on bulk OUT failed due to connection shutdown: {err}");
                } else {
                    log_warn!("Failed to call Endpoint.QueueRequests on bulk OUT: {err}");
                }
                while let Some(req) = self.batch.pop() {
                    let slot_id = request_slot_id(&req);
                    self.pool.return_request(slot_id, req);
                    self.in_flight_mask &= !(1u16 << slot_id);
                    self.free_slots.push(slot_id);
                }
                self.halted = true;
                self.fail_all_waiting_readers_shutdown();
            }
        }
    }

    fn fail_all_waiting_readers_shutdown(&mut self) {
        while let Some(reader) = self.waiting_readers.pop_front() {
            let _ = reader.fail(errno!(ESHUTDOWN));
        }
    }

    fn fail_one_waiting_reader(&mut self, err: Errno) {
        while let Some(reader) = self.waiting_readers.pop_front() {
            if reader.fail(err.clone()) {
                return;
            }
        }
    }

    fn sweep_cancelled_readers(&mut self) {
        self.waiting_readers.retain(|reader| !reader.is_cancelled());
    }
}

struct TxPipeline {
    pool: TxSlotPool,
    endpoint: fendpoint::EndpointProxy,
    closed: bool,
    halted: bool,
    slot_epoch: [u64; BULK_PIPELINE_DEPTH],
    free_slots: Vec<usize>,
    slot_op: [Option<u64>; BULK_PIPELINE_DEPTH],
    next_op_id: u64,
    active_ops: usize,
    ops: VecDeque<TxOp>,
    batch: Vec<frequest::Request>,
}

impl TxPipeline {
    fn new(pool: TxSlotPool, endpoint: fendpoint::EndpointProxy) -> Self {
        Self {
            pool,
            endpoint,
            closed: false,
            halted: false,
            slot_epoch: [0; BULK_PIPELINE_DEPTH],
            free_slots: (0..BULK_PIPELINE_DEPTH).rev().collect(),
            slot_op: [None; BULK_PIPELINE_DEPTH],
            next_op_id: 1,
            active_ops: 0,
            ops: VecDeque::new(),
            batch: Vec::with_capacity(BULK_PIPELINE_DEPTH),
        }
    }

    fn op_mut(&mut self, op_id: u64) -> Option<&mut TxOp> {
        let front_id = self.ops.front()?.id;
        let idx = usize::try_from(op_id.wrapping_sub(front_id)).ok()?;
        self.ops.get_mut(idx).filter(|op| op.id == op_id)
    }

    fn abort_unsubmitted_ops(&mut self, status: zx::Status) {
        for op in self.ops.iter_mut() {
            if op.unsubmitted_chunks > 0 {
                op.unsubmitted_chunks = 0;
                op.data = Vec::new();
                if op.error.is_none() {
                    op.error = Some(status);
                }
            }
        }
    }
}

/// Single-owner state machine coordinating USB bulk OUT (RX) and bulk IN (TX) VMO slot pipelines.
pub(crate) struct EndpointActor {
    rx: RxPipeline,
    tx: TxPipeline,
    stats: Arc<FunctionFsStats>,
    policy: Option<AdbSessionPolicy>,
    is_online: bool,
    online_epoch: u64,
}

impl EndpointActor {
    pub(crate) fn new(
        rx_pool: RxSlotPool,
        tx_pool: TxSlotPool,
        bulk_out: fendpoint::EndpointProxy,
        bulk_in: fendpoint::EndpointProxy,
        stats: Arc<FunctionFsStats>,
        waiting_readers: VecDeque<ReadRequest>,
        policy: Option<AdbSessionPolicy>,
    ) -> Self {
        Self {
            rx: RxPipeline::new(rx_pool, bulk_out, waiting_readers),
            tx: TxPipeline::new(tx_pool, bulk_in),
            stats,
            policy,
            is_online: false,
            online_epoch: 0,
        }
    }

    pub(crate) fn is_online(&self) -> bool {
        self.is_online
    }

    pub(crate) fn has_pending_tx(&self) -> bool {
        !self.tx.ops.is_empty()
    }

    pub(crate) fn is_tx_stopped(&self) -> bool {
        self.tx.closed || self.tx.halted
    }

    #[cfg(test)]
    pub(crate) fn policy(&self) -> Option<&AdbSessionPolicy> {
        self.policy.as_ref()
    }

    #[cfg(test)]
    pub(crate) fn ready_rx_len(&self) -> usize {
        self.rx.ready.len()
    }

    pub(crate) fn complete_rx_slot_during_drain(&mut self, completion: &mut fendpoint::Completion) {
        if let Some(slot_id) = self.rx.claim_in_flight_slot(completion) {
            self.rx.recycle_slot(slot_id);
        }
    }

    pub(crate) fn maybe_refill_rx(&mut self) {
        self.rx.maybe_refill(self.is_online, self.online_epoch);
    }

    pub(crate) fn fail_all_waiting_readers_shutdown(&mut self) {
        self.rx.fail_all_waiting_readers_shutdown();
    }

    /// Disarms and releases cancelled waiting readers and unsubmitted TX writes immediately.
    pub(crate) fn sweep_cancelled(&mut self) {
        self.rx.sweep_cancelled_readers();
        self.sweep_cancelled_tx();
    }

    fn sweep_cancelled_tx(&mut self) {
        let mut aborted_any = false;
        for op in self.tx.ops.iter_mut() {
            if op.disposition == TxOpDisposition::Active
                && op.queued_offset == 0
                && op.in_flight_chunks == 0
                && op.unsubmitted_chunks > 0
                && op.cancelled.load(Ordering::Acquire)
            {
                op.unsubmitted_chunks = 0;
                op.data = Vec::new();
                op.permit = None;
                op.disposition = TxOpDisposition::Cancelled;
                if let Some(mut completer) = op.completer.take() {
                    completer.disarm();
                }
                self.tx.active_ops -= 1;
                aborted_any = true;
            }
        }
        if aborted_any {
            self.drain_completed_tx_ops();
        }
    }

    /// Streams available RX bytes into `reader` without intermediate heap allocations, coalescing
    /// consecutive full-slot transfers up to `reader.max_len` and stopping at USB short-packet
    /// boundaries (`slot.len < slot_size`) or when `rx.ready` is exhausted.
    fn fulfill_reader(&mut self, mut reader: ReadRequest) {
        let Some(completer) = reader.take_completer() else {
            return;
        };
        let max_len = reader.max_len;
        if max_len == 0 {
            completer.complete_with(|_| Ok(0));
            return;
        }
        let slot_size = self.rx.pool.slot_size();
        completer.complete_with(|out| {
            let mut total_written = 0usize;
            while let Some(front) = self.rx.ready.front() {
                let slot_id = front.slot_id;
                let slot_pos = front.pos;
                let slot_len = front.len;
                let avail_in_slot = slot_len - slot_pos;
                let to_copy = avail_in_slot.min(max_len - total_written);
                // SAFETY: `slot_id` is owned by `rx.ready` (not in-flight for DMA) and the actor
                // holds exclusive mutable access to `self` while copying out of the slot.
                let slice = unsafe { self.rx.pool.slice(slot_id, slot_pos, slot_pos + to_copy) };
                match out.write(slice) {
                    Ok(written) => {
                        if written > 0 {
                            if let Some(policy) = self.policy.as_mut() {
                                policy.on_rx_delivered(&slice[..written]);
                            }
                        }
                        total_written += written;
                        let new_pos = slot_pos + written;
                        if new_pos < slot_len {
                            self.rx.ready.front_mut().expect("checked front exists").pos = new_pos;
                            break;
                        }
                        self.rx.ready.pop_front();
                        self.rx.recycle_slot(slot_id);
                        if slot_len < slot_size || total_written >= max_len {
                            break;
                        }
                    }
                    Err(err) => {
                        if total_written > 0 {
                            return Ok(total_written);
                        }
                        return Err(err);
                    }
                }
            }
            Ok(total_written)
        });
    }

    pub(crate) fn fulfill_waiting_readers(&mut self) {
        if !self.is_online {
            return;
        }
        while let Some(front) = self.rx.waiting_readers.front() {
            if front.is_cancelled() {
                self.rx.waiting_readers.pop_front();
                continue;
            }
            if front.max_len > 0 && self.rx.ready.is_empty() {
                break;
            }
            let reader = self.rx.waiting_readers.pop_front().expect("checked front exists");
            self.fulfill_reader(reader);
        }
    }

    pub(crate) fn on_read_request(&mut self, reader: ReadRequest) {
        if reader.is_cancelled() {
            return;
        }
        self.rx.waiting_readers.push_back(reader);
        self.fulfill_waiting_readers();
        if self.rx.halted {
            self.rx.fail_all_waiting_readers_shutdown();
        }
    }

    pub(crate) fn on_status_changed(&mut self, new_online: bool) {
        // TODO(https://fxbug.dev/42078432): Unregister endpoint VMOs when going offline and
        // re-register them on ONLINE transitions so DMA buffers do not stay pinned while
        // disconnected.
        let was_online = self.is_online;
        if was_online != new_online {
            self.online_epoch = self.online_epoch.wrapping_add(1);
        }
        if let Some(policy) = self.policy.as_mut() {
            policy.on_status_changed(was_online, new_online);
        }
        self.is_online = new_online;
        self.rx.halted = false;
        self.tx.halted = false;

        if new_online {
            self.fulfill_waiting_readers();
            self.maybe_refill_rx();
            self.pump_tx();
        } else {
            while let Some(ready) = self.rx.ready.pop_front() {
                self.rx.recycle_slot(ready.slot_id);
            }
            self.rx.fail_all_waiting_readers_shutdown();
            if was_online {
                self.tx.abort_unsubmitted_ops(zx::Status::IO_NOT_PRESENT);
                self.drain_completed_tx_ops();
            }
        }
    }

    pub(crate) fn on_rx_completions(
        &mut self,
        completions: Vec<fendpoint::Completion>,
    ) -> RxCompletionOutcome {
        let mut outcome = RxCompletionOutcome::default();
        let slot_size = self.rx.pool.slot_size();
        for mut c in completions {
            let Some(slot_id) = self.rx.claim_in_flight_slot(&mut c) else {
                continue;
            };
            if outcome.reset_session {
                self.rx.recycle_slot(slot_id);
                continue;
            }
            let slot_epoch_matches = self.rx.slot_epoch[slot_id] == self.online_epoch;

            match zx::Status::ok(c.status.unwrap_or(zx::sys::ZX_ERR_INTERNAL)) {
                Ok(()) => {
                    if !self.is_online || !slot_epoch_matches {
                        self.rx.recycle_slot(slot_id);
                        continue;
                    }
                    let raw_len = c.transfer_size.unwrap_or(0) as usize;
                    if raw_len > slot_size {
                        log_warn!(
                            "Dropping oversized USB bulk OUT transfer ({raw_len} bytes > {slot_size}-byte slot)"
                        );
                        self.stats.ep1_buffer_overflow_errors.fetch_add(1, Ordering::Relaxed);
                        self.rx.recycle_slot(slot_id);
                        continue;
                    }
                    let actual_len = raw_len;
                    // SAFETY: `slot_id` was removed from `rx.in_flight_mask` on completion and has
                    // not been re-queued to hardware DMA; the actor owns exclusive CPU access.
                    unsafe {
                        self.rx.pool.invalidate_and_flush(slot_id, actual_len);
                    }

                    if let Some(policy) = self.policy.as_mut() {
                        let activity = EndpointActivity {
                            ready_rx_len: self.rx.ready.len(),
                            in_flight_tx_slots: BULK_PIPELINE_DEPTH - self.tx.free_slots.len(),
                            queued_tx_ops: self.tx.active_ops,
                        };
                        // SAFETY: `slot_id` is not queued to DMA and was just cache-invalidated
                        // above.
                        let slice = unsafe { self.rx.pool.slice(slot_id, 0, actual_len) };
                        match policy.on_rx_completed(slice, slot_size, activity) {
                            RxPolicyAction::Deliver { event } => {
                                if let Some(event) = event {
                                    outcome.events.push(event);
                                }
                            }
                            RxPolicyAction::ResetSession { event } => {
                                if let Some(event) = event {
                                    outcome.events.push(event);
                                }
                                self.rx.recycle_slot(slot_id);
                                outcome.reset_session = true;
                                continue;
                            }
                        }
                    }

                    self.stats.ep1_total_bytes_read.fetch_add(actual_len as u64, Ordering::Relaxed);
                    self.stats.ep1_read_count.fetch_add(1, Ordering::Relaxed);
                    self.rx.ready.push_back(ReadyRxSlot { slot_id, pos: 0, len: actual_len });
                }
                Err(status) => {
                    self.rx.recycle_slot(slot_id);
                    if !slot_epoch_matches {
                        continue;
                    }
                    self.fulfill_waiting_readers();
                    if status == zx::Status::IO_REFUSED {
                        log_info!("Bulk OUT transfer aborted by USB halt/reset: {status}");
                    } else if is_shutdown_status(status) {
                        log_info!("Receive failed due to connection shutdown: {status}");
                        self.rx.halted = true;
                        self.rx.fail_all_waiting_readers_shutdown();
                    } else {
                        log_warn!("Failed to receive data from USB endpoint: {status}");
                        self.stats.ep1_read_errors.fetch_add(1, Ordering::Relaxed);
                        self.rx.fail_one_waiting_reader(errno!(EINVAL));
                    }
                }
            }
        }
        if !outcome.reset_session {
            self.fulfill_waiting_readers();
        }
        outcome
    }

    pub(crate) fn push_write(&mut self, mut req: WriteRequest) {
        if req.is_cancelled() {
            req.disarm();
            return;
        }
        if self.tx.closed || self.tx.halted {
            let _ = req.complete(error!(ESHUTDOWN));
            return;
        }
        let total_len = req.data.len();
        if total_len == 0 {
            let _ = req.complete(Ok(0));
            return;
        }
        let unsubmitted_chunks = total_len.div_ceil(self.tx.pool.slot_size());
        let id = self.tx.next_op_id;
        self.tx.next_op_id = self.tx.next_op_id.wrapping_add(1);
        let data = std::mem::take(&mut req.data);
        let completer = req.completer.take();
        let cancelled = Arc::clone(&req.cancelled);
        let permit = req.permit.take();
        self.tx.active_ops += 1;
        self.tx.ops.push_back(TxOp {
            id,
            total_len,
            data,
            queued_offset: 0,
            unsubmitted_chunks,
            in_flight_chunks: 0,
            disposition: TxOpDisposition::Active,
            error: None,
            cancelled,
            completer,
            permit,
        });
    }

    pub(crate) fn pump_tx(&mut self) {
        self.sweep_cancelled_tx();

        if !self.is_online || self.tx.closed || self.tx.halted {
            return;
        }
        let slot_size = self.tx.pool.slot_size();
        self.tx.batch.clear();
        let mut dropped_any = false;

        for op in self.tx.ops.iter_mut() {
            if op.error.is_some() {
                break;
            }
            if op.unsubmitted_chunks == 0 {
                continue;
            }
            if op.queued_offset == 0 && op.in_flight_chunks == 0 {
                if let Some(policy) = self.policy.as_mut()
                    && policy.should_drop_tx(&op.data, self.rx.ready.is_empty())
                {
                    op.unsubmitted_chunks = 0;
                    op.data = Vec::new();
                    op.permit = None;
                    op.disposition = TxOpDisposition::DroppedStale;
                    self.tx.active_ops -= 1;
                    dropped_any = true;
                    continue;
                }
            }
            if self.tx.free_slots.is_empty() {
                break;
            }
            while op.unsubmitted_chunks > 0 {
                let Some(slot_id) = self.tx.free_slots.pop() else {
                    break;
                };
                if op.queued_offset == 0 && op.in_flight_chunks == 0 {
                    if let Some(policy) = self.policy.as_mut() {
                        policy.on_tx_committed(&op.data, self.is_online);
                    }
                }
                let end = (op.queued_offset + slot_size).min(op.total_len);
                let chunk = &op.data[op.queued_offset..end];
                op.queued_offset = end;
                op.unsubmitted_chunks -= 1;
                // SAFETY: `slot_id` was popped from `tx.free_slots` (not queued to DMA) and
                // `chunk` borrows `op.data` (separate heap allocation that does not alias the VMO
                // mapping).
                unsafe {
                    self.tx.pool.write_and_flush(slot_id, chunk);
                }
                let chunk_len = chunk.len();
                if op.unsubmitted_chunks == 0 {
                    op.data = Vec::new();
                }
                self.tx.slot_op[slot_id] = Some(op.id);
                self.tx.slot_epoch[slot_id] = self.online_epoch;
                op.in_flight_chunks += 1;
                self.tx.batch.push(self.tx.pool.take_request(slot_id, chunk_len, false));
            }
            if self.tx.free_slots.is_empty() {
                break;
            }
        }

        if dropped_any {
            self.drain_completed_tx_ops();
        }
        if self.tx.batch.is_empty() {
            return;
        }

        let batch_len = self.tx.batch.len();
        for (i, req) in self.tx.batch.iter_mut().enumerate() {
            req.defer_completion = Some(i + 1 < batch_len);
        }

        match self.tx.endpoint.queue_requests(&self.tx.batch) {
            Ok(()) => self.tx.batch.clear(),
            Err(err) => {
                let status = if err.is_closed() {
                    log_info!("QueueRequests on bulk IN failed due to connection shutdown: {err}");
                    zx::Status::PEER_CLOSED
                } else {
                    log_warn!("Failed to call Endpoint.QueueRequests on bulk IN: {err}");
                    zx::Status::IO
                };
                self.tx.closed = true;
                while let Some(req) = self.tx.batch.pop() {
                    let slot_id = request_slot_id(&req);
                    self.tx.pool.return_request(slot_id, req);
                    self.tx.free_slots.push(slot_id);
                    if let Some(op_id) = self.tx.slot_op[slot_id].take()
                        && let Some(op) = self.tx.op_mut(op_id)
                    {
                        op.in_flight_chunks -= 1;
                        op.unsubmitted_chunks = 0;
                        op.data = Vec::new();
                        if op.error.is_none() {
                            op.error = Some(status);
                        }
                    }
                }
                self.tx.abort_unsubmitted_ops(status);
                self.drain_completed_tx_ops();
            }
        }
    }

    pub(crate) fn on_tx_completions(&mut self, completions: Vec<fendpoint::Completion>) {
        let mut shutdown_status = None;
        for mut c in completions {
            let Some(slot_id) = completion_slot_id(&c) else {
                log_warn!("Ignoring TX completion without valid VMO slot id");
                continue;
            };
            let Some(op_id) = self.tx.slot_op[slot_id].take() else {
                log_warn!("Ignoring unexpected completion for non-in-flight TX slot {slot_id}");
                continue;
            };
            if let Some(req) = c.request.take() {
                self.tx.pool.return_request(slot_id, req);
            }
            let slot_epoch_matches = self.tx.slot_epoch[slot_id] == self.online_epoch;
            self.tx.free_slots.push(slot_id);

            let status_res = zx::Status::ok(c.status.unwrap_or(zx::sys::ZX_ERR_INTERNAL));
            if let Some(op) = self.tx.op_mut(op_id) {
                op.in_flight_chunks -= 1;
                if let Err(status) = status_res {
                    op.unsubmitted_chunks = 0;
                    op.data = Vec::new();
                    if op.error.is_none() {
                        op.error = Some(status);
                    }
                    if slot_epoch_matches && is_shutdown_status(status) {
                        shutdown_status.get_or_insert(status);
                    }
                }
            }
        }

        if let Some(status) = shutdown_status {
            self.tx.halted = true;
            self.tx.abort_unsubmitted_ops(status);
        }
        self.drain_completed_tx_ops();
        self.pump_tx();
    }

    pub(crate) fn drain_completed_tx_ops(&mut self) {
        while let Some(front) = self.tx.ops.front() {
            if front.unsubmitted_chunks != 0 || front.in_flight_chunks != 0 {
                break;
            }
            let mut op = self.tx.ops.pop_front().expect("checked front exists");
            match op.disposition {
                TxOpDisposition::Cancelled => continue,
                TxOpDisposition::DroppedStale => {
                    self.stats.ep2_dropped_stale_tx.fetch_add(1, Ordering::Relaxed);
                    op.complete(Ok(op.total_len));
                }
                TxOpDisposition::Active => {
                    self.tx.active_ops -= 1;
                    let res = match op.error {
                        None => {
                            self.stats
                                .ep2_total_bytes_written
                                .fetch_add(op.total_len as u64, Ordering::Relaxed);
                            self.stats.ep2_write_count.fetch_add(1, Ordering::Relaxed);
                            Ok(op.total_len)
                        }
                        Some(status) if is_shutdown_status(status) => {
                            log_info!("Bulk IN write failed due to connection shutdown: {status}");
                            error!(ESHUTDOWN)
                        }
                        Some(status) => {
                            log_warn!("Failed to queue data to USB endpoint: {status}");
                            self.stats.ep2_write_errors.fetch_add(1, Ordering::Relaxed);
                            error!(EINVAL)
                        }
                    };
                    op.complete(res);
                }
            }
        }
    }

    pub(crate) fn abort_all_pending(&mut self) {
        self.rx.fail_all_waiting_readers_shutdown();
        while let Some(mut op) = self.tx.ops.pop_front() {
            if op.disposition == TxOpDisposition::Active {
                self.tx.active_ops -= 1;
            }
            op.complete(error!(ESHUTDOWN));
        }
        debug_assert_eq!(self.tx.active_ops, 0);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::PendingResult;
    use crate::slot_pool::tests::TestEndpoint;
    use crate::slot_pool::{BULK_NON_SG_SLOT_SIZE, BULK_RX_SG_SLOT_SIZE, BULK_TX_SG_SLOT_SIZE};
    use starnix_core::vfs::VecOutputBuffer;

    fn clone_vmo_id_request(req: &frequest::Request) -> frequest::Request {
        let data = req.data.as_ref().map(|regions| {
            regions
                .iter()
                .map(|r| frequest::BufferRegion {
                    vmo_id: Some(r.vmo_id.expect("Expected vmo_id")),
                    offset: r.offset,
                    size: r.size,
                    ..Default::default()
                })
                .collect()
        });
        frequest::Request {
            information: Some(frequest::RequestInfo::Bulk(frequest::BulkRequestInfo {
                ..Default::default()
            })),
            data,
            defer_completion: req.defer_completion,
            ..Default::default()
        }
    }

    pub(crate) async fn setup_test_actor_with_policy(
        supports_scatter_gather: bool,
        policy: Option<AdbSessionPolicy>,
    ) -> (EndpointActor, TestEndpoint, TestEndpoint, Arc<FunctionFsStats>) {
        let (bulk_out_proxy, bulk_out_stream) =
            fidl::endpoints::create_proxy_and_stream::<fendpoint::EndpointMarker>();
        let (bulk_in_proxy, bulk_in_stream) =
            fidl::endpoints::create_proxy_and_stream::<fendpoint::EndpointMarker>();
        let mut bulk_out_ep = TestEndpoint::new(bulk_out_stream);
        bulk_out_ep.supports_scatter_gather = supports_scatter_gather;
        let mut bulk_in_ep = TestEndpoint::new(bulk_in_stream);
        bulk_in_ep.supports_scatter_gather = supports_scatter_gather;

        let (pools_res, ()) = futures::join!(
            futures::future::try_join(
                RxSlotPool::new(&bulk_out_proxy, None),
                TxSlotPool::new(&bulk_in_proxy, None),
            ),
            async {
                futures::join!(bulk_out_ep.handle_init(), bulk_in_ep.handle_init());
            }
        );
        let (rx_pool, tx_pool) = pools_res.expect("init pools");
        let stats = Arc::new(FunctionFsStats::default());
        let actor = EndpointActor::new(
            rx_pool,
            tx_pool,
            bulk_out_proxy,
            bulk_in_proxy,
            Arc::clone(&stats),
            VecDeque::new(),
            policy,
        );
        (actor, bulk_out_ep, bulk_in_ep, stats)
    }

    async fn setup_test_actor() -> (EndpointActor, TestEndpoint, TestEndpoint, Arc<FunctionFsStats>)
    {
        setup_test_actor_with_policy(true, None).await
    }

    pub(crate) fn make_pending_read(
        max_len: usize,
    ) -> (ReadRequest, Arc<PendingResult<Vec<u8>>>, Arc<AtomicBool>) {
        let pending = Arc::<PendingResult<Vec<u8>>>::default();
        let pending_clone = Arc::clone(&pending);
        let (req, cancelled) = ReadRequest::new(
            max_len,
            AsyncReadCompleter::new(move |res| {
                let outcome = res.and_then(|writer| {
                    let mut out = VecOutputBuffer::new(max_len);
                    let n = writer(&mut out)?;
                    let mut bytes: Vec<u8> = out.into();
                    bytes.truncate(n);
                    Ok(bytes)
                });
                let _ = pending_clone.try_deliver(outcome);
            }),
        );
        (req, pending, cancelled)
    }

    pub(crate) fn make_pending_write(
        data: &[u8],
    ) -> (WriteRequest, Arc<PendingResult<usize>>, Arc<AtomicBool>) {
        let pending = Arc::<PendingResult<usize>>::default();
        let pending_clone = Arc::clone(&pending);
        let (req, cancelled) = WriteRequest::new(
            data.to_vec(),
            AsyncWriteCompleter::new(move |res| {
                let _ = pending_clone.try_deliver(res);
            }),
            None,
        );
        (req, pending, cancelled)
    }

    pub(crate) fn make_completion(
        req: &frequest::Request,
        status: Result<(), zx::Status>,
        transfer_size: usize,
    ) -> fendpoint::Completion {
        fendpoint::Completion {
            request: Some(clone_vmo_id_request(req)),
            status: Some(match status {
                Ok(()) => zx::sys::ZX_OK,
                Err(s) => s.into_raw(),
            }),
            transfer_size: Some(transfer_size as u64),
            ..Default::default()
        }
    }

    #[fuchsia::test]
    async fn test_actor_batched_rx_refill_and_offline_gate() {
        let (mut actor, mut bulk_out_ep, _bulk_in_ep, _stats) = setup_test_actor().await;

        // Offline: maybe_refill_rx must not submit any requests.
        actor.maybe_refill_rx();
        assert_eq!(actor.rx.in_flight_mask, 0);
        assert_eq!(actor.rx.free_slots.len(), BULK_PIPELINE_DEPTH);

        // Going online submits all slots with defer_completion = false.
        actor.on_status_changed(true);
        let initial_batch = bulk_out_ep.next_queued_batch().await;
        assert_eq!(initial_batch.len(), BULK_PIPELINE_DEPTH);
        for req in &initial_batch {
            assert_eq!(req.defer_completion, Some(false));
        }

        // Complete and consume 3 RX slots while remaining slots stay in flight: must wait for 4
        // free slots.
        for req in &initial_batch[0..3] {
            let (read_req, reader, _shared) = make_pending_read(64);
            actor.on_read_request(read_req);
            bulk_out_ep.write_request_data(req, &[0x42; 8]);
            assert_eq!(
                actor.on_rx_completions(vec![make_completion(req, Ok(()), 8)]),
                RxCompletionOutcome::default()
            );
            assert_eq!(reader.take_or_cancel(Ok(())).expect("rx bytes"), vec![0x42; 8]);
            actor.maybe_refill_rx();
            assert_eq!(
                actor.rx.free_slots.len(),
                BULK_PIPELINE_DEPTH - actor.rx.in_flight_mask.count_ones() as usize
            );
        }
        assert_eq!(actor.rx.free_slots.len(), 3);

        // Complete and consume a 4th RX slot: triggers a single 4-slot batched QueueRequests.
        let (read_req4, reader4, _shared4) = make_pending_read(64);
        actor.on_read_request(read_req4);
        bulk_out_ep.write_request_data(&initial_batch[3], &[0x99; 4]);
        assert_eq!(
            actor.on_rx_completions(vec![make_completion(&initial_batch[3], Ok(()), 4)]),
            RxCompletionOutcome::default()
        );
        assert_eq!(reader4.take_or_cancel(Ok(())).expect("4th rx bytes"), vec![0x99; 4]);
        actor.maybe_refill_rx();
        assert!(actor.rx.free_slots.is_empty());

        let refill_batch = bulk_out_ep.next_queued_batch().await;
        assert_eq!(refill_batch.len(), 4);
    }

    #[fuchsia::test]
    async fn test_actor_rx_coalescing_short_packet_boundary_and_partial_remainder() {
        let (mut actor, mut bulk_out_ep, _bulk_in_ep, _stats) =
            setup_test_actor_with_policy(false, None).await;
        assert_eq!(actor.rx.pool.slot_size(), BULK_NON_SG_SLOT_SIZE);

        actor.on_status_changed(true);
        let rx_slots = bulk_out_ep.next_queued_batch().await;

        // 1. Complete two full 4 KiB slots, one 1000-byte short packet, and a trailing 24-byte
        // header in a single OnCompletion batch. A waiting 16 KiB reader must coalesce the 9192
        // bytes of the first transfer and stop at the short packet without merging the 24-byte
        // header behind it.
        let (read_req1, reader1, _) = make_pending_read(16384);
        actor.on_read_request(read_req1);

        bulk_out_ep.write_request_data(&rx_slots[0], &[0x11; BULK_NON_SG_SLOT_SIZE]);
        bulk_out_ep.write_request_data(&rx_slots[1], &[0x22; BULK_NON_SG_SLOT_SIZE]);
        bulk_out_ep.write_request_data(&rx_slots[2], &[0x33; 1000]);
        bulk_out_ep.write_request_data(&rx_slots[3], &[0x44; 24]);

        assert_eq!(
            actor.on_rx_completions(vec![
                make_completion(&rx_slots[0], Ok(()), BULK_NON_SG_SLOT_SIZE),
                make_completion(&rx_slots[1], Ok(()), BULK_NON_SG_SLOT_SIZE),
                make_completion(&rx_slots[2], Ok(()), 1000),
                make_completion(&rx_slots[3], Ok(()), 24),
            ]),
            RxCompletionOutcome::default()
        );

        let coalesced = reader1.take_or_cancel(Ok(())).expect("coalesced transfer");
        assert_eq!(coalesced.len(), 2 * BULK_NON_SG_SLOT_SIZE + 1000);
        assert_eq!(&coalesced[..BULK_NON_SG_SLOT_SIZE], &[0x11; BULK_NON_SG_SLOT_SIZE]);
        assert_eq!(
            &coalesced[BULK_NON_SG_SLOT_SIZE..2 * BULK_NON_SG_SLOT_SIZE],
            &[0x22; BULK_NON_SG_SLOT_SIZE]
        );
        assert_eq!(&coalesced[2 * BULK_NON_SG_SLOT_SIZE..], &[0x33; 1000]);
        assert_eq!(actor.rx.free_slots.len(), 3);
        assert_eq!(actor.rx.ready.len(), 1);

        // Next reader gets the 24-byte header that remained queued in `rx.ready`.
        let (read_req2, reader2, _) = make_pending_read(16384);
        actor.on_read_request(read_req2);
        assert_eq!(reader2.take_or_cancel(Ok(())).expect("header"), vec![0x44; 24]);
        assert_eq!(actor.rx.free_slots.len(), 4);

        // 2. A 24-byte short packet followed by a 4 KiB full slot in the same batch must NOT
        // coalesce across the 24-byte short packet. Additionally, partial reads across the 4 KiB
        // slot retain the unconsumed slice in `rx.ready` until exhausted.
        bulk_out_ep.write_request_data(&rx_slots[4], &[0x55; 24]);
        let payload: Vec<u8> = (0..BULK_NON_SG_SLOT_SIZE).map(|i| (i % 251) as u8).collect();
        bulk_out_ep.write_request_data(&rx_slots[5], &payload);

        let (read_hdr, hdr_res, _) = make_pending_read(16384);
        actor.on_read_request(read_hdr);
        assert_eq!(
            actor.on_rx_completions(vec![
                make_completion(&rx_slots[4], Ok(()), 24),
                make_completion(&rx_slots[5], Ok(()), BULK_NON_SG_SLOT_SIZE),
            ]),
            RxCompletionOutcome::default()
        );
        assert_eq!(hdr_res.take_or_cancel(Ok(())).expect("24B packet"), vec![0x55; 24]);

        let (part1_req, part1_res, _) = make_pending_read(100);
        actor.on_read_request(part1_req);
        assert_eq!(part1_res.take_or_cancel(Ok(())).expect("part 1"), &payload[..100]);
        assert_eq!(actor.rx.ready.len(), 1);

        let (part2_req, part2_res, _) = make_pending_read(4096);
        actor.on_read_request(part2_req);
        assert_eq!(part2_res.take_or_cancel(Ok(())).expect("part 2"), &payload[100..]);
        assert!(actor.rx.ready.is_empty());
    }

    #[fuchsia::test]
    async fn test_actor_read_and_write_cancellation() {
        let (mut actor, mut bulk_out_ep, mut bulk_in_ep, stats) = setup_test_actor().await;

        // Queue a write while offline, then cancel it before going online: must not transmit.
        let (w_cancelled, cancelled_write_res, cancel_flag) = make_pending_write(b"cancel-me");
        actor.push_write(w_cancelled);
        cancel_flag.store(true, Ordering::Release);

        let (w_kept, kept_write_res, _) = make_pending_write(b"keep-me");
        actor.push_write(w_kept);

        // Queue two reads and cancel the first before an RX packet arrives: the second reader
        // receives the packet intact.
        let (r1, r1_res, r1_cancel) = make_pending_read(64);
        let (r2, r2_res, _r2_cancel) = make_pending_read(64);
        actor.on_read_request(r1);
        actor.on_read_request(r2);
        r1_cancel.store(true, Ordering::Release);

        actor.on_status_changed(true);
        let rx_slots = bulk_out_ep.next_queued_batch().await;
        let tx_batch = bulk_in_ep.next_queued_batch().await;
        assert_eq!(tx_batch.len(), 1);
        assert_eq!(bulk_in_ep.read_request_data(&tx_batch[0]), b"keep-me");
        actor.on_tx_completions(vec![make_completion(&tx_batch[0], Ok(()), 7)]);
        assert_eq!(kept_write_res.take_or_cancel(Ok(())), Ok(7));
        assert!(cancelled_write_res.is_waiting());
        assert_eq!(stats.ep2_write_count.load(Ordering::Relaxed), 1);
        assert_eq!(actor.tx.active_ops, 0);

        bulk_out_ep.write_request_data(&rx_slots[0], b"hello");
        assert_eq!(
            actor.on_rx_completions(vec![make_completion(&rx_slots[0], Ok(()), 5)]),
            RxCompletionOutcome::default()
        );
        assert!(r1_res.is_waiting());
        assert_eq!(r2_res.take_or_cancel(Ok(())), Ok(b"hello".to_vec()));
    }

    #[fuchsia::test]
    async fn test_actor_coalesced_tx_defer_completion_and_multi_batch_large_write() {
        let (mut actor, mut bulk_out_ep, mut bulk_in_ep, stats) = setup_test_actor().await;

        let completed_order = Arc::new(std::sync::Mutex::new(Vec::new()));
        let make_write = |id: usize, payload: &[u8]| {
            let pending = Arc::<PendingResult<usize>>::default();
            let pending_clone = Arc::clone(&pending);
            let order_clone = Arc::clone(&completed_order);
            let req = WriteRequest::new_unshared(
                payload.to_vec(),
                AsyncWriteCompleter::new(move |res| {
                    order_clone.lock().unwrap().push(id);
                    let _ = pending_clone.try_deliver(res);
                }),
            );
            (req, pending)
        };

        // Queue 3 small writes while offline -> buffered until online, then coalesced.
        let (r1, w1) = make_write(1, &[1, 2, 3]);
        let (r2, w2) = make_write(2, &[4, 5, 6, 7]);
        let (r3, w3) = make_write(3, &[8, 9]);
        actor.push_write(r1);
        actor.push_write(r2);
        actor.push_write(r3);
        actor.pump_tx();
        assert_eq!(actor.tx.free_slots.len(), BULK_PIPELINE_DEPTH);

        actor.on_status_changed(true);
        let _ = bulk_out_ep.next_queued_batch().await;
        let batch = bulk_in_ep.next_queued_batch().await;
        assert_eq!(batch.len(), 3);
        assert_eq!(batch[0].defer_completion, Some(true));
        assert_eq!(batch[1].defer_completion, Some(true));
        assert_eq!(batch[2].defer_completion, Some(false));
        assert_eq!(bulk_in_ep.read_request_data(&batch[0]), vec![1, 2, 3]);
        assert_eq!(bulk_in_ep.read_request_data(&batch[1]), vec![4, 5, 6, 7]);
        assert_eq!(bulk_in_ep.read_request_data(&batch[2]), vec![8, 9]);

        // Out-of-order chunk completions retire operations in strict FIFO order.
        actor.on_tx_completions(vec![
            make_completion(&batch[2], Ok(()), 2),
            make_completion(&batch[1], Ok(()), 4),
        ]);
        assert!(completed_order.lock().unwrap().is_empty());
        assert!(w1.is_waiting());

        actor.on_tx_completions(vec![make_completion(&batch[0], Ok(()), 3)]);
        assert_eq!(*completed_order.lock().unwrap(), vec![1, 2, 3]);
        assert_eq!(w1.take_or_cancel(Ok(())), Ok(3));
        assert_eq!(w2.take_or_cancel(Ok(())), Ok(4));
        assert_eq!(w3.take_or_cancel(Ok(())), Ok(2));
        assert_eq!(stats.ep2_write_count.load(Ordering::Relaxed), 3);

        assert_eq!(actor.rx.pool.slot_size(), BULK_RX_SG_SLOT_SIZE);
        assert_eq!(actor.tx.pool.slot_size(), BULK_TX_SG_SLOT_SIZE);

        // Submit a multi-batch write (> BULK_PIPELINE_DEPTH slots): the last slot in each batch
        // sets defer_completion = false.
        let large_len = (BULK_PIPELINE_DEPTH + 3) * BULK_TX_SG_SLOT_SIZE;
        let large_payload: Vec<u8> = (0..large_len).map(|i| (i % 253) as u8).collect();
        let (r_large, w_large) = make_write(4, &large_payload);
        actor.push_write(r_large);
        actor.pump_tx();

        let batch1 = bulk_in_ep.next_queued_batch().await;
        assert_eq!(batch1.len(), BULK_PIPELINE_DEPTH);
        for req in &batch1[..BULK_PIPELINE_DEPTH - 1] {
            assert_eq!(req.defer_completion, Some(true));
        }
        assert_eq!(batch1[BULK_PIPELINE_DEPTH - 1].defer_completion, Some(false));
        assert!(w_large.is_waiting());

        let c1: Vec<_> =
            batch1.iter().map(|r| make_completion(r, Ok(()), BULK_TX_SG_SLOT_SIZE)).collect();
        actor.on_tx_completions(c1);
        assert!(w_large.is_waiting());

        let batch2 = bulk_in_ep.next_queued_batch().await;
        assert_eq!(batch2.len(), 3);
        assert_eq!(batch2[0].defer_completion, Some(true));
        assert_eq!(batch2[1].defer_completion, Some(true));
        assert_eq!(batch2[2].defer_completion, Some(false));

        let c2: Vec<_> =
            batch2.iter().map(|r| make_completion(r, Ok(()), BULK_TX_SG_SLOT_SIZE)).collect();
        actor.on_tx_completions(c2);
        assert_eq!(w_large.take_or_cancel(Ok(())), Ok(large_len));
    }

    #[fuchsia::test]
    async fn test_actor_online_epoch_ignores_stale_disconnect_cancels() {
        let (mut actor, mut bulk_out_ep, _bulk_in_ep, _stats) = setup_test_actor().await;

        actor.on_status_changed(true);
        let epoch1_slots = bulk_out_ep.next_queued_batch().await;
        assert_eq!(epoch1_slots.len(), BULK_PIPELINE_DEPTH);

        // Unplug and replug before epoch 1's cancelled requests arrive.
        actor.on_status_changed(false);
        actor.on_status_changed(true);

        let (read_req, reader, _shared) = make_pending_read(64);
        actor.on_read_request(read_req);

        let stale_cancels: Vec<_> = epoch1_slots[0..4]
            .iter()
            .map(|r| make_completion(r, Err(zx::Status::IO_NOT_PRESENT), 0))
            .collect();
        assert_eq!(actor.on_rx_completions(stale_cancels), RxCompletionOutcome::default());
        assert!(!actor.rx.halted);
        assert!(reader.is_waiting());

        actor.maybe_refill_rx();
        let refill = bulk_out_ep.next_queued_batch().await;
        assert_eq!(refill.len(), 4);

        // An IO_NOT_PRESENT completion from the current epoch halts RX and fails waiting readers.
        assert_eq!(
            actor.on_rx_completions(vec![make_completion(
                &refill[0],
                Err(zx::Status::IO_NOT_PRESENT),
                0
            )]),
            RxCompletionOutcome::default()
        );
        assert!(actor.rx.halted);
        assert_eq!(reader.take_or_cancel(Ok(())).unwrap_err(), errno!(ESHUTDOWN));
    }

    fn make_unwritable_endpoint_proxy() -> (fendpoint::EndpointProxy, zx::Channel) {
        let (client, server) = zx::Channel::create();
        let ro_client =
            client.replace_handle(zx::Rights::READ | zx::Rights::WAIT).expect("strip WRITE right");
        let proxy = fendpoint::EndpointProxy::new(fidl::AsyncChannel::from_channel(ro_client));
        (proxy, server)
    }

    #[fuchsia::test]
    async fn test_actor_submit_rx_slots_queue_requests_failure_rolls_back_and_halts() {
        let (mut actor, _bulk_out_ep, _bulk_in_ep, _stats) = setup_test_actor().await;
        let (r1, r1_res, _) = make_pending_read(64);
        actor.on_read_request(r1);

        // Replace bulk OUT with a non-writable channel so one-way QueueRequests returns an error.
        let (bad_proxy, _server) = make_unwritable_endpoint_proxy();
        actor.rx.endpoint = bad_proxy;
        actor.on_status_changed(true);

        assert!(actor.rx.halted);
        assert_eq!(actor.rx.in_flight_mask, 0);
        assert_eq!(actor.rx.free_slots.len(), BULK_PIPELINE_DEPTH);
        assert_eq!(r1_res.take_or_cancel(Ok(())), error!(ESHUTDOWN));

        // Subsequent reads while halted fail immediately with ESHUTDOWN.
        let (r2, r2_res, _) = make_pending_read(64);
        actor.on_read_request(r2);
        assert_eq!(r2_res.take_or_cancel(Ok(())), error!(ESHUTDOWN));
    }

    #[fuchsia::test]
    async fn test_actor_pump_tx_queue_requests_failure_rolls_back_and_preserves_in_flight() {
        let (mut actor, mut bulk_out_ep, mut bulk_in_ep, stats) = setup_test_actor().await;
        actor.on_status_changed(true);
        let _ = bulk_out_ep.next_queued_batch().await;

        // Submit op1 cleanly while bulk IN is still connected.
        let (w1, w1_res, _) = make_pending_write(b"in-flight");
        actor.push_write(w1);
        actor.pump_tx();
        let batch1 = bulk_in_ep.next_queued_batch().await;
        assert_eq!(batch1.len(), 1);
        assert_eq!(actor.tx.free_slots.len(), BULK_PIPELINE_DEPTH - 1);

        // Force a non-closed QueueRequests failure while queuing op2 (in the failed batch) and
        // op3 (unsubmitted behind op2).
        let (bad_proxy, _server) = make_unwritable_endpoint_proxy();
        actor.tx.endpoint = bad_proxy;
        let op2_payload = vec![0xabu8; BULK_PIPELINE_DEPTH * BULK_TX_SG_SLOT_SIZE];
        let (w2, w2_res, _) = make_pending_write(&op2_payload);
        let (w3, w3_res, _) = make_pending_write(b"behind-op2");
        actor.push_write(w2);
        actor.push_write(w3);
        actor.pump_tx();

        assert!(actor.tx.closed);
        // All slots allocated to the failed batch were rolled back, leaving only op1's slot.
        assert_eq!(actor.tx.free_slots.len(), BULK_PIPELINE_DEPTH - 1);
        assert!(w1_res.is_waiting());
        assert!(w2_res.is_waiting());
        assert!(w3_res.is_waiting());

        // Completing op1 succeeds (its error was not overwritten) and drains both op2 and op3
        // with the same non-closed error (EINVAL) in FIFO order.
        actor.on_tx_completions(vec![make_completion(&batch1[0], Ok(()), 9)]);
        assert_eq!(w1_res.take_or_cancel(Ok(())), Ok(9));
        assert_eq!(w2_res.take_or_cancel(Ok(())), error!(EINVAL));
        assert_eq!(w3_res.take_or_cancel(Ok(())), error!(EINVAL));
        assert_eq!(stats.ep2_write_errors.load(Ordering::Relaxed), 2);
        assert_eq!(actor.tx.free_slots.len(), BULK_PIPELINE_DEPTH);
        assert!(!actor.has_pending_tx());

        // Subsequent writes after tx.closed fail immediately with ESHUTDOWN.
        let (w4, w4_res, _) = make_pending_write(b"after-close");
        actor.push_write(w4);
        assert_eq!(w4_res.take_or_cancel(Ok(())), error!(ESHUTDOWN));
    }

    #[fuchsia::test]
    async fn test_actor_on_status_changed_offline_cancels_multi_batch_tx_and_waiting_readers() {
        let (mut actor, mut bulk_out_ep, mut bulk_in_ep, _stats) = setup_test_actor().await;
        actor.on_status_changed(true);
        let rx_slots = bulk_out_ep.next_queued_batch().await;

        // Buffer one undelivered RX slot and submit a multi-batch TX op plus a second queued op.
        bulk_out_ep.write_request_data(&rx_slots[0], b"stale-rx");
        assert_eq!(
            actor.on_rx_completions(vec![make_completion(&rx_slots[0], Ok(()), 8)]),
            RxCompletionOutcome::default()
        );
        assert_eq!(actor.ready_rx_len(), 1);

        let large_len = (BULK_PIPELINE_DEPTH + 2) * BULK_TX_SG_SLOT_SIZE;
        let (w1, w1_res, _) = make_pending_write(&vec![0x11u8; large_len]);
        let (w2, w2_res, _) = make_pending_write(b"queued-behind");
        actor.push_write(w1);
        actor.push_write(w2);
        actor.pump_tx();
        let tx_batch1 = bulk_in_ep.next_queued_batch().await;
        assert_eq!(tx_batch1.len(), BULK_PIPELINE_DEPTH);

        // Queue a waiting reader alongside the multi-batch TX ops and verify offline fails it
        // immediately while aborting unsubmitted TX chunks.
        let (r_drain, r_drain_res, _) = make_pending_read(64);
        actor.on_read_request(r_drain);
        assert_eq!(r_drain_res.take_or_cancel(Ok(())), Ok(b"stale-rx".to_vec()));
        let (r_wait, r_wait_res, _) = make_pending_read(64);
        actor.on_read_request(r_wait);
        assert!(r_wait_res.is_waiting());

        actor.on_status_changed(false);
        assert_eq!(r_wait_res.take_or_cancel(Ok(())), error!(ESHUTDOWN));

        // Completing the in-flight chunks of w1 retires both w1 and w2 with ESHUTDOWN without
        // submitting w1's remaining 2 chunks or w2.
        let completions: Vec<_> =
            tx_batch1.iter().map(|r| make_completion(r, Ok(()), BULK_TX_SG_SLOT_SIZE)).collect();
        actor.on_tx_completions(completions);
        assert_eq!(w1_res.take_or_cancel(Ok(())), error!(ESHUTDOWN));
        assert_eq!(w2_res.take_or_cancel(Ok(())), error!(ESHUTDOWN));
        assert!(!actor.has_pending_tx());
        assert_eq!(actor.tx.free_slots.len(), BULK_PIPELINE_DEPTH);

        // Going offline with unread RX slots recycles them into free_slots.
        actor.on_status_changed(true);
        let stale: Vec<_> = rx_slots[1..4]
            .iter()
            .map(|r| make_completion(r, Err(zx::Status::IO_NOT_PRESENT), 0))
            .collect();
        assert_eq!(actor.on_rx_completions(stale), RxCompletionOutcome::default());
        actor.maybe_refill_rx();
        let rx_slots2 = bulk_out_ep.next_queued_batch().await;
        bulk_out_ep.write_request_data(&rx_slots2[0], b"unread");
        assert_eq!(
            actor.on_rx_completions(vec![make_completion(&rx_slots2[0], Ok(()), 6)]),
            RxCompletionOutcome::default()
        );
        assert_eq!(actor.ready_rx_len(), 1);
        let free_before_offline = actor.rx.free_slots.len();
        actor.on_status_changed(false);
        assert_eq!(actor.ready_rx_len(), 0);
        assert_eq!(actor.rx.free_slots.len(), free_before_offline + 1);
    }

    #[fuchsia::test]
    async fn test_actor_rx_overflow_io_refused_and_stale_epoch_filtering() {
        let (mut actor, mut bulk_out_ep, _bulk_in_ep, stats) =
            setup_test_actor_with_policy(false, None).await;
        actor.on_status_changed(true);
        let rx_slots = bulk_out_ep.next_queued_batch().await;
        let slot_size = actor.rx.pool.slot_size();

        let (r1, r1_res, _) = make_pending_read(64);
        let (r2, r2_res, _) = make_pending_read(64);
        actor.on_read_request(r1);
        actor.on_read_request(r2);

        // 1. Oversized transfer_size logs, increments overflow counter, and drops without waking
        // readers.
        assert_eq!(
            actor.on_rx_completions(vec![make_completion(&rx_slots[0], Ok(()), slot_size + 1)]),
            RxCompletionOutcome::default()
        );
        assert_eq!(stats.ep1_buffer_overflow_errors.load(Ordering::Relaxed), 1);
        assert_eq!(actor.rx.free_slots.len(), 1);
        assert_eq!(actor.ready_rx_len(), 0);
        assert!(r1_res.is_waiting());

        // 2. IO_REFUSED recycles the slot without halting RX or failing waiting readers.
        assert_eq!(
            actor.on_rx_completions(vec![make_completion(
                &rx_slots[1],
                Err(zx::Status::IO_REFUSED),
                0
            )]),
            RxCompletionOutcome::default()
        );
        assert!(!actor.rx.halted);
        assert_eq!(stats.ep1_read_errors.load(Ordering::Relaxed), 0);
        assert_eq!(actor.rx.free_slots.len(), 2);
        assert!(r1_res.is_waiting());

        // 3. Unmatched / non-in-flight completion is ignored without affecting readers.
        assert_eq!(
            actor.on_rx_completions(vec![make_completion(&rx_slots[1], Err(zx::Status::IO), 0)]),
            RxCompletionOutcome::default()
        );
        assert_eq!(stats.ep1_read_errors.load(Ordering::Relaxed), 0);
        assert!(r1_res.is_waiting());

        // 4. Non-shutdown error in current epoch fails exactly one waiting reader with EINVAL.
        assert_eq!(
            actor.on_rx_completions(vec![make_completion(&rx_slots[2], Err(zx::Status::IO), 0)]),
            RxCompletionOutcome::default()
        );
        assert_eq!(stats.ep1_read_errors.load(Ordering::Relaxed), 1);
        assert!(!actor.rx.halted);
        assert_eq!(r1_res.take_or_cancel(Ok(())), error!(EINVAL));
        assert!(r2_res.is_waiting());

        // 5. Across an offline-online bounce, stale-epoch Ok AND Err completions are recycled
        // without injecting prior-session bytes or failing live readers.
        actor.on_status_changed(false);
        assert_eq!(r2_res.take_or_cancel(Ok(())), error!(ESHUTDOWN));
        actor.on_status_changed(true);
        let (r3, r3_res, _) = make_pending_read(64);
        actor.on_read_request(r3);
        bulk_out_ep.write_request_data(&rx_slots[3], b"stale-data");
        assert_eq!(
            actor.on_rx_completions(vec![
                make_completion(&rx_slots[3], Ok(()), 10),
                make_completion(&rx_slots[4], Err(zx::Status::IO), 0),
                make_completion(&rx_slots[5], Err(zx::Status::CANCELED), 0),
            ]),
            RxCompletionOutcome::default()
        );
        assert!(!actor.rx.halted);
        assert_eq!(actor.ready_rx_len(), 0);
        assert!(r3_res.is_waiting());

        // 6. Current-epoch CANCELED halts RX and fails all waiting readers with ESHUTDOWN.
        actor.maybe_refill_rx();
        let refill = bulk_out_ep.next_queued_batch().await;
        assert_eq!(
            actor.on_rx_completions(vec![make_completion(
                &refill[0],
                Err(zx::Status::CANCELED),
                0
            )]),
            RxCompletionOutcome::default()
        );
        assert!(actor.rx.halted);
        assert_eq!(r3_res.take_or_cancel(Ok(())), error!(ESHUTDOWN));
    }

    #[fuchsia::test]
    async fn test_actor_rx_reset_session_recycles_remaining_batch_completions() {
        use crate::adb_policy::EVENT_HOST_RECONNECTED_CNXN_RX_BUSY;
        use crate::adb_policy::tests::make_adb_cnxn_header;

        let (mut actor, mut bulk_out_ep, mut bulk_in_ep, _stats) =
            setup_test_actor_with_policy(true, Some(AdbSessionPolicy::new())).await;
        actor.on_status_changed(true);
        let rx_slots = bulk_out_ep.next_queued_batch().await;

        let cnxn = make_adb_cnxn_header(0x01000001, 0);
        bulk_out_ep.write_request_data(&rx_slots[0], &cnxn);
        let (r0, r0_res, _) = make_pending_read(64);
        actor.on_read_request(r0);
        assert_eq!(
            actor.on_rx_completions(vec![make_completion(&rx_slots[0], Ok(()), cnxn.len())]),
            RxCompletionOutcome::default()
        );
        assert_eq!(r0_res.take_or_cancel(Ok(())).expect("cnxn"), cnxn);

        let (w0, w0_res, _) = make_pending_write(&cnxn);
        actor.push_write(w0);
        actor.pump_tx();
        let tx_batch = bulk_in_ep.next_queued_batch().await;
        actor.on_tx_completions(vec![make_completion(&tx_batch[0], Ok(()), cnxn.len())]);
        assert_eq!(w0_res.take_or_cancel(Ok(())), Ok(cnxn.len()));

        // Queue one undelivered packet so the next CNXN triggers ResetSession, followed by two
        // more completions in the same batch that must still be recycled cleanly.
        bulk_out_ep.write_request_data(&rx_slots[1], b"busy");
        bulk_out_ep.write_request_data(&rx_slots[2], &cnxn);
        bulk_out_ep.write_request_data(&rx_slots[3], b"trailing-1");
        bulk_out_ep.write_request_data(&rx_slots[4], b"trailing-2");
        let outcome = actor.on_rx_completions(vec![
            make_completion(&rx_slots[1], Ok(()), 4),
            make_completion(&rx_slots[2], Ok(()), cnxn.len()),
            make_completion(&rx_slots[3], Ok(()), 10),
            make_completion(&rx_slots[4], Err(zx::Status::IO), 0),
        ]);
        assert_eq!(
            outcome,
            RxCompletionOutcome {
                reset_session: true,
                events: vec![EVENT_HOST_RECONNECTED_CNXN_RX_BUSY],
            }
        );
        // Slots 0 (already consumed), 2, 3, and 4 were recycled; slot 1 sits in ready_rx;
        // slots 5..8 remain in flight.
        assert_eq!(actor.rx.free_slots.len(), 4);
        assert_eq!(actor.rx.in_flight_mask.count_ones() as usize, BULK_PIPELINE_DEPTH - 5);
    }

    #[fuchsia::test]
    async fn test_actor_tx_chunk_error_pauses_subsequent_ops_and_shutdown_halts() {
        let (mut actor, mut bulk_out_ep, mut bulk_in_ep, stats) = setup_test_actor().await;
        actor.on_status_changed(true);
        let _ = bulk_out_ep.next_queued_batch().await;

        // op1 spans 2 full TX slots + 1 more chunk; queue op2 behind it.
        let op1_len = (BULK_PIPELINE_DEPTH + 1) * BULK_TX_SG_SLOT_SIZE;
        let (w1, w1_res, _) = make_pending_write(&vec![0x22u8; op1_len]);
        let (w2, w2_res, _) = make_pending_write(b"after-error");
        actor.push_write(w1);
        actor.push_write(w2);
        actor.pump_tx();
        let batch1 = bulk_in_ep.next_queued_batch().await;
        assert_eq!(batch1.len(), BULK_PIPELINE_DEPTH);

        // Fail chunk 0 of op1 with IO while chunks 1..BULK_PIPELINE_DEPTH remain in flight:
        // op2 must NOT be submitted until op1 fully drains.
        actor.on_tx_completions(vec![make_completion(&batch1[0], Err(zx::Status::IO), 0)]);
        assert_eq!(actor.tx.free_slots.len(), 1);
        assert!(w1_res.is_waiting());
        assert!(w2_res.is_waiting());

        // Completing the remaining chunks of op1 retires op1 with EINVAL and submits op2.
        let rest: Vec<_> =
            batch1[1..].iter().map(|r| make_completion(r, Ok(()), BULK_TX_SG_SLOT_SIZE)).collect();
        actor.on_tx_completions(rest);
        assert_eq!(w1_res.take_or_cancel(Ok(())), error!(EINVAL));
        assert_eq!(stats.ep2_write_errors.load(Ordering::Relaxed), 1);

        let batch2 = bulk_in_ep.next_queued_batch().await;
        assert_eq!(batch2.len(), 1);
        assert_eq!(bulk_in_ep.read_request_data(&batch2[0]), b"after-error");
        actor.on_tx_completions(vec![make_completion(&batch2[0], Ok(()), 11)]);
        assert_eq!(w2_res.take_or_cancel(Ok(())), Ok(11));

        // A current-epoch IO_NOT_PRESENT completion halts TX, aborts queued ops, and rejects new
        // writes without submitting to bulk IN.
        let (w3, w3_res, _) = make_pending_write(&vec![0x33u8; op1_len]);
        let (w4, w4_res, _) = make_pending_write(b"queued-behind-shutdown");
        actor.push_write(w3);
        actor.push_write(w4);
        actor.pump_tx();
        let batch3 = bulk_in_ep.next_queued_batch().await;
        assert_eq!(batch3.len(), BULK_PIPELINE_DEPTH);

        actor.on_tx_completions(vec![make_completion(
            &batch3[0],
            Err(zx::Status::IO_NOT_PRESENT),
            0,
        )]);
        assert!(actor.tx.halted);
        assert!(actor.is_tx_stopped());

        let (w5, w5_res, _) = make_pending_write(b"rejected-while-halted");
        actor.push_write(w5);
        assert_eq!(w5_res.take_or_cancel(Ok(())), error!(ESHUTDOWN));

        let rest3: Vec<_> =
            batch3[1..].iter().map(|r| make_completion(r, Ok(()), BULK_TX_SG_SLOT_SIZE)).collect();
        actor.on_tx_completions(rest3);
        assert_eq!(w3_res.take_or_cancel(Ok(())), error!(ESHUTDOWN));
        assert_eq!(w4_res.take_or_cancel(Ok(())), error!(ESHUTDOWN));

        // Bounce offline -> online: a stale-epoch IO_NOT_PRESENT must NOT halt the new epoch.
        actor.on_status_changed(false);
        actor.on_status_changed(true);
        assert!(!actor.tx.halted);
        let (w6, w6_res, _) = make_pending_write(b"epoch-old");
        actor.push_write(w6);
        actor.pump_tx();
        let batch_old = bulk_in_ep.next_queued_batch().await;
        actor.on_status_changed(false);
        actor.on_status_changed(true);
        let (w7, w7_res, _) = make_pending_write(b"epoch-new");
        actor.push_write(w7);
        actor.pump_tx();
        let batch_new = bulk_in_ep.next_queued_batch().await;
        assert_eq!(batch_new.len(), 1);

        actor.on_tx_completions(vec![make_completion(
            &batch_old[0],
            Err(zx::Status::IO_NOT_PRESENT),
            0,
        )]);
        assert!(!actor.tx.halted);
        assert_eq!(w6_res.take_or_cancel(Ok(())), error!(ESHUTDOWN));
        assert!(w7_res.is_waiting());

        actor.on_tx_completions(vec![make_completion(&batch_new[0], Ok(()), 9)]);
        assert_eq!(w7_res.take_or_cancel(Ok(())), Ok(9));
    }

    #[fuchsia::test]
    async fn test_actor_zero_byte_write_completes_immediately_without_submitting() {
        let (mut actor, mut bulk_out_ep, _bulk_in_ep, stats) = setup_test_actor().await;

        let (w_off, w_off_res, _) = make_pending_write(&[]);
        actor.push_write(w_off);
        assert_eq!(w_off_res.take_or_cancel(Ok(())), Ok(0));
        assert!(!actor.has_pending_tx());

        actor.on_status_changed(true);
        let _ = bulk_out_ep.next_queued_batch().await;
        let (w_on, w_on_res, _) = make_pending_write(&[]);
        actor.push_write(w_on);
        actor.pump_tx();
        assert_eq!(w_on_res.take_or_cancel(Ok(())), Ok(0));
        assert!(!actor.has_pending_tx());
        assert_eq!(actor.tx.free_slots.len(), BULK_PIPELINE_DEPTH);
        assert_eq!(stats.ep2_write_count.load(Ordering::Relaxed), 0);
    }

    #[fuchsia::test]
    fn test_tx_write_budget_limits_ops_and_bytes_and_releases_on_drop() {
        let budget = Arc::new(TxWriteBudget::new());

        // 1. Operation count cap.
        let mut permits = Vec::new();
        for _ in 0..MAX_PENDING_TX_OPS {
            permits.push(budget.try_acquire(16).expect("within op limit"));
        }
        assert_eq!(budget.try_acquire(16).err(), Some(AcquirePermitError::Full));
        permits.pop();
        let extra = budget.try_acquire(16).expect("slot freed after drop");
        drop(extra);
        permits.clear();

        // 2. Oversized single write is admitted when idle, then blocks concurrent writes.
        let huge = budget.try_acquire(MAX_PENDING_TX_BYTES + 1024).expect("idle oversized write");
        assert_eq!(budget.try_acquire(1).err(), Some(AcquirePermitError::Full));
        drop(huge);

        // 3. Byte cap and shrinking update_bytes.
        let mut p1 = budget.try_acquire(MAX_PENDING_TX_BYTES - 100).expect("p1");
        assert_eq!(budget.try_acquire(101).err(), Some(AcquirePermitError::Full));
        p1.update_bytes(100);
        let p2 = budget.try_acquire(200).expect("admitted after shrink");
        drop(p1);
        drop(p2);

        // 4. Closing wakes registered waiters and rejects subsequent acquires with Closed.
        let waiter = Waiter::new();
        let p_hold = budget.try_acquire(MAX_PENDING_TX_BYTES).expect("fill budget");
        assert_eq!(
            budget.try_acquire_or_register_waiter(1, &waiter).err(),
            Some(AcquirePermitError::Full)
        );
        budget.close();
        assert_eq!(budget.try_acquire(1).err(), Some(AcquirePermitError::Closed));
        drop(p_hold);
    }
}
