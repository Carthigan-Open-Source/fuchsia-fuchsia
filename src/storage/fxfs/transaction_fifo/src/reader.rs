// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::errors::FifoError;
use crate::header::{
    FIFO_STATE_CLOSED, ReservationBacked, SharedStateWord, TRANSACTION_METADATA_MAX_AMOUNT,
};
use crate::{
    FIFO_CLOSED_SIGNAL, FIFO_READABLE_SIGNAL, FIFO_WRITABLE_SIGNAL, MappedFifoVmo, bincode_options,
};
use bincode::Options;
use serde::de::DeserializeOwned;
use std::fmt;
use std::marker::PhantomData;
#[cfg(test)]
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// A batch of deserialized transactions drained from [`FifoReader`] whose shared-memory
/// `read_ptr` update is deferred until [`FifoReader::commit_batch`] is called.
///
/// Deferring `commit_batch` until after Fxfs commits the transactions and replenishes
/// `available_metadata_space` guarantees that a writer woken from
/// [`crate::FifoWriter::wait_for_room`] immediately observes returned or replenished metadata
/// credits rather than failing with a spurious [`FifoError::NoSpace`].
#[derive(Debug)]
#[must_use = "ReadBatch must be passed to FifoReader::commit_batch (or FifoReader::close on error)"]
pub struct ReadBatch<T> {
    reader_addr: usize,
    old_read_ptr: u16,
    new_read_ptr: u16,
    items: Vec<(u16, T)>,
}

impl<T> ReadBatch<T> {
    /// Returns the number of remaining transactions in this batch.
    pub fn len(&self) -> usize {
        self.items.len()
    }

    /// Returns `true` if no remaining transactions are buffered in this batch.
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Yields `(seq, item)` pairs by value while retaining the batch token for
    /// [`FifoReader::commit_batch`].
    pub fn drain(&mut self) -> std::vec::Drain<'_, (u16, T)> {
        self.items.drain(..)
    }
}

/// Explicit interface for the reader role (Fxfs).
pub struct FifoReader<T> {
    mapping: MappedFifoVmo,
    /// Sequence number up to which Fxfs has drained entries from the ring. Advances in
    /// `drain_batch_up_to` before `read_ptr` in `shared_state` is published by
    /// [`Self::commit_batch`].
    last_known_write_ptr: u16,
    /// Local Fxfs tracking of the reader-owned `layer_seq` field in `shared_state`.
    /// Validated whenever `shared_state` is inspected or updated to detect peer tampering.
    last_known_layer_seq: u32,
    /// Local Fxfs tracking of the last known available metadata space.
    /// Used to detect if an untrusted peer illegally increased the value in shared memory.
    last_known_available_metadata_space: u64,
    /// Whether a [`ReadBatch`] has been drained whose `read_ptr` has not yet been published via
    /// [`Self::commit_batch`].
    has_uncommitted_batch: bool,
    /// Whether the reader has been closed (either cleanly or due to an unrecoverable error).
    closed: bool,
    /// Reusable buffer for copying serialized payloads out of shared memory into private memory
    /// before deserialization without per-slot heap allocations.
    scratch_buf: Vec<u8>,
    #[cfg(test)]
    pub(crate) callback_after_layer_seq_increment: Option<Arc<dyn Fn() + Send + Sync>>,
    #[cfg(test)]
    pub(crate) callback_before_read_ptr_update: Option<Arc<dyn Fn() + Send + Sync>>,
    #[cfg(test)]
    pub(crate) callback_before_cas_attempt: Option<Arc<dyn Fn(usize) + Send + Sync>>,
    _marker: PhantomData<T>,
}

impl<T> fmt::Debug for FifoReader<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FifoReader")
            .field("mapping", &self.mapping)
            .field("last_known_write_ptr", &self.last_known_write_ptr)
            .field("last_known_layer_seq", &self.last_known_layer_seq)
            .field("last_known_available_metadata_space", &self.last_known_available_metadata_space)
            .field("has_uncommitted_batch", &self.has_uncommitted_batch)
            .field("closed", &self.closed)
            .finish()
    }
}

