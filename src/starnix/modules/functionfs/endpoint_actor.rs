// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::adb_policy::{AdbSessionPolicy, EndpointActivity, RxPolicyAction};
use crate::slot_pool::{
    BULK_PIPELINE_DEPTH, RxSlotPool, TxSlotPool, completion_slot_id, is_shutdown_status,
};
use crate::{ADB_INTERACTION_TIMEOUT, FunctionFsState, FunctionFsStats, teardown_session_state};
use fidl_fuchsia_hardware_adb as fadb;
use fidl_fuchsia_hardware_usb_endpoint as fendpoint;
use fidl_fuchsia_hardware_usb_request as frequest;
use fuchsia_async as fasync;
use futures::future::{Either, Fuse};
use futures::{FutureExt, StreamExt, pin_mut};
use starnix_core::power::{mark_all_proxy_messages_handled, mark_proxy_message_handled};
use starnix_core::task::{WaitQueue, Waiter};
use starnix_core::vfs::{AsyncReadCompleter, AsyncWriteCompleter};
use starnix_logging::{log_info, log_warn};
use starnix_sync::{FunctionFsStateLock, FunctionFsTxBudgetLock, LockDepMutex};
use starnix_uapi::errors::Errno;
use starnix_uapi::vfs::FdEvents;
use starnix_uapi::{
    errno, error, usb_functionfs_event, usb_functionfs_event_type_FUNCTIONFS_DISABLE,
    usb_functionfs_event_type_FUNCTIONFS_ENABLE,
};
use std::collections::VecDeque;
use std::pin::Pin;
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
    inner: LockDepMutex<TxWriteBudgetInner, FunctionFsTxBudgetLock>,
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

    #[cfg(test)]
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HaltState {
    Running,
    /// Passive disconnect or reset (`ZX_ERR_IO_NOT_PRESENT`) observed while online: stop queuing
    /// new transfers and defer `ESHUTDOWN` until `OnStatusChanged(0)` or channel closure arrives.
    DeferredDisconnect,
    /// Non-disconnect shutdown (`ZX_ERR_BAD_STATE`, `ZX_ERR_CANCELED`, `ZX_ERR_PEER_CLOSED`):
    /// stop queuing new transfers and fail pending and subsequent requests immediately with
    /// `ESHUTDOWN` so userspace can recover through `StopAdb`.
    ImmediateShutdown,
}

