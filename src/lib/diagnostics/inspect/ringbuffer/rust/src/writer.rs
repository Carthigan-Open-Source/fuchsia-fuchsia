// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::circular::CircularSliceMut;
use crate::error::WriteError;
use crate::format::{HEADER_SIZE, MAX_CAPACITY, RingBufferHeader};
use crate::varint::{MAX_RECORD_SIZE, MAX_VARINT_BYTES, decode_varint, encode_varint};
use fuchsia_inspect::{BlobProperty, Node};
use std::borrow::Cow;

const MIN_BUFFER_SIZE: usize = HEADER_SIZE + 1;

/// Fixed-capacity `"RB01"` circular binary ring buffer backed by an Inspect [`BlobProperty`].
///
/// The content of this property type is opaque to the diagnostics and forensics systems.
///
/// Records are stored as canonical 1- to 4-byte unsigned LEB128 length prefixes followed by raw
/// payload bytes inside a circular region of `capacity` bytes (immediately following the 32-byte
/// `"RB01"` framing header). Zero-length records (`&[]`) are allowed and occupy a single `0x00`
/// framing byte. When space is insufficient for a new record, the oldest live records are evicted
/// in FIFO order within a single [`BlobProperty::atomic_write`] transaction.
///
/// Dropping a `RingBuffer` drops its owned [`BlobProperty`], removing it from the parent Inspect
/// [`Node`].
///
/// # Examples
///
/// ```no_run
/// use fuchsia_inspect::Inspector;
/// use inspect_ringbuffer::{RingBuffer, WriteError};
///
/// fn record_sample(inspector: &Inspector) -> Result<RingBuffer, WriteError> {
///     // 4032 usable bytes + 32-byte "RB01" header + 32-byte "BLOB" header fits in one 4 KiB page.
///     let mut ring = RingBuffer::new(inspector.root(), "events", 4032)?;
///     ring.append(b"event-1")?;
///     Ok(ring)
/// }
/// ```
#[derive(Debug)]
pub struct RingBuffer {
    blob: BlobProperty,
    header: RingBufferHeader,
}

impl RingBuffer {
    /// Creates a new [`BlobProperty`] attached to `node` and initializes an empty `"RB01"` ring
    /// buffer with `capacity` usable ring payload bytes (excluding both the 32-byte `"BLOB"` VMO
    /// header and the 32-byte `"RB01"` framing header).
    ///
    /// The total logical VMO size is `64 + capacity`, which the backing `BlobProperty` pads up to
    /// the next 4 KiB page boundary (for example, `capacity = 4032` fits in one 4 KiB page,
    /// whereas `capacity = 4096` allocates two pages).
    ///
    /// Creation and `"RB01"` header initialization run inside [`Node::atomic_update`] so readers
    /// (both parent-VMO readers and direct `ListBlobChildNames` / `OpenBlobChild` callers) do not
    /// observe an uninitialized header.
    ///
    /// The content of this property type is opaque to the diagnostics and forensics systems.
    ///
    /// # Errors
    ///
    /// - [`WriteError::ZeroCapacity`] if `capacity == 0`.
    /// - [`WriteError::CapacityExceedsMax`] if `capacity > MAX_CAPACITY`.
    /// - [`WriteError::ArithmeticOverflow`] if `HEADER_SIZE + capacity` overflows `usize`.
    /// - [`WriteError::NoOp`] if `node` is a no-op or allocating the backing [`BlobProperty`]
    ///   failed (yielding a no-op property).
    /// - [`WriteError::Inspect`] if the underlying [`BlobProperty::atomic_write`] fails with an
    ///   unexpected Inspect error.
    pub fn new<'a>(
        node: &Node,
        name: impl Into<Cow<'a, str>>,
        capacity: usize,
    ) -> Result<Self, WriteError> {
        if capacity == 0 {
            return Err(WriteError::ZeroCapacity);
        }
        if capacity > MAX_CAPACITY {
            return Err(WriteError::CapacityExceedsMax { capacity, max: MAX_CAPACITY });
        }
        let blob_payload_size =
            HEADER_SIZE.checked_add(capacity).ok_or(WriteError::ArithmeticOverflow)?;
        let name = name.into();
        node.atomic_update(|locked_node| {
            let blob = locked_node.create_blob_property(name, blob_payload_size);
            Self::from_blob(blob)
        })
    }

    /// Wraps an existing [`BlobProperty`] and initializes an empty `"RB01"` header at offset
    /// `0..32` of its payload.
    ///
    /// Usable ring payload capacity is `blob.payload_capacity() - HEADER_SIZE`. Initialization
    /// does not zero the remaining payload bytes so fresh `BlobProperty` allocations avoid
    /// faulting untouched VMO pages; callers reusing a previously written `BlobProperty` should
    /// zero its payload first if residual bytes must not remain. To prevent readers from observing
    /// an uninitialized header, create the blob and call `from_blob` inside the same
    /// [`Node::atomic_update`] closure.
    ///
    /// The content of this property type is opaque to the diagnostics and forensics systems.
    ///
    /// # Errors
    ///
    /// - [`WriteError::NoOp`] if `blob` is a no-op [`BlobProperty`].
    /// - [`WriteError::BufferTooSmall`] if `blob` is backed by a real buffer whose payload
    ///   capacity is less than `HEADER_SIZE + 1` (33 bytes).
    /// - [`WriteError::CapacityExceedsMax`] if `blob.payload_capacity() - HEADER_SIZE` exceeds
    ///   [`MAX_CAPACITY`].
    /// - [`WriteError::Inspect`] if [`BlobProperty::atomic_write`] returns an unexpected error.
    pub fn from_blob(blob: BlobProperty) -> Result<Self, WriteError> {
        let header = blob
            .atomic_write(|reader_writer| initialize_slice(reader_writer.as_mut_slice()))
            .map_err(map_inspect_error)??;
        Ok(Self { blob, header })
    }

    /// Appends `payload` as a new record, evicting the oldest live records as needed.
    ///
    /// Zero-length records (`&[]`) are allowed and encode as a single `0x00` varint byte. Payload
    /// bounds are checked before acquiring the backing [`BlobProperty`] lock, and appending
    /// performs no heap allocations. Residual bytes left behind in the dead gap after eviction are
    /// intentionally not zeroed.
    ///
    /// If an eviction error occurs because the backing buffer is corrupted, neither the VMO bytes
    /// nor this writer's in-memory header are modified.
    ///
    /// # Errors
    ///
    /// - [`WriteError::RecordTooLarge`] if `payload.len() > MAX_RECORD_SIZE`.
    /// - [`WriteError::RecordExceedsCapacity`] if the encoded frame (1- to 4-byte varint prefix
    ///   plus `payload.len()`) exceeds [`Self::capacity`].
    /// - [`WriteError::NoOp`] if the backing [`BlobProperty`] is a no-op.
    /// - [`WriteError::BufferTooSmall`] if the backing [`BlobProperty`] slice is shorter than
    ///   `HEADER_SIZE + 1` (33 bytes).
    /// - [`WriteError::CorruptedHeader`], [`WriteError::InvalidRecordLengthPrefix`],
    ///   [`WriteError::EvictionExceedsUsedBytes`], or
    ///   [`WriteError::DroppingLastRecordLeftUsedBytes`] if the existing header or an evicted
    ///   record frame is invalid or inconsistent.
    /// - [`WriteError::InvariantFailed`] if an internal ring buffer invariant is violated.
    /// - [`WriteError::ArithmeticOverflow`] if checked offset, length, or record-count arithmetic
    ///   overflows.
    /// - [`WriteError::Inspect`] if [`BlobProperty::atomic_write`] returns an unexpected error.
    pub fn append(&mut self, payload: &[u8]) -> Result<(), WriteError> {
        let (encoded_length, varint_length) =
            encode_and_check_record_length(payload.len(), self.header.capacity())?;
        let length_prefix = &encoded_length[..varint_length];
        self.blob
            .atomic_write(|reader_writer| {
                append_encoded_to_slice(
                    &mut self.header,
                    reader_writer.as_mut_slice(),
                    length_prefix,
                    payload,
                )
            })
            .map_err(map_inspect_error)?
    }

    /// Returns the usable ring payload capacity in bytes (excluding both `"BLOB"` and `"RB01"`
    /// headers).
    #[inline]
    pub const fn capacity(&self) -> u32 {
        self.header.capacity()
    }

    /// Returns the number of live (non-evicted) records currently in the ring buffer.
    #[inline]
    pub const fn live_records(&self) -> u32 {
        self.header.live_records()
    }

    /// Returns the count of records evicted due to capacity (saturating at `u32::MAX`).
    #[inline]
    pub const fn dropped_records(&self) -> u32 {
        self.header.dropped_records()
    }

    /// Returns the number of times `write_head` has wrapped around the end of the usable payload
    /// (wrapping modulo `2^32`).
    #[inline]
    pub const fn write_head_wraparounds(&self) -> u32 {
        self.header.write_head_wraparounds()
    }

    /// Returns a read-only view of the writer's authoritative `"RB01"` header.
    #[inline]
    pub const fn header(&self) -> &RingBufferHeader {
        &self.header
    }
}