impl<T> FifoReader<T> {
    /// Creates a new reader interface over a zero-initialized `vmo` with the negotiated
    /// `capacity_slots`.
    /// The slot size in bytes is automatically derived from the VMO size and capacity.
    pub fn new(vmo: zx::Vmo, capacity_slots: u32) -> Result<Self, FifoError> {
        let mapping = MappedFifoVmo::new(vmo, capacity_slots)?;
        if mapping.shared_state_atomic().load(Ordering::Acquire) != 0
            || mapping.available_metadata_space_atomic().load(Ordering::Relaxed) != 0
            || mapping.fifo_state_atomic().load(Ordering::Acquire) != 0
        {
            return Err(FifoError::InvalidState);
        }
        Ok(Self {
            mapping,
            last_known_write_ptr: 0,
            last_known_layer_seq: 0,
            last_known_available_metadata_space: 0,
            has_uncommitted_batch: false,
            closed: false,
            scratch_buf: Vec::new(),
            #[cfg(test)]
            callback_after_layer_seq_increment: None,
            #[cfg(test)]
            callback_before_read_ptr_update: None,
            #[cfg(test)]
            callback_before_cas_attempt: None,
            _marker: PhantomData,
        })
    }

    /// Returns a reference to the underlying VMO.
    pub fn vmo(&self) -> &zx::Vmo {
        self.mapping.vmo()
    }

    /// Returns the slot capacity of the FIFO.
    pub fn capacity_slots(&self) -> u32 {
        self.mapping.capacity_slots() as u32
    }

    /// Closes the reader, setting [`FIFO_STATE_CLOSED`] in the shared header and asserting
    /// [`FIFO_CLOSED_SIGNAL`] (`USER_4`) on the shared VMO to wake any blocked waiters.
    pub fn close(&mut self) {
        if self.closed {
            return;
        }
        self.closed = true;
        // `Ordering::Release` ensures all prior reader updates to `shared_state` happen-before a
        // writer observes `FIFO_STATE_CLOSED`; pairs with the `Ordering::Acquire` load in
        // `FifoWriter::is_closed`.
        self.mapping.fifo_state_atomic().fetch_or(FIFO_STATE_CLOSED, Ordering::Release);
        let _ = self.vmo().signal(zx::Signals::empty(), FIFO_CLOSED_SIGNAL);
    }

    /// Returns the maximum number of CAS attempts allowed before assuming an adversarial peer is
    /// causing livelock. An honest peer can legitimately mutate state at most `capacity_slots`
    /// times while `read_ptr` and `layer_seq` remain fixed, so `capacity_slots + 1` strong CAS
    /// attempts must eventually succeed unless a peer interferes unboundedly.
    fn max_cas_attempts(&self) -> usize {
        self.mapping.capacity_slots() + 1
    }

    #[cfg(test)]
    #[inline]
    fn before_cas_attempt(&self, attempt: usize) {
        if let Some(cb) = &self.callback_before_cas_attempt {
            cb(attempt);
        }
    }

    #[cfg(not(test))]
    #[inline]
    fn before_cas_attempt(&self, _attempt: usize) {}

    fn try_update_atomic_bounded(
        &self,
        atomic: &AtomicU64,
        success_order: Ordering,
        failure_order: Ordering,
        f: impl Fn(u64) -> Option<u64>,
    ) -> Result<(u64, u64), FifoError> {
        let max_attempts = self.max_cas_attempts();
        let mut current = atomic.load(failure_order);
        for attempt in 0..max_attempts {
            let next = f(current).ok_or(FifoError::InvalidState)?;
            self.before_cas_attempt(attempt);
            match atomic.compare_exchange(current, next, success_order, failure_order) {
                Ok(prev) => return Ok((prev, next)),
                Err(actual) => current = actual,
            }
        }
        Err(FifoError::InvalidState)
    }

    /// Returns `true` if the FIFO has been closed.
    pub fn is_closed(&self) -> bool {
        self.closed
    }

    /// Returns the current reader-tracked `layer_seq` value.
    pub fn layer_seq(&self) -> u32 {
        self.last_known_layer_seq
    }

    /// Returns the current available metadata space as observed in shared memory.
    pub fn available_metadata_space(&self) -> u64 {
        // `Ordering::Relaxed` suffices: `available_metadata_space` is a standalone credit counter
        // that does not guard any auxiliary shared memory. At tamper-check sites after draining,
        // the writer's prior `reserve_metadata_space` decrement already happened-before this load
        // via the `AcqRel`/`Acquire` synchronization on `shared_state`.
        self.mapping.available_metadata_space_atomic().load(Ordering::Relaxed)
    }

