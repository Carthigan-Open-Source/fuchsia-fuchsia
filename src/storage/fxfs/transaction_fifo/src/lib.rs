// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Safe, decoupled shared-VMO FIFO (`transaction_fifo`) library for passing metadata transactions
//! between an external volume and the Fxfs filesystem.
//!
//! # Overview
//!
//! The transaction FIFO provides a zero-IPC, high-throughput channel over a shared Zircon VMO
//! to stream filesystem mutations from a client volume (the writer) to the Fxfs host filesystem
//! (the reader).
//!
//! To prevent Undefined Behavior when accessing shared memory that may be concurrently read or
//! modified by an untrusted peer, this crate strictly uses `storage_ptr_slice::PtrByteSlice` and
//! `storage_ptr_slice::MutPtrByteSlice` rather than standard Rust slices (`&[u8]` / `&mut [u8]`).
//!
//! # VMO Layout and Format
//!
//! The VMO consists of a 64-byte control header followed by an array of fixed-size slots:
//!
//! ```text
//! +-----------------------------------------------------------------------------------+
//! | Offset 0..8   | shared_state (AtomicU64: read_ptr: u16, write_ptr: u16, layer_seq: u32) |
//! +-----------------------------------------------------------------------------------+
//! | Offset 8..16  | available_metadata_space (AtomicU64: reserved byte balance)       |
//! +-----------------------------------------------------------------------------------+
//! | Offset 16..24 | fifo_state (AtomicU64: FIFO_STATE_CLOSED flag)                    |
//! +-----------------------------------------------------------------------------------+
//! | Offset 24..64 | Reserved padding (cacheline alignment)                            |
//! +-----------------------------------------------------------------------------------+
//! | Offset 64..   | Slot 0: [payload_len: u32 (4B)][serialized transaction bytes...]  |
//! |               | Slot 1: [payload_len: u32 (4B)][serialized transaction bytes...]  |
//! |               | ...                                                               |
//! |               | Slot N-1                                                          |
//! +-----------------------------------------------------------------------------------+
//! ```
//!
//! - **`shared_state` (`AtomicU64`)**:
//!   - Bits 0..16: `read_ptr` (16-bit sequence number). Updated by [`FifoReader`] as items are
//!     consumed.
//!   - Bits 16..32: `write_ptr` (16-bit sequence number). Updated by [`FifoWriter`] as items are
//!     published.
//!   - Bits 32..64: `layer_seq` (32-bit counter). Incremented by [`FifoReader`] during compaction
//!     when sealing a mutable layer file.
//! - **`available_metadata_space` (`AtomicU64`)**:
//!   - Tracks available reserved metadata space. Replenished by Fxfs and decremented by the writer
//!     for reservation-backed transactions. The reader validates that the peer never illegally
//!     increments this value.
//! - **`fifo_state` (`AtomicU64`)**:
//!   - Tracks lifecycle flags such as [`FIFO_STATE_CLOSED`] so writers can observe a closed
//!     FIFO directly in shared memory without polling kernel VMO signals.
//! - **Slots Region**:
//!   - Contains a power-of-two number of slots (`capacity_slots`, capped at [`MAX_CAPACITY_SLOTS`]
//!     = 32,768 to prevent 16-bit sequence number aliasing).
//!   - Each slot begins with a 4-byte little-endian payload length followed by the serialized
//!     data (e.g. bincode-encoded [`WireTransaction`]).
//!
//! # Sequence Numbers and Serialization
//!
//! - `read_ptr` and `write_ptr` are wrapping 16-bit sequence numbers. The number of pending
//!   transactions is computed modulo `0x10000` via `write_ptr.wrapping_sub(read_ptr)`.
//! - Slots are indexed via modular arithmetic: `(seq as usize) % capacity_slots`. Because
//!   `capacity_slots` is a power of two, sequence numbers naturally wrap without discontinuous
//!   slot index jumps.
//! - Packing `read_ptr`, `write_ptr`, and `layer_seq` into a single 64-bit atomic word allows
//!   reader and writer to perform atomic compare-and-swap (bounded strong CAS / `update`)
//!   operations with Acquire/Release memory ordering, guaranteeing consistent snapshots across
//!   concurrent reads and writes.
//!
//! # Writer Role ([`FifoWriter`])
//!
//! 1. Checks `fifo_state` (`FIFO_STATE_CLOSED`) and available capacity in `shared_state`: if
//!    closed, fails with `FifoError::BadState`; if `write_ptr.wrapping_sub(read_ptr) ==
//!    capacity_slots`, fails with `FifoError::Full`. Writers can block on room using
//!    `FifoWriter::wait_for_room()`, which waits on [`FIFO_WRITABLE_SIGNAL`] and
//!    [`FIFO_CLOSED_SIGNAL`].
//! 2. Reserves metadata space from `available_metadata_space` if the transaction requires a
//!    reservation ([`ReservationBacked::needs_reservation`]).
//! 3. Writes the serialized payload and 4-byte length prefix to `slot_idx`.
//! 4. Atomically increments `write_ptr` in `shared_state` with `AcqRel` ordering, publishing the
//!    transaction and snapshotting the current `layer_seq`.
//! 5. If the FIFO was previously empty, signals [`FIFO_READABLE_SIGNAL`] on the VMO to wake the
//!    reader.
//! 6. Returns [`CommitResult`]: if `layer_seq` advanced since the last commit, reports
//!    `new_layer_seq` and `layers_sealed` so the client volume can seal its local in-memory layer.
//!
//! # Reader Role ([`FifoReader`])
//!
//! 1. Waits on [`FIFO_READABLE_SIGNAL`] when the FIFO is empty.
//! 2. Drains pending commands into a [`ReadBatch`], deserializing payloads safely from shared
//!    memory while deferring the shared `read_ptr` update.
//! 3. Commits the batch, replenishes metadata credits, and calls [`FifoReader::commit_batch`] to
//!    advance `read_ptr` with `Release` ordering (signaling [`FIFO_WRITABLE_SIGNAL`] if full and
//!    re-asserting [`FIFO_READABLE_SIGNAL`] if new entries arrived).
//! 4. **Compaction and Layer Sealing ([`FifoReader::seal_layer_and_drain`])**:
//!    - Atomically increments `layer_seq` and drains all entries up to that linearization point
//!      into a [`ReadBatch`].
//!    - Applies the batch to the current mutable layer, seals the layer, and calls
//!      [`FifoReader::commit_batch`]. Entries committed after the linearization point observed
//!      the incremented `layer_seq` and will be drained into the new layer.
//!
//! # Formal Model
//!
//! A best-effort standalone TLA+ design model of this protocol (honest safety/liveness and
//! adversarial shared-VMO peer containment) lives in `formal/TransactionFifo.tla`. See
//! `formal/README.md` for the Rust-to-TLA+ mapping table and optional instructions for running TLC
//! locally.

mod errors;
mod header;
mod reader;
mod writer;

use bitflags::bitflags;
pub use errors::FifoError;
pub use fxfs::object_store::AttributeId;
use fxfs::object_store::transaction::{Mutation, Transaction};
pub use header::{
    FIFO_STATE_CLOSED, FIFO_STATE_OFFSET, HEADER_SIZE, MAX_CAPACITY_SLOTS, METADATA_SPACE_OFFSET,
    ReservationBacked, SharedStateWord, TRANSACTION_METADATA_MAX_AMOUNT,
};
pub use reader::{FifoReader, ReadBatch};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use storage_ptr_slice::{MutPtrByteSlice, PtrByteSlice};
pub use writer::{CommitResult, FifoWriter};

/// Signal asserted when the FIFO has data available to read.
pub const FIFO_READABLE_SIGNAL: zx::Signals = zx::Signals::USER_0;
/// Signal asserted when the FIFO has room for writes.
pub const FIFO_WRITABLE_SIGNAL: zx::Signals = zx::Signals::USER_1;
/// Signal asserted when the FIFO is closed due to shutdown or an unrecoverable error.
pub const FIFO_CLOSED_SIGNAL: zx::Signals = zx::Signals::USER_4;

bitflags! {
    /// Bitmask of flags for [`WireTransaction`].
    #[derive(
        Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
    )]
    #[serde(transparent)]
    pub struct WireTransactionFlags: u32 {
        /// Indicates that this transaction borrows metadata space directly from Fxfs's
        /// global metadata reservation (for operations like unlink or truncate/shrink
        /// that do not increase net space usage after compaction).
        const BORROW_METADATA = 1 << 0;
    }
}

/// `WireTransaction` is the concrete, serializable transaction structure passed over `FifoWriter`.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct WireTransaction {
    /// Bitmask of transaction flags (e.g. [`WireTransactionFlags::BORROW_METADATA`]).
    pub flags: WireTransactionFlags,
    /// Ordered mutations to apply in this transaction.
    pub mutations: Vec<Mutation>,
}

impl WireTransaction {
    /// Returns `true` if this transaction borrows metadata space from the global metadata
    /// reservation (corresponding to Fxfs `MetadataReservation::Borrowed`) rather than consuming
    /// a new per-transaction metadata reservation.
    // TODO(https://fxbug.dev/578104735): Think about preventing misuse of borrowing.
    pub fn borrow_metadata_space(&self) -> bool {
        self.flags.contains(WireTransactionFlags::BORROW_METADATA)
    }
}

impl ReservationBacked for WireTransaction {
    fn needs_reservation(&self) -> bool {
        !self.borrow_metadata_space()
    }
}

impl From<&Transaction<'_>> for WireTransaction {
    fn from(transaction: &Transaction<'_>) -> Self {
        let mut flags = WireTransactionFlags::empty();
        if transaction.metadata_reservation.is_borrowed() {
            flags |= WireTransactionFlags::BORROW_METADATA;
        }
        let mutations = transaction.mutations().iter().map(|m| m.mutation.clone()).collect();
        Self { flags, mutations }
    }
}

/// A command sent over the remote-volume transaction FIFO.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub enum WireCommand {
    /// A metadata transaction to validate and commit to the object store.
    Transaction(WireTransaction),
    /// Queues a graveyarded object or out-of-line extended attribute to be purged asynchronously
    /// once all active VMO children and in-flight operations have completed.
    Purge {
        object_id: u64,
        /// When `None`, tombstones the entire object (`GraveyardEntry`).
        /// When `Some(attribute_id)`, tombstones a single out-of-line extended attribute
        /// (`GraveyardAttributeEntry`).
        attribute_id: Option<AttributeId>,
    },
}

impl ReservationBacked for WireCommand {
    fn needs_reservation(&self) -> bool {
        match self {
            Self::Transaction(tx) => tx.needs_reservation(),
            Self::Purge { .. } => false,
        }
    }
}

impl From<WireTransaction> for WireCommand {
    fn from(tx: WireTransaction) -> Self {
        Self::Transaction(tx)
    }
}

/// Returns the canonical bincode configuration shared by [`FifoWriter`] and [`FifoReader`]
/// (fixed-width integer encoding, rejecting trailing bytes).
#[inline]
pub(crate) fn bincode_options() -> impl bincode::Options {
    use bincode::Options;
    bincode::DefaultOptions::new().with_fixint_encoding()
}

/// Shared RAII wrapper around the VMAR-mapped FIFO VMO, header atomics, and slot byte slices.
pub(crate) struct MappedFifoVmo {
    vmo: Arc<zx::Vmo>,
    mapped_addr: usize,
    mapped_size: usize,
    capacity_slots: usize,
    slot_size_bytes: usize,
}

impl fmt::Debug for MappedFifoVmo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MappedFifoVmo")
            .field("vmo", &self.vmo)
            .field("mapped_addr", &self.mapped_addr)
            .field("mapped_size", &self.mapped_size)
            .field("capacity_slots", &self.capacity_slots)
            .field("slot_size_bytes", &self.slot_size_bytes)
            .finish()
    }
}

impl MappedFifoVmo {
    pub(crate) fn new(vmo: zx::Vmo, capacity_slots: u32) -> Result<Self, FifoError> {
        if !capacity_slots.is_power_of_two()
            || capacity_slots == 0
            || capacity_slots > MAX_CAPACITY_SLOTS
        {
            return Err(FifoError::InvalidConfiguration);
        }
        let capacity_slots = capacity_slots as usize;
        let vmo_size = vmo.get_size()? as usize;
        if vmo_size <= HEADER_SIZE {
            return Err(FifoError::InvalidConfiguration);
        }
        let slot_size_bytes = (vmo_size - HEADER_SIZE) / capacity_slots;
        if slot_size_bytes < 4 {
            return Err(FifoError::InvalidConfiguration);
        }
        let mapped_addr = fuchsia_runtime::vmar_root_self().map(
            0,
            &vmo,
            0,
            vmo_size,
            zx::VmarFlags::PERM_READ
                | zx::VmarFlags::PERM_WRITE
                | zx::VmarFlags::REQUIRE_NON_RESIZABLE,
        )?;
        Ok(Self {
            vmo: Arc::new(vmo),
            mapped_addr,
            mapped_size: vmo_size,
            capacity_slots,
            slot_size_bytes,
        })
    }

    #[inline]
    pub(crate) fn vmo(&self) -> &zx::Vmo {
        &self.vmo
    }

    #[inline]
    pub(crate) fn vmo_arc(&self) -> Arc<zx::Vmo> {
        Arc::clone(&self.vmo)
    }

    #[inline]
    pub(crate) fn capacity_slots(&self) -> usize {
        self.capacity_slots
    }

    #[inline]
    pub(crate) fn slot_size_bytes(&self) -> usize {
        self.slot_size_bytes
    }

    #[inline]
    pub(crate) fn shared_state_atomic(&self) -> &AtomicU64 {
        // SAFETY: `mapped_addr` is page-aligned and points to offset 0 of a valid RW VMAR mapping
        // of size `mapped_size > HEADER_SIZE` that outlives `&self`.
        unsafe { AtomicU64::from_ptr(self.mapped_addr as *mut u64) }
    }

    #[inline]
    pub(crate) fn available_metadata_space_atomic(&self) -> &AtomicU64 {
        // SAFETY: `mapped_addr + METADATA_SPACE_OFFSET` (offset 8) is 8-byte aligned and within
        // the `HEADER_SIZE` (64-byte) header of our valid RW VMAR mapping.
        unsafe { AtomicU64::from_ptr((self.mapped_addr + METADATA_SPACE_OFFSET) as *mut u64) }
    }

    #[inline]
    pub(crate) fn fifo_state_atomic(&self) -> &AtomicU64 {
        // SAFETY: `mapped_addr + FIFO_STATE_OFFSET` (offset 16) is 8-byte aligned and within
        // the `HEADER_SIZE` (64-byte) header of our valid RW VMAR mapping.
        unsafe { AtomicU64::from_ptr((self.mapped_addr + FIFO_STATE_OFFSET) as *mut u64) }
    }

    #[inline]
    pub(crate) fn slot_slice(&self, slot_idx: usize) -> PtrByteSlice<'_> {
        assert!(slot_idx < self.capacity_slots);
        let slot_offset = HEADER_SIZE + slot_idx * self.slot_size_bytes;
        let ptr = (self.mapped_addr + slot_offset) as *const u8;
        let raw_slice = std::ptr::slice_from_raw_parts(ptr, self.slot_size_bytes);
        // SAFETY: `raw_slice` covers `self.slot_size_bytes` bytes at `slot_offset`, which is
        // in-bounds of our mapped VMAR range for `slot_idx < self.capacity_slots` (enforced above).
        unsafe { PtrByteSlice::new(raw_slice) }
    }

    #[inline]
    pub(crate) fn slot_mut_slice(&mut self, slot_idx: usize) -> MutPtrByteSlice<'_> {
        assert!(slot_idx < self.capacity_slots);
        let slot_offset = HEADER_SIZE + slot_idx * self.slot_size_bytes;
        let ptr = (self.mapped_addr + slot_offset) as *mut u8;
        let raw_slice = std::ptr::slice_from_raw_parts_mut(ptr, self.slot_size_bytes);
        // SAFETY: `raw_slice` covers `self.slot_size_bytes` bytes at `slot_offset`, which is
        // in-bounds of our mapped VMAR range for `slot_idx < self.capacity_slots` (enforced above).
        unsafe { MutPtrByteSlice::new(raw_slice) }
    }
}