fn map_inspect_error(error: fuchsia_inspect::Error) -> WriteError {
    match error {
        fuchsia_inspect::Error::NoOp(_) => WriteError::NoOp,
        other => WriteError::Inspect(other),
    }
}

// The slice-based helpers below are kept as module-private free functions rather than methods on
// `RingBuffer` so `RingBuffer::append` can pass `&mut self.header` into
// `BlobProperty::atomic_write` without conflicting borrows on `self`, and so unit tests can
// exercise raw `&mut [u8]` slices directly without setting up an `Inspector` or backing VMO.

/// Splits `buffer` into the 32-byte `"RB01"` header slice and the non-empty ring payload slice.
///
/// # Errors
///
/// - [`WriteError::BufferTooSmall`] if `buffer.len() < MIN_BUFFER_SIZE` (`HEADER_SIZE + 1`,
///   33 bytes).
fn split_header_and_payload_mut(buffer: &mut [u8]) -> Result<(&mut [u8], &mut [u8]), WriteError> {
    let buffer_length = buffer.len();
    buffer
        .split_at_mut_checked(HEADER_SIZE)
        .filter(|(_, payload)| !payload.is_empty())
        .ok_or(WriteError::BufferTooSmall { actual: buffer_length, min: MIN_BUFFER_SIZE })
}

/// Validates that a usable payload `capacity` fits within [`MAX_CAPACITY`] and returns it as `u32`.
///
/// Callers must ensure `capacity >= 1` (for example, by splitting with
/// [`split_header_and_payload_mut`] first).
///
/// # Errors
///
/// - [`WriteError::CapacityExceedsMax`] if `capacity > MAX_CAPACITY`.
fn validate_payload_capacity(capacity: usize) -> Result<u32, WriteError> {
    match u32::try_from(capacity) {
        Ok(capacity_u32) if (capacity_u32 as usize) <= MAX_CAPACITY => Ok(capacity_u32),
        _ => Err(WriteError::CapacityExceedsMax { capacity, max: MAX_CAPACITY }),
    }
}

/// Initializes an empty `"RB01"` header at `buffer[..HEADER_SIZE]` without zeroing the remaining
/// payload bytes.
fn initialize_slice(buffer: &mut [u8]) -> Result<RingBufferHeader, WriteError> {
    let (header_bytes, payload_bytes) = split_header_and_payload_mut(buffer)?;
    let capacity_u32 = validate_payload_capacity(payload_bytes.len())?;
    let header = RingBufferHeader::new(capacity_u32);
    header_bytes.copy_from_slice(header.as_bytes());
    Ok(header)
}

/// Encodes `payload_length` as a canonical LEB128 varint and verifies the full frame (varint prefix
/// plus payload) fits within `capacity`.
///
/// Returns `(encoded_bytes, varint_length)`.
fn encode_and_check_record_length(
    payload_length: usize,
    capacity: u32,
) -> Result<([u8; MAX_VARINT_BYTES], usize), WriteError> {
    let payload_length_u32 = u32::try_from(payload_length).map_err(|_| {
        WriteError::RecordTooLarge { length: payload_length, max_record_size: MAX_RECORD_SIZE }
    })?;
    let (encoded_length, varint_length) =
        encode_varint(payload_length_u32).ok_or(WriteError::RecordTooLarge {
            length: payload_length,
            max_record_size: MAX_RECORD_SIZE,
        })?;
    let total_length_usize =
        varint_length.checked_add(payload_length).ok_or(WriteError::ArithmeticOverflow)?;
    match u32::try_from(total_length_usize) {
        Ok(total_length) if total_length <= capacity => Ok((encoded_length, varint_length)),
        _ => {
            Err(WriteError::RecordExceedsCapacity { encoded_length: total_length_usize, capacity })
        }
    }
}

/// Validates that `length_prefix_len` is non-zero, `payload_length` fits within
/// [`MAX_RECORD_SIZE`], and the framed length (`length_prefix_len + payload_length`) fits within
/// `capacity`, returning the total frame length as `u32`.
///
/// # Errors
///
/// - [`WriteError::InvariantFailed`] if `length_prefix_len == 0`.
/// - [`WriteError::RecordTooLarge`] if `payload_length > MAX_RECORD_SIZE`.
/// - [`WriteError::ArithmeticOverflow`] if `length_prefix_len + payload_length` overflows `usize`.
/// - [`WriteError::RecordExceedsCapacity`] if `length_prefix_len + payload_length > capacity`.
fn validate_record_bounds(
    length_prefix_len: usize,
    payload_length: usize,
    capacity: u32,
) -> Result<u32, WriteError> {
    if length_prefix_len == 0 {
        return Err(WriteError::InvariantFailed);
    }
    if payload_length > MAX_RECORD_SIZE {
        return Err(WriteError::RecordTooLarge {
            length: payload_length,
            max_record_size: MAX_RECORD_SIZE,
        });
    }
    let total_length_usize =
        length_prefix_len.checked_add(payload_length).ok_or(WriteError::ArithmeticOverflow)?;
    match u32::try_from(total_length_usize) {
        Ok(total_length) if total_length <= capacity => Ok(total_length),
        _ => {
            Err(WriteError::RecordExceedsCapacity { encoded_length: total_length_usize, capacity })
        }
    }
}