    /// Returns the last known available metadata space tracked locally by Fxfs.
    pub fn last_known_available_metadata_space(&self) -> u64 {
        self.last_known_available_metadata_space
    }

    /// Sets the available metadata space to an exact value and updates local tracking.
    pub fn set_available_metadata_space(&mut self, amount: u64) {
        self.last_known_available_metadata_space = amount;
        // `Ordering::Relaxed` suffices: initializes the standalone credit balance before sharing
        // the VMO (or in single-threaded test setup) and guards no auxiliary shared memory.
        self.mapping.available_metadata_space_atomic().store(amount, Ordering::Relaxed);
    }

    /// Adds `amount` of metadata space back into shared memory.
    ///
    /// Fails with [`FifoError::InvalidState`] and closes the FIFO if the stored value in shared
    /// memory exceeds `last_known_available_metadata_space` (peer tampering) or if bounded strong
    /// CAS retries are exhausted (peer livelock).
    pub fn add_available_metadata_space(&mut self, amount: u64) -> Result<u64, FifoError> {
        if self.is_closed() {
            return Err(FifoError::BadState);
        }
        let atomic = self.mapping.available_metadata_space_atomic();
        let last_known = self.last_known_available_metadata_space;
        // `Ordering::Relaxed` suffices for both the initial load and the CAS loop: this atomically
        // replenishes a standalone credit counter concurrently with
        // `FifoWriter::reserve_metadata_space` without guarding auxiliary shared memory, and prior
        // consumed reservations already happened-before this call via `shared_state`.
        let (_, new_val) = self
            .try_update_atomic_bounded(atomic, Ordering::Relaxed, Ordering::Relaxed, |current| {
                // Tampering check: The volume peer can ONLY decrease metadata space by reserving it.
                // It can NEVER legally increase metadata space!
                (current <= last_known).then(|| current.saturating_add(amount))
            })
            .inspect_err(|_| self.close())?;
        self.last_known_available_metadata_space =
            self.last_known_available_metadata_space.saturating_add(amount);
        Ok(new_val)
    }

    /// Returns `true` if the FIFO is open and a [`ReadBatch`] has been drained whose `read_ptr`
    /// has not yet been published via [`Self::commit_batch`].
    pub fn has_uncommitted_batch(&self) -> bool {
        !self.closed && self.has_uncommitted_batch
    }

    /// Returns the number of undrained transactions waiting in the FIFO.
    ///
    /// Note that entries already drained into an uncommitted [`ReadBatch`] are not included in
    /// this count; check [`Self::has_uncommitted_batch`] as well when determining whether all
    /// FIFO work has been committed.
    pub fn pending_transactions_count(&self) -> usize {
        // `Ordering::Acquire` pairs with the `Ordering::AcqRel` `write_ptr` increment in
        // `FifoWriter::write_transaction` (and any intervening RMW release sequence on
        // `shared_state`).
        let current = SharedStateWord(self.mapping.shared_state_atomic().load(Ordering::Acquire));
        let pending = current.write_ptr().wrapping_sub(self.last_known_write_ptr);
        pending as usize
    }

    /// Waits asynchronously until new transactions arrive ([`FIFO_READABLE_SIGNAL`]) or the FIFO
    /// is closed ([`FIFO_CLOSED_SIGNAL`]).
    ///
    /// # Errors
    ///
    /// Returns [`FifoError::BadState`] if the reader is already closed,
    /// [`FifoError::InvalidBatchState`] if an uncommitted [`ReadBatch`] is active (waiting while
    /// `read_ptr` lags `write_ptr` could clear [`FIFO_READABLE_SIGNAL`] and hang because writers
    /// skip signaling when `!old_state.is_empty()`), or [`FifoError::Vmo`] if signaling/waiting
    /// fails.
    pub async fn wait_for_data(&self) -> Result<(), FifoError> {
        if self.is_closed() {
            return Err(FifoError::BadState);
        }
        if self.has_uncommitted_batch {
            return Err(FifoError::InvalidBatchState);
        }
        loop {
            if self.pending_transactions_count() > 0 {
                return Ok(());
            }
            self.vmo().signal(FIFO_READABLE_SIGNAL, zx::Signals::empty())?;
            if self.pending_transactions_count() > 0 {
                // Re-assert `FIFO_READABLE_SIGNAL` in case another concurrent waiter cleared or
                // is about to await `OnSignals` on `&self`.
                self.vmo().signal(zx::Signals::empty(), FIFO_READABLE_SIGNAL)?;
                return Ok(());
            }
            let signals = fuchsia_async::OnSignals::new(
                self.vmo(),
                FIFO_READABLE_SIGNAL | FIFO_CLOSED_SIGNAL,
            )
            .await?;
            if signals.contains(FIFO_CLOSED_SIGNAL) && self.pending_transactions_count() == 0 {
                return Ok(());
            }
        }
    }
}