impl Drop for MappedFifoVmo {
    fn drop(&mut self) {
        if self.mapped_addr != 0 {
            // SAFETY: We do not retain any references or slices to this mapping since all accesses
            // go through lifetime-bounded `storage_ptr_slice` views and header `AtomicU64` refs.
            let _ = unsafe {
                fuchsia_runtime::vmar_root_self().unmap(self.mapped_addr, self.mapped_size)
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fuchsia_sync::Mutex;
    use futures::StreamExt;
    use fxfs::filesystem::FxFilesystem;
    use fxfs::object_handle::ObjectHandle;
    use fxfs::object_store::object_record::{ObjectAttributes, ObjectKey, ObjectKind, ObjectValue};
    use fxfs::object_store::transaction::{LockKey, Options, ReservationOptions, lock_keys};
    use fxfs::object_store::volume::root_volume;
    use fxfs::object_store::{HandleOptions, NewChildStoreOptions, ObjectStore};
    use serde::{Deserialize, Serialize};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, mpsc};
    use storage_device::DeviceHolder;
    use storage_device::fake_device::FakeDevice;

    #[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
    struct TestTransaction {
        tx_id: u64,
        payload: [u8; 24],
    }

    impl TestTransaction {
        fn reserving(tx_id: u64) -> Self {
            let mut payload = [0u8; 24];
            payload[0] = 0xFE;
            Self { tx_id, payload }
        }

        fn borrowing(tx_id: u64) -> Self {
            let mut payload = [0u8; 24];
            payload[0] = 0x00;
            Self { tx_id, payload }
        }
    }

    impl ReservationBacked for TestTransaction {
        fn needs_reservation(&self) -> bool {
            self.payload[0] == 0xFE
        }
    }

    const SLOT_SIZE: usize = 128;

    fn create_vmo_pair(capacity_slots: u32) -> (zx::Vmo, zx::Vmo) {
        let vmo_size = HEADER_SIZE + (capacity_slots as usize) * SLOT_SIZE;
        let vmo = zx::Vmo::create(vmo_size as u64).expect("VMO creation failed");
        let vmo_dup = vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("Duplicate failed");
        (vmo, vmo_dup)
    }

    #[fuchsia::test]
    fn test_push_pop_basic() {
        let (vmo_writer, vmo_reader) = create_vmo_pair(4);
        let mut writer = FifoWriter::<TestTransaction>::new(vmo_writer, 4).expect("FifoWriter new");
        let mut reader = FifoReader::<TestTransaction>::new(vmo_reader, 4).expect("FifoReader new");

        assert!(writer.has_room());
        assert_eq!(reader.pending_transactions_count(), 0);
        assert_eq!(writer.vmo().get_size().unwrap(), reader.vmo().get_size().unwrap());

        let tx = TestTransaction { tx_id: 123, payload: [0xAA; 24] };

        let commit_res = writer.write_transaction(&tx).expect("write_transaction");

        assert_eq!(commit_res.tx_seq, 0);
        assert_eq!(commit_res.new_layer_seq, None);
        assert_eq!(commit_res.layers_sealed, 0);

        assert_eq!(reader.pending_transactions_count(), 1);

        let mut consumed_ids = Vec::new();
        let mut batch = reader.drain_batch(usize::MAX).expect("drain_batch").unwrap();
        let consumed_count = batch.len();
        for (seq, read_tx) in batch.drain() {
            assert_eq!(read_tx, tx);
            consumed_ids.push(seq);
        }
        reader.commit_batch(batch).expect("commit_batch");

        assert_eq!(consumed_count, 1);
        assert_eq!(consumed_ids, vec![0]);
        assert_eq!(reader.pending_transactions_count(), 0);
    }

    #[fuchsia::test]
    fn test_add_metadata_space_race_false_positive_tamper() {
        let (vmo_writer, vmo_reader) = create_vmo_pair(4);
        let mut writer = FifoWriter::<TestTransaction>::new(vmo_writer, 4).unwrap();
        let mut reader = FifoReader::<TestTransaction>::new(vmo_reader, 4).unwrap();

        let initial_space = TRANSACTION_METADATA_MAX_AMOUNT * 2;
        reader.set_available_metadata_space(initial_space);

        let tx = TestTransaction::reserving(1);
        writer.write_transaction(&tx).unwrap();

        reader.add_available_metadata_space(1000).unwrap();

        let batch = reader.drain_batch(usize::MAX).unwrap().unwrap();
        reader.commit_batch(batch).unwrap();

        // Subsequent replenishments must succeed without a false-positive tamper error.
        reader
            .add_available_metadata_space(1000)
            .expect("second add should succeed without tamper false positive");
    }

    #[fuchsia::test]
    fn test_drain_batch_if_any_match() {
        let (vmo_writer, vmo_reader) = create_vmo_pair(4);
        let mut writer = FifoWriter::<TestTransaction>::new(vmo_writer, 4).expect("FifoWriter new");
        let mut reader = FifoReader::<TestTransaction>::new(vmo_reader, 4).expect("FifoReader new");

        let tx1 = TestTransaction { tx_id: 10, payload: [1; 24] };
        let tx2 = TestTransaction { tx_id: 20, payload: [2; 24] };

        writer.write_transaction(&tx1).expect("write tx1");
        writer.write_transaction(&tx2).expect("write tx2");

        assert_eq!(reader.pending_transactions_count(), 2);

        // 1. Predicate does not match any transaction (tx_id == 30).
        let maybe_batch = reader
            .drain_batch_if_any_match(usize::MAX, |tx| tx.tx_id == 30)
            .expect("drain_batch_if_any_match");

        assert!(maybe_batch.is_none());
        assert_eq!(reader.pending_transactions_count(), 2); // Read ptr unchanged!

        // 2. Predicate matches tx2 (tx_id == 20). Both tx1 and tx2 must be drained in order.
        let mut batch = reader
            .drain_batch_if_any_match(usize::MAX, |tx| tx.tx_id == 20)
            .expect("drain_batch_if_any_match")
            .expect("expected matching batch");
        let consumed = batch.len();
        let consumed_ids = drain_tx_ids(&mut batch);
        reader.commit_batch(batch).expect("commit_batch");

        assert_eq!(consumed, 2);
        assert_eq!(consumed_ids, vec![10, 20]);
        assert_eq!(reader.pending_transactions_count(), 0);
    }

    #[fuchsia::test]
    fn test_fifo_full_and_empty() {
        let (vmo_writer, vmo_reader) = create_vmo_pair(2);
        let mut writer = FifoWriter::<TestTransaction>::new(vmo_writer, 2).expect("FifoWriter new");
        let mut reader = FifoReader::<TestTransaction>::new(vmo_reader, 2).expect("FifoReader new");

        let tx1 = TestTransaction { tx_id: 1, payload: [1; 24] };
        let tx2 = TestTransaction { tx_id: 2, payload: [2; 24] };
        let tx3 = TestTransaction { tx_id: 3, payload: [3; 24] };

        writer.write_transaction(&tx1).unwrap();
        writer.write_transaction(&tx2).unwrap();

        assert!(!writer.has_room());
        let err = writer.write_transaction(&tx3);
        assert_eq!(err, Err(FifoError::Full));

        // Reader drains and commits all pending transactions (both slots).
        let batch = reader.drain_batch(usize::MAX).unwrap().unwrap();
        assert_eq!(batch.len(), 2);
        reader.commit_batch(batch).unwrap();
        assert!(writer.has_room());

        // Now writer can write tx3
        writer.write_transaction(&tx3).unwrap();
    }

    #[fuchsia::test]
    fn test_compaction_seal_handshake() {
        let (vmo_writer, vmo_reader) = create_vmo_pair(4);
        let mut writer = FifoWriter::<TestTransaction>::new(vmo_writer, 4).expect("FifoWriter new");
        let mut reader = FifoReader::<TestTransaction>::new(vmo_reader, 4).expect("FifoReader new");

        let tx1 = TestTransaction { tx_id: 10, payload: [10; 24] };
        writer.write_transaction(&tx1).unwrap();

        let (new_layer_seq, mut batch) =
            reader.seal_layer_and_drain().expect("seal_layer_and_drain");
        let drained_ids: Vec<(u16, u64)> = batch.drain().map(|(seq, tx)| (seq, tx.tx_id)).collect();
        reader.commit_batch(batch).expect("commit_batch");

        assert_eq!(new_layer_seq, 1);
        assert_eq!(drained_ids, vec![(0, 10)]);

        // When writer writes next transaction, it should observe the new layer_seq = 1 and
        // layers_sealed = 1
        let tx2 = TestTransaction { tx_id: 20, payload: [20; 24] };
        let commit_res = writer.write_transaction(&tx2).unwrap();

        assert_eq!(commit_res.new_layer_seq, Some(1));
        assert_eq!(commit_res.layers_sealed, 1);
    }

    #[fuchsia::test]
    fn test_increment_layer_seq() {
        let (vmo_writer, vmo_reader) = create_vmo_pair(4);
        let mut writer = FifoWriter::<TestTransaction>::new(vmo_writer, 4).unwrap();
        let mut reader = FifoReader::<TestTransaction>::new(vmo_reader, 4).unwrap();

        assert_eq!(reader.increment_layer_seq(), 1);
        assert_eq!(reader.increment_layer_seq(), 2);

        let tx = TestTransaction { tx_id: 1, payload: [1; 24] };
        let res = writer.write_transaction(&tx).unwrap();
        assert_eq!(res.new_layer_seq, Some(2));
        assert_eq!(res.layers_sealed, 2);
    }

    #[fuchsia::test]
    fn test_multi_threaded_chaos_interleaving() {
        let (vmo_writer, vmo_reader) = create_vmo_pair(16);
        let writer =
            Arc::new(Mutex::new(FifoWriter::<TestTransaction>::new(vmo_writer, 16).unwrap()));
        let mut reader = FifoReader::<TestTransaction>::new(vmo_reader, 16).unwrap();

        let total_items = 200u64;
        let writer_clone = Arc::clone(&writer);

        let writer_handle = std::thread::spawn(move || {
            for i in 0..total_items {
                let tx = TestTransaction { tx_id: i, payload: [0; 24] };
                loop {
                    let mut guard = writer_clone.lock();
                    if guard.has_room() {
                        guard.write_transaction(&tx).unwrap();
                        break;
                    }
                    drop(guard);
                    std::thread::yield_now();
                }
            }
        });

        let mut received_items = Vec::new();
        let mut total_consumed = 0u64;
        let mut cycle = 0;

        while total_consumed < total_items {
            cycle += 1;
            let batch = if cycle % 5 == 0 {
                // Perform a compaction seal every 5 iterations
                Some(reader.seal_layer_and_drain().unwrap().1)
            } else {
                reader.drain_batch(usize::MAX).unwrap()
            };
            if let Some(mut batch) = batch {
                let ids = drain_tx_ids(&mut batch);
                total_consumed += ids.len() as u64;
                received_items.extend(ids);
                reader.commit_batch(batch).unwrap();
            }
            std::thread::yield_now();
        }

        writer_handle.join().unwrap();
        assert_eq!(received_items.len(), total_items as usize);
        for (idx, id) in received_items.into_iter().enumerate() {
            assert_eq!(id, idx as u64);
        }
    }

    #[fuchsia::test]
    fn test_async_wait_for_data_and_room() {
        let (vmo_writer, vmo_reader) = create_vmo_pair(2);
        let writer = Arc::new(Mutex::new(
            FifoWriter::<TestTransaction>::new(vmo_writer, 2).expect("FifoWriter new"),
        ));
        let mut reader = FifoReader::<TestTransaction>::new(vmo_reader, 2).expect("FifoReader new");

        let (tx_step, rx_step) = mpsc::channel();
        let (tx_writer_sleeping, mut rx_writer_sleeping) = futures::channel::mpsc::unbounded();
        writer.lock().callback_before_wait_for_room_sleep = Some(Arc::new(move || {
            let _ = tx_writer_sleeping.unbounded_send(());
        }));

        let reader_thread = std::thread::spawn(move || {
            let mut executor = fuchsia_async::LocalExecutor::default();
            executor.run_singlethreaded(async move {
                // Step 1: Poll wait_for_data once while empty so OnSignals is registered, then
                // notify writer and await wakeup.
                {
                    let mut wait_fut = std::pin::pin!(reader.wait_for_data());
                    assert!(futures::poll!(wait_fut.as_mut()).is_pending());
                    tx_step.send("reader_waiting").unwrap();
                    wait_fut.await.expect("wait_for_data");
                }

                let mut batch1 = reader.drain_batch(usize::MAX).expect("drain_batch").unwrap();
                assert_eq!(batch1.len(), 1);
                let items1: Vec<(u16, u64)> =
                    batch1.drain().map(|(seq, tx)| (seq, tx.tx_id)).collect();
                assert_eq!(items1, vec![(0, 100)]);
                reader.commit_batch(batch1).expect("commit_batch");

                // Step 2: Tell writer we are ready for the fill, wait until writer blocks in
                // wait_for_room (confirming both slots are populated), then drain both slots.
                tx_step.send("reader_ready_for_fill").unwrap();
                rx_writer_sleeping.next().await.unwrap();
                reader.wait_for_data().await.expect("wait_for_data");

                let batch2 = reader.drain_batch(usize::MAX).expect("drain_batch").unwrap();
                assert_eq!(batch2.len(), 2);
                reader.commit_batch(batch2).expect("commit_batch");

                // Step 3: Wait for and drain tx4 written after wait_for_room unblocked.
                reader.wait_for_data().await.expect("wait_for_data tx4");
                let mut batch4 = reader.drain_batch(usize::MAX).expect("drain_batch tx4").unwrap();
                assert_eq!(batch4.len(), 1);
                assert_eq!(drain_tx_ids(&mut batch4), vec![103]);
                reader.commit_batch(batch4).expect("commit_batch tx4");
            })
        });

        let writer_thread = std::thread::spawn(move || {
            assert_eq!(rx_step.recv().unwrap(), "reader_waiting");

            let tx1 = TestTransaction { tx_id: 100, payload: [1; 24] };
            writer.lock().write_transaction(&tx1).expect("write tx1");

            assert_eq!(rx_step.recv().unwrap(), "reader_ready_for_fill");

            let tx2 = TestTransaction { tx_id: 101, payload: [2; 24] };
            let tx3 = TestTransaction { tx_id: 102, payload: [3; 24] };
            writer.lock().write_transaction(&tx2).expect("write tx2");
            writer.lock().write_transaction(&tx3).expect("write tx3");
            FifoWriter::wait_for_room(&writer).expect("wait_for_room");
            assert!(writer.lock().has_room());

            let tx4 = TestTransaction { tx_id: 103, payload: [4; 24] };
            writer.lock().write_transaction(&tx4).expect("write tx4");
        });

        reader_thread.join().expect("reader thread join");
        writer_thread.join().expect("writer thread join");
    }

    #[fuchsia::test]
    fn test_async_wait_for_room_on_seal() {
        let (vmo_writer, vmo_reader) = create_vmo_pair(2);
        let writer = Arc::new(Mutex::new(
            FifoWriter::<TestTransaction>::new(vmo_writer, 2).expect("FifoWriter new"),
        ));
        let mut reader = FifoReader::<TestTransaction>::new(vmo_reader, 2).expect("FifoReader new");

        let (tx_sleeping, rx_sleeping) = mpsc::channel();
        writer.lock().callback_before_wait_for_room_sleep = Some(Arc::new(move || {
            let _ = tx_sleeping.send(());
        }));

        let reader_thread = std::thread::spawn(move || {
            rx_sleeping.recv().unwrap();

            let (new_layer, batch) = reader.seal_layer_and_drain().expect("seal");
            assert_eq!(batch.len(), 2);
            reader.commit_batch(batch).expect("commit_batch");
            assert_eq!(new_layer, 1);
        });

        let writer_thread = std::thread::spawn(move || {
            let tx1 = TestTransaction { tx_id: 1, payload: [1; 24] };
            let tx2 = TestTransaction { tx_id: 2, payload: [2; 24] };
            writer.lock().write_transaction(&tx1).unwrap();
            writer.lock().write_transaction(&tx2).unwrap();
            assert!(!writer.lock().has_room());

            FifoWriter::wait_for_room(&writer).expect("wait_for_room");
            assert!(writer.lock().has_room());
        });

        reader_thread.join().expect("reader thread join");
        writer_thread.join().expect("writer thread join");
    }

    #[fuchsia::test]
    fn test_interleaved_write_during_compaction_drain() {
        let (vmo_writer, vmo_reader) = create_vmo_pair(4);
        let writer =
            Arc::new(Mutex::new(FifoWriter::<TestTransaction>::new(vmo_writer, 4).unwrap()));
        let mut reader = FifoReader::<TestTransaction>::new(vmo_reader, 4).unwrap();

        let tx1 = TestTransaction { tx_id: 10, payload: [10; 24] };
        writer.lock().write_transaction(&tx1).unwrap();

        let writer_clone = Arc::clone(&writer);
        reader.callback_after_layer_seq_increment = Some(Arc::new(move || {
            let tx2 = TestTransaction { tx_id: 20, payload: [20; 24] };
            let commit_res = writer_clone.lock().write_transaction(&tx2).unwrap();
            assert_eq!(commit_res.tx_seq, 1);
            assert_eq!(commit_res.new_layer_seq, Some(1));
        }));

        let (new_layer_seq, mut batch1) =
            reader.seal_layer_and_drain().expect("seal_layer_and_drain");
        let drained_ids: Vec<(u16, u64)> =
            batch1.drain().map(|(seq, tx)| (seq, tx.tx_id)).collect();
        reader.commit_batch(batch1).expect("commit_batch");

        assert_eq!(new_layer_seq, 1);
        assert_eq!(drained_ids, vec![(0, 10)]);
        assert_eq!(reader.pending_transactions_count(), 1);

        let mut batch2 = reader.drain_batch(usize::MAX).expect("drain_batch").unwrap();
        let next_drained_ids: Vec<(u16, u64)> =
            batch2.drain().map(|(seq, tx)| (seq, tx.tx_id)).collect();
        reader.commit_batch(batch2).expect("commit_batch");
        assert_eq!(next_drained_ids, vec![(1, 20)]);
        assert_eq!(reader.pending_transactions_count(), 0);
    }

    #[fuchsia::test]
    fn test_interleaved_layer_seq_increment_before_write_ptr_increment() {
        let (vmo_writer, vmo_reader) = create_vmo_pair(4);
        let mut writer = FifoWriter::<TestTransaction>::new(vmo_writer, 4).unwrap();
        let reader =
            Arc::new(Mutex::new(FifoReader::<TestTransaction>::new(vmo_reader, 4).unwrap()));

        let reader_clone = Arc::clone(&reader);
        writer.callback_after_payload_write = Some(Arc::new(move || {
            let mut guard = reader_clone.lock();
            let (new_layer_seq, batch) = guard.seal_layer_and_drain().unwrap();
            assert!(batch.is_empty(), "Should not drain any items when write_ptr is 0");
            guard.commit_batch(batch).unwrap();
            assert_eq!(new_layer_seq, 1);
        }));

        let tx1 = TestTransaction { tx_id: 99, payload: [99; 24] };
        let commit_res = writer.write_transaction(&tx1).unwrap();

        assert_eq!(commit_res.tx_seq, 0);
        assert_eq!(commit_res.new_layer_seq, Some(1));
        assert_eq!(reader.lock().pending_transactions_count(), 1);
    }

    #[fuchsia::test]
    fn test_interleaved_read_ptr_update_during_write() {
        let (vmo_writer, vmo_reader) = create_vmo_pair(4);
        let writer =
            Arc::new(Mutex::new(FifoWriter::<TestTransaction>::new(vmo_writer, 4).unwrap()));
        let mut reader = FifoReader::<TestTransaction>::new(vmo_reader, 4).unwrap();

        let tx1 = TestTransaction { tx_id: 1, payload: [1; 24] };
        writer.lock().write_transaction(&tx1).unwrap();

        let writer_clone = Arc::clone(&writer);
        reader.callback_before_read_ptr_update = Some(Arc::new(move || {
            let tx2 = TestTransaction { tx_id: 2, payload: [2; 24] };
            let commit_res = writer_clone.lock().write_transaction(&tx2).unwrap();
            assert_eq!(commit_res.tx_seq, 1);
        }));

        let mut batch = reader.drain_batch(usize::MAX).unwrap().unwrap();
        let count = batch.len();
        let seqs: Vec<u16> = batch.drain().map(|(seq, _)| seq).collect();
        reader.commit_batch(batch).unwrap();
        assert_eq!(count, 1);
        assert_eq!(seqs, vec![0]);

        assert_eq!(reader.pending_transactions_count(), 1);
    }

    #[fuchsia::test]
    fn test_metadata_space_accounting_and_tamper_detection() {
        let (vmo_writer, vmo_reader) = create_vmo_pair(4);
        let vmo_bad_peer = vmo_writer.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
        let mut writer = FifoWriter::<TestTransaction>::new(vmo_writer, 4).unwrap();
        let mut reader = FifoReader::<TestTransaction>::new(vmo_reader, 4).unwrap();

        let initial_space = TRANSACTION_METADATA_MAX_AMOUNT * 3;
        reader.set_available_metadata_space(initial_space);
        assert_eq!(reader.available_metadata_space(), initial_space);

        // Writer reserves one transaction -> space drops by TRANSACTION_METADATA_MAX_AMOUNT
        let tx1 = TestTransaction::reserving(1);
        writer.write_transaction(&tx1).unwrap();
        assert_eq!(reader.available_metadata_space(), TRANSACTION_METADATA_MAX_AMOUNT * 2);

        // Fxfs replenishes 1,000 bytes -> space increases
        let new_val = reader.add_available_metadata_space(1_000).expect("Replenish success");

        assert_eq!(new_val, (TRANSACTION_METADATA_MAX_AMOUNT * 2) + 1_000);
        assert_eq!(
            writer.available_metadata_space(),
            (TRANSACTION_METADATA_MAX_AMOUNT * 2) + 1_000
        );

        // Evil volume writes 999,999 to offset 8 in VMO
        let bad_val = 999_999_u64;
        vmo_bad_peer.write(&bad_val.to_ne_bytes(), METADATA_SPACE_OFFSET as u64).unwrap();
        assert_eq!(reader.available_metadata_space(), 999_999);

        // Fxfs attempts to add space and detects current (999,999) > last_known -> InvalidState!
        let result = reader.add_available_metadata_space(1_000);
        assert_eq!(result, Err(FifoError::InvalidState));
    }

    #[fuchsia::test]
    fn test_metadata_borrowing_bypasses_reservation() {
        let (vmo_writer, vmo_reader) = create_vmo_pair(2);
        let mut writer = FifoWriter::<TestTransaction>::new(vmo_writer, 2).unwrap();
        let mut reader = FifoReader::<TestTransaction>::new(vmo_reader, 2).unwrap();

        // 0 metadata space available
        reader.set_available_metadata_space(0);
        assert_eq!(reader.available_metadata_space(), 0);

        // Reserving transaction must fail with NoSpace
        let tx_reserving = TestTransaction::reserving(1);
        assert_eq!(writer.write_transaction(&tx_reserving), Err(FifoError::NoSpace));

        // Borrowing transaction must succeed even with 0 available space
        let tx_borrowing = TestTransaction::borrowing(2);
        assert!(writer.write_transaction(&tx_borrowing).is_ok());
        assert_eq!(reader.available_metadata_space(), 0);
    }

    #[fuchsia::test]
    fn test_wait_for_room_interleaved_refill_race() {
        let (vmo_writer, vmo_reader) = create_vmo_pair(1);
        let writer =
            Arc::new(Mutex::new(FifoWriter::<TestTransaction>::new(vmo_writer, 1).unwrap()));
        let mut reader = FifoReader::<TestTransaction>::new(vmo_reader, 1).unwrap();

        // Fill FIFO (1 slot capacity)
        let tx1 = TestTransaction { tx_id: 1, payload: [1; 24] };
        writer.lock().write_transaction(&tx1).unwrap();
        assert!(!writer.lock().has_room());

        let writer_weak = Arc::downgrade(&writer);
        let (tx_interleaved, rx_interleaved) = mpsc::channel();
        let stealer_ran = Arc::new(AtomicBool::new(false));
        let (tx_sleeping, rx_sleeping) = mpsc::channel();

        {
            let mut guard = writer.lock();
            guard.callback_after_wait_for_room_signal = Some(Arc::new(move || {
                if !stealer_ran.swap(true, Ordering::SeqCst) {
                    // Task B intercepts after Task A wakes up from wait_one, before Task A
                    // re-acquires lock!
                    let tx_stealer = TestTransaction { tx_id: 99, payload: [99; 24] };
                    let writer_arc = writer_weak.upgrade().unwrap();
                    let commit_res = writer_arc.lock().write_transaction(&tx_stealer);
                    tx_interleaved.send(commit_res).unwrap();
                }
            }));
            guard.callback_before_wait_for_room_sleep = Some(Arc::new(move || {
                let _ = tx_sleeping.send(());
            }));
        }

        let writer_task = writer.clone();
        let (tx_step, rx_step) = mpsc::channel();

        let thread_handle = std::thread::spawn(move || {
            tx_step.send("waiting_started").unwrap();
            FifoWriter::wait_for_room(&writer_task).unwrap();
            tx_step.send("wait_completed").unwrap();
        });

        assert_eq!(rx_step.recv().unwrap(), "waiting_started");
        let _ = rx_sleeping.recv().unwrap();

        // Reader drains and commits 1 transaction (frees 1 slot and signals USER_1)
        let batch1 = reader.drain_batch(usize::MAX).unwrap().unwrap();
        reader.commit_batch(batch1).unwrap();

        // Task B (stealer) inserted its transaction inside the hook!
        let stealer_res = rx_interleaved.recv().unwrap();
        assert!(stealer_res.is_ok());

        // Wait for Task A to re-enter sleep state in wait_for_room
        let _ = rx_sleeping.recv().unwrap();

        // Now reader drains and commits another transaction so Task A can finally wake up and
        // succeed
        let batch2 = reader.drain_batch(usize::MAX).unwrap().unwrap();
        reader.commit_batch(batch2).unwrap();

        assert_eq!(rx_step.recv().unwrap(), "wait_completed");
        thread_handle.join().unwrap();
        assert_eq!(Arc::strong_count(&writer), 1);
    }

    #[fuchsia::test]
    fn test_wait_for_room_pre_freed_slot() {
        let (vmo_writer, vmo_reader) = create_vmo_pair(2);
        let writer =
            Arc::new(Mutex::new(FifoWriter::<TestTransaction>::new(vmo_writer, 2).unwrap()));
        let mut reader = FifoReader::<TestTransaction>::new(vmo_reader, 2).unwrap();

        // Fill FIFO
        let tx1 = TestTransaction { tx_id: 1, payload: [1; 24] };
        let tx2 = TestTransaction { tx_id: 2, payload: [2; 24] };
        writer.lock().write_transaction(&tx1).unwrap();
        writer.lock().write_transaction(&tx2).unwrap();

        // Reader frees 1 slot before wait_for_room is invoked
        let batch = reader.drain_batch(usize::MAX).unwrap().unwrap();
        reader.commit_batch(batch).unwrap();

        // Calling wait_for_room with an existing slot available should return immediately
        FifoWriter::wait_for_room(&writer).unwrap();
        assert!(writer.lock().has_room());
    }

    #[fuchsia::test(threads = 4)]
    async fn test_multi_threaded_writers_single_slot_frees_one_writer() {
        let (vmo_writer, vmo_reader) = create_vmo_pair(1);
        let writer =
            Arc::new(Mutex::new(FifoWriter::<TestTransaction>::new(vmo_writer, 1).unwrap()));
        let mut reader = FifoReader::<TestTransaction>::new(vmo_reader, 1).unwrap();

        // Fill FIFO (1 slot capacity)
        let tx1 = TestTransaction { tx_id: 1, payload: [1; 24] };
        writer.lock().write_transaction(&tx1).unwrap();
        assert!(!writer.lock().has_room());

        let (tx_done, mut rx_done) = futures::channel::mpsc::unbounded();
        let num_writers = 5usize;

        let mut tasks = Vec::new();
        for i in 0..num_writers {
            let writer_clone = Arc::clone(&writer);
            let tx_done_clone = tx_done.clone();
            tasks.push(fuchsia_async::Task::spawn(async move {
                let tx = TestTransaction { tx_id: 10 + i as u64, payload: [10 + i as u8; 24] };
                loop {
                    let commit_res = writer_clone.lock().write_transaction(&tx);
                    match commit_res {
                        Ok(res) => {
                            let _ = tx_done_clone.unbounded_send((i, res.tx_seq));
                            break;
                        }
                        Err(FifoError::Full) => {
                            let w = Arc::clone(&writer_clone);
                            fuchsia_async::unblock(move || FifoWriter::wait_for_room(&w))
                                .await
                                .unwrap();
                        }
                        Err(e) => panic!("Unexpected error: {:?}", e),
                    }
                }
            }));
        }

        let mut completed = Vec::new();

        // Gradually drain remaining slots until all 5 tasks finish
        for _ in 0..num_writers {
            fuchsia_async::Timer::new(fuchsia_async::MonotonicInstant::after(
                zx::MonotonicDuration::from_millis(10),
            ))
            .await;
            if let Some(batch) = reader.drain_batch(usize::MAX).unwrap() {
                reader.commit_batch(batch).unwrap();
            }
            let res = rx_done.next().await.unwrap();
            completed.push(res);
        }

        for task in tasks {
            task.await;
        }

        assert_eq!(completed.len(), num_writers);
    }

    #[fuchsia::test]
    fn test_ringbuffer_wraparound() {
        let (vmo_writer, vmo_reader) = create_vmo_pair(4);
        let mut writer = FifoWriter::<TestTransaction>::new(vmo_writer, 4).unwrap();
        let mut reader = FifoReader::<TestTransaction>::new(vmo_reader, 4).unwrap();

        // Initialize near sequence wrap-around point: write_ptr = 0xFFFE, read_ptr = 0xFFFE
        writer.set_initial_sequence_for_test(0xFFFE, 0xFFFE, 0);
        reader.set_initial_sequence_for_test(0xFFFE, 0);

        assert_eq!(reader.pending_transactions_count(), 0);

        // Write 4 transactions to wrap 0xFFFE -> 0xFFFF -> 0x0000 -> 0x0001
        let tx1 = TestTransaction { tx_id: 1, payload: [1; 24] };
        let tx2 = TestTransaction { tx_id: 2, payload: [2; 24] };
        let tx3 = TestTransaction { tx_id: 3, payload: [3; 24] };
        let tx4 = TestTransaction { tx_id: 4, payload: [4; 24] };

        assert_eq!(writer.write_transaction(&tx1).unwrap().tx_seq, 0xFFFE);
        assert_eq!(writer.write_transaction(&tx2).unwrap().tx_seq, 0xFFFF);
        assert_eq!(writer.write_transaction(&tx3).unwrap().tx_seq, 0x0000);
        assert_eq!(writer.write_transaction(&tx4).unwrap().tx_seq, 0x0001);

        assert_eq!(reader.pending_transactions_count(), 4);
        assert!(!writer.has_room());

        let mut batch = reader.drain_batch(usize::MAX).unwrap().unwrap();
        let count = batch.len();
        let consumed_seqs: Vec<(u16, u64)> =
            batch.drain().map(|(seq, tx)| (seq, tx.tx_id)).collect();
        reader.commit_batch(batch).unwrap();

        assert_eq!(count, 4);
        assert_eq!(consumed_seqs, vec![(0xFFFE, 1), (0xFFFF, 2), (0x0000, 3), (0x0001, 4)]);
        assert_eq!(reader.pending_transactions_count(), 0);
        assert!(writer.has_room());
    }

    #[fuchsia::test]
    fn test_layer_seq_rollover() {
        assert!(SharedStateWord::is_newer_layer(0x0000_0001, 0x0000_0000));
        assert!(SharedStateWord::is_newer_layer(0x0000_0000, 0xFFFF_FFFF));
        assert!(!SharedStateWord::is_newer_layer(0xFFFF_FFFF, 0x0000_0000));
        assert!(!SharedStateWord::is_newer_layer(5, 5));
    }

    #[fuchsia::test]
    fn test_wire_transaction() {
        let wire_tx =
            WireTransaction { flags: WireTransactionFlags::BORROW_METADATA, mutations: vec![] };
        assert_eq!(wire_tx.flags, WireTransactionFlags::BORROW_METADATA);
        assert!(!wire_tx.needs_reservation());

        let wire_tx2 = WireTransaction { flags: WireTransactionFlags::empty(), mutations: vec![] };
        assert_eq!(wire_tx2.flags, WireTransactionFlags::empty());
        assert!(wire_tx2.needs_reservation());

        let bytes = bincode::serialize(&wire_tx).unwrap();
        let deserialized: WireTransaction = bincode::deserialize(&bytes).unwrap();
        assert_eq!(wire_tx, deserialized);
    }

    #[fuchsia::test]
    fn test_invalid_configurations() {
        let vmo = zx::Vmo::create(4096).unwrap();
        // Non-power of two capacity
        assert_eq!(
            FifoWriter::<TestTransaction>::new(
                vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
                3
            )
            .err(),
            Some(FifoError::InvalidConfiguration)
        );
        // Zero capacity
        assert_eq!(
            FifoWriter::<TestTransaction>::new(
                vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
                0
            )
            .err(),
            Some(FifoError::InvalidConfiguration)
        );
        // Excess capacity
        assert_eq!(
            FifoWriter::<TestTransaction>::new(
                vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
                1 << 16
            )
            .err(),
            Some(FifoError::InvalidConfiguration)
        );
        // Slot size too small (capacity = 1024 gives (4096 - 64) / 1024 = 3 bytes < 4)
        assert_eq!(
            FifoWriter::<TestTransaction>::new(
                vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
                1024
            )
            .err(),
            Some(FifoError::InvalidConfiguration)
        );
        // Dirty header word rejected by FifoReader::new
        let dirty_vmo = zx::Vmo::create(4096).unwrap();
        dirty_vmo.write(&1u64.to_ne_bytes(), 0).unwrap();
        assert_eq!(
            FifoReader::<TestTransaction>::new(dirty_vmo, 4).err(),
            Some(FifoError::InvalidState)
        );
    }

    #[fuchsia::test]
    fn test_advance_layer_seq_to() {
        let (vmo_writer, vmo_reader) = create_vmo_pair(4);
        let mut writer = FifoWriter::<TestTransaction>::new(vmo_writer, 4).unwrap();
        let mut reader = FifoReader::<TestTransaction>::new(vmo_reader, 4).unwrap();

        assert_eq!(writer.last_known_layer_seq(), 0);
        assert_eq!(writer.advance_layer_seq_to(0), 0);
        assert_eq!(writer.advance_layer_seq_to(3), 3);
        assert_eq!(writer.last_known_layer_seq(), 3);
        // Older or equal layer sequence numbers are ignored (including modular wrap-around).
        assert_eq!(writer.advance_layer_seq_to(2), 3);
        assert_eq!(writer.advance_layer_seq_to(0xFFFF_FFFF), 3);

        // If the reader seals up to layer 3, a writer already advanced to 3 does not re-report it.
        for _ in 0..3 {
            reader.increment_layer_seq();
        }
        let commit1 = writer.write_transaction(&TestTransaction::borrowing(1)).unwrap();
        assert_eq!(commit1.new_layer_seq, None);
        assert_eq!(commit1.layers_sealed, 0);

        // Wrap-around across u32::MAX via advance_layer_seq_to.
        writer.set_initial_sequence_for_test(1, 0, 0xFFFF_FFFE);
        assert_eq!(writer.advance_layer_seq_to(0x0000_0001), 0x0000_0001);
        assert_eq!(writer.advance_layer_seq_to(0xFFFF_FFFF), 0x0000_0001);
    }

    #[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
    struct DynamicTestTransaction {
        data: Vec<u8>,
    }

    impl ReservationBacked for DynamicTestTransaction {
        fn needs_reservation(&self) -> bool {
            false
        }
    }

    #[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
    struct ZeroSizedTransaction;

    impl ReservationBacked for ZeroSizedTransaction {
        fn needs_reservation(&self) -> bool {
            false
        }
    }

    #[fuchsia::test]
    fn test_extreme_ringbuffer_wraparound_multiple_capacities() {
        for capacity in [1, 2, 4, 8, 16, 64, 512, 4096, 32768] {
            let vmo_size = HEADER_SIZE + (capacity as usize) * SLOT_SIZE;
            let vmo_w = zx::Vmo::create(vmo_size as u64).unwrap();
            let vmo_r = vmo_w.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
            let mut writer = FifoWriter::<TestTransaction>::new(vmo_w, capacity).unwrap();
            let mut reader = FifoReader::<TestTransaction>::new(vmo_r, capacity).unwrap();

            // Set initial sequence numbers near 16-bit wrap point (0xFFF0)
            writer.set_initial_sequence_for_test(0xFFF0, 0xFFF0, 0);
            reader.set_initial_sequence_for_test(0xFFF0, 0);

            // Execute 150 push/pop cycles to wrap past 0xFFFF into 0x0000..
            let mut current_seq: u16 = 0xFFF0;
            for i in 0..150u64 {
                let tx = TestTransaction::borrowing(i);
                let commit_res = writer.write_transaction(&tx).unwrap();
                assert_eq!(commit_res.tx_seq, current_seq);

                let mut batch = reader.drain_batch(usize::MAX).unwrap().unwrap();
                let count = batch.len();
                let (seq, read_tx) = batch.drain().next().unwrap();
                assert_eq!(read_tx.tx_id, i);
                reader.commit_batch(batch).unwrap();
                assert_eq!(count, 1);
                assert_eq!(seq, current_seq);

                current_seq = current_seq.wrapping_add(1);
            }
        }
    }

    #[fuchsia::test]
    fn test_extreme_layer_seq_rollover_end_to_end() {
        let (vmo_writer, vmo_reader) = create_vmo_pair(4);
        let mut writer = FifoWriter::<TestTransaction>::new(vmo_writer, 4).unwrap();
        let mut reader = FifoReader::<TestTransaction>::new(vmo_reader, 4).unwrap();

        // Start near u32::MAX (0xFFFF_FFFE)
        writer.set_initial_sequence_for_test(0, 0, 0xFFFF_FFFE);
        reader.set_initial_sequence_for_test(0, 0xFFFF_FFFE);

        // First seal: 0xFFFF_FFFE -> 0xFFFF_FFFF
        let (new_layer, batch) = reader.seal_layer_and_drain().unwrap();
        assert_eq!(new_layer, 0xFFFF_FFFF);
        assert!(batch.is_empty());
        reader.commit_batch(batch).unwrap();

        let tx1 = TestTransaction::borrowing(1);
        let res1 = writer.write_transaction(&tx1).unwrap();
        assert_eq!(res1.new_layer_seq, Some(0xFFFF_FFFF));
        assert_eq!(res1.layers_sealed, 1);

        // Second seal: 0xFFFF_FFFF -> 0x0000_0000 (Rollover!)
        let (new_layer, mut batch) = reader.seal_layer_and_drain().unwrap();
        assert_eq!(new_layer, 0x0000_0000);
        let items: Vec<(u16, u64)> = batch.drain().map(|(seq, tx)| (seq, tx.tx_id)).collect();
        assert_eq!(items, vec![(0, 1)]);
        reader.commit_batch(batch).unwrap();

        let tx2 = TestTransaction::borrowing(2);
        let res2 = writer.write_transaction(&tx2).unwrap();
        assert_eq!(res2.new_layer_seq, Some(0x0000_0000));
        assert_eq!(res2.layers_sealed, 1);

        // Multiple rapid seals across rollover: 0 -> 1 -> 2 -> 3 -> 4
        for expected in 1..=4u32 {
            assert_eq!(reader.increment_layer_seq(), expected);
        }

        let tx3 = TestTransaction::borrowing(3);
        let res3 = writer.write_transaction(&tx3).unwrap();
        assert_eq!(res3.new_layer_seq, Some(4));
        assert_eq!(res3.layers_sealed, 4);
    }

    #[fuchsia::test]
    fn test_single_slot_ringbuffer_stress() {
        let (vmo_writer, vmo_reader) = create_vmo_pair(1);
        let mut writer = FifoWriter::<TestTransaction>::new(vmo_writer, 1).unwrap();
        let mut reader = FifoReader::<TestTransaction>::new(vmo_reader, 1).unwrap();

        // Give reader metadata space for reserving transactions
        reader.set_available_metadata_space(TRANSACTION_METADATA_MAX_AMOUNT * 2000);

        // Wrap-around across 16-bit sequence boundary with single slot
        writer.set_initial_sequence_for_test(0xFFF8, 0xFFF8, 0);
        reader.set_initial_sequence_for_test(0xFFF8, 0);

        let mut expected_seq: u16 = 0xFFF8;
        for i in 0..1000u64 {
            assert!(writer.has_room());
            assert_eq!(reader.pending_transactions_count(), 0);

            // Alternate between reserving and borrowing
            let tx = if i % 2 == 0 {
                TestTransaction::reserving(i)
            } else {
                TestTransaction::borrowing(i)
            };
            let commit_res = writer.write_transaction(&tx).unwrap();
            assert_eq!(commit_res.tx_seq, expected_seq);

            // Buffer is now full
            assert!(!writer.has_room());
            assert_eq!(reader.pending_transactions_count(), 1);

            // Attempting another write MUST fail with FifoError::Full
            let tx_overflow = TestTransaction::borrowing(99999);
            assert_eq!(writer.write_transaction(&tx_overflow), Err(FifoError::Full));

            // Reader drains and commits the single slot
            let mut batch = reader.drain_batch(usize::MAX).unwrap().unwrap();
            let count = batch.len();
            let items: Vec<(u16, u64)> = batch.drain().map(|(seq, tx)| (seq, tx.tx_id)).collect();
            reader.commit_batch(batch).unwrap();
            assert_eq!(count, 1);
            assert_eq!(items, vec![(expected_seq, i)]);

            // Buffer is now empty again
            assert!(writer.has_room());
            assert_eq!(reader.pending_transactions_count(), 0);

            expected_seq = expected_seq.wrapping_add(1);
        }
    }

    #[fuchsia::test]
    fn test_empty_vs_full_burst_transitions() {
        let capacity = 8;
        let (vmo_writer, vmo_reader) = create_vmo_pair(capacity);
        let mut writer = FifoWriter::<TestTransaction>::new(vmo_writer, capacity).unwrap();
        let mut reader = FifoReader::<TestTransaction>::new(vmo_reader, capacity).unwrap();

        // Give reader ample metadata space
        reader.set_available_metadata_space(TRANSACTION_METADATA_MAX_AMOUNT * 5000);

        // Start near sequence wrap point
        writer.set_initial_sequence_for_test(0xFFE0, 0xFFE0, 0);
        reader.set_initial_sequence_for_test(0xFFE0, 0);

        let mut expected_seq: u16 = 0xFFE0;
        let mut next_id = 0u64;

        for _burst in 0..50 {
            assert!(writer.has_room());
            assert_eq!(reader.pending_transactions_count(), 0);

            // Fill all 8 slots
            for _ in 0..capacity {
                let tx = if next_id % 2 == 0 {
                    TestTransaction::reserving(next_id)
                } else {
                    TestTransaction::borrowing(next_id)
                };
                let commit_res = writer.write_transaction(&tx).unwrap();
                assert_eq!(commit_res.tx_seq, expected_seq);
                expected_seq = expected_seq.wrapping_add(1);
                next_id += 1;
            }

            // Buffer is completely full
            assert!(!writer.has_room());
            assert_eq!(reader.pending_transactions_count(), capacity as usize);

            // 9th write fails
            let tx_overflow = TestTransaction::borrowing(99999);
            assert_eq!(writer.write_transaction(&tx_overflow), Err(FifoError::Full));

            // Drain all 8 slots at once
            let mut batch = reader.drain_batch(usize::MAX).unwrap().unwrap();
            let count = batch.len();
            let drained_ids = drain_tx_ids(&mut batch);
            reader.commit_batch(batch).unwrap();

            assert_eq!(count, capacity as usize);
            assert_eq!(drained_ids.len(), capacity as usize);
            assert_eq!(reader.pending_transactions_count(), 0);
            assert!(writer.has_room());
        }
    }

    #[fuchsia::test]
    fn test_payload_boundaries_exact_and_oversized() {
        let capacity_slots = 2u32;
        let (vmo_w, vmo_r) = create_vmo_pair(capacity_slots);
        let actual_vmo_size = vmo_w.get_size().unwrap() as usize;
        let slot_size_bytes = (actual_vmo_size - HEADER_SIZE) / (capacity_slots as usize);

        let mut writer = FifoWriter::<DynamicTestTransaction>::new(vmo_w, capacity_slots).unwrap();
        let mut reader = FifoReader::<DynamicTestTransaction>::new(vmo_r, capacity_slots).unwrap();

        // Bincode Vec<u8> overhead is 8 bytes (u64 length prefix).
        // Total serialized bytes = 8 + payload.len().
        // Max allowed serialized bytes = slot_size_bytes - 4.
        // Therefore max data len = slot_size_bytes - 4 - 8.
        let max_data_len = slot_size_bytes - 4 - 8;
        let exact_fit_tx = DynamicTestTransaction { data: vec![0xAB; max_data_len] };

        let commit_res = writer.write_transaction(&exact_fit_tx).expect("Exact fit should succeed");
        assert_eq!(commit_res.tx_seq, 0);

        let mut batch = reader.drain_batch(usize::MAX).unwrap().unwrap();
        let count = batch.len();
        let read_tx = batch.drain().next().map(|(_, tx)| tx);
        reader.commit_batch(batch).unwrap();
        assert_eq!(count, 1);
        assert_eq!(read_tx, Some(exact_fit_tx));

        // 1 byte oversized: data len = max_data_len + 1 -> serialized size = max_data_len + 9
        // = slot_size_bytes - 3. (slot_size_bytes - 3) + 4 = slot_size_bytes + 1 > slot_size_bytes.
        let oversized_tx = DynamicTestTransaction { data: vec![0xCD; max_data_len + 1] };
        assert_eq!(writer.write_transaction(&oversized_tx), Err(FifoError::InvalidConfiguration));

        // Test reader rejection when slot length header in VMO is tampered
        let tx_valid = DynamicTestTransaction { data: vec![1, 2, 3] };
        let _ = writer.write_transaction(&tx_valid).unwrap();

        // Tamper slot 1's length header in VMO: set length to slot_size_bytes - 3 (1 byte over
        // the max allowed payload of slot_size_bytes - 4).
        let slot_1_offset = (HEADER_SIZE + slot_size_bytes) as u64;
        let corrupted_len = (slot_size_bytes as u32) - 3;
        reader.vmo().write(&corrupted_len.to_ne_bytes(), slot_1_offset).unwrap();

        assert_eq!(reader.drain_batch(usize::MAX).unwrap_err(), FifoError::InvalidConfiguration);
    }

    #[fuchsia::test]
    fn test_small_slot_size() {
        // With capacity = 4096 on a 20480-byte (5 * 4096) VMO:
        // (20480 - 64) / 4096 = 4 bytes per slot.
        let vmo = zx::Vmo::create(5 * 4096).unwrap();
        let vmo_dup = vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
        let mut writer = FifoWriter::<ZeroSizedTransaction>::new(vmo, 4096).unwrap();
        let mut reader = FifoReader::<ZeroSizedTransaction>::new(vmo_dup, 4096).unwrap();

        // ZeroSizedTransaction serializes to 0 bytes in bincode.
        // 0 + 4 = 4 <= 4 bytes slot size.
        let res = writer.write_transaction(&ZeroSizedTransaction).unwrap();
        assert_eq!(res.tx_seq, 0);

        let mut batch = reader.drain_batch(usize::MAX).unwrap().unwrap();
        let count = batch.len();
        let items: Vec<_> = batch.drain().collect();
        reader.commit_batch(batch).unwrap();

        assert_eq!(count, 1);
        assert_eq!(items, vec![(0, ZeroSizedTransaction)]);
    }

    #[fuchsia::test]
    fn test_wire_transaction_empty_mutation_list_fifo_roundtrip() {
        let (vmo_writer, vmo_reader) = create_vmo_pair(2);
        let mut writer = FifoWriter::<WireTransaction>::new(vmo_writer, 2).unwrap();
        let mut reader = FifoReader::<WireTransaction>::new(vmo_reader, 2).unwrap();

        let tx_reserving_empty =
            WireTransaction { flags: WireTransactionFlags::empty(), mutations: vec![] };
        let tx_borrowing_empty =
            WireTransaction { flags: WireTransactionFlags::BORROW_METADATA, mutations: vec![] };

        // Give reader enough metadata space for the reserving transaction
        reader.set_available_metadata_space(TRANSACTION_METADATA_MAX_AMOUNT * 2);

        writer.write_transaction(&tx_reserving_empty).expect("Reserving empty mutations write");
        writer.write_transaction(&tx_borrowing_empty).expect("Borrowing empty mutations write");

        let mut batch = reader.drain_batch(usize::MAX).unwrap().unwrap();
        let count = batch.len();
        let received: Vec<_> = batch.drain().collect();
        reader.commit_batch(batch).unwrap();

        assert_eq!(count, 2);
        assert_eq!(received[0], (0, tx_reserving_empty));
        assert_eq!(received[1], (1, tx_borrowing_empty));
    }

    #[fuchsia::test(threads = 4)]
    async fn test_adversarial_multi_threaded_high_contention_single_slot() {
        let (vmo_writer, vmo_reader) = create_vmo_pair(1);
        let writer =
            Arc::new(Mutex::new(FifoWriter::<TestTransaction>::new(vmo_writer, 1).unwrap()));
        let mut reader = FifoReader::<TestTransaction>::new(vmo_reader, 1).unwrap();

        let num_writers = 20;
        let txs_per_writer = 10;
        let total_txs = num_writers * txs_per_writer;

        let (tx_done, mut rx_done) = futures::channel::mpsc::unbounded();
        let mut tasks = Vec::new();

        for writer_id in 0..num_writers {
            let writer_clone = Arc::clone(&writer);
            let tx_done_clone = tx_done.clone();
            tasks.push(fuchsia_async::Task::spawn(async move {
                for i in 0..txs_per_writer {
                    let tx_id = (writer_id as u64) * 1000 + (i as u64);
                    let tx = TestTransaction::borrowing(tx_id);
                    loop {
                        let res = writer_clone.lock().write_transaction(&tx);
                        match res {
                            Ok(commit) => {
                                tx_done_clone
                                    .unbounded_send((writer_id, tx_id, commit.tx_seq))
                                    .unwrap();
                                break;
                            }
                            Err(FifoError::Full) => {
                                let w = Arc::clone(&writer_clone);
                                fuchsia_async::unblock(move || FifoWriter::wait_for_room(&w))
                                    .await
                                    .unwrap();
                            }
                            Err(e) => panic!("Unexpected error: {:?}", e),
                        }
                    }
                }
            }));
        }

        let mut received_seqs = Vec::new();
        let mut received_ids = Vec::new();

        while received_ids.len() < total_txs {
            fuchsia_async::Timer::new(fuchsia_async::MonotonicInstant::after(
                zx::MonotonicDuration::from_micros(200),
            ))
            .await;

            if let Some(mut batch) = reader.drain_batch(usize::MAX).unwrap() {
                for (seq, tx) in batch.drain() {
                    received_seqs.push(seq);
                    received_ids.push(tx.tx_id);
                }
                reader.commit_batch(batch).unwrap();
            }
        }

        for task in tasks {
            task.await;
        }

        let mut writer_results = Vec::new();
        for _ in 0..total_txs {
            writer_results.push(rx_done.next().await.unwrap());
        }

        assert_eq!(received_seqs.len(), total_txs);
        assert_eq!(received_ids.len(), total_txs);
        for (i, seq) in received_seqs.iter().enumerate() {
            assert_eq!(*seq, i as u16);
        }
        writer_results.sort_by_key(|&(_, _, seq)| seq);
        for (i, &(_, tx_id, seq)) in writer_results.iter().enumerate() {
            assert_eq!(seq, i as u16);
            assert_eq!(tx_id, received_ids[i]);
        }
    }

    #[fuchsia::test(threads = 4)]
    async fn test_adversarial_compaction_drain_racing_with_flood_writers() {
        let (vmo_writer, vmo_reader) = create_vmo_pair(4);
        let writer =
            Arc::new(Mutex::new(FifoWriter::<TestTransaction>::new(vmo_writer, 4).unwrap()));
        let mut reader = FifoReader::<TestTransaction>::new(vmo_reader, 4).unwrap();

        let num_writers = 4;
        let txs_per_writer = 25;
        let total_txs = num_writers * txs_per_writer;

        let (tx_done, mut rx_done) = futures::channel::mpsc::unbounded();
        let mut tasks = Vec::new();

        for writer_id in 0..num_writers {
            let writer_clone = Arc::clone(&writer);
            let tx_done_clone = tx_done.clone();
            tasks.push(fuchsia_async::Task::spawn(async move {
                for i in 0..txs_per_writer {
                    let tx = TestTransaction::borrowing((writer_id as u64) * 1000 + i as u64);
                    loop {
                        let res = writer_clone.lock().write_transaction(&tx);
                        match res {
                            Ok(commit) => {
                                tx_done_clone.unbounded_send((writer_id, commit)).unwrap();
                                break;
                            }
                            Err(FifoError::Full) => {
                                let w = Arc::clone(&writer_clone);
                                fuchsia_async::unblock(move || FifoWriter::wait_for_room(&w))
                                    .await
                                    .unwrap();
                            }
                            Err(e) => panic!("Unexpected error: {:?}", e),
                        }
                    }
                }
            }));
        }

        let mut total_drained = 0;
        let mut total_seals = 0;
        let mut drained_by_layer = Vec::new();

        while total_drained < total_txs {
            fuchsia_async::Timer::new(fuchsia_async::MonotonicInstant::after(
                zx::MonotonicDuration::from_micros(500),
            ))
            .await;

            if total_seals < 5 && total_drained < total_txs - 10 {
                let (layer_seq, mut batch) = reader.seal_layer_and_drain().unwrap();
                let layer_items: Vec<(u16, u64)> =
                    batch.drain().map(|(seq, tx)| (seq, tx.tx_id)).collect();
                total_drained += layer_items.len();
                reader.commit_batch(batch).unwrap();
                drained_by_layer.push((Some(layer_seq), layer_items));
                total_seals += 1;
            } else if let Some(mut batch) = reader.drain_batch(usize::MAX).unwrap() {
                let batch_items: Vec<(u16, u64)> =
                    batch.drain().map(|(seq, tx)| (seq, tx.tx_id)).collect();
                total_drained += batch_items.len();
                reader.commit_batch(batch).unwrap();
                if !batch_items.is_empty() {
                    drained_by_layer.push((None, batch_items));
                }
            }
        }

        for task in tasks {
            task.await;
        }

        let mut writer_results = Vec::new();
        for _ in 0..total_txs {
            writer_results.push(rx_done.next().await.unwrap());
        }

        assert_eq!(total_drained, total_txs);
        assert_eq!(writer_results.len(), total_txs);

        // Verify contiguous sequence ordering across all drained batches and compaction
        // linearizability: any commit that observed `new_layer_seq == Some(L)` happened after
        // seal `L` incremented `layer_seq`, so it must never have been drained into seal `<= L`.
        let mut expected_seq = 0u16;
        let mut sealed_seq_for_tx = vec![None; total_txs];
        for (sealed_layer, items) in &drained_by_layer {
            for &(seq, _) in items {
                assert_eq!(seq, expected_seq);
                sealed_seq_for_tx[seq as usize] = *sealed_layer;
                expected_seq += 1;
            }
        }
        assert_eq!(expected_seq as usize, total_txs);

        for &(_, commit) in &writer_results {
            if let Some(observed_layer) = commit.new_layer_seq
                && let Some(drained_into_seal) = sealed_seq_for_tx[commit.tx_seq as usize]
            {
                assert!(
                    drained_into_seal > observed_layer,
                    "tx {} observed layer {} but was drained into already-sealed layer {}",
                    commit.tx_seq,
                    observed_layer,
                    drained_into_seal
                );
            }
        }
    }

    #[fuchsia::test]
    fn test_adversarial_metadata_tampering_and_overdraw() {
        let (vmo_writer, vmo_reader) = create_vmo_pair(4);
        let vmo_bad_peer = vmo_writer.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
        let mut writer = FifoWriter::<TestTransaction>::new(vmo_writer, 4).unwrap();
        let mut reader = FifoReader::<TestTransaction>::new(vmo_reader, 4).unwrap();

        // 1. Initial available metadata space = 0 -> Reserving write fails with NoSpace
        reader.set_available_metadata_space(0);
        let tx_reserving = TestTransaction::reserving(1);
        assert_eq!(writer.write_transaction(&tx_reserving), Err(FifoError::NoSpace));

        // 2. Insufficient space (e.g. 100 bytes < 98_304) -> Reserving write fails with NoSpace
        reader.set_available_metadata_space(100);
        assert_eq!(writer.write_transaction(&tx_reserving), Err(FifoError::NoSpace));

        // 3. Exact space for 1 transaction (98_304) -> Reserving write succeeds and exhausts space
        reader.set_available_metadata_space(TRANSACTION_METADATA_MAX_AMOUNT);
        assert!(writer.write_transaction(&tx_reserving).is_ok());
        assert_eq!(reader.available_metadata_space(), 0);
        assert_eq!(writer.write_transaction(&tx_reserving), Err(FifoError::NoSpace));
        let batch = reader.drain_batch(usize::MAX).unwrap().unwrap();
        reader.commit_batch(batch).unwrap();
        assert_eq!(reader.last_known_available_metadata_space(), 0);

        // 4. Tampering: Untrusted peer writes u64::MAX to offset 8 in VMO
        vmo_bad_peer.write(&u64::MAX.to_ne_bytes(), METADATA_SPACE_OFFSET as u64).unwrap();
        assert_eq!(reader.available_metadata_space(), u64::MAX);

        // Fxfs attempts to add space and detects tampering -> returns InvalidState and closes FIFO
        assert_eq!(reader.add_available_metadata_space(1000), Err(FifoError::InvalidState));
        assert!(reader.is_closed());
        assert_eq!(writer.write_transaction(&tx_reserving), Err(FifoError::BadState));
        assert_eq!(reader.drain_batch(usize::MAX).unwrap_err(), FifoError::BadState);

        // 5a. Tampering slot payload length to 1 byte past the slot boundary
        // (`actual_slot_size - 3`, exceeding max payload `actual_slot_size - 4`)
        let (vmo_writer, vmo_reader) = create_vmo_pair(4);
        let vmo_bad_peer = vmo_writer.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
        let mut writer = FifoWriter::<TestTransaction>::new(vmo_writer, 4).unwrap();
        let mut reader = FifoReader::<TestTransaction>::new(vmo_reader, 4).unwrap();
        let actual_slot_size = (reader.vmo().get_size().unwrap() as usize - HEADER_SIZE) / 4;

        let tx_valid = TestTransaction::borrowing(2);
        writer.write_transaction(&tx_valid).unwrap();

        let slot_0_offset = HEADER_SIZE as u64;
        let boundary_overflow_len = (actual_slot_size - 3) as u32;
        vmo_bad_peer.write(&boundary_overflow_len.to_le_bytes(), slot_0_offset).unwrap();

        assert_eq!(reader.drain_batch(usize::MAX).unwrap_err(), FifoError::InvalidConfiguration);
        assert!(reader.is_closed());
        assert_eq!(writer.write_transaction(&tx_valid), Err(FifoError::BadState));

        // 5b. Tampering slot payload length to u32::MAX (arithmetic overflow guard on `len + 4`)
        let (vmo_writer, vmo_reader) = create_vmo_pair(4);
        let vmo_bad_peer = vmo_writer.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
        let mut writer = FifoWriter::<TestTransaction>::new(vmo_writer, 4).unwrap();
        let mut reader = FifoReader::<TestTransaction>::new(vmo_reader, 4).unwrap();
        writer.write_transaction(&tx_valid).unwrap();
        vmo_bad_peer.write(&u32::MAX.to_le_bytes(), slot_0_offset).unwrap();
        assert_eq!(reader.drain_batch(usize::MAX).unwrap_err(), FifoError::InvalidConfiguration);
        assert!(reader.is_closed());

        // 6a. Tampering slot payload with truncated length (non-deserializable)
        let (vmo_writer, vmo_reader) = create_vmo_pair(4);
        let vmo_bad_peer = vmo_writer.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
        let mut writer = FifoWriter::<TestTransaction>::new(vmo_writer, 4).unwrap();
        let mut reader = FifoReader::<TestTransaction>::new(vmo_reader, 4).unwrap();
        writer.write_transaction(&tx_valid).unwrap();

        let garbage_len = 20u32;
        vmo_bad_peer.write(&garbage_len.to_le_bytes(), slot_0_offset).unwrap();
        vmo_bad_peer.write(&[0xFF; 20], slot_0_offset + 4).unwrap();

        assert_eq!(reader.drain_batch(usize::MAX).unwrap_err(), FifoError::InvalidConfiguration);
        assert!(reader.is_closed());
        assert_eq!(writer.write_transaction(&tx_valid), Err(FifoError::BadState));

        // 6b. Tampering slot payload length to include trailing unconsumed bytes
        let (vmo_writer, vmo_reader) = create_vmo_pair(4);
        let vmo_bad_peer = vmo_writer.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
        let mut writer = FifoWriter::<TestTransaction>::new(vmo_writer, 4).unwrap();
        let mut reader = FifoReader::<TestTransaction>::new(vmo_reader, 4).unwrap();
        writer.write_transaction(&tx_valid).unwrap();

        let mut raw_len = [0u8; 4];
        vmo_bad_peer.read(&mut raw_len, slot_0_offset).unwrap();
        let trailing_len = u32::from_le_bytes(raw_len) + 1;
        vmo_bad_peer.write(&trailing_len.to_le_bytes(), slot_0_offset).unwrap();

        assert_eq!(reader.drain_batch(usize::MAX).unwrap_err(), FifoError::InvalidConfiguration);
        assert!(reader.is_closed());
    }

    #[fuchsia::test]
    async fn test_adversarial_async_cancellation_and_resource_cleanup() {
        let (vmo_writer, vmo_reader) = create_vmo_pair(1);
        let writer =
            Arc::new(Mutex::new(FifoWriter::<TestTransaction>::new(vmo_writer, 1).unwrap()));
        let mut reader = FifoReader::<TestTransaction>::new(vmo_reader, 1).unwrap();

        // 1. Fill and drain the 1-slot FIFO, verifying wait_for_room resolves cleanly.
        let tx = TestTransaction::borrowing(1);
        writer.lock().write_transaction(&tx).unwrap();
        assert!(!writer.lock().has_room());

        // Reader drains and commits 1 slot -> asserts USER_1
        let batch = reader.drain_batch(usize::MAX).unwrap().unwrap();
        reader.commit_batch(batch).unwrap();

        // New wait_for_room must resolve cleanly
        FifoWriter::wait_for_room(&writer).unwrap();
        assert!(writer.lock().has_room());

        // Fill FIFO again
        writer.lock().write_transaction(&tx).unwrap();

        // 2. Repeatedly spawn and cancel wait_for_data on reader 200 times
        let batch = reader.drain_batch(usize::MAX).unwrap().unwrap();
        reader.commit_batch(batch).unwrap();
        assert_eq!(reader.pending_transactions_count(), 0);

        for _ in 0..200 {
            let mut wait_future = Box::pin(reader.wait_for_data());
            let _ = futures::poll!(&mut wait_future);
            drop(wait_future);
        }

        // Writer pushes transaction -> asserts USER_0
        writer.lock().write_transaction(&tx).unwrap();

        // New wait_for_data must resolve cleanly
        reader.wait_for_data().await.unwrap();
        assert_eq!(reader.pending_transactions_count(), 1);
    }

    #[fuchsia::test]
    fn test_shared_state_word_tampering_detection() {
        let tx1 = TestTransaction::borrowing(1);

        // 1. Peer tampers write_ptr so pending > capacity_slots (e.g. write_ptr = 10 > 4)
        let (vmo_writer, vmo_reader) = create_vmo_pair(4);
        let vmo_bad_peer = vmo_writer.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
        let mut writer = FifoWriter::<TestTransaction>::new(vmo_writer, 4).unwrap();
        let mut reader = FifoReader::<TestTransaction>::new(vmo_reader, 4).unwrap();
        writer.write_transaction(&tx1).unwrap();

        let tampered_write = SharedStateWord(0).with_read_ptr(0).with_write_ptr(10);
        vmo_bad_peer.write(&tampered_write.0.to_ne_bytes(), 0).unwrap();
        assert_eq!(reader.drain_batch(usize::MAX).unwrap_err(), FifoError::InvalidState);
        assert!(reader.is_closed());
        assert_eq!(reader.seal_layer_and_drain().unwrap_err(), FifoError::BadState);
        assert_eq!(writer.write_transaction(&tx1), Err(FifoError::BadState));

        // 2. Peer tampers read_ptr so read_ptr != last_known_write_ptr
        let (vmo_writer, vmo_reader) = create_vmo_pair(4);
        let vmo_bad_peer = vmo_writer.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
        let mut writer = FifoWriter::<TestTransaction>::new(vmo_writer, 4).unwrap();
        let mut reader = FifoReader::<TestTransaction>::new(vmo_reader, 4).unwrap();
        writer.write_transaction(&tx1).unwrap();

        let tampered_read = SharedStateWord(0).with_read_ptr(1).with_write_ptr(2);
        vmo_bad_peer.write(&tampered_read.0.to_ne_bytes(), 0).unwrap();
        assert_eq!(reader.seal_layer_and_drain().unwrap_err(), FifoError::InvalidState);
        assert!(reader.is_closed());
        assert_eq!(reader.drain_batch(usize::MAX).unwrap_err(), FifoError::BadState);
        assert_eq!(writer.write_transaction(&tx1), Err(FifoError::BadState));

        // 3. Valid state (read_ptr = 0, write_ptr = 1), then tamper read_ptr before commit_batch
        let (vmo_writer, vmo_reader) = create_vmo_pair(4);
        let vmo_bad_peer = vmo_writer.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
        let mut writer = FifoWriter::<TestTransaction>::new(vmo_writer, 4).unwrap();
        let mut reader = FifoReader::<TestTransaction>::new(vmo_reader, 4).unwrap();
        writer.write_transaction(&tx1).unwrap();

        let vmo_bad_peer_clone = vmo_bad_peer.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
        reader.callback_before_read_ptr_update = Some(Arc::new(move || {
            let tampered = SharedStateWord(0).with_read_ptr(3).with_write_ptr(1);
            vmo_bad_peer_clone.write(&tampered.0.to_ne_bytes(), 0).unwrap();
        }));
        let batch = reader.drain_batch(usize::MAX).unwrap().unwrap();
        assert_eq!(reader.commit_batch(batch), Err(FifoError::InvalidState));
        assert!(reader.is_closed());
        assert_eq!(writer.write_transaction(&tx1), Err(FifoError::BadState));

        // 4. Peer tampers reader-owned layer_seq before drain_batch and before
        // seal_layer_and_drain
        let (vmo_writer, vmo_reader) = create_vmo_pair(4);
        let vmo_bad_peer = vmo_writer.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
        let mut writer = FifoWriter::<TestTransaction>::new(vmo_writer, 4).unwrap();
        let mut reader = FifoReader::<TestTransaction>::new(vmo_reader, 4).unwrap();
        writer.write_transaction(&tx1).unwrap();

        let tampered_layer =
            SharedStateWord(0).with_read_ptr(0).with_write_ptr(1).with_layer_seq(9);
        vmo_bad_peer.write(&tampered_layer.0.to_ne_bytes(), 0).unwrap();
        assert_eq!(reader.drain_batch(usize::MAX).unwrap_err(), FifoError::InvalidState);
        assert!(reader.is_closed());

        let (vmo_writer, vmo_reader) = create_vmo_pair(4);
        let vmo_bad_peer = vmo_writer.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
        let mut writer = FifoWriter::<TestTransaction>::new(vmo_writer, 4).unwrap();
        let mut reader = FifoReader::<TestTransaction>::new(vmo_reader, 4).unwrap();
        writer.write_transaction(&tx1).unwrap();
        vmo_bad_peer.write(&tampered_layer.0.to_ne_bytes(), 0).unwrap();
        assert_eq!(reader.seal_layer_and_drain().unwrap_err(), FifoError::InvalidState);
        assert!(reader.is_closed());
    }

    #[fuchsia::test]
    async fn test_fifo_closed_signal_wakes_waiters() {
        let (vmo_writer, vmo_reader) = create_vmo_pair(1);
        let vmo_signaler = vmo_writer.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
        let writer =
            Arc::new(Mutex::new(FifoWriter::<TestTransaction>::new(vmo_writer, 1).unwrap()));
        let reader = FifoReader::<TestTransaction>::new(vmo_reader, 1).unwrap();

        // 1. Reader wait_for_data returns Ok(()) when FIFO_CLOSED_SIGNAL is asserted on empty FIFO
        vmo_signaler.signal(zx::Signals::empty(), FIFO_CLOSED_SIGNAL).unwrap();
        reader.wait_for_data().await.unwrap();

        // 2. Writer wait_for_room returns BadState when FIFO_CLOSED_SIGNAL is asserted on full FIFO
        vmo_signaler.signal(FIFO_CLOSED_SIGNAL, zx::Signals::empty()).unwrap();
        writer.lock().write_transaction(&TestTransaction::borrowing(1)).unwrap();
        assert!(!writer.lock().has_room());
        vmo_signaler.signal(zx::Signals::empty(), FIFO_CLOSED_SIGNAL).unwrap();
        assert_eq!(FifoWriter::wait_for_room(&writer), Err(FifoError::BadState));
    }

    #[fuchsia::test]
    async fn test_fifo_closed_header_and_signal_fails_wait_for_room_and_write_transaction() {
        let (vmo_writer, vmo_reader) = create_vmo_pair(2);
        let vmo_signaler = vmo_writer.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
        let writer =
            Arc::new(Mutex::new(FifoWriter::<TestTransaction>::new(vmo_writer, 2).unwrap()));
        let mut reader = FifoReader::<TestTransaction>::new(vmo_reader, 2).unwrap();
        reader.set_available_metadata_space(TRANSACTION_METADATA_MAX_AMOUNT * 2);

        assert!(!writer.lock().is_closed());

        // Reader closes the FIFO via reader.close() (sets FIFO_STATE_CLOSED in header and asserts
        // FIFO_CLOSED_SIGNAL on VMO).
        reader.close();
        assert!(reader.is_closed());
        assert!(writer.lock().is_closed());
        assert_eq!(reader.drain_batch(1).unwrap_err(), FifoError::BadState);

        // Clear FIFO_CLOSED_SIGNAL on the VMO to verify that fast-path checks use the shared
        // header word (`fifo_state`) rather than querying VMO signals.
        vmo_signaler.signal(FIFO_CLOSED_SIGNAL, zx::Signals::empty()).unwrap();

        // 1. write_transaction fails with BadState immediately even though the FIFO has room,
        // metadata space, and no VMO signals asserted.
        let mut guard = writer.lock();
        assert!(guard.has_room());
        assert_eq!(
            guard.write_transaction(&TestTransaction::borrowing(1)),
            Err(FifoError::BadState)
        );
        drop(guard);

        // 2. wait_for_room fails with BadState immediately via the shared header word.
        assert_eq!(FifoWriter::wait_for_room(&writer), Err(FifoError::BadState));
    }

    #[fuchsia::test]
    fn test_reader_decrements_and_enforces_metadata_space_per_transaction() {
        let (vmo_writer, vmo_reader) = create_vmo_pair(4);
        let vmo_bad_peer = vmo_writer.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
        let mut writer = FifoWriter::<TestTransaction>::new(vmo_writer, 4).unwrap();
        let mut reader = FifoReader::<TestTransaction>::new(vmo_reader, 4).unwrap();

        // Initial metadata space: 2 transactions worth
        reader.set_available_metadata_space(TRANSACTION_METADATA_MAX_AMOUNT * 2);
        assert_eq!(
            reader.last_known_available_metadata_space(),
            TRANSACTION_METADATA_MAX_AMOUNT * 2
        );

        // Writer writes 1 reserving and 1 borrowing transaction
        let tx_reserving = TestTransaction::reserving(1);
        let tx_borrowing = TestTransaction::borrowing(2);
        writer.write_transaction(&tx_reserving).unwrap();
        writer.write_transaction(&tx_borrowing).unwrap();

        // Drain transactions
        let batch = reader.drain_batch(usize::MAX).unwrap().unwrap();
        let consumed = batch.len();
        reader.commit_batch(batch).unwrap();
        assert_eq!(consumed, 2);

        // Reader's last_known_available_metadata_space decremented by 1 *
        // TRANSACTION_METADATA_MAX_AMOUNT
        assert_eq!(reader.last_known_available_metadata_space(), TRANSACTION_METADATA_MAX_AMOUNT);
        assert_eq!(reader.available_metadata_space(), TRANSACTION_METADATA_MAX_AMOUNT);

        // Now test tampering detection: peer maliciously increments available_metadata_space
        vmo_bad_peer
            .write(
                &(TRANSACTION_METADATA_MAX_AMOUNT * 10).to_ne_bytes(),
                METADATA_SPACE_OFFSET as u64,
            )
            .unwrap();
        writer.write_transaction(&tx_borrowing).unwrap();

        // Draining must detect tampering (vmo_available > last_known_available_metadata_space)
        assert_eq!(reader.drain_batch(usize::MAX).unwrap_err(), FifoError::InvalidState);
    }

    #[fuchsia::test]
    async fn test_wire_transaction_from_transaction_and_roundtrip() {
        let device = DeviceHolder::new(FakeDevice::new(8192, 512));
        let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
        let root_vol = root_volume(fs.clone()).await.expect("root_volume failed");
        let store = root_vol
            .new_volume("test_vol", NewChildStoreOptions::default())
            .await
            .expect("new_volume failed");
        let store_id = store.store_object_id();

        let (vmo_writer, vmo_reader) = create_vmo_pair(4);
        let mut writer = FifoWriter::<WireTransaction>::new(vmo_writer, 4).unwrap();
        let mut reader = FifoReader::<WireTransaction>::new(vmo_reader, 4).unwrap();
        reader.set_available_metadata_space(TRANSACTION_METADATA_MAX_AMOUNT * 2);

        // 1. Construct a reserving Transaction and convert via WireTransaction::from(&tx)
        let mut tx_new = store
            .new_transaction(
                lock_keys![],
                Options { reservation: ReservationOptions::New, ..Default::default() },
            )
            .await
            .expect("new_transaction failed");
        let created =
            ObjectStore::create_object(&store, &mut tx_new, HandleOptions::default(), None)
                .await
                .expect("create_object failed");
        let created_id = created.object_id();
        let wire_new = WireTransaction::from(&tx_new);
        drop(tx_new);

        assert!(!wire_new.borrow_metadata_space());
        assert!(wire_new.needs_reservation());
        assert!(!wire_new.mutations.is_empty());

        // 2. Construct a borrowing Transaction and convert via WireTransaction::from(&tx)
        let mut tx_borrowed = store
            .new_transaction(
                lock_keys![LockKey::object(store_id, created_id)],
                Options { reservation: ReservationOptions::Borrowed, ..Default::default() },
            )
            .await
            .expect("new_transaction borrowed failed");
        tx_borrowed.add(
            store_id,
            Mutation::replace_or_insert_object(
                ObjectKey::object(created_id),
                ObjectValue::Object {
                    kind: ObjectKind::File { refs: 1 },
                    attributes: ObjectAttributes::default(),
                    legacy_allocated_size: 0,
                },
            ),
        );
        let wire_borrowed = WireTransaction::from(&tx_borrowed);
        drop(tx_borrowed);

        assert!(wire_borrowed.borrow_metadata_space());
        assert!(!wire_borrowed.needs_reservation());

        // 3. Push both over FifoWriter and drain on FifoReader
        writer.write_transaction(&wire_new).expect("write wire_new");
        assert_eq!(reader.available_metadata_space(), TRANSACTION_METADATA_MAX_AMOUNT);
        writer.write_transaction(&wire_borrowed).expect("write wire_borrowed");
        assert_eq!(reader.available_metadata_space(), TRANSACTION_METADATA_MAX_AMOUNT);

        let mut batch = reader
            .drain_batch_if_any_match(usize::MAX, |tx| tx.borrow_metadata_space())
            .expect("drain_batch_if_any_match")
            .unwrap();
        let count = batch.len();
        let consumed: Vec<_> = batch.drain().collect();
        reader.commit_batch(batch).expect("commit_batch");
        assert_eq!(count, 2);
        assert_eq!(consumed, vec![(0, wire_new), (1, wire_borrowed)]);

        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    fn test_uncommitted_batch_close_on_caller_error() {
        let (vmo_writer, vmo_reader) = create_vmo_pair(4);
        let mut writer = FifoWriter::<TestTransaction>::new(vmo_writer, 4).unwrap();
        let mut reader = FifoReader::<TestTransaction>::new(vmo_reader, 4).unwrap();

        writer.write_transaction(&TestTransaction::borrowing(1)).unwrap();
        writer.write_transaction(&TestTransaction::borrowing(2)).unwrap();

        // Closing after a caller error while holding an uncommitted `ReadBatch` closes the FIFO
        // for both reads and writes and clears `has_uncommitted_batch()`.
        let batch = reader.drain_batch(usize::MAX).unwrap().unwrap();
        assert!(reader.has_uncommitted_batch());
        reader.close();
        assert!(reader.is_closed());
        assert!(!reader.has_uncommitted_batch());
        assert_eq!(reader.commit_batch(batch), Err(FifoError::BadState));
        assert_eq!(reader.drain_batch(1).unwrap_err(), FifoError::BadState);
        assert_eq!(
            writer.write_transaction(&TestTransaction::borrowing(3)),
            Err(FifoError::BadState)
        );

        // Closing after a caller error while holding an uncommitted `seal_layer_and_drain` batch
        // closes the FIFO and clears `has_uncommitted_batch()`.
        let (vmo_writer2, vmo_reader2) = create_vmo_pair(4);
        let mut writer2 = FifoWriter::<TestTransaction>::new(vmo_writer2, 4).unwrap();
        let mut reader2 = FifoReader::<TestTransaction>::new(vmo_reader2, 4).unwrap();
        writer2.write_transaction(&TestTransaction::borrowing(1)).unwrap();

        let (_, batch2) = reader2.seal_layer_and_drain().unwrap();
        assert!(reader2.has_uncommitted_batch());
        reader2.close();
        assert!(reader2.is_closed());
        assert!(!reader2.has_uncommitted_batch());
        assert_eq!(reader2.commit_batch(batch2), Err(FifoError::BadState));
        assert_eq!(reader2.drain_batch(1).unwrap_err(), FifoError::BadState);
        assert_eq!(
            writer2.write_transaction(&TestTransaction::borrowing(2)),
            Err(FifoError::BadState)
        );
    }

    #[fuchsia::test]
    fn test_adversarial_infinite_reservation_tamper_detection() {
        // Case 1: Peer replenishes metadata space to overdraw reservations during `drain_batch`.
        // Even though the shared atomic returns to 0, `FifoReader` tracks
        // `last_known_available_metadata_space` and rejects the unbacked 2nd transaction before
        // returning a batch, closing the FIFO.
        let (vmo_writer, vmo_reader) = create_vmo_pair(4);
        let vmo_bad_peer = vmo_writer.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
        let mut writer = FifoWriter::<TestTransaction>::new(vmo_writer, 4).unwrap();
        let mut reader = FifoReader::<TestTransaction>::new(vmo_reader, 4).unwrap();

        // 1. Initial space for 1 transaction.
        reader.set_available_metadata_space(TRANSACTION_METADATA_MAX_AMOUNT);

        // 2. Writer reserves 1 transaction. Shared space -> 0.
        writer.write_transaction(&TestTransaction::reserving(1)).unwrap();
        assert_eq!(reader.available_metadata_space(), 0);

        // 3. Bad peer replenishes space to MAX_AMOUNT illegally.
        vmo_bad_peer
            .write(&TRANSACTION_METADATA_MAX_AMOUNT.to_ne_bytes(), METADATA_SPACE_OFFSET as u64)
            .unwrap();

        // 4. Writer writes a 2nd reserving transaction. Shared space -> 0 (illegal overdraw).
        writer.write_transaction(&TestTransaction::reserving(2)).unwrap();

        // 5. Fxfs attempts to drain both: batch validation rejects the unbacked 2nd transaction
        // with `InvalidState` before returning a batch, closing the FIFO.
        let err = reader.drain_batch(usize::MAX).unwrap_err();
        assert_eq!(err, FifoError::InvalidState);
        assert!(reader.is_closed());
        assert_eq!(reader.add_available_metadata_space(100), Err(FifoError::BadState));
        assert_eq!(reader.drain_batch(usize::MAX).unwrap_err(), FifoError::BadState);
        assert_eq!(
            writer.write_transaction(&TestTransaction::borrowing(3)),
            Err(FifoError::BadState)
        );

        // Case 2: Same overdraw during `seal_layer_and_drain` rejects the tampered batch before
        // returning it.
        let (vmo_writer2, vmo_reader2) = create_vmo_pair(4);
        let vmo_bad_peer2 = vmo_writer2.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
        let mut writer2 = FifoWriter::<TestTransaction>::new(vmo_writer2, 4).unwrap();
        let mut reader2 = FifoReader::<TestTransaction>::new(vmo_reader2, 4).unwrap();
        reader2.set_available_metadata_space(TRANSACTION_METADATA_MAX_AMOUNT);
        writer2.write_transaction(&TestTransaction::reserving(1)).unwrap();
        vmo_bad_peer2
            .write(&TRANSACTION_METADATA_MAX_AMOUNT.to_ne_bytes(), METADATA_SPACE_OFFSET as u64)
            .unwrap();
        writer2.write_transaction(&TestTransaction::reserving(2)).unwrap();

        let err2 = reader2.seal_layer_and_drain().unwrap_err();
        assert_eq!(err2, FifoError::InvalidState);
        assert!(reader2.is_closed());

        // Case 3: Peer inflates credit to 2 * MAX_AMOUNT and pushes 1 reserving transaction,
        // leaving shared credit (MAX_AMOUNT) > updated `last_known_available_metadata_space` (0).
        let (vmo_writer3, vmo_reader3) = create_vmo_pair(4);
        let vmo_bad_peer3 = vmo_writer3.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
        let mut writer3 = FifoWriter::<TestTransaction>::new(vmo_writer3, 4).unwrap();
        let mut reader3 = FifoReader::<TestTransaction>::new(vmo_reader3, 4).unwrap();
        reader3.set_available_metadata_space(TRANSACTION_METADATA_MAX_AMOUNT);
        vmo_bad_peer3
            .write(
                &(TRANSACTION_METADATA_MAX_AMOUNT * 2).to_ne_bytes(),
                METADATA_SPACE_OFFSET as u64,
            )
            .unwrap();
        writer3.write_transaction(&TestTransaction::reserving(1)).unwrap();

        let err3 = reader3.drain_batch(usize::MAX).unwrap_err();
        assert_eq!(err3, FifoError::InvalidState);
        assert!(reader3.is_closed());
    }

    fn create_fifo_pair<T>(capacity_slots: u32) -> (FifoWriter<T>, FifoReader<T>) {
        let (vmo_writer, vmo_reader) = create_vmo_pair(capacity_slots);
        (
            FifoWriter::new(vmo_writer, capacity_slots).unwrap(),
            FifoReader::new(vmo_reader, capacity_slots).unwrap(),
        )
    }

    fn drain_tx_ids(batch: &mut ReadBatch<TestTransaction>) -> Vec<u64> {
        batch.drain().map(|(_, tx)| tx.tx_id).collect()
    }

    #[fuchsia::test]
    fn test_deferred_commit_batch_wakes_writer_after_credit_replenishment() {
        let (writer, mut reader) = create_fifo_pair::<TestTransaction>(2);
        let writer = Arc::new(Mutex::new(writer));
        reader.set_available_metadata_space(TRANSACTION_METADATA_MAX_AMOUNT * 2);

        writer.lock().write_transaction(&TestTransaction::reserving(1)).unwrap();
        writer.lock().write_transaction(&TestTransaction::reserving(2)).unwrap();
        assert!(!writer.lock().has_room());
        assert_eq!(writer.lock().available_metadata_space(), 0);

        let (tx_sleeping, rx_sleeping) = mpsc::channel();
        writer.lock().callback_before_wait_for_room_sleep = Some(Arc::new(move || {
            let _ = tx_sleeping.send(());
        }));

        let writer_clone = Arc::clone(&writer);
        let writer_thread = std::thread::spawn(move || {
            FifoWriter::wait_for_room(&writer_clone).expect("wait_for_room");
            // Immediately reserve metadata space on wakeup: must observe credits replenished
            // prior to `commit_batch` rather than failing with spurious `FifoError::NoSpace`.
            writer_clone
                .lock()
                .write_transaction(&TestTransaction::reserving(3))
                .expect("write_transaction after wakeup");
        });

        rx_sleeping.recv().unwrap();

        let mut batch = reader.drain_batch(2).unwrap().expect("expected pending batch");
        assert_eq!(batch.len(), 2);
        // Before `commit_batch`, slots remain occupied in shared memory.
        assert!(!writer.lock().has_room());
        assert_eq!(drain_tx_ids(&mut batch), vec![1, 2]);

        // Replenish credits BEFORE publishing `read_ptr` via `commit_batch`.
        reader.add_available_metadata_space(TRANSACTION_METADATA_MAX_AMOUNT * 2).unwrap();
        reader.commit_batch(batch).unwrap();

        writer_thread.join().expect("writer thread join");
        assert_eq!(reader.pending_transactions_count(), 1);
    }

    #[fuchsia::test]
    fn test_partial_drain_batch_and_seal_layer_and_drain() {
        let (mut writer, mut reader) = create_fifo_pair::<TestTransaction>(4);
        assert_eq!(reader.capacity_slots(), 4);
        assert_eq!(reader.layer_seq(), 0);

        for id in 1..=4 {
            writer.write_transaction(&TestTransaction::borrowing(id)).unwrap();
        }
        assert!(!writer.has_room());

        // Drain only 2 of the 4 pending items.
        let mut batch1 = reader.drain_batch(2).unwrap().unwrap();
        assert_eq!(drain_tx_ids(&mut batch1), vec![1, 2]);
        reader.commit_batch(batch1).unwrap();
        assert!(writer.has_room());
        assert_eq!(reader.pending_transactions_count(), 2);

        // Drain the remaining 2 items via `seal_layer_and_drain`.
        let (new_layer_seq, mut batch2) = reader.seal_layer_and_drain().unwrap();
        assert_eq!(new_layer_seq, 1);
        assert_eq!(reader.layer_seq(), 1);
        assert_eq!(drain_tx_ids(&mut batch2), vec![3, 4]);
        reader.commit_batch(batch2).unwrap();
        assert_eq!(reader.pending_transactions_count(), 0);

        // Starting a second drain while an uncommitted batch is active fails and closes the FIFO.
        let (_, _uncommitted) = reader.seal_layer_and_drain().unwrap();
        assert_eq!(reader.drain_batch(1).unwrap_err(), FifoError::InvalidBatchState);
        assert!(reader.is_closed());
    }

    #[fuchsia::test]
    fn test_drain_batch_if_any_match_chunks_until_target_item() {
        let (mut writer, mut reader) = create_fifo_pair::<TestTransaction>(8);
        for id in 1..=7 {
            writer.write_transaction(&TestTransaction::borrowing(id)).unwrap();
        }

        // Predicate with no match leaves all items pending.
        assert!(reader.drain_batch_if_any_match(3, |tx| tx.tx_id == 99).unwrap().is_none());
        assert_eq!(reader.pending_transactions_count(), 7);

        // Matching item #5 drains in bounded chunks of 3 until item #5 is consumed, then stops
        // without draining trailing non-matching items (#7).
        let mut batch1 = reader.drain_batch_if_any_match(3, |tx| tx.tx_id == 5).unwrap().unwrap();
        assert_eq!(drain_tx_ids(&mut batch1), vec![1, 2, 3]);
        reader.commit_batch(batch1).unwrap();

        let mut batch2 = reader.drain_batch_if_any_match(3, |tx| tx.tx_id == 5).unwrap().unwrap();
        assert_eq!(drain_tx_ids(&mut batch2), vec![4, 5, 6]);
        reader.commit_batch(batch2).unwrap();

        assert!(reader.drain_batch_if_any_match(3, |tx| tx.tx_id == 5).unwrap().is_none());
        assert_eq!(reader.pending_transactions_count(), 1);
    }

    #[fuchsia::test]
    fn test_wire_command_transaction_and_purge_round_trip() {
        let (mut writer, mut reader) = create_fifo_pair::<WireCommand>(4);

        // Purge does not require metadata space reservation even when available space is 0.
        let purge_obj = WireCommand::Purge { object_id: 42, attribute_id: None };
        let purge_attr = WireCommand::Purge { object_id: 42, attribute_id: Some(AttributeId(64)) };
        assert!(!purge_obj.needs_reservation());
        assert!(!purge_attr.needs_reservation());
        writer.write_transaction(&purge_obj).unwrap();
        writer.write_transaction(&purge_attr).unwrap();

        let tx_cmd = WireCommand::from(WireTransaction {
            flags: WireTransactionFlags::BORROW_METADATA,
            mutations: vec![],
        });
        assert!(!tx_cmd.needs_reservation());
        writer.write_transaction(&tx_cmd).unwrap();

        let reserving_cmd = WireCommand::Transaction(WireTransaction {
            flags: WireTransactionFlags::empty(),
            mutations: vec![],
        });
        assert!(reserving_cmd.needs_reservation());
        assert_eq!(writer.write_transaction(&reserving_cmd), Err(FifoError::NoSpace));

        reader.add_available_metadata_space(TRANSACTION_METADATA_MAX_AMOUNT).unwrap();
        writer.write_transaction(&reserving_cmd).unwrap();

        let mut batch = reader.drain_batch(4).unwrap().unwrap();
        let seen: Vec<WireCommand> = batch.drain().map(|(_, cmd)| cmd).collect();
        reader.commit_batch(batch).unwrap();
        assert_eq!(seen, vec![purge_obj, purge_attr, tx_cmd, reserving_cmd]);
    }

    #[fuchsia::test]
    fn test_commit_batch_reasserts_readable_signal_when_new_items_arrived() {
        let (mut writer, mut reader) = create_fifo_pair::<TestTransaction>(4);
        let is_readable = |vmo: &zx::Vmo| {
            vmo.wait_one(FIFO_READABLE_SIGNAL, zx::MonotonicInstant::INFINITE_PAST)
                .to_result()
                .is_ok_and(|s| s.contains(FIFO_READABLE_SIGNAL))
        };

        // 1. Writer pushes item #1; reader drains it into an uncommitted ReadBatch.
        writer.write_transaction(&TestTransaction::borrowing(1)).unwrap();
        let mut batch1 = reader.drain_batch(1).unwrap().unwrap();
        assert_eq!(reader.pending_transactions_count(), 0);

        // 2. Simulate `fifo_consumer_loop` clearing `FIFO_READABLE_SIGNAL` while `batch1` is still
        // uncommitted (`read_ptr == 0, write_ptr == 1`).
        reader.vmo().signal(FIFO_READABLE_SIGNAL, zx::Signals::empty()).unwrap();
        assert!(!is_readable(reader.vmo()));

        // 3. Writer appends item #2 while `batch1` is uncommitted. Because shared memory is
        // non-empty (`read_ptr=0 != write_ptr=1`), the writer does NOT assert
        // `FIFO_READABLE_SIGNAL`.
        writer.write_transaction(&TestTransaction::borrowing(2)).unwrap();
        assert!(!is_readable(reader.vmo()));

        // 4. `commit_batch(batch1)` advances `read_ptr` from 0 -> 1 and sees `write_ptr (2) != 1`,
        // so it must re-assert `FIFO_READABLE_SIGNAL` to wake any sleeping consumer.
        assert_eq!(drain_tx_ids(&mut batch1), vec![1]);
        reader.commit_batch(batch1).unwrap();
        assert!(
            is_readable(reader.vmo()),
            "commit_batch must assert FIFO_READABLE_SIGNAL when unread items remain"
        );

        // 5. Draining and committing the final item with no further writes leaves no readable
        // signal asserted after clearing.
        let mut batch2 = reader.drain_batch(1).unwrap().unwrap();
        reader.vmo().signal(FIFO_READABLE_SIGNAL, zx::Signals::empty()).unwrap();
        assert_eq!(drain_tx_ids(&mut batch2), vec![2]);
        reader.commit_batch(batch2).unwrap();
        assert!(!is_readable(reader.vmo()));
    }

    #[fuchsia::test]
    fn test_empty_seal_and_partial_drain_signals_across_u16_wraparound() {
        let has_signal = |vmo: &zx::Vmo, sig: zx::Signals| {
            vmo.wait_one(sig, zx::MonotonicInstant::INFINITE_PAST)
                .to_result()
                .is_ok_and(|s| s.contains(sig))
        };

        let (mut writer, mut reader) = create_fifo_pair::<TestTransaction>(4);
        writer.set_initial_sequence_for_test(0xFFFE, 0xFFFE, 0);
        reader.set_initial_sequence_for_test(0xFFFE, 0);

        // 1. Empty `seal_layer_and_drain` at 0xFFFE: `batch.is_empty()`, `has_uncommitted_batch()`
        // is true while `pending_transactions_count()` is 0. Fill all 4 slots across
        // 0xFFFE..=0x0001 so the ring becomes full (`write_ptr = 0x0002`, `read_ptr = 0xFFFE`),
        // clear signals, and commit `empty_batch`. Because `consumed_pending == 0`, `commit_batch`
        // must re-assert `FIFO_READABLE_SIGNAL` without spuriously asserting `FIFO_WRITABLE_SIGNAL`
        // even though `prev_state.is_full(4)` is true.
        assert!(!reader.has_uncommitted_batch());
        let (sealed_seq, empty_batch) = reader.seal_layer_and_drain().unwrap();
        assert_eq!(sealed_seq, 1);
        assert!(empty_batch.is_empty());
        assert_eq!(empty_batch.len(), 0);
        assert!(reader.has_uncommitted_batch());
        assert_eq!(reader.pending_transactions_count(), 0);

        let commit_res = writer.write_transaction(&TestTransaction::borrowing(10)).unwrap();
        assert_eq!(commit_res.tx_seq, 0xFFFE);
        assert_eq!(commit_res.new_layer_seq, Some(1));
        for id in [11, 12, 13] {
            writer.write_transaction(&TestTransaction::borrowing(id)).unwrap();
        }
        assert!(!writer.has_room());
        reader
            .vmo()
            .signal(FIFO_READABLE_SIGNAL | FIFO_WRITABLE_SIGNAL, zx::Signals::empty())
            .unwrap();

        reader.commit_batch(empty_batch).unwrap();
        assert!(!reader.has_uncommitted_batch());
        assert!(has_signal(reader.vmo(), FIFO_READABLE_SIGNAL));
        assert!(!has_signal(reader.vmo(), FIFO_WRITABLE_SIGNAL));

        // 2. Clear signals and drain 2 items across 0xFFFE, 0xFFFF -> `new_read_ptr = 0x0000`.
        reader
            .vmo()
            .signal(FIFO_READABLE_SIGNAL | FIFO_WRITABLE_SIGNAL, zx::Signals::empty())
            .unwrap();
        let mut batch1 = reader.drain_batch(2).unwrap().unwrap();
        assert!(!batch1.is_empty());
        assert!(reader.has_uncommitted_batch());
        assert_eq!(reader.pending_transactions_count(), 2);
        let seqs_and_ids: Vec<(u16, u64)> =
            batch1.drain().map(|(seq, tx)| (seq, tx.tx_id)).collect();
        assert_eq!(seqs_and_ids, vec![(0xFFFE, 10), (0xFFFF, 11)]);
        assert!(batch1.is_empty());

        // `commit_batch` frees 2 slots from a full ring AND sees 2 unread items at 0x0000..0x0002,
        // so both `FIFO_WRITABLE_SIGNAL` and `FIFO_READABLE_SIGNAL` must be asserted.
        reader.commit_batch(batch1).unwrap();
        assert!(!reader.has_uncommitted_batch());
        assert!(has_signal(reader.vmo(), FIFO_WRITABLE_SIGNAL));
        assert!(has_signal(reader.vmo(), FIFO_READABLE_SIGNAL));

        let mut batch2 = reader.drain_batch(4).unwrap().unwrap();
        let seqs_and_ids2: Vec<(u16, u64)> =
            batch2.drain().map(|(seq, tx)| (seq, tx.tx_id)).collect();
        assert_eq!(seqs_and_ids2, vec![(0x0000, 12), (0x0001, 13)]);
        reader.commit_batch(batch2).unwrap();
        assert_eq!(reader.pending_transactions_count(), 0);
    }

    #[fuchsia::test]
    fn test_batch_lifecycle_misuse_errors_close_fifo() {
        // 1. Re-entering `drain_batch`, `drain_batch_if_any_match`, or `seal_layer_and_drain`
        // while an uncommitted batch is active returns `InvalidBatchState` and closes the FIFO.
        for mode in 0..3 {
            let (mut writer, mut reader) = create_fifo_pair::<TestTransaction>(4);
            writer.write_transaction(&TestTransaction::borrowing(1)).unwrap();
            let _held = reader.drain_batch(1).unwrap().unwrap();
            assert!(reader.has_uncommitted_batch());

            let err = match mode {
                0 => reader.drain_batch(1).unwrap_err(),
                1 => reader.drain_batch_if_any_match(1, |_| true).unwrap_err(),
                _ => reader.seal_layer_and_drain().unwrap_err(),
            };
            assert_eq!(err, FifoError::InvalidBatchState);
            assert!(reader.is_closed());
            assert!(!reader.has_uncommitted_batch());
            assert_eq!(
                writer.write_transaction(&TestTransaction::borrowing(2)),
                Err(FifoError::BadState)
            );
        }

        // 2. Committing a `ReadBatch` from a different `FifoReader` (even with matching sequence
        // pointers `0..0` or `0..1`) returns `InvalidBatchState` and closes the target reader.
        let (_writer_a, mut reader_a) = create_fifo_pair::<TestTransaction>(4);
        let (_writer_b, mut reader_b) = create_fifo_pair::<TestTransaction>(4);
        let (_, batch_from_a) = reader_a.seal_layer_and_drain().unwrap();
        let (_, _batch_from_b) = reader_b.seal_layer_and_drain().unwrap();

        assert_eq!(reader_b.commit_batch(batch_from_a), Err(FifoError::InvalidBatchState));
        assert!(reader_b.is_closed());
        assert!(!reader_b.has_uncommitted_batch());

        // 3. Committing when no uncommitted batch is active returns `InvalidBatchState` and closes.
        let (_writer_c, mut reader_c) = create_fifo_pair::<TestTransaction>(4);
        let (_, batch_from_a2) = {
            let (_w, mut r) = create_fifo_pair::<TestTransaction>(4);
            r.seal_layer_and_drain().unwrap()
        };
        assert_eq!(reader_c.commit_batch(batch_from_a2), Err(FifoError::InvalidBatchState));
        assert!(reader_c.is_closed());
    }

    #[fuchsia::test]
    async fn test_wait_for_data_rejects_uncommitted_batch() {
        let is_readable = |vmo: &zx::Vmo| {
            vmo.wait_one(FIFO_READABLE_SIGNAL, zx::MonotonicInstant::INFINITE_PAST)
                .to_result()
                .is_ok_and(|s| s.contains(FIFO_READABLE_SIGNAL))
        };

        // 1. Non-empty uncommitted batch: `wait_for_data` fails before clearing
        // `FIFO_READABLE_SIGNAL` and does not close the FIFO.
        let (mut writer, mut reader) = create_fifo_pair::<TestTransaction>(4);
        writer.write_transaction(&TestTransaction::borrowing(1)).unwrap();
        let batch = reader.drain_batch(1).unwrap().unwrap();
        assert_eq!(reader.pending_transactions_count(), 0);
        assert!(is_readable(reader.vmo()));

        assert_eq!(reader.wait_for_data().await, Err(FifoError::InvalidBatchState));
        assert!(!reader.is_closed());
        assert!(reader.has_uncommitted_batch());
        assert!(is_readable(reader.vmo()));

        reader.commit_batch(batch).unwrap();
        writer.write_transaction(&TestTransaction::borrowing(2)).unwrap();
        assert!(reader.wait_for_data().await.is_ok());
        let batch2 = reader.drain_batch(1).unwrap().unwrap();
        reader.commit_batch(batch2).unwrap();

        // 2. Empty uncommitted batch from `seal_layer_and_drain` also returns `InvalidBatchState`,
        // while `close()` takes precedence (`BadState`).
        let (_, empty_batch) = reader.seal_layer_and_drain().unwrap();
        assert!(empty_batch.is_empty());
        assert_eq!(reader.wait_for_data().await, Err(FifoError::InvalidBatchState));
        assert!(!reader.is_closed());

        reader.close();
        assert_eq!(reader.wait_for_data().await, Err(FifoError::BadState));
    }

    #[fuchsia::test]
    fn test_honest_max_cas_contention_succeeds() {
        const CAPACITY: u32 = 4;
        const EXPECTED_MAX_ATTEMPTS: usize = CAPACITY as usize + 1;

        // 1. `seal_layer_and_drain` tolerates `capacity_slots` honest writer commits between CAS
        // retries and succeeds on the `(capacity_slots + 1)`th attempt.
        let (writer, mut reader) = create_fifo_pair::<TestTransaction>(CAPACITY);
        let writer = Arc::new(Mutex::new(writer));
        let writer_cb = Arc::clone(&writer);
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_cb = Arc::clone(&attempts);
        reader.callback_before_cas_attempt = Some(Arc::new(move |attempt| {
            attempts_cb.store(attempt + 1, Ordering::Relaxed);
            if attempt < CAPACITY as usize {
                writer_cb
                    .lock()
                    .write_transaction(&TestTransaction::borrowing(attempt as u64))
                    .unwrap();
            }
        }));
        let (layer_seq, mut batch) = reader.seal_layer_and_drain().unwrap();
        reader.callback_before_cas_attempt = None;
        assert_eq!(attempts.load(Ordering::Relaxed), EXPECTED_MAX_ATTEMPTS);
        assert!(!reader.is_closed());
        assert_eq!(layer_seq, 1);
        assert_eq!(drain_tx_ids(&mut batch), vec![0, 1, 2, 3]);
        reader.commit_batch(batch).unwrap();

        // 2. `commit_batch` on a partial batch tolerates maximal remaining honest writer commits
        // (`capacity_slots - 1`) while `old_read_ptr` has not yet advanced.
        let (mut writer, mut reader) = create_fifo_pair::<TestTransaction>(CAPACITY);
        writer.write_transaction(&TestTransaction::borrowing(10)).unwrap();
        let mut batch = reader.drain_batch(1).unwrap().unwrap();
        assert_eq!(batch.drain().count(), 1);
        let writer = Arc::new(Mutex::new(writer));
        let writer_cb = Arc::clone(&writer);
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_cb = Arc::clone(&attempts);
        reader.callback_before_cas_attempt = Some(Arc::new(move |attempt| {
            attempts_cb.store(attempt + 1, Ordering::Relaxed);
            if attempt < CAPACITY as usize - 1 {
                writer_cb
                    .lock()
                    .write_transaction(&TestTransaction::borrowing(11 + attempt as u64))
                    .unwrap();
            }
        }));
        reader.commit_batch(batch).unwrap();
        reader.callback_before_cas_attempt = None;
        assert_eq!(attempts.load(Ordering::Relaxed), CAPACITY as usize);
        assert!(!reader.is_closed());
        let mut rem_batch = reader.drain_batch(usize::MAX).unwrap().unwrap();
        assert_eq!(drain_tx_ids(&mut rem_batch), vec![11, 12, 13]);
        reader.commit_batch(rem_batch).unwrap();

        // 3. `commit_batch` on an empty batch from `seal_layer_and_drain` tolerates all
        // `capacity_slots` concurrent writer commits and succeeds on attempt `capacity_slots + 1`.
        let (writer, mut reader) = create_fifo_pair::<TestTransaction>(CAPACITY);
        let (_, empty_batch) = reader.seal_layer_and_drain().unwrap();
        assert!(empty_batch.is_empty());
        let writer = Arc::new(Mutex::new(writer));
        let writer_cb = Arc::clone(&writer);
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_cb = Arc::clone(&attempts);
        reader.callback_before_cas_attempt = Some(Arc::new(move |attempt| {
            attempts_cb.store(attempt + 1, Ordering::Relaxed);
            if attempt < CAPACITY as usize {
                writer_cb
                    .lock()
                    .write_transaction(&TestTransaction::borrowing(30 + attempt as u64))
                    .unwrap();
            }
        }));
        reader.commit_batch(empty_batch).unwrap();
        reader.callback_before_cas_attempt = None;
        assert_eq!(attempts.load(Ordering::Relaxed), EXPECTED_MAX_ATTEMPTS);
        assert!(!reader.is_closed());
        let mut rem_batch = reader.drain_batch(usize::MAX).unwrap().unwrap();
        assert_eq!(drain_tx_ids(&mut rem_batch), vec![30, 31, 32, 33]);
        reader.commit_batch(rem_batch).unwrap();

        // 4. `add_available_metadata_space` tolerates `capacity_slots` honest reservations.
        let (writer, mut reader) = create_fifo_pair::<TestTransaction>(CAPACITY);
        reader
            .add_available_metadata_space(CAPACITY as u64 * TRANSACTION_METADATA_MAX_AMOUNT)
            .unwrap();
        let writer = Arc::new(Mutex::new(writer));
        let writer_cb = Arc::clone(&writer);
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_cb = Arc::clone(&attempts);
        reader.callback_before_cas_attempt = Some(Arc::new(move |attempt| {
            attempts_cb.store(attempt + 1, Ordering::Relaxed);
            if attempt < CAPACITY as usize {
                writer_cb
                    .lock()
                    .write_transaction(&TestTransaction::reserving(20 + attempt as u64))
                    .unwrap();
            }
        }));
        let new_space = reader.add_available_metadata_space(123).unwrap();
        reader.callback_before_cas_attempt = None;
        assert_eq!(attempts.load(Ordering::Relaxed), EXPECTED_MAX_ATTEMPTS);
        assert!(!reader.is_closed());
        assert_eq!(new_space, 123);
    }

    #[fuchsia::test]
    fn test_adversarial_cas_livelock_closes_fifo() {
        const CAPACITY: u32 = 4;
        const EXPECTED_MAX_ATTEMPTS: usize = CAPACITY as usize + 1;

        // 1. Bounded CAS livelock protection in `add_available_metadata_space`.
        let (writer, mut reader) = create_fifo_pair::<TestTransaction>(CAPACITY);
        let vmo_bad_peer = writer.vmo().duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
        reader.add_available_metadata_space(1000).unwrap();
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_cb = Arc::clone(&attempts);
        reader.callback_before_cas_attempt = Some(Arc::new(move |attempt| {
            attempts_cb.store(attempt + 1, Ordering::Relaxed);
            // Decrease metadata space monotonically (passes tampering check) right before each CAS.
            let next_val = 999u64 - attempt as u64;
            vmo_bad_peer.write(&next_val.to_ne_bytes(), METADATA_SPACE_OFFSET as u64).unwrap();
        }));
        assert_eq!(reader.add_available_metadata_space(100), Err(FifoError::InvalidState));
        assert!(reader.is_closed());
        assert!(writer.is_closed());
        assert_eq!(reader.last_known_available_metadata_space(), 1000);
        assert_eq!(reader.layer_seq(), 0);
        assert!(!reader.has_uncommitted_batch());
        assert_eq!(attempts.load(Ordering::Relaxed), EXPECTED_MAX_ATTEMPTS);

        // 2. Bounded CAS livelock protection in `seal_layer_and_drain`.
        let (writer, mut reader) = create_fifo_pair::<TestTransaction>(CAPACITY);
        let vmo_bad_peer = writer.vmo().duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_cb = Arc::clone(&attempts);
        reader.callback_before_cas_attempt =
            Some(Arc::new(move |attempt| {
                attempts_cb.store(attempt + 1, Ordering::Relaxed);
                // Flip `write_ptr` between valid in-capacity values 1 and 2 right before each CAS.
                let toggled = SharedStateWord(0)
                    .with_read_ptr(0)
                    .with_write_ptr(if attempt % 2 == 0 { 1 } else { 2 });
                vmo_bad_peer.write(&toggled.0.to_ne_bytes(), 0).unwrap();
            }));
        assert_eq!(reader.seal_layer_and_drain().unwrap_err(), FifoError::InvalidState);
        assert!(reader.is_closed());
        assert!(writer.is_closed());
        assert_eq!(reader.layer_seq(), 0);
        assert!(!reader.has_uncommitted_batch());
        assert_eq!(attempts.load(Ordering::Relaxed), EXPECTED_MAX_ATTEMPTS);

        // 3. Bounded CAS livelock protection in `commit_batch` (`advance_read_ptr`).
        let (mut writer, mut reader) = create_fifo_pair::<TestTransaction>(CAPACITY);
        writer.write_transaction(&TestTransaction::borrowing(1)).unwrap();
        let batch = reader.drain_batch(1).unwrap().unwrap();
        let vmo_bad_peer = writer.vmo().duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_cb = Arc::clone(&attempts);
        reader.callback_before_cas_attempt =
            Some(Arc::new(move |attempt| {
                attempts_cb.store(attempt + 1, Ordering::Relaxed);
                // Toggle `write_ptr` between valid pending counts 2 and 3 right before each CAS.
                let toggled = SharedStateWord(0)
                    .with_read_ptr(0)
                    .with_write_ptr(if attempt % 2 == 0 { 2 } else { 3 });
                vmo_bad_peer.write(&toggled.0.to_ne_bytes(), 0).unwrap();
            }));
        assert_eq!(reader.commit_batch(batch), Err(FifoError::InvalidState));
        assert!(reader.is_closed());
        assert!(writer.is_closed());
        assert!(!reader.has_uncommitted_batch());
        assert_eq!(attempts.load(Ordering::Relaxed), EXPECTED_MAX_ATTEMPTS);
    }

    #[fuchsia::test]
    fn test_shared_state_word_cas_predicates() {
        let cap = 4;

        // Valid wrap-around advance: read 0xFFFF -> 0x0001 while write is 0x0002 (pending = 3 <= 4,
        // consumed = 2 <= 3).
        let word =
            SharedStateWord(0).with_read_ptr(0xFFFF).with_write_ptr(0x0002).with_layer_seq(7);
        assert_eq!(
            word.try_advance_read_ptr(0xFFFF, 7, 0x0001, cap),
            Some(word.with_read_ptr(0x0001))
        );

        // Mismatched `read_ptr` or `layer_seq` is rejected.
        assert_eq!(word.try_advance_read_ptr(0xFFFE, 7, 0x0001, cap), None);
        assert_eq!(word.try_advance_read_ptr(0xFFFF, 6, 0x0001, cap), None);
        assert_eq!(word.try_seal_layer(0xFFFE, 7, cap), None);
        assert_eq!(word.try_seal_layer(0xFFFF, 6, cap), None);

        // `total_pending < consumed_pending` (writer rolled backwards behind `new_read_ptr`).
        let rolled_back_write =
            SharedStateWord(0).with_read_ptr(0xFFFF).with_write_ptr(0x0000).with_layer_seq(7);
        assert_eq!(rolled_back_write.try_advance_read_ptr(0xFFFF, 7, 0x0001, cap), None);

        // Overflowed `total_pending > capacity_slots`.
        let overflowed =
            SharedStateWord(0).with_read_ptr(0xFFFF).with_write_ptr(0x0004).with_layer_seq(7);
        assert_eq!(overflowed.try_advance_read_ptr(0xFFFF, 7, 0x0001, cap), None);
        assert_eq!(overflowed.try_seal_layer(0xFFFF, 7, cap), None);

        // `MAX_CAPACITY_SLOTS` boundary.
        let max_full = SharedStateWord(0)
            .with_read_ptr(100)
            .with_write_ptr(100u16.wrapping_add(MAX_CAPACITY_SLOTS as u16))
            .with_layer_seq(9);
        assert_eq!(
            max_full.try_seal_layer(100, 9, MAX_CAPACITY_SLOTS),
            Some(max_full.with_incremented_layer_seq())
        );
        assert_eq!(
            max_full.try_advance_read_ptr(100, 9, 105, MAX_CAPACITY_SLOTS),
            Some(max_full.with_read_ptr(105))
        );
        let too_many = SharedStateWord(0)
            .with_read_ptr(100)
            .with_write_ptr(100u16.wrapping_add(MAX_CAPACITY_SLOTS as u16 + 1))
            .with_layer_seq(9);
        assert_eq!(too_many.try_seal_layer(100, 9, MAX_CAPACITY_SLOTS), None);
        assert_eq!(too_many.try_advance_read_ptr(100, 9, 105, MAX_CAPACITY_SLOTS), None);
    }
}