/// Appends a pre-encoded record (`length_prefix` + `payload`) into `buffer`, evicting the oldest
/// live records in FIFO order as needed without zeroing dead gaps.
///
/// Zero-length records (`&[]`) are allowed and encode as a single `0x00` varint byte. If an
/// eviction check fails because `header` or `buffer` is corrupted, neither `buffer` nor `*header`
/// is modified.
///
/// # Errors
///
/// Errors from internal [`RingBufferHeader::record_eviction`], [`RingBufferHeader::record_append`],
/// and [`CircularSliceMut::write_at`] calls ([`crate::error::InternalWriteError`]) are mapped onto
/// [`WriteError`] via [`From`].
///
/// - [`WriteError::BufferTooSmall`] if `buffer.len() < HEADER_SIZE + 1` (33 bytes).
/// - [`WriteError::CorruptedHeader`] if `header` is invalid or inconsistent with `buffer`.
/// - [`WriteError::RecordTooLarge`] if `payload.len() > MAX_RECORD_SIZE`.
/// - [`WriteError::RecordExceedsCapacity`] if `length_prefix.len() + payload.len()` exceeds
///   `header.capacity()`.
/// - [`WriteError::InvalidRecordLengthPrefix`], [`WriteError::EvictionExceedsUsedBytes`], or
///   [`WriteError::DroppingLastRecordLeftUsedBytes`] if an evicted record frame is invalid or
///   inconsistent.
/// - [`WriteError::InvariantFailed`] if `length_prefix` is empty or an internal ring buffer
///   invariant is violated.
/// - [`WriteError::ArithmeticOverflow`] if checked offset, length, or record-count arithmetic
///   overflows.
fn append_encoded_to_slice(
    header: &mut RingBufferHeader,
    buffer: &mut [u8],
    length_prefix: &[u8],
    payload: &[u8],
) -> Result<(), WriteError> {
    let capacity = header.capacity();
    let (header_bytes, payload_bytes) = split_header_and_payload_mut(buffer)?;

    // Work on a local copy of the header and finish eviction checks before writing any bytes so a
    // corruption error leaves both `buffer` and `*header` untouched.
    let mut next_header = *header;
    let mut used_bytes =
        next_header.validate(payload_bytes.len()).map_err(|_| WriteError::CorruptedHeader)?;
    let mut free_bytes = capacity.checked_sub(used_bytes).ok_or(WriteError::ArithmeticOverflow)?;
    let mut circular_payload =
        CircularSliceMut::new(payload_bytes).ok_or(WriteError::CorruptedHeader)?;

    let total_length = validate_record_bounds(length_prefix.len(), payload.len(), capacity)?;

    while free_bytes < total_length {
        let (record_length, varint_length) = decode_varint(
            circular_payload.as_circular_slice(),
            next_header.read_head(),
            used_bytes,
        )
        .map_err(WriteError::InvalidRecordLengthPrefix)?;
        let evicted_length =
            varint_length.checked_add(record_length).ok_or(WriteError::ArithmeticOverflow)?;
        (used_bytes, free_bytes) = next_header.record_eviction(evicted_length)?;
    }

    let write_head = next_header.write_head();
    next_header.record_append(total_length)?;
    let (payload_offset, _) = circular_payload.write_at(write_head, length_prefix)?;
    let _ = circular_payload.write_at(payload_offset, payload)?;

    header_bytes.copy_from_slice(next_header.as_bytes());
    *header = next_header;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::circular::{CircularSlice, advance_offset};
    use crate::error::ReadError;
    use crate::format::HEADER_MAGIC;
    use fuchsia_inspect::hierarchy::Property;
    use fuchsia_inspect::{Inspector, InspectorConfig, reader};
    use rand::{Rng as _, SeedableRng as _};
    use rand_xorshift::XorShiftRng;
    use std::collections::VecDeque;

    fn append_to_slice(
        header: &mut RingBufferHeader,
        buffer: &mut [u8],
        payload: &[u8],
    ) -> Result<(), WriteError> {
        let (encoded_length, varint_length) =
            encode_and_check_record_length(payload.len(), header.capacity())?;
        append_encoded_to_slice(header, buffer, &encoded_length[..varint_length], payload)
    }

    // TODO(https://fxbug.dev/573704688): Replace with `RingBufferReader` once the reader CL lands.
    fn decode_all_records(snapshot: &[u8]) -> (RingBufferHeader, Vec<Vec<u8>>) {
        let (header, payload_bytes, used_bytes) =
            RingBufferHeader::parse_from_prefix(snapshot).expect("valid snapshot header");
        let circular = CircularSlice::new(payload_bytes).expect("non-empty payload");
        let mut cursor = header.read_head();
        let mut bytes_read: u32 = 0;
        let mut records = Vec::new();
        for _ in 0..header.live_records() {
            let remaining = used_bytes.checked_sub(bytes_read).unwrap();
            let (record_length, varint_length) =
                decode_varint(circular, cursor, remaining).expect("valid varint");
            let frame_length = varint_length.checked_add(record_length).unwrap();
            assert!(frame_length <= remaining);
            let (payload_offset, _) =
                advance_offset(cursor, varint_length, header.capacity()).unwrap();
            records.push(circular.read_cow(payload_offset, record_length).unwrap().into_owned());
            let (next_cursor, _) = advance_offset(cursor, frame_length, header.capacity()).unwrap();
            cursor = next_cursor;
            bytes_read = bytes_read.checked_add(frame_length).unwrap();
        }
        assert_eq!(bytes_read, used_bytes);
        (header, records)
    }

    async fn read_blob_bytes(inspector: &Inspector, name: &str) -> Option<Vec<u8>> {
        let hierarchy = reader::read(inspector).await.expect("read inspector hierarchy");
        hierarchy.properties.into_iter().find_map(|property| match property {
            Property::Bytes(property_name, bytes) if property_name == name => Some(bytes),
            _ => None,
        })
    }

    #[fuchsia::test]
    fn new_rejects_zero_capacity() {
        let inspector = Inspector::default();
        assert_eq!(
            RingBuffer::new(inspector.root(), "ring", 0).unwrap_err(),
            WriteError::ZeroCapacity
        );
    }

    #[fuchsia::test]
    fn new_rejects_capacity_one_above_max() {
        let inspector = Inspector::default();
        assert_eq!(
            RingBuffer::new(inspector.root(), "ring", MAX_CAPACITY + 1).unwrap_err(),
            WriteError::CapacityExceedsMax { capacity: MAX_CAPACITY + 1, max: MAX_CAPACITY }
        );
    }

    #[fuchsia::test]
    fn new_rejects_usize_max_capacity() {
        let inspector = Inspector::default();
        assert_eq!(
            RingBuffer::new(inspector.root(), "ring", usize::MAX).unwrap_err(),
            WriteError::CapacityExceedsMax { capacity: usize::MAX, max: MAX_CAPACITY }
        );
    }

    #[fuchsia::test]
    fn new_rejects_no_op_inspector() {
        let inspector = Inspector::new(InspectorConfig::default().no_op());
        assert_eq!(RingBuffer::new(inspector.root(), "ring", 16).unwrap_err(), WriteError::NoOp);
    }

    #[fuchsia::test]
    fn new_initializes_accessors_for_empty_ring() {
        let inspector = Inspector::default();
        let ring = RingBuffer::new(inspector.root(), "events", 24).unwrap();
        assert_eq!(ring.capacity(), 24);
        assert_eq!(ring.live_records(), 0);
        assert_eq!(ring.dropped_records(), 0);
        assert_eq!(ring.write_head_wraparounds(), 0);
        assert_eq!(ring.header().reserved(), 0);
    }

    #[fuchsia::test]
    async fn new_publishes_empty_header_to_inspector() {
        let inspector = Inspector::default();
        let ring = RingBuffer::new(inspector.root(), "events", 24).unwrap();

        let snapshot = read_blob_bytes(&inspector, "events").await.unwrap();
        let (header, records) = decode_all_records(&snapshot);
        assert_eq!(header, *ring.header());
        assert!(records.is_empty());
    }

    #[fuchsia::test]
    fn from_blob_rejects_no_op_blob_property() {
        assert_eq!(RingBuffer::from_blob(BlobProperty::default()).unwrap_err(), WriteError::NoOp);
    }

    #[fuchsia::test]
    fn from_blob_rejects_empty_blob() {
        let inspector = Inspector::default();
        let blob = inspector.root().create_blob_property("empty", 0);
        assert_eq!(
            RingBuffer::from_blob(blob).unwrap_err(),
            WriteError::BufferTooSmall { actual: 0, min: MIN_BUFFER_SIZE }
        );
    }

    #[fuchsia::test]
    fn from_blob_rejects_header_only_blob() {
        let inspector = Inspector::default();
        let blob = inspector.root().create_blob_property("header_only", HEADER_SIZE);
        assert_eq!(
            RingBuffer::from_blob(blob).unwrap_err(),
            WriteError::BufferTooSmall { actual: HEADER_SIZE, min: MIN_BUFFER_SIZE }
        );
    }

    #[fuchsia::test]
    fn from_blob_accepts_minimum_one_byte_usable_capacity() {
        let inspector = Inspector::default();
        let blob = inspector.root().create_blob_property("min", HEADER_SIZE + 1);
        let ring = RingBuffer::from_blob(blob).expect("33-byte blob yields 1-byte ring");
        assert_eq!(ring.capacity(), 1);
        assert_eq!(ring.live_records(), 0);
        assert_eq!(ring.dropped_records(), 0);
        assert_eq!(ring.write_head_wraparounds(), 0);
        assert_eq!(ring.header().magic(), HEADER_MAGIC);
    }

    #[fuchsia::test]
    async fn from_blob_writes_empty_header() {
        let inspector = Inspector::default();
        let blob = inspector.root().create_blob_property("reused", HEADER_SIZE + 16);
        blob.write_at(0, &[0x5Au8; HEADER_SIZE + 16]).unwrap();

        let _ring = RingBuffer::from_blob(blob).unwrap();
        let snapshot = read_blob_bytes(&inspector, "reused").await.unwrap();
        let (header, records) = decode_all_records(&snapshot);
        assert_eq!(header, RingBufferHeader::new(16));
        assert!(records.is_empty());
    }

    #[fuchsia::test]
    async fn from_blob_preserves_existing_payload_bytes() {
        let inspector = Inspector::default();
        let blob = inspector.root().create_blob_property("reused", HEADER_SIZE + 16);
        blob.write_at(0, &[0x5Au8; HEADER_SIZE + 16]).unwrap();

        let _ring = RingBuffer::from_blob(blob).unwrap();
        let snapshot = read_blob_bytes(&inspector, "reused").await.unwrap();
        assert_eq!(&snapshot[HEADER_SIZE..], &[0x5Au8; 16]);
    }

    #[fuchsia::test]
    async fn from_blob_inside_atomic_update_hides_uninitialized_blob_from_direct_readers() {
        let inspector = Inspector::default();
        let ring = inspector.root().atomic_update(|locked_node| {
            let blob = locked_node.create_blob_property("events", HEADER_SIZE + 16);
            assert_eq!(
                inspector.copy_blob_vmo_data("events-0"),
                Err(fuchsia_inspect::Error::ConcurrentTransaction(1))
            );
            RingBuffer::from_blob(blob).unwrap()
        });

        let snapshot = read_blob_bytes(&inspector, "events").await.unwrap();
        let (header, records) = decode_all_records(&snapshot);
        assert_eq!(header, *ring.header());
        assert!(records.is_empty());
    }

    #[fuchsia::test]
    fn append_checks_capacity_before_locking_blob() {
        // Using a no-op `BlobProperty` proves oversized records are rejected before `atomic_write`
        // (otherwise `WriteError::NoOp` would be returned).
        let mut ring =
            RingBuffer { blob: BlobProperty::default(), header: RingBufferHeader::new(8) };
        assert_eq!(
            ring.append(&[0u8; 8]),
            Err(WriteError::RecordExceedsCapacity { encoded_length: 9, capacity: 8 })
        );
    }

    #[fuchsia::test]
    fn append_returns_noop_when_backing_blob_is_noop() {
        let mut ring =
            RingBuffer { blob: BlobProperty::default(), header: RingBufferHeader::new(8) };
        assert_eq!(ring.append(b"ok"), Err(WriteError::NoOp));
    }

    #[fuchsia::test]
    async fn append_contiguous_records_publishes_to_inspector() {
        let inspector = Inspector::default();
        let mut ring = RingBuffer::new(inspector.root(), "events", 32).unwrap();
        ring.append(b"alpha").unwrap();
        ring.append(b"beta").unwrap();
        ring.append(b"gamma").unwrap();

        assert_eq!(ring.live_records(), 3);
        assert_eq!(ring.dropped_records(), 0);
        assert_eq!(ring.write_head_wraparounds(), 0);

        let snapshot = read_blob_bytes(&inspector, "events").await.unwrap();
        let (header, records) = decode_all_records(&snapshot);
        assert_eq!(header, *ring.header());
        assert_eq!(records, vec![b"alpha".to_vec(), b"beta".to_vec(), b"gamma".to_vec()]);
    }

    #[fuchsia::test]
    async fn append_evicts_and_wraps_around_updating_counters_and_snapshot() {
        let inspector = Inspector::default();
        let mut ring = RingBuffer::new(inspector.root(), "events", 8).unwrap();
        ring.append(b"aa").unwrap(); // 3 bytes -> [0..3]
        ring.append(b"bb").unwrap(); // 3 bytes -> [3..6]
        ring.append(b"cc").unwrap(); // 3 bytes -> evicts "aa", wraps [6..8, 0..1]
        ring.append(b"dddd").unwrap(); // 5 bytes -> evicts "bb", writes [1..6]

        assert_eq!(ring.live_records(), 2);
        assert_eq!(ring.dropped_records(), 2);
        assert_eq!(ring.write_head_wraparounds(), 1);

        let snapshot = read_blob_bytes(&inspector, "events").await.unwrap();
        let (header, records) = decode_all_records(&snapshot);
        assert_eq!(header, *ring.header());
        assert_eq!(header.dropped_records(), 2);
        assert_eq!(header.write_head_wraparounds(), 1);
        assert_eq!(records, vec![b"cc".to_vec(), b"dddd".to_vec()]);
    }

    #[fuchsia::test]
    async fn append_evicts_from_full_ring_at_nonzero_equal_heads() {
        let inspector = Inspector::default();
        let mut ring = RingBuffer::new(inspector.root(), "events", 10).unwrap();
        ring.append(b"12345").unwrap(); // 6 bytes -> write_head = 6
        ring.append(b"abcd").unwrap(); // 5 bytes -> evicts "12345", read_head = 6, write_head = 1
        ring.append(b"efgh").unwrap(); // 5 bytes -> full at read_head = write_head = 6
        assert_eq!(ring.header().read_head(), 6);
        assert_eq!(ring.header().write_head(), 6);
        assert_eq!(ring.live_records(), 2);

        ring.append(b"xy").unwrap(); // 3 bytes -> evicts wrapped "abcd" from offset 6
        assert_eq!(ring.header().read_head(), 1);
        assert_eq!(ring.header().write_head(), 9);
        assert_eq!(ring.live_records(), 2);
        assert_eq!(ring.dropped_records(), 2);
        assert_eq!(ring.write_head_wraparounds(), 1);

        let snapshot = read_blob_bytes(&inspector, "events").await.unwrap();
        let (header, records) = decode_all_records(&snapshot);
        assert_eq!(header, *ring.header());
        assert_eq!(records, vec![b"efgh".to_vec(), b"xy".to_vec()]);
    }

    #[fuchsia::test]
    async fn append_drains_all_records_at_nonzero_heads_without_resetting() {
        let inspector = Inspector::default();
        let mut ring = RingBuffer::new(inspector.root(), "events", 10).unwrap();
        ring.append(b"a").unwrap(); // 2 bytes
        ring.append(b"b").unwrap(); // 2 bytes
        ring.append(b"c").unwrap(); // 2 bytes -> write_head = 6

        // Appending a full-capacity record drains all 3 records at offset 6 without resetting heads.
        ring.append(b"123456789").unwrap();
        assert_eq!(ring.header().read_head(), 6);
        assert_eq!(ring.header().write_head(), 6);
        assert_eq!(ring.live_records(), 1);
        assert_eq!(ring.dropped_records(), 3);
        assert_eq!(ring.write_head_wraparounds(), 1);

        let snapshot = read_blob_bytes(&inspector, "events").await.unwrap();
        let (header, records) = decode_all_records(&snapshot);
        assert_eq!(header, *ring.header());
        assert_eq!(records, vec![b"123456789".to_vec()]);
    }

    #[fuchsia::test]
    async fn append_saturates_dropped_and_wraps_wraparounds_at_u32_max_and_publishes_to_inspector()
    {
        let inspector = Inspector::default();
        let mut ring = RingBuffer::new(inspector.root(), "events", 4).unwrap();
        ring.append(b"abc").unwrap();

        ring.header.set_dropped_records(u32::MAX);
        ring.header.set_write_head_wraparounds(u32::MAX);
        ring.blob
            .atomic_write(|reader_writer| {
                reader_writer.as_mut_slice()[..HEADER_SIZE].copy_from_slice(ring.header.as_bytes());
            })
            .unwrap();

        // Appending a full-capacity record evicts "abc" and wraps `write_head` back to 0:
        // `dropped_records` stays saturated at `u32::MAX` while `write_head_wraparounds` wraps to
        // `0`.
        ring.append(b"def").unwrap();
        assert_eq!(ring.live_records(), 1);
        assert_eq!(ring.dropped_records(), u32::MAX);
        assert_eq!(ring.write_head_wraparounds(), 0);

        let snapshot = read_blob_bytes(&inspector, "events").await.unwrap();
        let (header, records) = decode_all_records(&snapshot);
        assert_eq!(header, *ring.header());
        assert_eq!(header.dropped_records(), u32::MAX);
        assert_eq!(header.write_head_wraparounds(), 0);
        assert_eq!(records, vec![b"def".to_vec()]);
    }

    #[fuchsia::test]
    async fn dropping_ring_buffer_removes_blob_property_from_inspector() {
        let inspector = Inspector::default();
        let mut ring = RingBuffer::new(inspector.root(), "ephemeral", 16).unwrap();
        ring.append(b"hi").unwrap();
        assert!(read_blob_bytes(&inspector, "ephemeral").await.is_some());

        drop(ring);
        assert!(read_blob_bytes(&inspector, "ephemeral").await.is_none());
    }

    #[fuchsia::test]
    fn map_inspect_error_wraps_non_noop_error() {
        assert_eq!(
            map_inspect_error(fuchsia_inspect::Error::VmoMissing),
            WriteError::Inspect(fuchsia_inspect::Error::VmoMissing)
        );
    }

    #[fuchsia::test]
    fn initialize_slice_rejects_empty_buffer() {
        let mut buffer = [];
        assert_eq!(
            initialize_slice(&mut buffer),
            Err(WriteError::BufferTooSmall { actual: 0, min: MIN_BUFFER_SIZE })
        );
    }

    #[fuchsia::test]
    fn initialize_slice_rejects_buffer_smaller_than_header() {
        let mut buffer = [0u8; HEADER_SIZE - 1];
        assert_eq!(
            initialize_slice(&mut buffer),
            Err(WriteError::BufferTooSmall { actual: HEADER_SIZE - 1, min: MIN_BUFFER_SIZE })
        );
    }

    #[fuchsia::test]
    fn initialize_slice_rejects_header_only_buffer() {
        let mut buffer = [0u8; HEADER_SIZE];
        assert_eq!(
            initialize_slice(&mut buffer),
            Err(WriteError::BufferTooSmall { actual: HEADER_SIZE, min: MIN_BUFFER_SIZE })
        );
    }

    #[fuchsia::test]
    fn validate_payload_capacity_rejects_one_above_max() {
        assert_eq!(
            validate_payload_capacity(MAX_CAPACITY + 1),
            Err(WriteError::CapacityExceedsMax { capacity: MAX_CAPACITY + 1, max: MAX_CAPACITY })
        );
    }

    #[fuchsia::test]
    fn validate_payload_capacity_rejects_usize_max() {
        assert_eq!(
            validate_payload_capacity(usize::MAX),
            Err(WriteError::CapacityExceedsMax { capacity: usize::MAX, max: MAX_CAPACITY })
        );
    }

    #[fuchsia::test]
    fn initialize_slice_accepts_minimum_one_byte_usable_capacity() {
        let mut buffer = [0u8; HEADER_SIZE + 1];
        let header = initialize_slice(&mut buffer).expect("33-byte slice yields 1-byte ring");
        assert_eq!(header.capacity(), 1);
        assert_eq!(header.live_records(), 0);
        assert_eq!(header.dropped_records(), 0);
        assert_eq!(header.write_head_wraparounds(), 0);
        assert_eq!(header.magic(), HEADER_MAGIC);
    }

    #[fuchsia::test]
    fn initialize_slice_writes_empty_header() {
        let mut buffer = [0x5Au8; HEADER_SIZE + 16];
        let header = initialize_slice(&mut buffer).unwrap();
        let (decoded_header, records) = decode_all_records(&buffer);
        assert_eq!(header, RingBufferHeader::new(16));
        assert_eq!(decoded_header, header);
        assert!(records.is_empty());
    }

    #[fuchsia::test]
    fn initialize_slice_preserves_existing_payload_bytes() {
        let mut buffer = [0x5Au8; HEADER_SIZE + 16];
        let _header = initialize_slice(&mut buffer).unwrap();
        assert_eq!(&buffer[HEADER_SIZE..], &[0x5Au8; 16]);
    }

    #[fuchsia::test]
    fn encode_record_length_rejects_one_above_max_record_size() {
        assert_eq!(
            encode_and_check_record_length(MAX_RECORD_SIZE + 1, MAX_CAPACITY as u32),
            Err(WriteError::RecordTooLarge {
                length: MAX_RECORD_SIZE + 1,
                max_record_size: MAX_RECORD_SIZE,
            })
        );
    }

    #[fuchsia::test]
    fn encode_record_length_rejects_usize_max() {
        assert_eq!(
            encode_and_check_record_length(usize::MAX, MAX_CAPACITY as u32),
            Err(WriteError::RecordTooLarge {
                length: usize::MAX,
                max_record_size: MAX_RECORD_SIZE,
            })
        );
    }

    #[fuchsia::test]
    fn encode_record_length_accepts_max_one_byte_varint_filling_capacity() {
        let (encoded, varint_length) = encode_and_check_record_length(127, 128).unwrap();
        assert_eq!(&encoded[..varint_length], &[127]);
    }

    #[fuchsia::test]
    fn encode_record_length_rejects_two_byte_varint_exceeding_capacity() {
        // 128 bytes requires a 2-byte varint prefix (130 bytes total > 129).
        assert_eq!(
            encode_and_check_record_length(128, 129),
            Err(WriteError::RecordExceedsCapacity { encoded_length: 130, capacity: 129 })
        );
    }

    #[fuchsia::test]
    fn append_zero_length_record_fills_one_byte_buffer() {
        let mut buffer = vec![0xFFu8; HEADER_SIZE + 1];
        let mut header = initialize_slice(&mut buffer).unwrap();

        append_to_slice(&mut header, &mut buffer, b"").unwrap();
        let (decoded_header, records) = decode_all_records(&buffer);
        assert_eq!(decoded_header, header);
        assert_eq!(records, vec![Vec::<u8>::new()]);
        assert_eq!(header.live_records(), 1);
        assert_eq!(header.dropped_records(), 0);
        assert_eq!(header.write_head_wraparounds(), 1);
        assert_eq!(header.read_head(), 0);
        assert_eq!(header.write_head(), 0);
    }

    #[fuchsia::test]
    fn append_zero_length_record_evicts_previous_in_one_byte_buffer() {
        let mut buffer = vec![0xFFu8; HEADER_SIZE + 1];
        let mut header = initialize_slice(&mut buffer).unwrap();
        append_to_slice(&mut header, &mut buffer, b"").unwrap();

        append_to_slice(&mut header, &mut buffer, b"").unwrap();
        let (decoded_header, records) = decode_all_records(&buffer);
        assert_eq!(decoded_header, header);
        assert_eq!(records, vec![Vec::<u8>::new()]);
        assert_eq!(header.live_records(), 1);
        assert_eq!(header.dropped_records(), 1);
        assert_eq!(header.write_head_wraparounds(), 2);
    }

    #[fuchsia::test]
    fn append_wraps_varint_prefix_across_boundary() {
        let mut buffer = vec![0u8; HEADER_SIZE + 140];
        let mut header = initialize_slice(&mut buffer).unwrap();

        // Advance `write_head` to 139 (2-byte varint + 137 = 139 bytes).
        append_to_slice(&mut header, &mut buffer, &[0x11u8; 137]).unwrap();

        // A 128-byte record uses a 2-byte varint (`[0x80, 0x01]`), so the prefix splits across
        // offset 139 -> 0 while the payload stays contiguous at 1..129.
        let payload = vec![0x22u8; 128];
        append_to_slice(&mut header, &mut buffer, &payload).unwrap();
        assert_eq!(header.read_head(), 139);
        assert_eq!(header.write_head(), 129);
        assert_eq!(header.write_head_wraparounds(), 1);
        let (_, records) = decode_all_records(&buffer);
        assert_eq!(records, vec![payload]);
    }

    #[fuchsia::test]
    fn append_wraps_payload_across_boundary() {
        let mut buffer = vec![0u8; HEADER_SIZE + 16];
        let mut header = initialize_slice(&mut buffer).unwrap();

        // Advance `write_head` to 12 (1-byte varint + 11 = 12 bytes).
        append_to_slice(&mut header, &mut buffer, &[0x11u8; 11]).unwrap();

        // A 6-byte record writes its varint at 12, then wraps its payload across 13..16 -> 0..3.
        let payload: Vec<u8> = (0..6u8).collect();
        append_to_slice(&mut header, &mut buffer, &payload).unwrap();
        assert_eq!(header.read_head(), 12);
        assert_eq!(header.write_head(), 3);
        assert_eq!(header.write_head_wraparounds(), 1);
        let (_, records) = decode_all_records(&buffer);
        assert_eq!(records, vec![payload]);
    }

    #[fuchsia::test]
    fn append_ending_exactly_at_capacity_increments_wraparounds() {
        let mut buffer = vec![0u8; HEADER_SIZE + 8];
        let mut header = initialize_slice(&mut buffer).unwrap();
        append_to_slice(&mut header, &mut buffer, b"abc").unwrap(); // 4 bytes
        append_to_slice(&mut header, &mut buffer, b"def").unwrap(); // 4 bytes -> exact end

        assert_eq!(header.read_head(), 0);
        assert_eq!(header.write_head(), 0);
        assert_eq!(header.live_records(), 2);
        assert_eq!(header.write_head_wraparounds(), 1);
        let (_, records) = decode_all_records(&buffer);
        assert_eq!(records, vec![b"abc".to_vec(), b"def".to_vec()]);
    }

    #[fuchsia::test]
    fn append_single_record_filling_entire_capacity() {
        let mut buffer = vec![0u8; HEADER_SIZE + 6];
        let mut header = initialize_slice(&mut buffer).unwrap();
        append_to_slice(&mut header, &mut buffer, b"12345").unwrap();

        assert_eq!(header.read_head(), 0);
        assert_eq!(header.write_head(), 0);
        assert_eq!(header.live_records(), 1);
        assert_eq!(header.write_head_wraparounds(), 1);
        let (_, records) = decode_all_records(&buffer);
        assert_eq!(records, vec![b"12345".to_vec()]);
    }

    #[fuchsia::test]
    fn append_evicts_oldest_record_when_full() {
        // Capacity 12: 8-byte payload (9 bytes framed) + 2-byte payload (3 bytes framed) = 12.
        let mut buffer = vec![0u8; HEADER_SIZE + 12];
        let mut header = initialize_slice(&mut buffer).unwrap();
        append_to_slice(&mut header, &mut buffer, b"ABCDEFGH").unwrap();
        append_to_slice(&mut header, &mut buffer, b"xy").unwrap();

        append_to_slice(&mut header, &mut buffer, b"zz").unwrap();
        assert_eq!(header.read_head(), 9);
        assert_eq!(header.write_head(), 3);
        assert_eq!(header.live_records(), 2);
        assert_eq!(header.dropped_records(), 1);

        let (_, records) = decode_all_records(&buffer);
        assert_eq!(records, vec![b"xy".to_vec(), b"zz".to_vec()]);
    }

    #[fuchsia::test]
    fn append_leaves_evicted_dead_gap_bytes_unzeroed() {
        // Capacity 12: evicting `"ABCDEFGH"` (9 bytes) to write `"zz"` (3 bytes) leaves dead gap
        // `3..9` untouched (`"CDEFGH"`).
        let mut buffer = vec![0u8; HEADER_SIZE + 12];
        let mut header = initialize_slice(&mut buffer).unwrap();
        append_to_slice(&mut header, &mut buffer, b"ABCDEFGH").unwrap();
        append_to_slice(&mut header, &mut buffer, b"xy").unwrap();

        append_to_slice(&mut header, &mut buffer, b"zz").unwrap();
        assert_eq!(&buffer[HEADER_SIZE + 3..HEADER_SIZE + 9], b"CDEFGH");
    }

    #[fuchsia::test]
    fn append_evicts_all_records_without_resetting_heads() {
        let mut buffer = vec![0u8; HEADER_SIZE + 10];
        let mut header = initialize_slice(&mut buffer).unwrap();
        append_to_slice(&mut header, &mut buffer, b"a").unwrap(); // 2 bytes
        append_to_slice(&mut header, &mut buffer, b"b").unwrap(); // 2 bytes
        append_to_slice(&mut header, &mut buffer, b"c").unwrap(); // 2 bytes -> write_head = 6

        // Insert a 9-byte payload (10 bytes total): must evict all 3 records without resetting
        // `write_head` from 6 to 0.
        append_to_slice(&mut header, &mut buffer, b"123456789").unwrap();
        assert_eq!(header.read_head(), 6);
        assert_eq!(header.write_head(), 6);
        assert_eq!(header.live_records(), 1);
        assert_eq!(header.dropped_records(), 3);
        assert_eq!(header.write_head_wraparounds(), 1);
        assert_eq!(
            u64::from(header.write_head_wraparounds()) * u64::from(header.capacity())
                + u64::from(header.write_head()),
            16
        );

        let (_, records) = decode_all_records(&buffer);
        assert_eq!(records, vec![b"123456789".to_vec()]);
    }

    #[fuchsia::test]
    fn append_evicts_from_full_buffer_at_nonzero_equal_heads() {
        let mut buffer = vec![0u8; HEADER_SIZE + 10];
        let mut header = initialize_slice(&mut buffer).unwrap();
        append_to_slice(&mut header, &mut buffer, b"12345").unwrap(); // 6 bytes -> write_head = 6
        append_to_slice(&mut header, &mut buffer, b"abcd").unwrap(); // 5 bytes -> evicts "12345", read_head = 6, write_head = 1
        append_to_slice(&mut header, &mut buffer, b"efgh").unwrap(); // 5 bytes -> full at read_head = write_head = 6
        assert_eq!(header.read_head(), 6);
        assert_eq!(header.write_head(), 6);
        assert_eq!(header.live_records(), 2);

        append_to_slice(&mut header, &mut buffer, b"xy").unwrap(); // 3 bytes -> evicts wrapped "abcd"
        assert_eq!(header.read_head(), 1);
        assert_eq!(header.write_head(), 9);
        assert_eq!(header.live_records(), 2);
        assert_eq!(header.dropped_records(), 2);
        assert_eq!(header.write_head_wraparounds(), 1);

        let (_, records) = decode_all_records(&buffer);
        assert_eq!(records, vec![b"efgh".to_vec(), b"xy".to_vec()]);
    }

    #[fuchsia::test]
    fn append_saturates_dropped_records_counter_at_u32_max() {
        let mut buffer = vec![0u8; HEADER_SIZE + 4];
        let mut header = initialize_slice(&mut buffer).unwrap();
        append_to_slice(&mut header, &mut buffer, b"abc").unwrap();
        header.set_dropped_records(u32::MAX);
        buffer[..HEADER_SIZE].copy_from_slice(header.as_bytes());

        append_to_slice(&mut header, &mut buffer, b"def").unwrap();
        assert_eq!(header.dropped_records(), u32::MAX);
        let (decoded_header, records) = decode_all_records(&buffer);
        assert_eq!(decoded_header.dropped_records(), u32::MAX);
        assert_eq!(records, vec![b"def".to_vec()]);
    }

    #[fuchsia::test]
    fn append_wraps_write_head_wraparounds_counter_at_u32_max() {
        let mut buffer = vec![0u8; HEADER_SIZE + 4];
        let mut header = initialize_slice(&mut buffer).unwrap();
        header.set_write_head_wraparounds(u32::MAX);
        buffer[..HEADER_SIZE].copy_from_slice(header.as_bytes());

        append_to_slice(&mut header, &mut buffer, b"abc").unwrap();
        assert_eq!(header.write_head_wraparounds(), 0);
        let (decoded_header, records) = decode_all_records(&buffer);
        assert_eq!(decoded_header.write_head_wraparounds(), 0);
        assert_eq!(records, vec![b"abc".to_vec()]);
    }

    fn assert_append_rolls_back_on_error(bad_prefix: &[u8], expected_error: WriteError) {
        let mut buffer = vec![0u8; HEADER_SIZE + 4];
        let mut header = initialize_slice(&mut buffer).unwrap();
        append_to_slice(&mut header, &mut buffer, b"abc").unwrap();
        buffer[HEADER_SIZE..HEADER_SIZE + bad_prefix.len()].copy_from_slice(bad_prefix);

        let original_buffer = buffer.clone();
        let original_header = header;
        assert_eq!(append_to_slice(&mut header, &mut buffer, b"z"), Err(expected_error));
        assert_eq!(header, original_header);
        assert_eq!(buffer, original_buffer);
    }

    #[fuchsia::test]
    fn append_rolls_back_on_non_canonical_eviction_varint() {
        assert_append_rolls_back_on_error(
            &[0x80, 0x00],
            WriteError::InvalidRecordLengthPrefix(ReadError::NonCanonicalVarint),
        );
    }

    #[fuchsia::test]
    fn append_rolls_back_on_too_long_eviction_varint() {
        assert_append_rolls_back_on_error(
            &[0x80, 0x80, 0x80, 0x80],
            WriteError::InvalidRecordLengthPrefix(ReadError::VarintTooLong),
        );
    }

    #[fuchsia::test]
    fn append_rolls_back_on_oversized_eviction_record_length() {
        assert_append_rolls_back_on_error(
            &[10, 0, 0, 0],
            WriteError::EvictionExceedsUsedBytes { evicted_bytes: 11, used_bytes: 4 },
        );
    }

    #[fuchsia::test]
    fn append_rolls_back_when_live_records_exhausted_during_eviction() {
        // Replaces the 4-byte record header with a 1-byte zero-length record so eviction drops
        // `live_records` to 0 while `used_bytes` still leaves 3 bytes.
        assert_append_rolls_back_on_error(
            &[0x00],
            WriteError::DroppingLastRecordLeftUsedBytes { remaining_used_bytes: 3 },
        );
    }

    #[fuchsia::test]
    fn append_rolls_back_when_final_eviction_leaves_nonzero_used_bytes() {
        // Replaces the 4-byte record header with a 1-byte zero-length record and appends a 1-byte
        // zero-length record so `free_bytes` reaches `total_length` on the same iteration that
        // `live_records` drops to 0 while `used_bytes` is still 3.
        let mut buffer = vec![0u8; HEADER_SIZE + 4];
        let mut header = initialize_slice(&mut buffer).unwrap();
        append_to_slice(&mut header, &mut buffer, b"abc").unwrap();
        buffer[HEADER_SIZE] = 0x00;

        let original_buffer = buffer.clone();
        let original_header = header;
        assert_eq!(
            append_to_slice(&mut header, &mut buffer, b""),
            Err(WriteError::DroppingLastRecordLeftUsedBytes { remaining_used_bytes: 3 })
        );
        assert_eq!(header, original_header);
        assert_eq!(buffer, original_buffer);
    }

    #[fuchsia::test]
    fn append_rolls_back_when_final_eviction_leaves_live_records_exceeding_used_bytes() {
        // Two 2-byte records occupy all 4 bytes. Corrupting the first record length to 3 makes the
        // first eviction consume all 4 bytes (`used_bytes == 0`) while `live_records` is still 1.
        let mut buffer = vec![0u8; HEADER_SIZE + 4];
        let mut header = initialize_slice(&mut buffer).unwrap();
        append_to_slice(&mut header, &mut buffer, b"a").unwrap();
        append_to_slice(&mut header, &mut buffer, b"b").unwrap();
        buffer[HEADER_SIZE] = 0x03;

        let original_buffer = buffer.clone();
        let original_header = header;
        assert_eq!(
            append_to_slice(&mut header, &mut buffer, b""),
            Err(WriteError::CorruptedHeader)
        );
        assert_eq!(header, original_header);
        assert_eq!(buffer, original_buffer);
    }

    #[fuchsia::test]
    fn append_rolls_back_on_truncated_eviction_varint() {
        let mut buffer = vec![0u8; HEADER_SIZE + 1];
        let mut header = initialize_slice(&mut buffer).unwrap();
        append_to_slice(&mut header, &mut buffer, b"").unwrap();
        buffer[HEADER_SIZE] = 0x80;

        let original_buffer = buffer.clone();
        let original_header = header;
        assert_eq!(
            append_to_slice(&mut header, &mut buffer, b""),
            Err(WriteError::InvalidRecordLengthPrefix(ReadError::TruncatedVarint))
        );
        assert_eq!(header, original_header);
        assert_eq!(buffer, original_buffer);
    }

    #[fuchsia::test]
    fn validate_record_bounds_rejects_payload_exceeding_max_record_size() {
        assert_eq!(
            validate_record_bounds(4, MAX_RECORD_SIZE + 1, u32::MAX),
            Err(WriteError::RecordTooLarge {
                length: MAX_RECORD_SIZE + 1,
                max_record_size: MAX_RECORD_SIZE,
            })
        );
    }

    #[fuchsia::test]
    fn append_encoded_to_slice_rejects_empty_length_prefix() {
        let mut buffer = vec![0u8; HEADER_SIZE + 4];
        let mut header = initialize_slice(&mut buffer).unwrap();
        append_to_slice(&mut header, &mut buffer, b"abc").unwrap();

        let original_buffer = buffer.clone();
        let original_header = header;
        assert_eq!(
            append_encoded_to_slice(&mut header, &mut buffer, &[], b"xy"),
            Err(WriteError::InvariantFailed)
        );
        assert_eq!(header, original_header);
        assert_eq!(buffer, original_buffer);
    }

    #[fuchsia::test]
    fn append_encoded_to_slice_rejects_total_length_exceeding_capacity() {
        let mut buffer = vec![0u8; HEADER_SIZE + 4];
        let mut header = initialize_slice(&mut buffer).unwrap();
        append_to_slice(&mut header, &mut buffer, b"abc").unwrap();

        let original_buffer = buffer.clone();
        let original_header = header;
        assert_eq!(
            append_encoded_to_slice(&mut header, &mut buffer, &[4], b"wxyz"),
            Err(WriteError::RecordExceedsCapacity { encoded_length: 5, capacity: 4 })
        );
        assert_eq!(header, original_header);
        assert_eq!(buffer, original_buffer);
    }

    #[fuchsia::test]
    fn append_encoded_to_slice_rejects_buffer_shorter_than_header() {
        let mut short_buffer = vec![0u8; HEADER_SIZE - 1];
        let mut header = RingBufferHeader::new(4);
        assert_eq!(
            append_encoded_to_slice(&mut header, &mut short_buffer, &[1], b"a"),
            Err(WriteError::BufferTooSmall { actual: HEADER_SIZE - 1, min: MIN_BUFFER_SIZE })
        );
    }

    #[fuchsia::test]
    fn append_encoded_to_slice_rejects_header_only_buffer() {
        let mut header_only_buffer = vec![0u8; HEADER_SIZE];
        let mut header = RingBufferHeader::new(4);
        assert_eq!(
            append_encoded_to_slice(&mut header, &mut header_only_buffer, &[1], b"a"),
            Err(WriteError::BufferTooSmall { actual: HEADER_SIZE, min: MIN_BUFFER_SIZE })
        );
    }

    #[fuchsia::test]
    fn append_rejects_mismatched_buffer_length() {
        let mut short_buffer = vec![0u8; HEADER_SIZE + 3];
        let mut header = RingBufferHeader::new(4);
        assert_eq!(
            append_to_slice(&mut header, &mut short_buffer, b"a"),
            Err(WriteError::CorruptedHeader)
        );
    }

    #[fuchsia::test]
    fn append_rejects_invalid_empty_header_with_nonzero_heads() {
        let mut buffer = vec![0u8; HEADER_SIZE + 4];
        let mut invalid_header = RingBufferHeader::new(4);
        invalid_header.set_read_head(2);
        invalid_header.set_write_head(2);
        assert_eq!(
            append_to_slice(&mut invalid_header, &mut buffer, b"a"),
            Err(WriteError::CorruptedHeader)
        );
    }

    #[fuchsia::test]
    fn append_matches_vec_deque_oracle_across_varied_capacities() {
        let mut rng = XorShiftRng::seed_from_u64(0x2026_1218_CAFE_CAFE);
        for capacity in [1usize, 2, 5, 7, 16, 64, 129, 200] {
            let mut buffer = vec![0xCCu8; HEADER_SIZE + capacity];
            let mut header = initialize_slice(&mut buffer).unwrap();
            let mut oracle: VecDeque<Vec<u8>> = VecDeque::new();
            let mut oracle_used: usize = 0;
            let mut expected_dropped: u32 = 0;
            let mut total_bytes_written: u64 = 0;

            let max_payload = if capacity <= 128 {
                capacity - 1
            } else if capacity == 129 {
                127
            } else {
                capacity - 2
            };
            for step in 0..400 {
                let record_length = match rng.next_u64() % 10 {
                    0 => 0,
                    1 => max_payload,
                    _ => (rng.next_u64() as usize) % (max_payload + 1),
                };
                let mut payload = vec![0u8; record_length];
                rng.fill_bytes(&mut payload);
                let (_, varint_length) = encode_varint(record_length as u32).unwrap();
                let frame_length = varint_length + record_length;
                assert!(frame_length <= capacity);

                while capacity - oracle_used < frame_length {
                    let evicted = oracle.pop_front().unwrap();
                    let (_, evicted_varint_length) = encode_varint(evicted.len() as u32).unwrap();
                    oracle_used -= evicted_varint_length + evicted.len();
                    expected_dropped = expected_dropped.saturating_add(1);
                }
                oracle.push_back(payload.clone());
                oracle_used += frame_length;
                total_bytes_written += frame_length as u64;

                append_to_slice(&mut header, &mut buffer, &payload).unwrap();
                let (decoded_header, decoded_records) = decode_all_records(&buffer);
                assert_eq!(decoded_header, header, "capacity={capacity}, step={step}");
                assert_eq!(
                    decoded_records,
                    oracle.iter().cloned().collect::<Vec<_>>(),
                    "capacity={capacity}, step={step}"
                );
                assert_eq!(
                    header.live_records() as usize,
                    oracle.len(),
                    "capacity={capacity}, step={step}"
                );
                assert_eq!(
                    header.dropped_records(),
                    expected_dropped,
                    "capacity={capacity}, step={step}"
                );
                assert_eq!(
                    u64::from(header.write_head_wraparounds()) * (capacity as u64)
                        + u64::from(header.write_head()),
                    total_bytes_written,
                    "capacity={capacity}, step={step}"
                );
            }
        }
    }
}