impl<T: DeserializeOwned + ReservationBacked> FifoReader<T> {
    fn read_item_from_slot(&mut self, slot_idx: usize) -> Result<T, FifoError> {
        let slot_slice = self.mapping.slot_slice(slot_idx);
        let raw_len = slot_slice.read::<u32>().ok_or(FifoError::InvalidConfiguration)?;
        let payload_len = u32::from_le(raw_len) as usize;
        if payload_len.checked_add(4).is_none_or(|total| total > self.mapping.slot_size_bytes()) {
            return Err(FifoError::InvalidConfiguration);
        }
        self.scratch_buf.clear();
        slot_slice.subslice(4..4 + payload_len).append_to(&mut self.scratch_buf);
        bincode_options()
            .with_limit(payload_len as u64)
            .deserialize(&self.scratch_buf)
            .map_err(|_| FifoError::InvalidConfiguration)
    }

    /// Validates `shared_state` on entry to a drain operation and returns the pending item count.
    fn load_and_validate_pending(&self) -> Result<u16, FifoError> {
        if self.has_uncommitted_batch {
            return Err(FifoError::InvalidBatchState);
        }
        // `Ordering::Acquire` ensures all of the peer's slot payload writes and credit
        // reservations in shared memory happen-before our subsequent slot reads and tamper check;
        // pairs with the `Ordering::AcqRel` `write_ptr` update in `FifoWriter::write_transaction`
        // (preserved across any intervening RMW release sequence on `shared_state`).
        let current = SharedStateWord(self.mapping.shared_state_atomic().load(Ordering::Acquire));
        if current.read_ptr() != self.last_known_write_ptr
            || current.layer_seq() != self.last_known_layer_seq
        {
            return Err(FifoError::InvalidState);
        }
        let pending = current.write_ptr().wrapping_sub(self.last_known_write_ptr);
        if (pending as usize) > self.mapping.capacity_slots() {
            return Err(FifoError::InvalidState);
        }
        Ok(pending)
    }

    /// Drains all entries in `self.last_known_write_ptr .. target_write_ptr` into an owned
    /// [`ReadBatch`], enforcing per-item metadata reservations and updating
    /// `self.last_known_available_metadata_space` and `self.last_known_write_ptr` while deferring
    /// the shared-memory `read_ptr` update until [`Self::commit_batch`].
    fn drain_batch_up_to(&mut self, target_write_ptr: u16) -> Result<ReadBatch<T>, FifoError> {
        debug_assert!(!self.has_uncommitted_batch);
        let start_ptr = self.last_known_write_ptr;
        let pending = target_write_ptr.wrapping_sub(start_ptr);
        let capacity_slots = self.mapping.capacity_slots();
        let mut items = Vec::with_capacity(pending as usize);
        let mut reserved_consumed = 0u64;
        for i in 0..pending {
            let seq = start_ptr.wrapping_add(i);
            let slot_idx = (seq as usize) % capacity_slots;
            let item = self.read_item_from_slot(slot_idx)?;
            if item.needs_reservation() {
                if self.last_known_available_metadata_space.saturating_sub(reserved_consumed)
                    < TRANSACTION_METADATA_MAX_AMOUNT
                {
                    return Err(FifoError::InvalidState);
                }
                reserved_consumed += TRANSACTION_METADATA_MAX_AMOUNT;
            }
            items.push((seq, item));
        }

        self.last_known_available_metadata_space =
            self.last_known_available_metadata_space.saturating_sub(reserved_consumed);
        if self.available_metadata_space() > self.last_known_available_metadata_space {
            return Err(FifoError::InvalidState);
        }

        self.last_known_write_ptr = target_write_ptr;
        self.has_uncommitted_batch = true;
        Ok(ReadBatch {
            reader_addr: self.mapping.mapped_addr,
            old_read_ptr: start_ptr,
            new_read_ptr: target_write_ptr,
            items,
        })
    }