struct RxPipeline {
    pool: RxSlotPool,
    endpoint: fendpoint::EndpointProxy,
    closed: bool,
    halt: HaltState,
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
            closed: false,
            halt: HaltState::Running,
            slot_epoch: [0; BULK_PIPELINE_DEPTH],
            in_flight_mask: 0,
            free_slots: (0..BULK_PIPELINE_DEPTH).rev().collect(),
            ready: VecDeque::new(),
            waiting_readers,
            batch: Vec::with_capacity(BULK_PIPELINE_DEPTH),
        }
    }

    fn is_halted(&self) -> bool {
        self.halt != HaltState::Running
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
        if self.closed || self.is_halted() || !is_online || self.free_slots.is_empty() {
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
                self.closed = true;
                self.halt = HaltState::ImmediateShutdown;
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
    halt: HaltState,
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
            halt: HaltState::Running,
            slot_epoch: [0; BULK_PIPELINE_DEPTH],
            free_slots: (0..BULK_PIPELINE_DEPTH).rev().collect(),
            slot_op: [None; BULK_PIPELINE_DEPTH],
            next_op_id: 1,
            active_ops: 0,
            ops: VecDeque::new(),
            batch: Vec::with_capacity(BULK_PIPELINE_DEPTH),
        }
    }

    fn is_halted(&self) -> bool {
        self.halt != HaltState::Running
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
        self.tx.closed || self.tx.is_halted()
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
            let is_cancellable_unsubmitted = op.queued_offset == 0 && op.unsubmitted_chunks > 0;
            let is_cancellable_parked_shutdown =
                op.unsubmitted_chunks == 0 && op.error.is_some_and(is_shutdown_status);
            if op.disposition == TxOpDisposition::Active
                && op.in_flight_chunks == 0
                && op.cancelled.load(Ordering::Acquire)
                && (is_cancellable_unsubmitted || is_cancellable_parked_shutdown)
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
        if self.rx.closed || self.rx.halt == HaltState::ImmediateShutdown {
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
            self.rx.halt = HaltState::Running;
            self.tx.halt = HaltState::Running;
        }
        if let Some(policy) = self.policy.as_mut() {
            policy.on_status_changed(was_online, new_online);
        }
        self.is_online = new_online;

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
                    } else if status == zx::Status::IO_NOT_PRESENT {
                        log_info!("Receive failed due to connection shutdown: {status}");
                        if self.rx.halt == HaltState::Running {
                            self.rx.halt = HaltState::DeferredDisconnect;
                        }
                        // While still online after a passive disconnect (`ZX_ERR_IO_NOT_PRESENT`),
                        // keep waiting readers parked until `OnStatusChanged(0)` or channel closure
                        // delivers `ESHUTDOWN`. During a cable unplug, the controller cancels
                        // in-flight endpoints directly before `SetConfigured(false)` reaches the
                        // function driver; failing readers early can cause userspace to tear down
                        // FunctionFS while the function driver still treats the link as online.
                        if !self.is_online
                            || self.rx.closed
                            || self.rx.halt == HaltState::ImmediateShutdown
                        {
                            self.rx.fail_all_waiting_readers_shutdown();
                        }
                    } else if is_shutdown_status(status) {
                        log_info!("Receive failed due to connection shutdown: {status}");
                        self.rx.halt = HaltState::ImmediateShutdown;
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
        if self.tx.closed || self.tx.halt == HaltState::ImmediateShutdown {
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

        if !self.is_online || self.tx.closed || self.tx.is_halted() {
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
                        let replace = match shutdown_status {
                            None => true,
                            Some(zx::Status::IO_NOT_PRESENT) => {
                                status != zx::Status::IO_NOT_PRESENT
                            }
                            Some(_) => false,
                        };
                        if replace {
                            shutdown_status = Some(status);
                        }
                    }
                }
            }
        }

        if let Some(status) = shutdown_status {
            if status == zx::Status::IO_NOT_PRESENT {
                if self.tx.halt == HaltState::Running {
                    self.tx.halt = HaltState::DeferredDisconnect;
                }
            } else {
                self.tx.halt = HaltState::ImmediateShutdown;
            }
            self.tx.abort_unsubmitted_ops(status);
        }
        self.drain_completed_tx_ops();
        self.pump_tx();
    }

    pub(crate) fn drain_completed_tx_ops(&mut self) {
        let defer_shutdown =
            self.is_online && self.tx.halt == HaltState::DeferredDisconnect && !self.tx.closed;
        while let Some(front) = self.tx.ops.front() {
            if front.unsubmitted_chunks != 0 || front.in_flight_chunks != 0 {
                break;
            }
            // While still online after a passive disconnect (`ZX_ERR_IO_NOT_PRESENT`), defer
            // delivering `ESHUTDOWN` until `OnStatusChanged(0)` or channel closure arrives so
            // userspace does not tear down FunctionFS before `SetConfigured(false)` runs on the
            // function driver.
            if defer_shutdown
                && front.disposition == TxOpDisposition::Active
                && front.error == Some(zx::Status::IO_NOT_PRESENT)
            {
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

impl Drop for EndpointActor {
    fn drop(&mut self) {
        self.abort_all_pending();
    }
}

/// RAII wrapper around a Starnix wake-events `zx::Counter` that zeroes any remaining unhandled
/// message count on drop.
///
/// Bind `WakeCounter` values before the FIDL proxies that feed them so Rust's reverse drop order
/// closes the proxies (and any derived streams) before zeroing the counters.
pub(crate) struct WakeCounter(zx::Counter);

impl WakeCounter {
    pub(crate) fn new(counter: zx::Counter) -> Self {
        Self(counter)
    }

    pub(crate) fn as_counter(&self) -> &zx::Counter {
        &self.0
    }

    pub(crate) fn mark_pending(&self) {
        self.0.add(1).expect("Failed to increment wake counter");
    }

    pub(crate) fn mark_handled(&self) {
        mark_proxy_message_handled(&self.0);
    }
}

impl Drop for WakeCounter {
    fn drop(&mut self) {
        mark_all_proxy_messages_handled(&self.0);
    }
}

pub(crate) fn drain_closed_receivers(receivers: &ActorReceivers) {
    receivers.read_rx.close();
    receivers.write_rx.close();
    receivers.cancel_wake_rx.close();
    receivers.closed_rx.close();
    receivers.tx_budget.close();
    while let Ok(reader) = receivers.read_rx.try_recv() {
        let _ = reader.fail(errno!(ESHUTDOWN));
    }
    while let Ok(req) = receivers.write_rx.try_recv() {
        let _ = req.complete(error!(ESHUTDOWN));
    }
}

struct EarlyReadersGuard(VecDeque<ReadRequest>);

impl Drop for EarlyReadersGuard {
    fn drop(&mut self) {
        for reader in self.0.drain(..) {
            let _ = reader.fail(errno!(ESHUTDOWN));
        }
    }
}

/// RAII guard ensuring `run_endpoint_actor` drains closed channels, zeroes wake counters (via
/// `WakeCounter` drops), and tears down `FunctionFsState` (when `teardown_session` is true) on
/// both normal return and mid-await future cancellation.
///
/// Declare this guard before rebinding the FIDL proxies so Rust's reverse drop order closes the
/// proxies (and any derived event streams or `EndpointActor` clones) before zeroing wake counters.
struct ActorTeardownGuard<'a> {
    adb_counter: Option<WakeCounter>,
    out_counter: Option<WakeCounter>,
    receivers: &'a ActorReceivers,
    state: Arc<LockDepMutex<FunctionFsState, FunctionFsStateLock>>,
    session_id: u64,
    teardown_session: bool,
}

impl Drop for ActorTeardownGuard<'_> {
    fn drop(&mut self) {
        drain_closed_receivers(self.receivers);
        if self.teardown_session {
            teardown_session_state(&self.state, self.session_id);
        }
    }
}

/// Transitions `actor` into farewell TX drain mode, returning `true` if no online bulk IN
/// transfers remain and the event loop can exit immediately.
fn begin_farewell_drain(
    actor: &mut EndpointActor,
    receivers: &ActorReceivers,
    idle_timer: &mut Pin<Box<Fuse<fasync::Timer>>>,
    draining: &mut bool,
    teardown_session: &mut bool,
) -> bool {
    *teardown_session = false;
    receivers.read_rx.close();
    receivers.write_rx.close();
    receivers.cancel_wake_rx.close();
    receivers.tx_budget.close();
    while let Ok(req) = receivers.write_rx.try_recv() {
        actor.push_write(req);
    }
    while let Ok(reader) = receivers.read_rx.try_recv() {
        let _ = reader.fail(errno!(ESHUTDOWN));
    }
    actor.fail_all_waiting_readers_shutdown();
    actor.pump_tx();
    *draining = true;
    if !actor.is_online() || !actor.has_pending_tx() || actor.is_tx_stopped() {
        return true;
    }
    idle_timer
        .set(fasync::Timer::new(fasync::MonotonicInstant::after(ADB_INTERACTION_TIMEOUT)).fuse());
    false
}

/// Keeps the container awake while bulk IN transfers are actively pending on an online endpoint
/// without proxying bulk IN completions through a separate wake channel.
fn sync_tx_wake(
    holding_tx_wake: &mut bool,
    actor: &EndpointActor,
    out_counter: Option<&WakeCounter>,
) {
    let need_tx_wake = actor.is_online() && actor.has_pending_tx() && !actor.is_tx_stopped();
    if need_tx_wake == *holding_tx_wake {
        return;
    }
    *holding_tx_wake = need_tx_wake;
    if let Some(counter) = out_counter {
        if need_tx_wake {
            counter.mark_pending();
        } else {
            counter.mark_handled();
        }
    }
}

/// Runs the single-owner event loop multiplexing FunctionFS read/write/cancel channels, USB bulk
/// OUT/IN completion streams, `UsbAdbImpl.OnStatusChanged` events, and wake-lease / farewell drain
/// timers.
///
/// `next_session_fut` must be a readiness signal that does not consume the successor session
/// payload, so the caller can dequeue the successor session after this function returns.
pub(crate) async fn run_endpoint_actor<F>(
    adb_proxy: fadb::UsbAdbImpl_Proxy,
    adb_counter: Option<WakeCounter>,
    bulk_out_proxy: fendpoint::EndpointProxy,
    out_counter: Option<WakeCounter>,
    bulk_in_proxy: fendpoint::EndpointProxy,
    receivers: &ActorReceivers,
    next_session_fut: &mut F,
    state: Arc<LockDepMutex<FunctionFsState, FunctionFsStateLock>>,
    stats: Arc<FunctionFsStats>,
    session_id: u64,
    policy: Option<AdbSessionPolicy>,
) where
    F: futures::future::FusedFuture<Output = ()> + Unpin,
{
    let mut teardown = ActorTeardownGuard {
        adb_counter,
        out_counter,
        receivers,
        state,
        session_id,
        teardown_session: true,
    };
    // Rebind proxies after `teardown` so they (and any derived event streams or `EndpointActor`
    // clones) are always dropped before `ActorTeardownGuard` zeroes the wake counters.
    let (adb_proxy, bulk_out_proxy, bulk_in_proxy) = (adb_proxy, bulk_out_proxy, bulk_in_proxy);

    if receivers.closed_rx.is_closed()
        || receivers.read_rx.is_closed()
        || receivers.write_rx.is_closed()
    {
        teardown.teardown_session = false;
        return;
    }

    let mut early_readers = EarlyReadersGuard(VecDeque::new());
    let init_res = {
        let init_fut = futures::future::try_join(
            RxSlotPool::new(&bulk_out_proxy, teardown.out_counter.as_ref().map(|c| c.as_counter())),
            TxSlotPool::new(&bulk_in_proxy, None),
        )
        .fuse();
        pin_mut!(init_fut);
        loop {
            let read_fut = receivers.read_rx.recv().fuse();
            let closed_fut = receivers.closed_rx.recv().fuse();
            pin_mut!(read_fut, closed_fut);
            futures::select_biased! {
                _ = &mut *next_session_fut => break None,
                res = init_fut => break Some(res),
                msg = read_fut => match msg {
                    Ok(reader) => {
                        if !reader.is_cancelled() {
                            early_readers.0.push_back(reader);
                        }
                    }
                    Err(_) => break None,
                },
                _ = closed_fut => break None,
            }
        }
    };

    let (rx_pool, tx_pool) = match init_res {
        Some(Ok(pools)) => pools,
        Some(Err(status)) => {
            log_warn!("Failed to initialize USB endpoint slot pools: {status}");
            return;
        }
        None => {
            teardown.teardown_session = false;
            return;
        }
    };

    let mut actor = EndpointActor::new(
        rx_pool,
        tx_pool,
        bulk_out_proxy.clone(),
        bulk_in_proxy.clone(),
        Arc::clone(&stats),
        std::mem::take(&mut early_readers.0),
        policy,
    );

    while let Ok(req) = receivers.write_rx.try_recv() {
        actor.push_write(req);
    }
    actor.sweep_cancelled();

    let mut adb_events = adb_proxy.take_event_stream();
    let mut bulk_out_events = bulk_out_proxy.take_event_stream();
    let mut bulk_in_events = bulk_in_proxy.take_event_stream();

    let mut idle_timer: Pin<Box<Fuse<fasync::Timer>>> = Box::pin(Fuse::terminated());
    let mut holding_wake_lease = false;
    let mut holding_tx_wake = false;
    let mut last_activity: Option<fasync::MonotonicInstant> = None;
    let mut draining = false;
    let mut cancel_wake_closed = false;

    loop {
        sync_tx_wake(&mut holding_tx_wake, &actor, teardown.out_counter.as_ref());
        let read_fut = if draining { Fuse::terminated() } else { receivers.read_rx.recv().fuse() };
        let write_fut =
            if draining { Fuse::terminated() } else { receivers.write_rx.recv().fuse() };
        let cancel_wake_fut = if draining || cancel_wake_closed {
            Fuse::terminated()
        } else {
            receivers.cancel_wake_rx.recv().fuse()
        };
        // While draining farewell TX writes, disable successor-session preemption so a fast
        // daemon respawn cannot cut off an in-flight farewell packet. Drain exits immediately on
        // wire TX completion, OFFLINE, or endpoint error, and is bounded by
        // `ADB_INTERACTION_TIMEOUT` if the host stops polling bulk IN.
        let mut next_session_guard = if draining {
            Either::Left(Fuse::<futures::future::Pending<()>>::terminated())
        } else {
            Either::Right(&mut *next_session_fut)
        };
        pin_mut!(read_fut, write_fut, cancel_wake_fut);

        futures::select_biased! {
            adb_ev = adb_events.next() => {
                match adb_ev {
                    Some(Ok(fadb::UsbAdbImpl_Event::OnStatusChanged { status })) => {
                        let new_online = status.contains(fadb::StatusFlags::ONLINE);
                        if draining {
                            if let Some(counter) = teardown.adb_counter.as_ref() {
                                counter.mark_handled();
                            }
                            if !new_online {
                                break;
                            }
                            continue;
                        }
                        let stale_session = {
                            let mut state_locked = teardown.state.lock();
                            if state_locked.session_id != session_id {
                                true
                            } else {
                                state_locked.is_online = new_online;
                                state_locked.event_queue.push_back(usb_functionfs_event {
                                    type_: if new_online {
                                        usb_functionfs_event_type_FUNCTIONFS_ENABLE
                                    } else {
                                        usb_functionfs_event_type_FUNCTIONFS_DISABLE
                                    } as u8,
                                    ..Default::default()
                                });
                                state_locked
                                    .record_event(if new_online { "ENABLE" } else { "DISABLE" });
                                state_locked.waiters.notify_fd_events(FdEvents::POLLIN);
                                state_locked.waiters.notify_all();
                                false
                            }
                        };
                        if let Some(counter) = teardown.adb_counter.as_ref() {
                            counter.mark_handled();
                        }
                        if stale_session {
                            teardown.teardown_session = false;
                            if !new_online
                                || begin_farewell_drain(
                                    &mut actor,
                                    receivers,
                                    &mut idle_timer,
                                    &mut draining,
                                    &mut teardown.teardown_session,
                                )
                            {
                                break;
                            }
                            continue;
                        }
                        if !new_online && actor.is_online() {
                            while let Ok(reader) = receivers.read_rx.try_recv() {
                                actor.on_read_request(reader);
                            }
                            while let Ok(req) = receivers.write_rx.try_recv() {
                                actor.push_write(req);
                            }
                        }
                        actor.on_status_changed(new_online);
                    }
                    Some(Err(err)) => {
                        if !err.is_closed() {
                            log_warn!("Failed to receive on UsbAdbImpl event stream: {err}");
                        }
                        break;
                    }
                    None => {
                        break;
                    }
                }
            }
            in_ev = bulk_in_events.next() => {
                if !draining {
                    while let Ok(req) = receivers.write_rx.try_recv() {
                        actor.push_write(req);
                    }
                }
                match in_ev {
                    Some(Ok(fendpoint::EndpointEvent::OnCompletion { completion })) => {
                        let drain_abort = draining
                            && completion.iter().any(|c| {
                                zx::Status::ok(c.status.unwrap_or(zx::sys::ZX_ERR_INTERNAL))
                                    .is_err()
                            });
                        if !draining && holding_wake_lease {
                            last_activity = Some(fasync::MonotonicInstant::now());
                        }
                        actor.on_tx_completions(completion);
                        if draining
                            && (drain_abort || !actor.has_pending_tx() || actor.is_tx_stopped())
                        {
                            break;
                        }
                    }
                    Some(Err(err)) => {
                        if !err.is_closed() {
                            log_warn!("Failed to receive on bulk IN endpoint: {err}");
                            stats.ep2_write_errors.fetch_add(1, Ordering::Relaxed);
                        }
                        break;
                    }
                    None => {
                        break;
                    }
                }
            }
            _ = next_session_guard => {
                if begin_farewell_drain(
                    &mut actor,
                    receivers,
                    &mut idle_timer,
                    &mut draining,
                    &mut teardown.teardown_session,
                ) {
                    break;
                }
            }
            read_msg = read_fut => {
                match read_msg {
                    Ok(reader) => {
                        actor.on_read_request(reader);
                        while let Ok(more) = receivers.read_rx.try_recv() {
                            actor.on_read_request(more);
                        }
                        actor.maybe_refill_rx();
                    }
                    Err(_) => {
                        if begin_farewell_drain(
                            &mut actor,
                            receivers,
                            &mut idle_timer,
                            &mut draining,
                            &mut teardown.teardown_session,
                        ) {
                            break;
                        }
                    }
                }
            }
            write_msg = write_fut => {
                match write_msg {
                    Ok(req) => {
                        actor.push_write(req);
                        while let Ok(more) = receivers.write_rx.try_recv() {
                            actor.push_write(more);
                        }
                        if holding_wake_lease {
                            last_activity = Some(fasync::MonotonicInstant::now());
                        }
                        actor.pump_tx();
                    }
                    Err(_) => {
                        if begin_farewell_drain(
                            &mut actor,
                            receivers,
                            &mut idle_timer,
                            &mut draining,
                            &mut teardown.teardown_session,
                        ) {
                            break;
                        }
                    }
                }
            }
            cancel_msg = cancel_wake_fut => {
                match cancel_msg {
                    Ok(()) => {
                        while let Ok(reader) = receivers.read_rx.try_recv() {
                            actor.on_read_request(reader);
                        }
                        while let Ok(req) = receivers.write_rx.try_recv() {
                            actor.push_write(req);
                        }
                        actor.sweep_cancelled();
                        actor.maybe_refill_rx();
                        actor.pump_tx();
                    }
                    Err(_) => {
                        cancel_wake_closed = true;
                    }
                }
            }
            out_ev = bulk_out_events.next() => {
                if !draining {
                    while let Ok(reader) = receivers.read_rx.try_recv() {
                        actor.on_read_request(reader);
                    }
                }
                match out_ev {
                    Some(Ok(fendpoint::EndpointEvent::OnCompletion { completion })) => {
                        if draining {
                            if let Some(counter) = teardown.out_counter.as_ref() {
                                counter.mark_handled();
                            }
                            for mut comp in completion {
                                actor.complete_rx_slot_during_drain(&mut comp);
                            }
                            continue;
                        }
                        let all_shutdown = completion.is_empty()
                            || completion.iter().all(|c| {
                                match zx::Status::ok(
                                    c.status.unwrap_or(zx::sys::ZX_ERR_INTERNAL),
                                ) {
                                    Ok(()) => false,
                                    Err(status) => is_shutdown_status(status),
                                }
                            });
                        let outcome = actor.on_rx_completions(completion);
                        if !outcome.events.is_empty() {
                            let mut state_locked = teardown.state.lock();
                            if state_locked.session_id == session_id {
                                for event in outcome.events {
                                    state_locked.record_event(event);
                                }
                            }
                        }
                        if all_shutdown {
                            if let Some(counter) = teardown.out_counter.as_ref() {
                                counter.mark_handled();
                            }
                        } else {
                            let now = fasync::MonotonicInstant::now();
                            last_activity = Some(now);
                            if holding_wake_lease {
                                if let Some(counter) = teardown.out_counter.as_ref() {
                                    counter.mark_handled();
                                }
                            } else {
                                holding_wake_lease = true;
                                idle_timer
                                    .set(fasync::Timer::new(now + ADB_INTERACTION_TIMEOUT).fuse());
                            }
                        }
                        if outcome.reset_session {
                            break;
                        }
                        actor.maybe_refill_rx();
                    }
                    Some(Err(err)) => {
                        if !err.is_closed() {
                            log_warn!("Failed to receive on bulk OUT endpoint: {err}");
                            stats.ep1_read_errors.fetch_add(1, Ordering::Relaxed);
                        }
                        break;
                    }
                    None => {
                        break;
                    }
                }
            }
            _ = idle_timer => {
                if draining {
                    break;
                }
                if holding_wake_lease {
                    let now = fasync::MonotonicInstant::now();
                    if let Some(last) = last_activity
                        && now < last + ADB_INTERACTION_TIMEOUT
                    {
                        idle_timer.set(fasync::Timer::new(last + ADB_INTERACTION_TIMEOUT).fuse());
                    } else {
                        holding_wake_lease = false;
                        last_activity = None;
                        if let Some(counter) = teardown.out_counter.as_ref() {
                            counter.mark_handled();
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::PendingResult;
    use crate::slot_pool::tests::TestEndpoint;
    use crate::slot_pool::{BULK_NON_SG_SLOT_SIZE, BULK_RX_SG_SLOT_SIZE, BULK_TX_SG_SLOT_SIZE};
    use starnix_core::vfs::VecOutputBuffer;

    pub(crate) fn clone_vmo_id_request(req: &frequest::Request) -> frequest::Request {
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
        assert!(!actor.rx.is_halted());
        assert!(reader.is_waiting());

        actor.maybe_refill_rx();
        let refill = bulk_out_ep.next_queued_batch().await;
        assert_eq!(refill.len(), 4);

        // An IO_NOT_PRESENT completion from the current epoch halts RX while keeping waiting
        // readers parked until OnStatusChanged(0) delivers ESHUTDOWN.
        assert_eq!(
            actor.on_rx_completions(vec![make_completion(
                &refill[0],
                Err(zx::Status::IO_NOT_PRESENT),
                0
            )]),
            RxCompletionOutcome::default()
        );
        assert_eq!(actor.rx.halt, HaltState::DeferredDisconnect);
        assert!(!actor.rx.closed);
        assert!(reader.is_waiting());

        // Subsequent reads while online and halted also stay parked rather than failing early,
        // and a duplicate ONLINE status does not clear halted onto the dead endpoint.
        let (read_req2, reader2, _shared2) = make_pending_read(64);
        actor.on_read_request(read_req2);
        assert!(reader2.is_waiting());
        actor.on_status_changed(true);
        assert_eq!(actor.rx.halt, HaltState::DeferredDisconnect);
        assert!(reader.is_waiting());
        assert!(reader2.is_waiting());

        // Offline transition fails all parked readers with ESHUTDOWN and clears halted.
        actor.on_status_changed(false);
        assert!(!actor.rx.is_halted());
        assert_eq!(reader.take_or_cancel(Ok(())).unwrap_err(), errno!(ESHUTDOWN));
        assert_eq!(reader2.take_or_cancel(Ok(())).unwrap_err(), errno!(ESHUTDOWN));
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

        assert!(actor.rx.closed);
        assert_eq!(actor.rx.halt, HaltState::ImmediateShutdown);
        assert_eq!(actor.rx.in_flight_mask, 0);
        assert_eq!(actor.rx.free_slots.len(), BULK_PIPELINE_DEPTH);
        assert_eq!(r1_res.take_or_cancel(Ok(())), error!(ESHUTDOWN));

        // Subsequent reads while closed fail immediately with ESHUTDOWN.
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
        assert!(!actor.rx.is_halted());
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
        assert!(!actor.rx.is_halted());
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
        assert!(!actor.rx.is_halted());
        assert_eq!(actor.ready_rx_len(), 0);
        assert!(r3_res.is_waiting());

        // 6. Current-epoch CANCELED immediately halts RX and fails waiting and subsequent readers
        // with ESHUTDOWN without waiting for OnStatusChanged(0).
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
        assert_eq!(actor.rx.halt, HaltState::ImmediateShutdown);
        assert_eq!(r3_res.take_or_cancel(Ok(())), error!(ESHUTDOWN));
        let (r4, r4_res, _) = make_pending_read(64);
        actor.on_read_request(r4);
        assert_eq!(r4_res.take_or_cancel(Ok(())), error!(ESHUTDOWN));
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

        // A current-epoch IO_NOT_PRESENT completion halts TX, aborts queued ops, and parks
        // shutdown ESHUTDOWN completions (including new writes) until OnStatusChanged(0).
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
        assert_eq!(actor.tx.halt, HaltState::DeferredDisconnect);
        assert!(actor.is_tx_stopped());

        let (w5, w5_res, _) = make_pending_write(b"parked-while-halted");
        actor.push_write(w5);
        actor.pump_tx();
        assert!(w5_res.is_waiting());

        let rest3: Vec<_> =
            batch3[1..].iter().map(|r| make_completion(r, Ok(()), BULK_TX_SG_SLOT_SIZE)).collect();
        actor.on_tx_completions(rest3);
        assert!(w3_res.is_waiting());
        assert!(w4_res.is_waiting());
        assert!(w5_res.is_waiting());
        assert_eq!(actor.tx.free_slots.len(), BULK_PIPELINE_DEPTH);

        // Duplicate ONLINE status while halted does not clear halted or drain parked ops.
        actor.on_status_changed(true);
        assert_eq!(actor.tx.halt, HaltState::DeferredDisconnect);
        assert!(w3_res.is_waiting());
        assert!(w4_res.is_waiting());
        assert!(w5_res.is_waiting());

        // Offline transition clears halted and fails all parked writes with ESHUTDOWN.
        actor.on_status_changed(false);
        assert!(!actor.tx.is_halted());
        assert_eq!(w3_res.take_or_cancel(Ok(())), error!(ESHUTDOWN));
        assert_eq!(w4_res.take_or_cancel(Ok(())), error!(ESHUTDOWN));
        assert_eq!(w5_res.take_or_cancel(Ok(())), error!(ESHUTDOWN));
        assert!(!actor.has_pending_tx());

        // Reconnect online: a stale-epoch IO_NOT_PRESENT must NOT halt the new epoch or stall
        // behind parked shutdown gating.
        actor.on_status_changed(true);
        assert!(!actor.tx.is_halted());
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
        assert!(!actor.tx.is_halted());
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

    #[fuchsia::test]
    fn test_tx_write_budget_lock_level_orders_below_functionfs_state_lock() {
        use starnix_sync::{LockLevel, WaitQueueImplLock};

        const _: () = assert!(FunctionFsStateLock::LOCK_ID < FunctionFsTxBudgetLock::LOCK_ID);
        const _: () = assert!(FunctionFsTxBudgetLock::LOCK_ID < WaitQueueImplLock::LOCK_ID);

        let state =
            LockDepMutex::<FunctionFsState, FunctionFsStateLock>::new(FunctionFsState::default());
        let budget = Arc::new(TxWriteBudget::new());

        let _state_guard = state.lock();
        let mut permit = budget.try_acquire(MAX_PENDING_TX_BYTES).expect("acquire under state");
        let waiter = Waiter::new();
        assert_eq!(
            budget.try_acquire_or_register_waiter(1, &waiter).err(),
            Some(AcquirePermitError::Full)
        );
        permit.update_bytes(32);
        drop(permit);
        budget.close();
        assert_eq!(budget.try_acquire(1).err(), Some(AcquirePermitError::Closed));
    }

    #[fuchsia::test]
    fn test_run_endpoint_actor_wake_lease_coalesces_and_rearms_lazily() {
        use fidl::endpoints::RequestStream;

        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(1_000_000_000));

        let (adb_proxy, adb_stream) =
            fidl::endpoints::create_proxy_and_stream::<fadb::UsbAdbImpl_Marker>();
        let (bulk_out_proxy, bulk_out_stream) =
            fidl::endpoints::create_proxy_and_stream::<fendpoint::EndpointMarker>();
        let (bulk_in_proxy, bulk_in_stream) =
            fidl::endpoints::create_proxy_and_stream::<fendpoint::EndpointMarker>();
        let mut bulk_out_ep = TestEndpoint::new(bulk_out_stream);
        let mut bulk_in_ep = TestEndpoint::new(bulk_in_stream);

        let out_counter = zx::Counter::create();
        out_counter.add(2).expect("seed init replies");

        let (handle, receivers) = ActorHandle::new_pair();
        let state = Arc::new(LockDepMutex::new(FunctionFsState {
            session_id: 1,
            has_input_output_endpoints: true,
            ..Default::default()
        }));
        let stats = Arc::new(FunctionFsStats::default());
        let mut next_session: Fuse<futures::future::Pending<()>> = Fuse::terminated();

        let mut actor_fut = Box::pin(
            run_endpoint_actor(
                adb_proxy,
                None,
                bulk_out_proxy,
                Some(WakeCounter::new(
                    out_counter.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("dup counter"),
                )),
                bulk_in_proxy,
                &receivers,
                &mut next_session,
                Arc::clone(&state),
                Arc::clone(&stats),
                1,
                None,
            )
            .fuse(),
        );

        {
            let mut init_driver = Box::pin(
                async {
                    futures::join!(bulk_out_ep.handle_init(), bulk_in_ep.handle_init());
                }
                .fuse(),
            );
            let mut combined = Box::pin(async {
                futures::select! {
                    _ = actor_fut => panic!("actor exited during init"),
                    _ = init_driver => {}
                }
            });
            assert!(exec.run_until_stalled(&mut combined).is_ready());
        }
        assert!(exec.run_until_stalled(&mut actor_fut).is_pending());
        assert_eq!(out_counter.read().expect("read counter"), 0);

        adb_stream
            .control_handle()
            .send_on_status_changed(fadb::StatusFlags::ONLINE)
            .expect("send ONLINE");
        assert!(exec.run_until_stalled(&mut actor_fut).is_pending());
        let rx_slots = {
            let mut batch_fut = Box::pin(bulk_out_ep.next_queued_batch());
            match exec.run_until_stalled(&mut batch_fut) {
                std::task::Poll::Ready(b) => b,
                std::task::Poll::Pending => panic!("expected initial RX batch"),
            }
        };

        // 1. Shutdown-only RX completion decrements out_counter immediately without holding lease.
        out_counter.add(1).expect("add counter");
        bulk_out_ep.complete(clone_vmo_id_request(&rx_slots[0]), Err(zx::Status::CANCELED), 0);
        assert!(exec.run_until_stalled(&mut actor_fut).is_pending());
        assert_eq!(out_counter.read().expect("read counter"), 0);

        // Bounce offline -> online and drain 3 more stale slots so a fresh epoch refill is queued.
        adb_stream
            .control_handle()
            .send_on_status_changed(fadb::StatusFlags::empty())
            .expect("send offline");
        adb_stream
            .control_handle()
            .send_on_status_changed(fadb::StatusFlags::ONLINE)
            .expect("send online");
        assert!(exec.run_until_stalled(&mut actor_fut).is_pending());
        for req in &rx_slots[1..4] {
            out_counter.add(1).expect("stale cancel counter");
            bulk_out_ep.complete(clone_vmo_id_request(req), Err(zx::Status::CANCELED), 0);
        }
        assert!(exec.run_until_stalled(&mut actor_fut).is_pending());
        assert_eq!(out_counter.read().expect("stale cancels decremented"), 0);
        let epoch3_slots =
            match exec.run_until_stalled(&mut Box::pin(bulk_out_ep.next_queued_batch())) {
                std::task::Poll::Ready(b) => b,
                std::task::Poll::Pending => panic!("expected fresh epoch RX refill batch"),
            };

        // 2. First active RX completion holds +1 wake lease on out_counter.
        out_counter.add(1).expect("rx1 counter");
        bulk_out_ep.write_request_data(&epoch3_slots[0], &[0x11; 4]);
        bulk_out_ep.complete(clone_vmo_id_request(&epoch3_slots[0]), Ok(()), 4);
        assert!(exec.run_until_stalled(&mut actor_fut).is_pending());
        assert_eq!(out_counter.read().expect("wake lease held"), 1);

        // 3. Second RX completion 1s later coalesces onto the same +1 lease and updates last_activity.
        exec.set_fake_time(exec.now() + zx::Duration::from_seconds(1));
        out_counter.add(1).expect("rx2 counter");
        bulk_out_ep.write_request_data(&epoch3_slots[1], &[0x22; 4]);
        bulk_out_ep.complete(clone_vmo_id_request(&epoch3_slots[1]), Ok(()), 4);
        assert!(exec.run_until_stalled(&mut actor_fut).is_pending());
        assert_eq!(out_counter.read().expect("coalesced wake lease"), 1);

        // 4. At t + 2s (when initial timer fires), lazy re-arm sees activity at t + 1s and keeps lease.
        exec.set_fake_time(exec.now() + zx::Duration::from_seconds(1));
        assert!(exec.wake_expired_timers());
        assert!(exec.run_until_stalled(&mut actor_fut).is_pending());
        assert_eq!(out_counter.read().expect("lazily extended wake lease"), 1);

        // 5. At t + 3s (2s after second RX), wake lease is released back to 0.
        exec.set_fake_time(exec.now() + zx::Duration::from_seconds(1));
        assert!(exec.wake_expired_timers());
        assert!(exec.run_until_stalled(&mut actor_fut).is_pending());
        assert_eq!(out_counter.read().expect("wake lease released"), 0);

        handle.close();
        assert!(exec.run_until_stalled(&mut actor_fut).is_ready());
    }

    #[fuchsia::test]
    fn test_run_endpoint_actor_farewell_tx_drain_and_next_session_preempt() {
        use fidl::endpoints::RequestStream;

        // Part A: Farewell TX write queued right before ActorHandle::close() drains to completion
        // and exits immediately without waiting on any timer.
        {
            let mut exec = fasync::TestExecutor::new_with_fake_time();
            exec.set_fake_time(fasync::MonotonicInstant::from_nanos(1_000_000_000));
            let mut test_fut = Box::pin(async {
                let (adb_proxy, adb_stream) =
                    fidl::endpoints::create_proxy_and_stream::<fadb::UsbAdbImpl_Marker>();
                let (bulk_out_proxy, bulk_out_stream) =
                    fidl::endpoints::create_proxy_and_stream::<fendpoint::EndpointMarker>();
                let (bulk_in_proxy, bulk_in_stream) =
                    fidl::endpoints::create_proxy_and_stream::<fendpoint::EndpointMarker>();
                let mut bulk_out_ep = TestEndpoint::new(bulk_out_stream);
                let mut bulk_in_ep = TestEndpoint::new(bulk_in_stream);
                let (handle, receivers) = ActorHandle::new_pair();
                let state = Arc::new(LockDepMutex::new(FunctionFsState {
                    session_id: 1,
                    has_input_output_endpoints: true,
                    ..Default::default()
                }));
                let stats = Arc::new(FunctionFsStats::default());

                let (farewell_req, farewell_done, _) = make_pending_write(b"CLSE_FAREWELL");
                let driver_fut = async move {
                    futures::join!(bulk_out_ep.handle_init(), bulk_in_ep.handle_init());
                    adb_stream
                        .control_handle()
                        .send_on_status_changed(fadb::StatusFlags::ONLINE)
                        .expect("send ONLINE");
                    let _ = bulk_out_ep.next_queued_batch().await;

                    handle.write_tx.send_blocking(farewell_req).expect("queue farewell write");
                    handle.close();

                    let tx_batch = bulk_in_ep.next_queued_batch().await;
                    assert_eq!(tx_batch.len(), 1);
                    assert_eq!(bulk_in_ep.read_request_data(&tx_batch[0]), b"CLSE_FAREWELL");
                    bulk_in_ep.complete(clone_vmo_id_request(&tx_batch[0]), Ok(()), 13);
                    (adb_stream, bulk_out_ep, bulk_in_ep)
                };

                let mut next_session: Fuse<futures::future::Pending<()>> = Fuse::terminated();
                let actor_fut = run_endpoint_actor(
                    adb_proxy,
                    None,
                    bulk_out_proxy,
                    None,
                    bulk_in_proxy,
                    &receivers,
                    &mut next_session,
                    state,
                    stats,
                    1,
                    None,
                );
                let ((), _keep_alive) = futures::join!(actor_fut, driver_fut);
                assert_eq!(farewell_done.take_or_cancel(Ok(())), Ok(13));
            });
            assert!(exec.run_until_stalled(&mut test_fut).is_ready());
        }

        // Part B: If a successor session arrives via next_session_fut while a farewell TX is
        // draining, drain continues until wire completion instead of dropping the farewell packet.
        {
            let mut exec = fasync::TestExecutor::new_with_fake_time();
            exec.set_fake_time(fasync::MonotonicInstant::from_nanos(1_000_000_000));

            let (adb_proxy, adb_stream) =
                fidl::endpoints::create_proxy_and_stream::<fadb::UsbAdbImpl_Marker>();
            let (bulk_out_proxy, bulk_out_stream) =
                fidl::endpoints::create_proxy_and_stream::<fendpoint::EndpointMarker>();
            let (bulk_in_proxy, bulk_in_stream) =
                fidl::endpoints::create_proxy_and_stream::<fendpoint::EndpointMarker>();
            let mut bulk_out_ep = TestEndpoint::new(bulk_out_stream);
            let mut bulk_in_ep = TestEndpoint::new(bulk_in_stream);
            let (handle, receivers) = ActorHandle::new_pair();
            let (next_tx, next_rx) = async_channel::unbounded::<()>();
            let state = Arc::new(LockDepMutex::new(FunctionFsState {
                session_id: 1,
                has_input_output_endpoints: true,
                ..Default::default()
            }));
            let stats = Arc::new(FunctionFsStats::default());
            let mut next_session = Box::pin(next_rx.recv().map(|_| ()).fuse());

            let mut actor_fut = Box::pin(
                run_endpoint_actor(
                    adb_proxy,
                    None,
                    bulk_out_proxy,
                    None,
                    bulk_in_proxy,
                    &receivers,
                    &mut next_session,
                    Arc::clone(&state),
                    Arc::clone(&stats),
                    1,
                    None,
                )
                .fuse(),
            );

            {
                let mut init_driver = Box::pin(
                    async {
                        futures::join!(bulk_out_ep.handle_init(), bulk_in_ep.handle_init());
                    }
                    .fuse(),
                );
                let mut combined = Box::pin(async {
                    futures::select! {
                        _ = actor_fut => panic!("actor exited during init"),
                        _ = init_driver => {}
                    }
                });
                assert!(exec.run_until_stalled(&mut combined).is_ready());
            }

            adb_stream
                .control_handle()
                .send_on_status_changed(fadb::StatusFlags::ONLINE)
                .expect("send ONLINE");
            assert!(exec.run_until_stalled(&mut actor_fut).is_pending());

            let (farewell_req, farewell_res, _) = make_pending_write(b"FAST_RESPAWN_CLSE");
            handle.write_tx.send_blocking(farewell_req).expect("queue farewell write");
            handle.close();
            assert!(exec.run_until_stalled(&mut actor_fut).is_pending());

            let tx_batch =
                match exec.run_until_stalled(&mut Box::pin(bulk_in_ep.next_queued_batch())) {
                    std::task::Poll::Ready(b) => b,
                    std::task::Poll::Pending => panic!("expected queued farewell TX"),
                };
            assert_eq!(tx_batch.len(), 1);
            assert_eq!(bulk_in_ep.read_request_data(&tx_batch[0]), b"FAST_RESPAWN_CLSE");

            // Successor session arrives while farewell TX is still in flight: drain must NOT abort.
            next_tx.send_blocking(()).expect("signal successor session");
            assert!(exec.run_until_stalled(&mut actor_fut).is_pending());
            assert!(farewell_res.is_waiting());

            // Wire completion finishes farewell drain immediately with Ok(len).
            bulk_in_ep.complete(clone_vmo_id_request(&tx_batch[0]), Ok(()), 17);
            assert!(exec.run_until_stalled(&mut actor_fut).is_ready());
            assert_eq!(farewell_res.take_or_cancel(Ok(())), Ok(17));
        }
    }

    #[fuchsia::test]
    fn test_run_endpoint_actor_wedged_drain_bounded_by_interaction_timeout_and_offline() {
        use fidl::endpoints::RequestStream;

        // Part A: Wedged farewell TX drain stays pending before ADB_INTERACTION_TIMEOUT even with
        // a successor session ready, then terminates cleanly at the timeout.
        {
            let mut exec = fasync::TestExecutor::new_with_fake_time();
            exec.set_fake_time(fasync::MonotonicInstant::from_nanos(1_000_000_000));

            let (adb_proxy, adb_stream) =
                fidl::endpoints::create_proxy_and_stream::<fadb::UsbAdbImpl_Marker>();
            let (bulk_out_proxy, bulk_out_stream) =
                fidl::endpoints::create_proxy_and_stream::<fendpoint::EndpointMarker>();
            let (bulk_in_proxy, bulk_in_stream) =
                fidl::endpoints::create_proxy_and_stream::<fendpoint::EndpointMarker>();
            let mut bulk_out_ep = TestEndpoint::new(bulk_out_stream);
            let mut bulk_in_ep = TestEndpoint::new(bulk_in_stream);
            let (handle, receivers) = ActorHandle::new_pair();
            let (next_tx, next_rx) = async_channel::unbounded::<()>();
            let state = Arc::new(LockDepMutex::new(FunctionFsState {
                session_id: 1,
                has_input_output_endpoints: true,
                ..Default::default()
            }));
            let stats = Arc::new(FunctionFsStats::default());
            let mut next_session = Box::pin(next_rx.recv().map(|_| ()).fuse());

            let mut actor_fut = Box::pin(
                run_endpoint_actor(
                    adb_proxy,
                    None,
                    bulk_out_proxy,
                    None,
                    bulk_in_proxy,
                    &receivers,
                    &mut next_session,
                    Arc::clone(&state),
                    Arc::clone(&stats),
                    1,
                    None,
                )
                .fuse(),
            );

            {
                let mut init_driver = Box::pin(
                    async {
                        futures::join!(bulk_out_ep.handle_init(), bulk_in_ep.handle_init());
                    }
                    .fuse(),
                );
                let mut combined = Box::pin(async {
                    futures::select! {
                        _ = actor_fut => panic!("actor exited during init"),
                        _ = init_driver => {}
                    }
                });
                assert!(exec.run_until_stalled(&mut combined).is_ready());
            }

            adb_stream
                .control_handle()
                .send_on_status_changed(fadb::StatusFlags::ONLINE)
                .expect("send ONLINE");
            assert!(exec.run_until_stalled(&mut actor_fut).is_pending());

            let (wedged_req, wedged_res, _) = make_pending_write(b"WEDGED");
            handle.write_tx.send_blocking(wedged_req).expect("send wedged");
            handle.close();
            next_tx.send_blocking(()).expect("signal successor session");

            assert!(exec.run_until_stalled(&mut actor_fut).is_pending());

            // Advancing less than ADB_INTERACTION_TIMEOUT keeps drain pending even with successor
            // ready.
            exec.set_fake_time(exec.now() + zx::Duration::from_seconds(1));
            assert!(!exec.wake_expired_timers());
            assert!(exec.run_until_stalled(&mut actor_fut).is_pending());

            // Advancing across ADB_INTERACTION_TIMEOUT terminates wedged drain cleanly.
            exec.set_fake_time(exec.now() + zx::Duration::from_seconds(1));
            assert!(exec.wake_expired_timers());
            assert!(exec.run_until_stalled(&mut actor_fut).is_ready());
            assert_eq!(wedged_res.take_or_cancel(Ok(())), error!(ESHUTDOWN));
        }

        // Part B: OFFLINE status exits an active farewell drain immediately, while an active wake
        // lease stays held during drain and is released on exit.
        {
            let mut exec = fasync::TestExecutor::new_with_fake_time();
            exec.set_fake_time(fasync::MonotonicInstant::from_nanos(1_000_000_000));

            let (adb_proxy, adb_stream) =
                fidl::endpoints::create_proxy_and_stream::<fadb::UsbAdbImpl_Marker>();
            let (bulk_out_proxy, bulk_out_stream) =
                fidl::endpoints::create_proxy_and_stream::<fendpoint::EndpointMarker>();
            let (bulk_in_proxy, bulk_in_stream) =
                fidl::endpoints::create_proxy_and_stream::<fendpoint::EndpointMarker>();
            let mut bulk_out_ep = TestEndpoint::new(bulk_out_stream);
            let mut bulk_in_ep = TestEndpoint::new(bulk_in_stream);
            let out_counter = zx::Counter::create();
            out_counter.add(2).expect("seed init replies");
            let (handle, receivers) = ActorHandle::new_pair();
            let state = Arc::new(LockDepMutex::new(FunctionFsState {
                session_id: 1,
                has_input_output_endpoints: true,
                ..Default::default()
            }));
            let stats = Arc::new(FunctionFsStats::default());
            let mut next_session: Fuse<futures::future::Pending<()>> = Fuse::terminated();

            let mut actor_fut = Box::pin(
                run_endpoint_actor(
                    adb_proxy,
                    None,
                    bulk_out_proxy,
                    Some(WakeCounter::new(
                        out_counter.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("dup"),
                    )),
                    bulk_in_proxy,
                    &receivers,
                    &mut next_session,
                    Arc::clone(&state),
                    Arc::clone(&stats),
                    1,
                    None,
                )
                .fuse(),
            );

            {
                let mut init_driver = Box::pin(
                    async {
                        futures::join!(bulk_out_ep.handle_init(), bulk_in_ep.handle_init());
                    }
                    .fuse(),
                );
                let mut combined = Box::pin(async {
                    futures::select! {
                        _ = actor_fut => panic!("actor exited during init"),
                        _ = init_driver => {}
                    }
                });
                assert!(exec.run_until_stalled(&mut combined).is_ready());
            }

            adb_stream
                .control_handle()
                .send_on_status_changed(fadb::StatusFlags::ONLINE)
                .expect("send ONLINE");
            assert!(exec.run_until_stalled(&mut actor_fut).is_pending());
            let rx_slots =
                match exec.run_until_stalled(&mut Box::pin(bulk_out_ep.next_queued_batch())) {
                    std::task::Poll::Ready(b) => b,
                    std::task::Poll::Pending => panic!("expected initial RX batch"),
                };

            // Active RX completion acquires the +1 wake lease.
            out_counter.add(1).expect("rx counter");
            bulk_out_ep.write_request_data(&rx_slots[0], &[0xaa; 4]);
            bulk_out_ep.complete(clone_vmo_id_request(&rx_slots[0]), Ok(()), 4);
            assert!(exec.run_until_stalled(&mut actor_fut).is_pending());
            assert_eq!(out_counter.read().expect("wake lease held"), 1);

            let (farewell_req, farewell_res, _) = make_pending_write(b"DRAIN_OFFLINE");
            handle.write_tx.send_blocking(farewell_req).expect("send farewell");
            handle.close();
            assert!(exec.run_until_stalled(&mut actor_fut).is_pending());

            let tx_batch =
                match exec.run_until_stalled(&mut Box::pin(bulk_in_ep.next_queued_batch())) {
                    std::task::Poll::Ready(b) => b,
                    std::task::Poll::Pending => panic!("expected queued farewell TX"),
                };
            assert_eq!(tx_batch.len(), 1);
            // Both the RX idle wake lease (+1) and active TX wake hold (+1) stay held during drain.
            assert_eq!(out_counter.read().expect("wake counts held during drain"), 2);

            // OFFLINE terminates the active drain immediately without waiting for timeout.
            adb_stream
                .control_handle()
                .send_on_status_changed(fadb::StatusFlags::empty())
                .expect("send OFFLINE");
            assert!(exec.run_until_stalled(&mut actor_fut).is_ready());
            assert_eq!(out_counter.read().expect("wake lease released on exit"), 0);
            assert_eq!(farewell_res.take_or_cancel(Ok(())), error!(ESHUTDOWN));
        }

        // Part C: A bulk IN TX error aborts an active farewell drain immediately even when
        // additional farewell writes remain in flight.
        {
            let mut exec = fasync::TestExecutor::new_with_fake_time();
            exec.set_fake_time(fasync::MonotonicInstant::from_nanos(1_000_000_000));

            let (adb_proxy, adb_stream) =
                fidl::endpoints::create_proxy_and_stream::<fadb::UsbAdbImpl_Marker>();
            let (bulk_out_proxy, bulk_out_stream) =
                fidl::endpoints::create_proxy_and_stream::<fendpoint::EndpointMarker>();
            let (bulk_in_proxy, bulk_in_stream) =
                fidl::endpoints::create_proxy_and_stream::<fendpoint::EndpointMarker>();
            let mut bulk_out_ep = TestEndpoint::new(bulk_out_stream);
            let mut bulk_in_ep = TestEndpoint::new(bulk_in_stream);
            let (handle, receivers) = ActorHandle::new_pair();
            let state = Arc::new(LockDepMutex::new(FunctionFsState {
                session_id: 1,
                has_input_output_endpoints: true,
                ..Default::default()
            }));
            let stats = Arc::new(FunctionFsStats::default());
            let mut next_session: Fuse<futures::future::Pending<()>> = Fuse::terminated();

            let mut actor_fut = Box::pin(
                run_endpoint_actor(
                    adb_proxy,
                    None,
                    bulk_out_proxy,
                    None,
                    bulk_in_proxy,
                    &receivers,
                    &mut next_session,
                    Arc::clone(&state),
                    Arc::clone(&stats),
                    1,
                    None,
                )
                .fuse(),
            );

            {
                let mut init_driver = Box::pin(
                    async {
                        futures::join!(bulk_out_ep.handle_init(), bulk_in_ep.handle_init());
                    }
                    .fuse(),
                );
                let mut combined = Box::pin(async {
                    futures::select! {
                        _ = actor_fut => panic!("actor exited during init"),
                        _ = init_driver => {}
                    }
                });
                assert!(exec.run_until_stalled(&mut combined).is_ready());
            }

            adb_stream
                .control_handle()
                .send_on_status_changed(fadb::StatusFlags::ONLINE)
                .expect("send ONLINE");
            assert!(exec.run_until_stalled(&mut actor_fut).is_pending());

            let (req1, res1, _) = make_pending_write(b"TX_ERR_1");
            let (req2, res2, _) = make_pending_write(b"TX_ERR_2");
            handle.write_tx.send_blocking(req1).expect("send tx1");
            handle.write_tx.send_blocking(req2).expect("send tx2");
            handle.close();
            assert!(exec.run_until_stalled(&mut actor_fut).is_pending());

            let tx_batch =
                match exec.run_until_stalled(&mut Box::pin(bulk_in_ep.next_queued_batch())) {
                    std::task::Poll::Ready(b) => b,
                    std::task::Poll::Pending => panic!("expected queued TX batch"),
                };
            assert_eq!(tx_batch.len(), 2);

            // Complete only the first request with an error; drain exits immediately without
            // waiting for the second request or timeout.
            bulk_in_ep.complete(
                clone_vmo_id_request(&tx_batch[0]),
                Err(zx::Status::IO_NOT_PRESENT),
                0,
            );
            assert!(exec.run_until_stalled(&mut actor_fut).is_ready());
            assert_eq!(res1.take_or_cancel(Ok(())), error!(ESHUTDOWN));
            assert_eq!(res2.take_or_cancel(Ok(())), error!(ESHUTDOWN));
        }
    }

    #[fuchsia::test]
    fn test_run_endpoint_actor_cancel_runs_raii_teardown() {
        use fidl::endpoints::RequestStream;
        use starnix_uapi::usb_functionfs_event_type_FUNCTIONFS_UNBIND;

        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(1_000_000_000));

        let (adb_proxy, mut adb_stream) =
            fidl::endpoints::create_proxy_and_stream::<fadb::UsbAdbImpl_Marker>();
        let (bulk_out_proxy, bulk_out_stream) =
            fidl::endpoints::create_proxy_and_stream::<fendpoint::EndpointMarker>();
        let (bulk_in_proxy, bulk_in_stream) =
            fidl::endpoints::create_proxy_and_stream::<fendpoint::EndpointMarker>();
        let mut bulk_out_ep = TestEndpoint::new(bulk_out_stream);
        let mut bulk_in_ep = TestEndpoint::new(bulk_in_stream);

        let adb_counter = zx::Counter::create();
        let out_counter = zx::Counter::create();
        out_counter.add(2).expect("seed init replies");

        let (handle, receivers) = ActorHandle::new_pair();
        let state = Arc::new(LockDepMutex::new(FunctionFsState {
            session_id: 1,
            has_input_output_endpoints: true,
            ..Default::default()
        }));
        let active_closed_rx = state.lock().set_test_active_session();
        let stats = Arc::new(FunctionFsStats::default());
        let mut next_session: Fuse<futures::future::Pending<()>> = Fuse::terminated();

        let mut actor_fut = Box::pin(
            run_endpoint_actor(
                adb_proxy,
                Some(WakeCounter::new(
                    adb_counter.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("dup adb"),
                )),
                bulk_out_proxy,
                Some(WakeCounter::new(
                    out_counter.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("dup out"),
                )),
                bulk_in_proxy,
                &receivers,
                &mut next_session,
                Arc::clone(&state),
                Arc::clone(&stats),
                1,
                None,
            )
            .fuse(),
        );

        {
            let mut init_driver = Box::pin(
                async {
                    futures::join!(bulk_out_ep.handle_init(), bulk_in_ep.handle_init());
                }
                .fuse(),
            );
            let mut combined = Box::pin(async {
                futures::select! {
                    _ = actor_fut => panic!("actor exited during init"),
                    _ = init_driver => {}
                }
            });
            assert!(exec.run_until_stalled(&mut combined).is_ready());
        }

        adb_counter.add(1).expect("seed online event counter");
        adb_stream
            .control_handle()
            .send_on_status_changed(fadb::StatusFlags::ONLINE)
            .expect("send ONLINE");
        assert!(exec.run_until_stalled(&mut actor_fut).is_pending());
        let rx_slots = match exec.run_until_stalled(&mut Box::pin(bulk_out_ep.next_queued_batch()))
        {
            std::task::Poll::Ready(b) => b,
            std::task::Poll::Pending => panic!("expected initial RX batch"),
        };

        // Hold an active wake lease on out_counter and an unhandled count on adb_counter.
        out_counter.add(1).expect("rx counter");
        bulk_out_ep.write_request_data(&rx_slots[0], &[0x55; 4]);
        bulk_out_ep.complete(clone_vmo_id_request(&rx_slots[0]), Ok(()), 4);
        assert!(exec.run_until_stalled(&mut actor_fut).is_pending());
        assert_eq!(out_counter.read().expect("wake lease held"), 1);
        adb_counter.add(1).expect("unhandled adb counter");

        // Queue both a waiting reader (after draining the ready 4 bytes) and an in-flight TX write.
        let (drain_req, drain_res, _) = make_pending_read(64);
        handle.read_tx.send_blocking(drain_req).expect("send drain read");
        let (wait_req, wait_res, _) = make_pending_read(64);
        handle.read_tx.send_blocking(wait_req).expect("send waiting read");
        let (tx_req, tx_res, _) = make_pending_write(b"IN_FLIGHT_CANCEL");
        handle.write_tx.send_blocking(tx_req).expect("send tx");
        assert!(exec.run_until_stalled(&mut actor_fut).is_pending());
        assert_eq!(drain_res.take_or_cancel(Ok(())), Ok(vec![0x55; 4]));
        assert!(wait_res.is_waiting());
        assert!(tx_res.is_waiting());

        // Drop the in-flight future mid-await: RAII teardown must close proxies, zero both
        // counters, fail pending reads/writes with ESHUTDOWN, and tear down FunctionFsState.
        drop(actor_fut);

        assert_eq!(adb_counter.read().expect("adb counter zeroed"), 0);
        assert_eq!(out_counter.read().expect("out counter zeroed"), 0);
        assert_eq!(wait_res.take_or_cancel(Ok(())), error!(ESHUTDOWN));
        assert_eq!(tx_res.take_or_cancel(Ok(())), error!(ESHUTDOWN));
        assert!(receivers.read_rx.is_closed());
        assert!(receivers.write_rx.is_closed());
        assert!(active_closed_rx.is_closed());
        assert!(matches!(
            exec.run_until_stalled(&mut Box::pin(adb_stream.next())),
            std::task::Poll::Ready(None)
        ));

        let state_locked = state.lock();
        assert!(!state_locked.is_online);
        assert!(!state_locked.has_input_output_endpoints);
        assert!(!state_locked.has_active_session());
        assert_eq!(
            state_locked.event_queue.back().map(|e| e.type_),
            Some(usb_functionfs_event_type_FUNCTIONFS_UNBIND as u8)
        );
    }

    #[fuchsia::test]
    fn test_run_endpoint_actor_cancel_wake_sweeps_idle_and_offline_requests() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(1_000_000_000));

        let (adb_proxy, _adb_stream) =
            fidl::endpoints::create_proxy_and_stream::<fadb::UsbAdbImpl_Marker>();
        let (bulk_out_proxy, bulk_out_stream) =
            fidl::endpoints::create_proxy_and_stream::<fendpoint::EndpointMarker>();
        let (bulk_in_proxy, bulk_in_stream) =
            fidl::endpoints::create_proxy_and_stream::<fendpoint::EndpointMarker>();
        let mut bulk_out_ep = TestEndpoint::new(bulk_out_stream);
        let mut bulk_in_ep = TestEndpoint::new(bulk_in_stream);
        let (handle, receivers) = ActorHandle::new_pair();
        let state = Arc::new(LockDepMutex::new(FunctionFsState {
            session_id: 1,
            has_input_output_endpoints: true,
            ..Default::default()
        }));
        let stats = Arc::new(FunctionFsStats::default());
        let mut next_session: Fuse<futures::future::Pending<()>> = Fuse::terminated();

        let mut actor_fut = Box::pin(
            run_endpoint_actor(
                adb_proxy,
                None,
                bulk_out_proxy,
                None,
                bulk_in_proxy,
                &receivers,
                &mut next_session,
                Arc::clone(&state),
                Arc::clone(&stats),
                1,
                None,
            )
            .fuse(),
        );

        {
            let mut init_driver = Box::pin(
                async {
                    futures::join!(bulk_out_ep.handle_init(), bulk_in_ep.handle_init());
                }
                .fuse(),
            );
            let mut combined = Box::pin(async {
                futures::select! {
                    _ = actor_fut => panic!("actor exited during init"),
                    _ = init_driver => {}
                }
            });
            assert!(exec.run_until_stalled(&mut combined).is_ready());
        }

        // Queue a read and a full-budget write while offline.
        let (read_req, read_res, read_cancel) = make_pending_read(64);
        handle.read_tx.send_blocking(read_req).expect("send read");

        let permit =
            handle.tx_budget.try_acquire(MAX_PENDING_TX_BYTES).expect("acquire full tx budget");
        let write_res = Arc::<PendingResult<usize>>::default();
        let write_res_clone = Arc::clone(&write_res);
        let (write_req, write_cancel) = WriteRequest::new(
            vec![0xabu8; 64],
            AsyncWriteCompleter::new(move |res| {
                let _ = write_res_clone.try_deliver(res);
            }),
            Some(permit),
        );
        handle.write_tx.send_blocking(write_req).expect("send write");
        assert!(exec.run_until_stalled(&mut actor_fut).is_pending());
        assert_eq!(handle.tx_budget.try_acquire(1).err(), Some(AcquirePermitError::Full));

        // Flip cancel flags and wake the offline actor: completers are disarmed and the TX budget
        // permit is released immediately without going online.
        read_cancel.store(true, Ordering::Release);
        write_cancel.store(true, Ordering::Release);
        handle.notify_cancel();
        assert!(exec.run_until_stalled(&mut actor_fut).is_pending());

        let reacquired = handle.tx_budget.try_acquire(1).expect("budget released after cancel");
        drop(reacquired);
        assert!(read_res.is_waiting());
        assert!(write_res.is_waiting());

        handle.close();
        assert!(exec.run_until_stalled(&mut actor_fut).is_ready());
    }

    #[fuchsia::test]
    async fn test_actor_shutdown_completes_prior_ok_tx_and_sweeps_cancelled_parked_ops() {
        let (mut actor, mut bulk_out_ep, mut bulk_in_ep, _stats) = setup_test_actor().await;
        actor.on_status_changed(true);
        let _ = bulk_out_ep.next_queued_batch().await;

        let budget = Arc::new(TxWriteBudget::new());
        let p_ok = budget.try_acquire(16).expect("ok permit");
        let p_shut = budget.try_acquire(MAX_PENDING_TX_BYTES / 2).expect("shut permit");

        let ok_res = Arc::<PendingResult<usize>>::default();
        let ok_res_c = Arc::clone(&ok_res);
        let (w_ok, _) = WriteRequest::new(
            b"ok-first".to_vec(),
            AsyncWriteCompleter::new(move |res| {
                let _ = ok_res_c.try_deliver(res);
            }),
            Some(p_ok),
        );

        let shut_res = Arc::<PendingResult<usize>>::default();
        let shut_res_c = Arc::clone(&shut_res);
        let (w_shut, shut_cancel) = WriteRequest::new(
            b"shut-second".to_vec(),
            AsyncWriteCompleter::new(move |res| {
                let _ = shut_res_c.try_deliver(res);
            }),
            Some(p_shut),
        );

        actor.push_write(w_ok);
        actor.push_write(w_shut);
        actor.pump_tx();
        let batch = bulk_in_ep.next_queued_batch().await;
        assert_eq!(batch.len(), 2);

        // Complete op 1 with Ok and op 2 with IO_NOT_PRESENT in the same batch: op 1 still
        // completes immediately while op 2 parks until OnStatusChanged(0).
        actor.on_tx_completions(vec![
            make_completion(&batch[0], Ok(()), 8),
            make_completion(&batch[1], Err(zx::Status::IO_NOT_PRESENT), 0),
        ]);
        assert_eq!(actor.tx.halt, HaltState::DeferredDisconnect);
        assert_eq!(ok_res.take_or_cancel(Ok(())), Ok(8));
        assert!(shut_res.is_waiting());

        // Queue a third write filling the remaining budget while halted.
        let p_queued = budget.try_acquire(MAX_PENDING_TX_BYTES / 2).expect("queued permit");
        let queued_res = Arc::<PendingResult<usize>>::default();
        let queued_res_c = Arc::clone(&queued_res);
        let (w_queued, queued_cancel) = WriteRequest::new(
            b"queued-third".to_vec(),
            AsyncWriteCompleter::new(move |res| {
                let _ = queued_res_c.try_deliver(res);
            }),
            Some(p_queued),
        );
        actor.push_write(w_queued);
        assert_eq!(budget.try_acquire(1).err(), Some(AcquirePermitError::Full));

        // Cancelling both the parked shutdown-errored op and the queued op releases all budget
        // permits immediately on sweep_cancelled without waiting for OnStatusChanged(0).
        shut_cancel.store(true, Ordering::Release);
        queued_cancel.store(true, Ordering::Release);
        actor.sweep_cancelled();
        let reacquired = budget.try_acquire(MAX_PENDING_TX_BYTES).expect("full budget released");
        drop(reacquired);
        assert!(shut_res.is_waiting());
        assert!(queued_res.is_waiting());
        assert!(!actor.has_pending_tx());
    }

    #[fuchsia::test]
    fn test_run_endpoint_actor_channel_closure_fails_parked_shutdown_reads_and_writes() {
        use fidl::endpoints::RequestStream;

        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(1_000_000_000));

        let (adb_proxy, adb_stream) =
            fidl::endpoints::create_proxy_and_stream::<fadb::UsbAdbImpl_Marker>();
        let (bulk_out_proxy, bulk_out_stream) =
            fidl::endpoints::create_proxy_and_stream::<fendpoint::EndpointMarker>();
        let (bulk_in_proxy, bulk_in_stream) =
            fidl::endpoints::create_proxy_and_stream::<fendpoint::EndpointMarker>();
        let mut bulk_out_ep = TestEndpoint::new(bulk_out_stream);
        let mut bulk_in_ep = TestEndpoint::new(bulk_in_stream);
        let (handle, receivers) = ActorHandle::new_pair();
        let state = Arc::new(LockDepMutex::new(FunctionFsState {
            session_id: 1,
            has_input_output_endpoints: true,
            ..Default::default()
        }));
        let stats = Arc::new(FunctionFsStats::default());
        let mut next_session: Fuse<futures::future::Pending<()>> = Fuse::terminated();

        let mut actor_fut = Box::pin(
            run_endpoint_actor(
                adb_proxy,
                None,
                bulk_out_proxy,
                None,
                bulk_in_proxy,
                &receivers,
                &mut next_session,
                Arc::clone(&state),
                Arc::clone(&stats),
                1,
                None,
            )
            .fuse(),
        );

        {
            let mut init_driver = Box::pin(
                async {
                    futures::join!(bulk_out_ep.handle_init(), bulk_in_ep.handle_init());
                }
                .fuse(),
            );
            let mut combined = Box::pin(async {
                futures::select! {
                    _ = actor_fut => panic!("actor exited during init"),
                    _ = init_driver => {}
                }
            });
            assert!(exec.run_until_stalled(&mut combined).is_ready());
        }

        adb_stream
            .control_handle()
            .send_on_status_changed(fadb::StatusFlags::ONLINE)
            .expect("send ONLINE");
        assert!(exec.run_until_stalled(&mut actor_fut).is_pending());
        let rx_slots = match exec.run_until_stalled(&mut Box::pin(bulk_out_ep.next_queued_batch()))
        {
            std::task::Poll::Ready(b) => b,
            std::task::Poll::Pending => panic!("expected initial RX batch"),
        };

        let (read_req, read_res, _) = make_pending_read(64);
        let (write_req, write_res, _) = make_pending_write(b"UNPLUG_TX");
        handle.read_tx.send_blocking(read_req).expect("send read");
        handle.write_tx.send_blocking(write_req).expect("send write");
        assert!(exec.run_until_stalled(&mut actor_fut).is_pending());

        let tx_batch = match exec.run_until_stalled(&mut Box::pin(bulk_in_ep.next_queued_batch())) {
            std::task::Poll::Ready(b) => b,
            std::task::Poll::Pending => panic!("expected queued TX"),
        };

        // Direct controller cancellations arrive before OnStatusChanged(0): both read and write
        // stay parked while the actor remains online.
        bulk_out_ep.complete(
            clone_vmo_id_request(&rx_slots[0]),
            Err(zx::Status::IO_NOT_PRESENT),
            0,
        );
        bulk_in_ep.complete(clone_vmo_id_request(&tx_batch[0]), Err(zx::Status::IO_NOT_PRESENT), 0);
        assert!(exec.run_until_stalled(&mut actor_fut).is_pending());
        assert!(read_res.is_waiting());
        assert!(write_res.is_waiting());

        // Closing the UsbAdbImpl channel without OnStatusChanged(0) terminates the actor and
        // delivers ESHUTDOWN to all parked readers and writers.
        drop(adb_stream);
        assert!(exec.run_until_stalled(&mut actor_fut).is_ready());
        assert_eq!(read_res.take_or_cancel(Ok(())), error!(ESHUTDOWN));
        assert_eq!(write_res.take_or_cancel(Ok(())), error!(ESHUTDOWN));
    }

    #[fuchsia::test]
    async fn test_actor_non_disconnect_shutdown_fails_immediately_and_rejects_subsequent_ops() {
        for status in [zx::Status::BAD_STATE, zx::Status::CANCELED, zx::Status::PEER_CLOSED] {
            let (mut actor, mut bulk_out_ep, mut bulk_in_ep, stats) = setup_test_actor().await;
            actor.on_status_changed(true);
            let rx_slots = bulk_out_ep.next_queued_batch().await;

            // RX: a good completion in the same batch is delivered to the waiting reader first,
            // buffered rx.ready bytes are still readable after ImmediateShutdown, and remaining
            // waiting and subsequent reads fail immediately with ESHUTDOWN (without incrementing
            // ep1_read_errors).
            let (r_good, r_good_res, _) = make_pending_read(64);
            let (r_fail, r_fail_res, _) = make_pending_read(64);
            actor.on_read_request(r_good);
            actor.on_read_request(r_fail);
            bulk_out_ep.write_request_data(&rx_slots[0], b"good");
            actor.on_rx_completions(vec![
                make_completion(&rx_slots[0], Ok(()), 4),
                make_completion(&rx_slots[1], Err(status), 0),
                make_completion(&rx_slots[2], Err(zx::Status::IO_NOT_PRESENT), 0),
            ]);
            assert_eq!(actor.rx.halt, HaltState::ImmediateShutdown);
            assert_eq!(stats.ep1_read_errors.load(Ordering::Relaxed), 0);
            assert_eq!(r_good_res.take_or_cancel(Ok(())), Ok(b"good".to_vec()));
            assert_eq!(r_fail_res.take_or_cancel(Ok(())), error!(ESHUTDOWN));

            // Subsequent reads while still online fail immediately instead of parking.
            let (r_after, r_after_res, _) = make_pending_read(64);
            actor.on_read_request(r_after);
            assert_eq!(r_after_res.take_or_cancel(Ok(())), error!(ESHUTDOWN));

            // Buffered rx.ready data arriving before ImmediateShutdown is still delivered before
            // the next read fails with ESHUTDOWN.
            let (mut buf_actor, mut buf_out_ep, _buf_in_ep, _buf_stats) = setup_test_actor().await;
            buf_actor.on_status_changed(true);
            let rx_slots_buf = buf_out_ep.next_queued_batch().await;
            buf_out_ep.write_request_data(&rx_slots_buf[0], b"bufd");
            buf_actor.on_rx_completions(vec![
                make_completion(&rx_slots_buf[0], Ok(()), 4),
                make_completion(&rx_slots_buf[1], Err(status), 0),
            ]);
            assert_eq!(buf_actor.rx.halt, HaltState::ImmediateShutdown);
            let (r_buf, r_buf_res, _) = make_pending_read(64);
            buf_actor.on_read_request(r_buf);
            assert_eq!(r_buf_res.take_or_cancel(Ok(())), Ok(b"bufd".to_vec()));
            let (r_eof, r_eof_res, _) = make_pending_read(64);
            buf_actor.on_read_request(r_eof);
            assert_eq!(r_eof_res.take_or_cancel(Ok(())), error!(ESHUTDOWN));

            // TX: non-disconnect shutdown fails the failing op and queued-behind ops immediately
            // with ESHUTDOWN and rejects subsequent writes immediately (releasing their permits).
            let budget = Arc::new(TxWriteBudget::new());
            let p1 = budget.try_acquire(4).expect("p1");
            let p2 = budget.try_acquire(4).expect("p2");
            let p3 = budget.try_acquire(4).expect("p3");
            let w1_res = Arc::<PendingResult<usize>>::default();
            let w1_res_c = Arc::clone(&w1_res);
            let (w1, _) = WriteRequest::new(
                b"tx01".to_vec(),
                AsyncWriteCompleter::new(move |res| {
                    let _ = w1_res_c.try_deliver(res);
                }),
                Some(p1),
            );
            let w2_res = Arc::<PendingResult<usize>>::default();
            let w2_res_c = Arc::clone(&w2_res);
            let (w2, _) = WriteRequest::new(
                vec![0x42u8; BULK_TX_SG_SLOT_SIZE * BULK_PIPELINE_DEPTH],
                AsyncWriteCompleter::new(move |res| {
                    let _ = w2_res_c.try_deliver(res);
                }),
                Some(p2),
            );
            let w3_res = Arc::<PendingResult<usize>>::default();
            let w3_res_c = Arc::clone(&w3_res);
            let (w3, _) = WriteRequest::new(
                b"tx03".to_vec(),
                AsyncWriteCompleter::new(move |res| {
                    let _ = w3_res_c.try_deliver(res);
                }),
                Some(p3),
            );
            actor.push_write(w1);
            actor.push_write(w2);
            actor.push_write(w3);
            actor.pump_tx();
            let tx_batch = bulk_in_ep.next_queued_batch().await;
            assert_eq!(tx_batch.len(), BULK_PIPELINE_DEPTH);

            // Fail w1 with `status` and complete w2's in-flight chunks; w1, w2, and unsubmitted
            // w3 all complete immediately with ESHUTDOWN without waiting for OnStatusChanged(0).
            let mut comps = vec![make_completion(&tx_batch[0], Err(status), 0)];
            comps.extend(
                tx_batch[1..].iter().map(|r| make_completion(r, Ok(()), BULK_TX_SG_SLOT_SIZE)),
            );
            actor.on_tx_completions(comps);
            assert_eq!(actor.tx.halt, HaltState::ImmediateShutdown);
            assert_eq!(stats.ep2_write_errors.load(Ordering::Relaxed), 0);
            assert_eq!(w1_res.take_or_cancel(Ok(())), error!(ESHUTDOWN));
            assert_eq!(w2_res.take_or_cancel(Ok(())), error!(ESHUTDOWN));
            assert_eq!(w3_res.take_or_cancel(Ok(())), error!(ESHUTDOWN));
            assert!(!actor.has_pending_tx());

            // Subsequent write while still online fails immediately and frees its permit.
            let p_after = budget.try_acquire(MAX_PENDING_TX_BYTES).expect("p_after");
            let w_after_res = Arc::<PendingResult<usize>>::default();
            let w_after_res_c = Arc::clone(&w_after_res);
            let (w_after, _) = WriteRequest::new(
                b"after".to_vec(),
                AsyncWriteCompleter::new(move |res| {
                    let _ = w_after_res_c.try_deliver(res);
                }),
                Some(p_after),
            );
            actor.push_write(w_after);
            assert_eq!(w_after_res.take_or_cancel(Ok(())), error!(ESHUTDOWN));
            let _reacquired =
                budget.try_acquire(MAX_PENDING_TX_BYTES).expect("permit released immediately");

            // Going offline and back online clears ImmediateShutdown for the new epoch.
            actor.on_status_changed(false);
            actor.on_status_changed(true);
            assert_eq!(actor.rx.halt, HaltState::Running);
            assert_eq!(actor.tx.halt, HaltState::Running);
        }

        // Mixed batches (both orderings): IO_NOT_PRESENT alongside BAD_STATE in a single
        // completion batch always selects ImmediateShutdown and fails all ops immediately.
        for pair in [
            (zx::Status::IO_NOT_PRESENT, zx::Status::BAD_STATE),
            (zx::Status::BAD_STATE, zx::Status::IO_NOT_PRESENT),
        ] {
            let (mut actor, mut bulk_out_ep, mut bulk_in_ep, _stats) = setup_test_actor().await;
            actor.on_status_changed(true);
            let _ = bulk_out_ep.next_queued_batch().await;
            let (w1, w1_res, _) = make_pending_write(b"first");
            let (w2, w2_res, _) = make_pending_write(b"second");
            actor.push_write(w1);
            actor.push_write(w2);
            actor.pump_tx();
            let batch = bulk_in_ep.next_queued_batch().await;
            assert_eq!(batch.len(), 2);
            actor.on_tx_completions(vec![
                make_completion(&batch[0], Err(pair.0), 0),
                make_completion(&batch[1], Err(pair.1), 0),
            ]);
            assert_eq!(actor.tx.halt, HaltState::ImmediateShutdown);
            assert_eq!(w1_res.take_or_cancel(Ok(())), error!(ESHUTDOWN));
            assert_eq!(w2_res.take_or_cancel(Ok(())), error!(ESHUTDOWN));
        }

        // Cross-batch upgrade: IO_NOT_PRESENT followed by a newly pushed write while parked, then
        // BAD_STATE upgrades DeferredDisconnect to ImmediateShutdown and drains all ops.
        let (mut actor, mut bulk_out_ep, mut bulk_in_ep, _stats) = setup_test_actor().await;
        actor.on_status_changed(true);
        let _ = bulk_out_ep.next_queued_batch().await;

        let (w1, w1_res, _) = make_pending_write(b"first");
        let (w2, w2_res, _) = make_pending_write(b"second");
        actor.push_write(w1);
        actor.push_write(w2);
        actor.pump_tx();
        let batch = bulk_in_ep.next_queued_batch().await;
        assert_eq!(batch.len(), 2);

        actor.on_tx_completions(vec![make_completion(
            &batch[0],
            Err(zx::Status::IO_NOT_PRESENT),
            0,
        )]);
        assert_eq!(actor.tx.halt, HaltState::DeferredDisconnect);
        assert!(w1_res.is_waiting());

        let (w3, w3_res, _) = make_pending_write(b"queued-during-deferred");
        actor.push_write(w3);
        assert!(w3_res.is_waiting());

        actor.on_tx_completions(vec![make_completion(&batch[1], Err(zx::Status::BAD_STATE), 0)]);
        assert_eq!(actor.tx.halt, HaltState::ImmediateShutdown);
        assert_eq!(w1_res.take_or_cancel(Ok(())), error!(ESHUTDOWN));
        assert_eq!(w2_res.take_or_cancel(Ok(())), error!(ESHUTDOWN));
        assert_eq!(w3_res.take_or_cancel(Ok(())), error!(ESHUTDOWN));
    }

    #[fuchsia::test]
    fn test_run_endpoint_actor_holds_wake_counter_during_tx_without_rx_lease() {
        use fidl::endpoints::RequestStream;

        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(1_000_000_000));

        let (adb_proxy, adb_stream) =
            fidl::endpoints::create_proxy_and_stream::<fadb::UsbAdbImpl_Marker>();
        let (bulk_out_proxy, bulk_out_stream) =
            fidl::endpoints::create_proxy_and_stream::<fendpoint::EndpointMarker>();
        let (bulk_in_proxy, bulk_in_stream) =
            fidl::endpoints::create_proxy_and_stream::<fendpoint::EndpointMarker>();
        let mut bulk_out_ep = TestEndpoint::new(bulk_out_stream);
        let mut bulk_in_ep = TestEndpoint::new(bulk_in_stream);
        let out_counter = zx::Counter::create();
        out_counter.add(2).expect("seed init replies");
        let (handle, receivers) = ActorHandle::new_pair();
        let state = Arc::new(LockDepMutex::new(FunctionFsState {
            session_id: 1,
            has_input_output_endpoints: true,
            ..Default::default()
        }));
        let stats = Arc::new(FunctionFsStats::default());
        let mut next_session: Fuse<futures::future::Pending<()>> = Fuse::terminated();

        let mut actor_fut = Box::pin(
            run_endpoint_actor(
                adb_proxy,
                None,
                bulk_out_proxy,
                Some(WakeCounter::new(
                    out_counter.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("dup"),
                )),
                bulk_in_proxy,
                &receivers,
                &mut next_session,
                Arc::clone(&state),
                Arc::clone(&stats),
                1,
                None,
            )
            .fuse(),
        );

        {
            let mut init_driver = Box::pin(
                async {
                    futures::join!(bulk_out_ep.handle_init(), bulk_in_ep.handle_init());
                }
                .fuse(),
            );
            let mut combined = Box::pin(async {
                futures::select! {
                    _ = actor_fut => panic!("actor exited during init"),
                    _ = init_driver => {}
                }
            });
            assert!(exec.run_until_stalled(&mut combined).is_ready());
        }
        assert!(exec.run_until_stalled(&mut actor_fut).is_pending());
        assert_eq!(out_counter.read().expect("idle counter"), 0);

        // 1. Offline queued write does NOT hold wake counter while disconnected.
        let (w_offline, w_offline_res, _) = make_pending_write(b"queued-offline");
        handle.write_tx.send_blocking(w_offline).expect("send offline write");
        assert!(exec.run_until_stalled(&mut actor_fut).is_pending());
        assert_eq!(out_counter.read().expect("no wake hold while offline"), 0);

        // Going online starts pumping the offline write and immediately holds +1 on out_counter.
        adb_stream
            .control_handle()
            .send_on_status_changed(fadb::StatusFlags::ONLINE)
            .expect("send ONLINE");
        assert!(exec.run_until_stalled(&mut actor_fut).is_pending());
        let rx_slots = match exec.run_until_stalled(&mut Box::pin(bulk_out_ep.next_queued_batch()))
        {
            std::task::Poll::Ready(b) => b,
            std::task::Poll::Pending => panic!("expected RX batch"),
        };
        let offline_batch =
            match exec.run_until_stalled(&mut Box::pin(bulk_in_ep.next_queued_batch())) {
                std::task::Poll::Ready(b) => b,
                std::task::Poll::Pending => panic!("expected queued offline TX"),
            };
        assert_eq!(offline_batch.len(), 1);
        assert_eq!(out_counter.read().expect("tx wake held once online"), 1);

        bulk_in_ep.complete(clone_vmo_id_request(&offline_batch[0]), Ok(()), 14);
        assert!(exec.run_until_stalled(&mut actor_fut).is_pending());
        assert_eq!(w_offline_res.take_or_cancel(Ok(())), Ok(14));
        assert_eq!(out_counter.read().expect("tx wake released after completion"), 0);

        // 2. Device-initiated >128 KiB write without any RX wake lease holds +1 across all chunks
        // and across >2s elapsed time until the final chunk completes.
        let big_len = BULK_TX_SG_SLOT_SIZE * (BULK_PIPELINE_DEPTH + 1);
        let (w_big, w_big_res, _) = make_pending_write(&vec![0x5au8; big_len]);
        handle.write_tx.send_blocking(w_big).expect("send big write");
        assert!(exec.run_until_stalled(&mut actor_fut).is_pending());
        let batch1 = match exec.run_until_stalled(&mut Box::pin(bulk_in_ep.next_queued_batch())) {
            std::task::Poll::Ready(b) => b,
            std::task::Poll::Pending => panic!("expected first 8 chunks"),
        };
        assert_eq!(batch1.len(), BULK_PIPELINE_DEPTH);
        assert_eq!(out_counter.read().expect("tx wake held for >128KiB write"), 1);

        exec.set_fake_time(exec.now() + ADB_INTERACTION_TIMEOUT + zx::Duration::from_seconds(1));
        let _ = exec.wake_expired_timers();
        assert!(exec.run_until_stalled(&mut actor_fut).is_pending());
        assert_eq!(out_counter.read().expect("tx wake stays held past 2s idle"), 1);

        for req in &batch1 {
            bulk_in_ep.complete(clone_vmo_id_request(req), Ok(()), BULK_TX_SG_SLOT_SIZE as u64);
        }
        assert!(exec.run_until_stalled(&mut actor_fut).is_pending());
        let batch2 = match exec.run_until_stalled(&mut Box::pin(bulk_in_ep.next_queued_batch())) {
            std::task::Poll::Ready(b) => b,
            std::task::Poll::Pending => panic!("expected 9th chunk"),
        };
        assert_eq!(batch2.len(), 1);
        assert_eq!(out_counter.read().expect("tx wake still held for final chunk"), 1);

        bulk_in_ep.complete(clone_vmo_id_request(&batch2[0]), Ok(()), BULK_TX_SG_SLOT_SIZE as u64);
        assert!(exec.run_until_stalled(&mut actor_fut).is_pending());
        assert_eq!(w_big_res.take_or_cancel(Ok(())), Ok(big_len));
        assert_eq!(out_counter.read().expect("tx wake released when big write finishes"), 0);

        // 2b. Simultaneous RX wake lease (+1) and active TX wake hold (+1) count to 2; idle_timer
        // expiration releases only the RX lease (2 -> 1), and TX completion releases the rest
        // (1 -> 0) without underflow.
        out_counter.add(1).expect("rx counter");
        bulk_out_ep.write_request_data(&rx_slots[0], &[0xaa; 4]);
        bulk_out_ep.complete(clone_vmo_id_request(&rx_slots[0]), Ok(()), 4);
        assert!(exec.run_until_stalled(&mut actor_fut).is_pending());
        assert_eq!(out_counter.read().expect("rx lease held"), 1);

        let (w_both, w_both_res, _) = make_pending_write(b"both-held");
        handle.write_tx.send_blocking(w_both).expect("send both write");
        assert!(exec.run_until_stalled(&mut actor_fut).is_pending());
        let both_batch = match exec.run_until_stalled(&mut Box::pin(bulk_in_ep.next_queued_batch()))
        {
            std::task::Poll::Ready(b) => b,
            std::task::Poll::Pending => panic!("expected both TX"),
        };
        assert_eq!(out_counter.read().expect("rx + tx wake both held"), 2);

        exec.set_fake_time(exec.now() + ADB_INTERACTION_TIMEOUT);
        assert!(exec.wake_expired_timers());
        assert!(exec.run_until_stalled(&mut actor_fut).is_pending());
        assert_eq!(out_counter.read().expect("rx lease expired, tx wake still held"), 1);

        bulk_in_ep.complete(clone_vmo_id_request(&both_batch[0]), Ok(()), 9);
        assert!(exec.run_until_stalled(&mut actor_fut).is_pending());
        assert_eq!(w_both_res.take_or_cancel(Ok(())), Ok(9));
        assert_eq!(out_counter.read().expect("tx wake released to zero"), 0);

        // 3. TX halt (IO_NOT_PRESENT) releases TX wake hold immediately so a parked disconnect
        // cannot hold the container awake indefinitely.
        let (w_halt, w_halt_res, _) = make_pending_write(b"halt-me");
        handle.write_tx.send_blocking(w_halt).expect("send halt write");
        assert!(exec.run_until_stalled(&mut actor_fut).is_pending());
        let halt_batch = match exec.run_until_stalled(&mut Box::pin(bulk_in_ep.next_queued_batch()))
        {
            std::task::Poll::Ready(b) => b,
            std::task::Poll::Pending => panic!("expected halt TX"),
        };
        assert_eq!(out_counter.read().expect("tx wake held before halt"), 1);
        bulk_in_ep.complete(
            clone_vmo_id_request(&halt_batch[0]),
            Err(zx::Status::IO_NOT_PRESENT),
            0,
        );
        assert!(exec.run_until_stalled(&mut actor_fut).is_pending());
        assert!(w_halt_res.is_waiting());
        assert_eq!(out_counter.read().expect("tx wake released on halt"), 0);

        // Bounce offline -> online to clear halt, then verify farewell TX drain started without
        // an RX lease holds +1 until wire completion and zeroes on exit.
        adb_stream
            .control_handle()
            .send_on_status_changed(fadb::StatusFlags::empty())
            .expect("send offline");
        adb_stream
            .control_handle()
            .send_on_status_changed(fadb::StatusFlags::ONLINE)
            .expect("send online");
        assert!(exec.run_until_stalled(&mut actor_fut).is_pending());
        assert_eq!(w_halt_res.take_or_cancel(Ok(())), error!(ESHUTDOWN));

        let (farewell, farewell_res, _) = make_pending_write(b"farewell-no-rx-lease");
        handle.write_tx.send_blocking(farewell).expect("send farewell");
        handle.close();
        assert!(exec.run_until_stalled(&mut actor_fut).is_pending());
        let farewell_batch =
            match exec.run_until_stalled(&mut Box::pin(bulk_in_ep.next_queued_batch())) {
                std::task::Poll::Ready(b) => b,
                std::task::Poll::Pending => panic!("expected farewell TX"),
            };
        assert_eq!(farewell_batch.len(), 1);
        assert_eq!(out_counter.read().expect("tx wake held during farewell drain"), 1);

        bulk_in_ep.complete(clone_vmo_id_request(&farewell_batch[0]), Ok(()), 20);
        assert!(exec.run_until_stalled(&mut actor_fut).is_ready());
        assert_eq!(farewell_res.take_or_cancel(Ok(())), Ok(20));
        assert_eq!(out_counter.read().expect("counter zeroed on exit"), 0);
    }
}