    /// Atomically publishes `new_read_ptr` in `shared_state`, signaling [`FIFO_WRITABLE_SIGNAL`]
    /// when slots are freed from a full ring and [`FIFO_READABLE_SIGNAL`] when unread entries
    /// remain after `new_read_ptr`.
    fn advance_read_ptr(&self, old_read_ptr: u16, new_read_ptr: u16) -> Result<(), FifoError> {
        #[cfg(test)]
        if let Some(cb) = &self.callback_before_read_ptr_update {
            cb();
        }

        let consumed_pending = new_read_ptr.wrapping_sub(old_read_ptr);
        let expected_layer_seq = self.last_known_layer_seq;
        let capacity_slots = self.capacity_slots();

        // Atomically update `read_ptr` via bounded strong CAS without clobbering any concurrent
        // `write_ptr` updates made by the peer during our draining loop.
        // `Ordering::Release` on success ensures both our `read_item_from_slot` reads and any
        // preceding `add_available_metadata_space` credit replenishments happen-before a woken
        // writer observes room (`Ordering::Acquire` in `FifoWriter::has_room` and
        // `FifoWriter::write_transaction`) and reserves metadata space or overwrites reclaimed
        // slots. `Ordering::Relaxed` suffices for `failure_order` since no slot memory is read
        // from failed/retried loads.
        let (prev_raw, _) = self.try_update_atomic_bounded(
            self.mapping.shared_state_atomic(),
            Ordering::Release,
            Ordering::Relaxed,
            |raw| {
                SharedStateWord(raw)
                    .try_advance_read_ptr(
                        old_read_ptr,
                        expected_layer_seq,
                        new_read_ptr,
                        capacity_slots,
                    )
                    .map(|w| w.0)
            },
        )?;
        let prev_state = SharedStateWord(prev_raw);
        let mut signals = zx::Signals::empty();
        if consumed_pending > 0 && prev_state.is_full(capacity_slots) {
            signals |= FIFO_WRITABLE_SIGNAL;
        }
        if prev_state.write_ptr() != new_read_ptr {
            // While `read_ptr` lagged `last_known_write_ptr` (during an uncommitted `ReadBatch`),
            // a writer appending new items saw `!old_state.is_empty()` and skipped signaling
            // `FIFO_READABLE_SIGNAL`. Re-assert it here so a sleeping consumer loop cannot miss
            // those items.
            signals |= FIFO_READABLE_SIGNAL;
        }
        if !signals.is_empty() {
            self.vmo().signal(zx::Signals::empty(), signals)?;
        }
        Ok(())
    }

    /// Scans the `pending` slots starting at `self.last_known_write_ptr` and returns `true` if any
    /// deserialized item satisfies `predicate`.
    ///
    /// Does not buffer items across the scan; callers must independently validate every record
    /// read during the subsequent drain pass.
    fn any_pending_matches<P>(&mut self, pending: u16, mut predicate: P) -> Result<bool, FifoError>
    where
        P: FnMut(&T) -> bool,
    {
        let capacity_slots = self.mapping.capacity_slots();
        for i in 0..pending {
            let seq = self.last_known_write_ptr.wrapping_add(i);
            let slot_idx = (seq as usize) % capacity_slots;
            if predicate(&self.read_item_from_slot(slot_idx)?) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn drain_batch_inner<P>(
        &mut self,
        max_items: usize,
        predicate: Option<P>,
    ) -> Result<Option<ReadBatch<T>>, FifoError>
    where
        P: FnMut(&T) -> bool,
    {
        let pending = self.load_and_validate_pending()?;
        if pending == 0 || max_items == 0 {
            return Ok(None);
        }
        if let Some(predicate) = predicate
            && !self.any_pending_matches(pending, predicate)?
        {
            return Ok(None);
        }
        let count = (pending as usize).min(max_items) as u16;
        let batch_write_ptr = self.last_known_write_ptr.wrapping_add(count);
        self.drain_batch_up_to(batch_write_ptr).map(Some)
    }

    /// Drains up to `max_items` pending transactions into an owned [`ReadBatch`] without advancing
    /// `read_ptr` in shared memory yet.
    ///
    /// Returns `Ok(None)` if no transactions are pending or `max_items == 0`.
    /// When `Ok(Some(batch))` is returned, the caller must commit the transactions, replenish any
    /// metadata credits, and invoke [`Self::commit_batch`] (or [`Self::close`] on error).
    ///
    /// # Errors
    ///
    /// Returns [`FifoError::BadState`] if the reader is already closed. On any other error
    /// ([`FifoError::InvalidBatchState`] if an uncommitted batch is already active,
    /// [`FifoError::InvalidState`] for peer tampering, or [`FifoError::InvalidConfiguration`] for
    /// a corrupt slot payload), this method closes the FIFO before returning the error.
    pub fn drain_batch(&mut self, max_items: usize) -> Result<Option<ReadBatch<T>>, FifoError> {
        if self.is_closed() {
            return Err(FifoError::BadState);
        }
        self.drain_batch_inner(max_items, None::<fn(&T) -> bool>).inspect_err(|_| self.close())
    }

    /// Drains up to `max_items` pending transactions into an owned [`ReadBatch`] if at least one
    /// currently pending transaction satisfies `predicate`, without advancing `read_ptr` in shared
    /// memory yet.
    ///
    /// Returns `Ok(None)` if no transactions are pending, `max_items == 0`, or no pending
    /// transaction satisfies `predicate`. When a match occurs at index `>= max_items`, the first
    /// `max_items` prefix entries are drained in FIFO order so callers can invoke this method in a
    /// bounded loop until it returns `Ok(None)`.
    ///
    /// Note that `predicate` is strictly an optimization hint to avoid draining when no relevant
    /// transactions are pending. Pending slots are re-read from shared memory when constructing
    /// [`ReadBatch`], so callers **must** independently validate every single record in the
    /// returned batch and must **not** assume `predicate` performed any validation.
    ///
    /// # Errors
    ///
    /// Returns [`FifoError::BadState`] if the reader is already closed. On any other error
    /// ([`FifoError::InvalidBatchState`] if an uncommitted batch is already active,
    /// [`FifoError::InvalidState`] for peer tampering, or [`FifoError::InvalidConfiguration`] for
    /// a corrupt slot payload), this method closes the FIFO before returning the error.
    pub fn drain_batch_if_any_match<P>(
        &mut self,
        max_items: usize,
        predicate: P,
    ) -> Result<Option<ReadBatch<T>>, FifoError>
    where
        P: FnMut(&T) -> bool,
    {
        if self.is_closed() {
            return Err(FifoError::BadState);
        }
        self.drain_batch_inner(max_items, Some(predicate)).inspect_err(|_| self.close())
    }

    /// Atomically increments `layer_seq` in `shared_state` and drains all transactions committed
    /// up to that exact linearization point into an owned [`ReadBatch`], without advancing
    /// `read_ptr` in shared memory yet.
    ///
    /// The caller must apply the batch to the current mutable layer, seal the layer, replenish any
    /// metadata credits, and then call [`Self::commit_batch`]. If any step fails before
    /// [`Self::commit_batch`], the caller **must** call [`Self::close`].
    ///
    /// # Errors
    ///
    /// Returns [`FifoError::BadState`] if the reader is already closed. On any other error
    /// ([`FifoError::InvalidBatchState`] if an uncommitted batch is already active,
    /// [`FifoError::InvalidState`] for peer tampering, or [`FifoError::InvalidConfiguration`] for
    /// a corrupt slot payload), this method closes the FIFO before returning the error.
    pub fn seal_layer_and_drain(&mut self) -> Result<(u32, ReadBatch<T>), FifoError> {
        if self.is_closed() {
            return Err(FifoError::BadState);
        }
        self.seal_layer_and_drain_inner().inspect_err(|_| self.close())
    }

    fn seal_layer_and_drain_inner(&mut self) -> Result<(u32, ReadBatch<T>), FifoError> {
        if self.has_uncommitted_batch {
            return Err(FifoError::InvalidBatchState);
        }
        // 1. Atomically increment `layer_seq` and capture `write_ptr` at the exact linearization
        // point. `Ordering::AcqRel` on success pairs with the `Ordering::AcqRel` `write_ptr` RMW
        // in `FifoWriter::write_transaction`: the `Acquire` half ensures the peer's slot payload
        // writes and credit reservations up to `captured_write_ptr` happen-before our slot reads
        // and tamper check, while the `Release` half publishes the incremented `layer_seq` to
        // subsequent writer commits. `Ordering::Relaxed` suffices for `failure_order` since no slot
        // memory is read if the CAS retries or fails.
        let old_read_ptr = self.last_known_write_ptr;
        let expected_layer_seq = self.last_known_layer_seq;
        let capacity_slots = self.capacity_slots();
        let (old_raw, _) = self.try_update_atomic_bounded(
            self.mapping.shared_state_atomic(),
            Ordering::AcqRel,
            Ordering::Relaxed,
            |raw| {
                SharedStateWord(raw)
                    .try_seal_layer(old_read_ptr, expected_layer_seq, capacity_slots)
                    .map(|w| w.0)
            },
        )?;
        let old_state = SharedStateWord(old_raw);
        let captured_write_ptr = old_state.write_ptr();
        let new_layer_seq = expected_layer_seq.wrapping_add(1);
        self.last_known_layer_seq = new_layer_seq;

        #[cfg(test)]
        if let Some(cb) = &self.callback_after_layer_seq_increment {
            cb();
        }

        // 2. Drain all pending entries up to `captured_write_ptr` for Fxfs's current mutable
        // layer. Any mutations pushed by the peer AFTER step 1 observed
        // `layer_seq == new_layer_seq` on their atomic update and were committed into
        // `new_layer_seq` on the volume side; they remain in the ring to be drained into
        // `new_layer_seq` after the caller seals the current layer and calls `commit_batch`.
        let batch = self.drain_batch_up_to(captured_write_ptr)?;
        Ok((new_layer_seq, batch))
    }

    /// Publishes `batch`'s `new_read_ptr` in shared memory, signaling [`FIFO_WRITABLE_SIGNAL`] if
    /// the FIFO was previously full and [`FIFO_READABLE_SIGNAL`] if additional unread entries
    /// arrived while the batch was uncommitted.
    ///
    /// # Errors
    ///
    /// Returns [`FifoError::BadState`] if the reader is already closed. On any other error
    /// ([`FifoError::InvalidBatchState`] if no matching uncommitted batch is active,
    /// [`FifoError::InvalidState`] if the peer tampered with `shared_state`, or
    /// [`FifoError::Vmo`] if signaling failed), this method closes the FIFO before returning the
    /// error.
    pub fn commit_batch(&mut self, batch: ReadBatch<T>) -> Result<(), FifoError> {
        if self.is_closed() {
            return Err(FifoError::BadState);
        }
        if !self.has_uncommitted_batch
            || batch.reader_addr != self.mapping.mapped_addr
            || batch.new_read_ptr != self.last_known_write_ptr
        {
            self.close();
            return Err(FifoError::InvalidBatchState);
        }
        self.has_uncommitted_batch = false;
        self.advance_read_ptr(batch.old_read_ptr, batch.new_read_ptr).inspect_err(|_| self.close())
    }

    /// Atomically increments `layer_seq` in the shared state word and returns the new `layer_seq`.
    #[cfg(test)]
    pub(crate) fn increment_layer_seq(&mut self) -> u32 {
        // `Ordering::Release` publishes the incremented `layer_seq` to the `Ordering::AcqRel`
        // `write_ptr` RMW in `FifoWriter::write_transaction` (and preserves active release
        // sequences on `shared_state`). `Ordering::Relaxed` suffices for `fetch_order` since this
        // method reads no slot memory.
        let old_state = SharedStateWord(self.mapping.shared_state_atomic().update(
            Ordering::Release,
            Ordering::Relaxed,
            |val| SharedStateWord(val).with_incremented_layer_seq().0,
        ));
        let new_layer_seq = old_state.layer_seq().wrapping_add(1);
        self.last_known_layer_seq = new_layer_seq;
        new_layer_seq
    }

    #[cfg(test)]
    pub(crate) fn set_initial_sequence_for_test(&mut self, write_ptr: u16, layer_seq: u32) {
        self.last_known_write_ptr = write_ptr;
        self.last_known_layer_seq = layer_seq;
    }
}
