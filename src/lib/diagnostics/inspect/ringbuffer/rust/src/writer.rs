// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::error::WriteError;
use fuchsia_inspect::{BlobProperty, Node};
use inspect_ringbuffer_format::__internal::{
    CircularSlice, CircularSliceMut, advance_offset, decode_varint, encode_varint, header_as_bytes,
    header_new, header_record_append, header_record_eviction, header_validate,
};
use inspect_ringbuffer_format::{
    MAX_CAPACITY, MAX_RECORD_SIZE, MAX_VARINT_BYTES, RING_BUFFER_HEADER_SIZE_BYTES,
    RingBufferHeader,
};
use std::borrow::Cow;

const MIN_BUFFER_SIZE: usize = RING_BUFFER_HEADER_SIZE_BYTES + 1;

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
    /// Upper bound on the payload prefix `0..dirty_payload_bytes` that may contain non-zero bytes.
    ///
    /// Starts at `0` for freshly allocated VMOs from [`Self::new`] so [`Self::clear_and_zero`]
    /// avoids faulting untouched VMO pages, starts at `capacity` for [`Self::from_blob`] because
    /// a reused blob may already hold non-zero payload bytes, grows monotonically up to `capacity`
    /// as records are appended, and resets to `0` after [`Self::clear_and_zero`].
    dirty_payload_bytes: u32,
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
    /// - [`WriteError::ArithmeticOverflow`] if `RING_BUFFER_HEADER_SIZE_BYTES + capacity` overflows `usize`.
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
        let blob_payload_size = RING_BUFFER_HEADER_SIZE_BYTES
            .checked_add(capacity)
            .ok_or(WriteError::ArithmeticOverflow)?;
        let name = name.into();
        node.atomic_update(|locked_node| {
            let blob = locked_node.create_blob_property(name, blob_payload_size);
            Self::from_new_blob(blob)
        })
    }

    /// Wraps an existing [`BlobProperty`] and initializes an empty `"RB01"` header at offset
    /// `0..32` of its payload.
    ///
    /// Usable ring payload capacity is `blob.payload_capacity() - RING_BUFFER_HEADER_SIZE_BYTES`. Initialization
    /// does not zero the remaining payload bytes so fresh `BlobProperty` allocations avoid
    /// faulting untouched VMO pages; callers reusing a previously written `BlobProperty` can call
    /// [`Self::clear_and_zero`] if residual bytes must be wiped. To prevent readers from observing
    /// an uninitialized header, create the blob and call `from_blob` inside the same
    /// [`Node::atomic_update`] closure.
    ///
    /// The content of this property type is opaque to the diagnostics and forensics systems.
    ///
    /// # Errors
    ///
    /// - [`WriteError::NoOp`] if `blob` is a no-op [`BlobProperty`].
    /// - [`WriteError::BufferTooSmall`] if `blob` is backed by a real buffer whose payload
    ///   capacity is less than `RING_BUFFER_HEADER_SIZE_BYTES + 1` (33 bytes).
    /// - [`WriteError::CapacityExceedsMax`] if `blob.payload_capacity() - RING_BUFFER_HEADER_SIZE_BYTES` exceeds
    ///   [`MAX_CAPACITY`].
    /// - [`WriteError::Inspect`] if [`BlobProperty::atomic_write`] returns an unexpected error.
    pub fn from_blob(blob: BlobProperty) -> Result<Self, WriteError> {
        Self::from_dirty_blob(blob)
    }

    fn from_new_blob(blob: BlobProperty) -> Result<Self, WriteError> {
        Self::from_blob_initialized(blob, false)
    }

    fn from_dirty_blob(blob: BlobProperty) -> Result<Self, WriteError> {
        Self::from_blob_initialized(blob, true)
    }

    fn from_blob_initialized(blob: BlobProperty, assume_dirty: bool) -> Result<Self, WriteError> {
        let header = blob
            .atomic_write(|reader_writer| initialize_slice(reader_writer.as_mut_slice()))
            .map_err(map_inspect_error)??;
        let dirty_payload_bytes = if assume_dirty { header.capacity() } else { 0 };
        Ok(Self { blob, header, dirty_payload_bytes })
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
    ///   `RING_BUFFER_HEADER_SIZE_BYTES + 1` (33 bytes).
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
                let previous_wraparounds = self.header.write_head_wraparounds();
                append_encoded_to_slice(
                    &mut self.header,
                    reader_writer.as_mut_slice(),
                    length_prefix,
                    payload,
                )?;
                if self.header.write_head_wraparounds() != previous_wraparounds {
                    self.dirty_payload_bytes = self.header.capacity();
                } else {
                    self.dirty_payload_bytes =
                        self.dirty_payload_bytes.max(self.header.write_head());
                }
                Ok(())
            })
            .map_err(map_inspect_error)?
    }

    /// Clears all live records, resets all mutable header fields (`read_head`, `write_head`,
    /// `live_records`, `dropped_records`, `write_head_wraparounds`, and `reserved`) to `0`, and
    /// zeroes all payload bytes that may have been written, within a single
    /// [`BlobProperty::atomic_write`] transaction.
    ///
    /// To avoid faulting untouched physical VMO pages on empty or lightly used ring buffers
    /// created with [`Self::new`], only the payload prefix that has actually been written is
    /// zeroed (or the entire `capacity` once writes have reached or wrapped around the end of the
    /// buffer, or on buffers created via [`Self::from_blob`] whose prior contents are unknown).
    ///
    /// # Errors
    ///
    /// - [`WriteError::NoOp`] if the backing [`BlobProperty`] is a no-op.
    /// - [`WriteError::BufferTooSmall`] if the backing [`BlobProperty`] slice is shorter than
    ///   `RING_BUFFER_HEADER_SIZE_BYTES + 1` (33 bytes).
    /// - [`WriteError::CapacityExceedsMax`] if the backing payload length exceeds
    ///   [`MAX_CAPACITY`].
    /// - [`WriteError::Inspect`] if [`BlobProperty::atomic_write`] returns an unexpected error.
    pub fn clear_and_zero(&mut self) -> Result<(), WriteError> {
        self.blob
            .atomic_write(|reader_writer| {
                clear_and_zero_slice(
                    &mut self.header,
                    &mut self.dirty_payload_bytes,
                    reader_writer.as_mut_slice(),
                )
            })
            .map_err(map_inspect_error)?
    }

    /// Returns a copy of the oldest live record at `header.read_head()`, or `Ok(None)` if the ring
    /// buffer is empty.
    ///
    /// Reads directly from the backing [`BlobProperty`] without maintaining a duplicate in-memory
    /// copy of buffered records. When `self.live_records() == 0`, returns `Ok(None)` without
    /// locking the backing [`BlobProperty`].
    ///
    /// # Errors
    ///
    /// - [`WriteError::NoOp`] if the backing [`BlobProperty`] is a no-op.
    /// - [`WriteError::BufferTooSmall`] if the backing [`BlobProperty`] slice is shorter than
    ///   `RING_BUFFER_HEADER_SIZE_BYTES + 1` (33 bytes).
    /// - [`WriteError::CorruptedHeader`] if the ring buffer header is invalid or inconsistent with
    ///   the backing payload.
    /// - [`WriteError::InvalidRecordLengthPrefix`] if the oldest record's varint length prefix is
    ///   invalid.
    /// - [`WriteError::InvariantFailed`] if the oldest record's frame bounds are inconsistent with
    ///   the header's occupied bytes.
    /// - [`WriteError::ArithmeticOverflow`] if checked offset or length arithmetic overflows.
    /// - [`WriteError::Inspect`] if [`BlobProperty::atomic_read`] returns an unexpected error.
    pub fn peek_oldest(&self) -> Result<Option<Vec<u8>>, WriteError> {
        if self.header.live_records() == 0 {
            return Ok(None);
        }
        self.blob
            .atomic_read(|bytes| peek_oldest_from_slice(&self.header, bytes))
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
/// - [`WriteError::BufferTooSmall`] if `buffer.len() < MIN_BUFFER_SIZE` (`RING_BUFFER_HEADER_SIZE_BYTES + 1`,
///   33 bytes).
fn split_header_and_payload(buffer: &[u8]) -> Result<(&[u8], &[u8]), WriteError> {
    let buffer_length = buffer.len();
    buffer
        .split_at_checked(RING_BUFFER_HEADER_SIZE_BYTES)
        .filter(|(_, payload)| !payload.is_empty())
        .ok_or(WriteError::BufferTooSmall { actual: buffer_length, min: MIN_BUFFER_SIZE })
}

/// Splits `buffer` into the 32-byte `"RB01"` header slice and the non-empty ring payload slice.
///
/// # Errors
///
/// - [`WriteError::BufferTooSmall`] if `buffer.len() < MIN_BUFFER_SIZE` (`RING_BUFFER_HEADER_SIZE_BYTES + 1`,
///   33 bytes).
fn split_header_and_payload_mut(buffer: &mut [u8]) -> Result<(&mut [u8], &mut [u8]), WriteError> {
    let buffer_length = buffer.len();
    buffer
        .split_at_mut_checked(RING_BUFFER_HEADER_SIZE_BYTES)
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

/// Initializes an empty `"RB01"` header at `buffer[..RING_BUFFER_HEADER_SIZE_BYTES]` without zeroing the remaining
/// payload bytes.
fn initialize_slice(buffer: &mut [u8]) -> Result<RingBufferHeader, WriteError> {
    let (header_bytes, payload_bytes) = split_header_and_payload_mut(buffer)?;
    let capacity_u32 = validate_payload_capacity(payload_bytes.len())?;
    let header = header_new(capacity_u32);
    header_bytes.copy_from_slice(header_as_bytes(&header));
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
/// Errors from internal header-transition and circular-slice write helpers
/// (`InternalWriteError`) are mapped onto [`WriteError`] via [`From`].
///
/// - [`WriteError::BufferTooSmall`] if `buffer.len() < RING_BUFFER_HEADER_SIZE_BYTES + 1` (33 bytes).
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
    let mut used_bytes = header_validate(&next_header, payload_bytes.len())
        .map_err(|_| WriteError::CorruptedHeader)?;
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
        (used_bytes, free_bytes) = header_record_eviction(&mut next_header, evicted_length)?;
    }

    let write_head = next_header.write_head();
    header_record_append(&mut next_header, total_length)?;
    let (payload_offset, _) = circular_payload.write_at(write_head, length_prefix)?;
    let _ = circular_payload.write_at(payload_offset, payload)?;

    header_bytes.copy_from_slice(header_as_bytes(&next_header));
    *header = next_header;
    Ok(())
}

/// Computes how many leading payload bytes (`0..len`) must be zeroed during
/// [`clear_and_zero_slice`].
///
/// Returns the full `payload_length` whenever writes have ever reached or wrapped around the end
/// of the buffer (`write_head_wraparounds > 0`, `dropped_records > 0`, `read_head != 0`, a full
/// buffer with `live_records > 0 && write_head == 0`, or `dirty_payload_bytes >= payload_length`)
/// or when `header.capacity()` does not match `payload_length`. Otherwise returns
/// `max(dirty_payload_bytes, header.write_head())` clamped to `payload_length`, leaving unwritten
/// trailing bytes untouched so uncommitted VMO pages are not faulted.
fn compute_bytes_to_zero(
    header: &RingBufferHeader,
    payload_length: usize,
    dirty_payload_bytes: u32,
) -> usize {
    if header.write_head_wraparounds() > 0
        || header.dropped_records() > 0
        || header.read_head() != 0
        || (header.live_records() > 0 && header.write_head() == 0)
        || (header.capacity() as usize) != payload_length
        || (dirty_payload_bytes as usize) >= payload_length
    {
        return payload_length;
    }
    let used_prefix = dirty_payload_bytes.max(header.write_head()) as usize;
    used_prefix.min(payload_length)
}

/// Zeroes the dirty prefix of `buffer`'s payload and resets its `"RB01"` header to an empty state,
/// updating `*header` and resetting `*dirty_payload_bytes` to `0`.
///
/// Leaves `buffer`, `*header`, and `*dirty_payload_bytes` unchanged on error.
///
/// # Errors
///
/// - [`WriteError::BufferTooSmall`] if `buffer.len() < RING_BUFFER_HEADER_SIZE_BYTES + 1` (33 bytes).
/// - [`WriteError::CapacityExceedsMax`] if the payload length exceeds [`MAX_CAPACITY`].
fn clear_and_zero_slice(
    header: &mut RingBufferHeader,
    dirty_payload_bytes: &mut u32,
    buffer: &mut [u8],
) -> Result<(), WriteError> {
    let (header_bytes, payload_bytes) = split_header_and_payload_mut(buffer)?;
    let capacity_u32 = validate_payload_capacity(payload_bytes.len())?;
    let bytes_to_zero = compute_bytes_to_zero(header, payload_bytes.len(), *dirty_payload_bytes);

    payload_bytes[..bytes_to_zero].fill(0);
    let fresh_header = header_new(capacity_u32);
    header_bytes.copy_from_slice(header_as_bytes(&fresh_header));
    *header = fresh_header;
    *dirty_payload_bytes = 0;
    Ok(())
}

/// Reads the single oldest live record at `header.read_head()` from `buffer`, returning
/// `Ok(None)` when `header.live_records() == 0`.
///
/// # Errors
///
/// - [`WriteError::BufferTooSmall`] if `buffer.len() < RING_BUFFER_HEADER_SIZE_BYTES + 1`
///   (33 bytes).
/// - [`WriteError::CorruptedHeader`] if `header` is invalid or inconsistent with `buffer`.
/// - [`WriteError::InvalidRecordLengthPrefix`] if the oldest record's varint length prefix is
///   invalid.
/// - [`WriteError::InvariantFailed`] if the oldest record's frame bounds are inconsistent with
///   `used_bytes`.
/// - [`WriteError::ArithmeticOverflow`] if checked offset or length arithmetic overflows.
fn peek_oldest_from_slice(
    header: &RingBufferHeader,
    buffer: &[u8],
) -> Result<Option<Vec<u8>>, WriteError> {
    let (_, payload_bytes) = split_header_and_payload(buffer)?;
    let used_bytes =
        header_validate(header, payload_bytes.len()).map_err(|_| WriteError::CorruptedHeader)?;
    if header.live_records() == 0 {
        return Ok(None);
    }

    let circular_payload = CircularSlice::new(payload_bytes).ok_or(WriteError::CorruptedHeader)?;
    // `header_validate` above guarantees `header.read_head() < capacity` and
    // `used_bytes <= capacity == circular_payload.capacity()`, so `decode_varint` cannot return
    // `ReadError::OffsetOutOfBounds` and only fails on an invalid varint length prefix.
    let (record_length, varint_length) =
        decode_varint(circular_payload, header.read_head(), used_bytes)
            .map_err(WriteError::InvalidRecordLengthPrefix)?;
    let frame_length =
        varint_length.checked_add(record_length).ok_or(WriteError::ArithmeticOverflow)?;
    let remaining_bytes =
        used_bytes.checked_sub(frame_length).ok_or(WriteError::InvariantFailed)?;
    let remaining_records = header.live_records() - 1;
    if (remaining_records == 0 && remaining_bytes != 0) || remaining_bytes < remaining_records {
        return Err(WriteError::InvariantFailed);
    }

    let (payload_offset, _) = advance_offset(header.read_head(), varint_length, header.capacity())
        .ok_or(WriteError::ArithmeticOverflow)?;
    let payload = circular_payload
        .read_cow(payload_offset, record_length)
        .map_err(|_| WriteError::InvariantFailed)?;
    Ok(Some(payload.into_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use fuchsia_inspect::hierarchy::Property;
    use fuchsia_inspect::{Inspector, InspectorConfig, reader};
    use inspect_ringbuffer_format::{HEADER_MAGIC, ReadError};
    use inspect_ringbuffer_reader::RingBufferReader;
    use rand::{Rng as _, SeedableRng as _};
    use rand_xorshift::XorShiftRng;
    use std::collections::VecDeque;

    const READ_HEAD_OFFSET: usize = 8;
    const WRITE_HEAD_OFFSET: usize = 12;
    const LIVE_RECORDS_OFFSET: usize = 16;
    const DROPPED_RECORDS_OFFSET: usize = 20;
    const WRITE_HEAD_WRAPAROUNDS_OFFSET: usize = 24;

    /// Builds a validated [`RingBufferHeader`] from `base` with selected little-endian `u32`
    /// fields replaced by `(byte_offset, value)` pairs.
    fn patch_header_fields(base: &RingBufferHeader, patches: &[(usize, u32)]) -> RingBufferHeader {
        let mut raw = vec![0u8; RING_BUFFER_HEADER_SIZE_BYTES + base.capacity() as usize];
        raw[..RING_BUFFER_HEADER_SIZE_BYTES].copy_from_slice(header_as_bytes(base));
        for &(offset, value) in patches {
            raw[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        }
        *RingBufferReader::new(&raw).expect("patched header must remain valid").header()
    }

    fn append_to_slice(
        header: &mut RingBufferHeader,
        buffer: &mut [u8],
        payload: &[u8],
    ) -> Result<(), WriteError> {
        let (encoded_length, varint_length) =
            encode_and_check_record_length(payload.len(), header.capacity())?;
        append_encoded_to_slice(header, buffer, &encoded_length[..varint_length], payload)
    }

    fn decode_all_records(buffer: &[u8]) -> (RingBufferHeader, Vec<Vec<u8>>) {
        let reader = RingBufferReader::new(buffer).expect("valid ring buffer");
        let records =
            reader.iter().map(|record| record.expect("valid record").into_owned()).collect();
        (*reader.header(), records)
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

        let buffer = read_blob_bytes(&inspector, "events").await.unwrap();
        let (header, records) = decode_all_records(&buffer);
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
        let blob =
            inspector.root().create_blob_property("header_only", RING_BUFFER_HEADER_SIZE_BYTES);
        assert_eq!(
            RingBuffer::from_blob(blob).unwrap_err(),
            WriteError::BufferTooSmall {
                actual: RING_BUFFER_HEADER_SIZE_BYTES,
                min: MIN_BUFFER_SIZE
            }
        );
    }

    #[fuchsia::test]
    fn from_blob_accepts_minimum_one_byte_usable_capacity() {
        let inspector = Inspector::default();
        let blob = inspector.root().create_blob_property("min", RING_BUFFER_HEADER_SIZE_BYTES + 1);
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
        let blob =
            inspector.root().create_blob_property("reused", RING_BUFFER_HEADER_SIZE_BYTES + 16);
        blob.write_at(0, &[0x5Au8; RING_BUFFER_HEADER_SIZE_BYTES + 16]).unwrap();

        let _ring = RingBuffer::from_blob(blob).unwrap();
        let buffer = read_blob_bytes(&inspector, "reused").await.unwrap();
        let (header, records) = decode_all_records(&buffer);
        assert_eq!(header, header_new(16));
        assert!(records.is_empty());
    }

    #[fuchsia::test]
    async fn from_blob_preserves_existing_payload_bytes() {
        let inspector = Inspector::default();
        let blob =
            inspector.root().create_blob_property("reused", RING_BUFFER_HEADER_SIZE_BYTES + 16);
        blob.write_at(0, &[0x5Au8; RING_BUFFER_HEADER_SIZE_BYTES + 16]).unwrap();

        let _ring = RingBuffer::from_blob(blob).unwrap();
        let buffer = read_blob_bytes(&inspector, "reused").await.unwrap();
        assert_eq!(&buffer[RING_BUFFER_HEADER_SIZE_BYTES..], &[0x5Au8; 16]);
    }

    #[fuchsia::test]
    async fn from_blob_inside_atomic_update_hides_uninitialized_blob_from_direct_readers() {
        let inspector = Inspector::default();
        let ring = inspector.root().atomic_update(|locked_node| {
            let blob =
                locked_node.create_blob_property("events", RING_BUFFER_HEADER_SIZE_BYTES + 16);
            assert_eq!(
                inspector.copy_blob_vmo_data("events-0"),
                Err(fuchsia_inspect::Error::ConcurrentTransaction(1))
            );
            RingBuffer::from_blob(blob).unwrap()
        });

        let buffer = read_blob_bytes(&inspector, "events").await.unwrap();
        let (header, records) = decode_all_records(&buffer);
        assert_eq!(header, *ring.header());
        assert!(records.is_empty());
    }

    #[fuchsia::test]
    fn append_checks_capacity_before_locking_blob() {
        // Using a no-op `BlobProperty` proves oversized records are rejected before `atomic_write`
        // (otherwise `WriteError::NoOp` would be returned).
        let mut ring = RingBuffer {
            blob: BlobProperty::default(),
            header: header_new(8),
            dirty_payload_bytes: 0,
        };
        assert_eq!(
            ring.append(&[0u8; 8]),
            Err(WriteError::RecordExceedsCapacity { encoded_length: 9, capacity: 8 })
        );
    }

    #[fuchsia::test]
    fn append_returns_noop_when_backing_blob_is_noop() {
        let mut ring = RingBuffer {
            blob: BlobProperty::default(),
            header: header_new(8),
            dirty_payload_bytes: 0,
        };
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

        let buffer = read_blob_bytes(&inspector, "events").await.unwrap();
        let (header, records) = decode_all_records(&buffer);
        assert_eq!(header, *ring.header());
        assert_eq!(records, vec![b"alpha".to_vec(), b"beta".to_vec(), b"gamma".to_vec()]);
    }

    #[fuchsia::test]
    async fn append_evicts_and_wraps_around_updating_counters_and_buffer() {
        let inspector = Inspector::default();
        let mut ring = RingBuffer::new(inspector.root(), "events", 8).unwrap();
        ring.append(b"aa").unwrap(); // 3 bytes -> [0..3]
        ring.append(b"bb").unwrap(); // 3 bytes -> [3..6]
        ring.append(b"cc").unwrap(); // 3 bytes -> evicts "aa", wraps [6..8, 0..1]
        ring.append(b"dddd").unwrap(); // 5 bytes -> evicts "bb", writes [1..6]

        assert_eq!(ring.live_records(), 2);
        assert_eq!(ring.dropped_records(), 2);
        assert_eq!(ring.write_head_wraparounds(), 1);

        let buffer = read_blob_bytes(&inspector, "events").await.unwrap();
        let (header, records) = decode_all_records(&buffer);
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

        let buffer = read_blob_bytes(&inspector, "events").await.unwrap();
        let (header, records) = decode_all_records(&buffer);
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

        let buffer = read_blob_bytes(&inspector, "events").await.unwrap();
        let (header, records) = decode_all_records(&buffer);
        assert_eq!(header, *ring.header());
        assert_eq!(records, vec![b"123456789".to_vec()]);
    }

    #[fuchsia::test]
    async fn append_saturates_dropped_and_wraps_wraparounds_at_u32_max_and_publishes_to_inspector()
    {
        let inspector = Inspector::default();
        let mut ring = RingBuffer::new(inspector.root(), "events", 4).unwrap();
        ring.append(b"abc").unwrap();

        ring.header = patch_header_fields(
            &ring.header,
            &[(DROPPED_RECORDS_OFFSET, u32::MAX), (WRITE_HEAD_WRAPAROUNDS_OFFSET, u32::MAX)],
        );
        ring.blob
            .atomic_write(|reader_writer| {
                reader_writer.as_mut_slice()[..RING_BUFFER_HEADER_SIZE_BYTES]
                    .copy_from_slice(header_as_bytes(&ring.header));
            })
            .unwrap();

        // Appending a full-capacity record evicts "abc" and wraps `write_head` back to 0:
        // `dropped_records` stays saturated at `u32::MAX` while `write_head_wraparounds` wraps to
        // `0`.
        ring.append(b"def").unwrap();
        assert_eq!(ring.live_records(), 1);
        assert_eq!(ring.dropped_records(), u32::MAX);
        assert_eq!(ring.write_head_wraparounds(), 0);

        let buffer = read_blob_bytes(&inspector, "events").await.unwrap();
        let (header, records) = decode_all_records(&buffer);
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
        let mut buffer = [0u8; RING_BUFFER_HEADER_SIZE_BYTES - 1];
        assert_eq!(
            initialize_slice(&mut buffer),
            Err(WriteError::BufferTooSmall {
                actual: RING_BUFFER_HEADER_SIZE_BYTES - 1,
                min: MIN_BUFFER_SIZE
            })
        );
    }

    #[fuchsia::test]
    fn initialize_slice_rejects_header_only_buffer() {
        let mut buffer = [0u8; RING_BUFFER_HEADER_SIZE_BYTES];
        assert_eq!(
            initialize_slice(&mut buffer),
            Err(WriteError::BufferTooSmall {
                actual: RING_BUFFER_HEADER_SIZE_BYTES,
                min: MIN_BUFFER_SIZE
            })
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
        let mut buffer = [0u8; RING_BUFFER_HEADER_SIZE_BYTES + 1];
        let header = initialize_slice(&mut buffer).expect("33-byte slice yields 1-byte ring");
        assert_eq!(header.capacity(), 1);
        assert_eq!(header.live_records(), 0);
        assert_eq!(header.dropped_records(), 0);
        assert_eq!(header.write_head_wraparounds(), 0);
        assert_eq!(header.magic(), HEADER_MAGIC);
    }

    #[fuchsia::test]
    fn initialize_slice_writes_empty_header() {
        let mut buffer = [0x5Au8; RING_BUFFER_HEADER_SIZE_BYTES + 16];
        let header = initialize_slice(&mut buffer).unwrap();
        let (decoded_header, records) = decode_all_records(&buffer);
        assert_eq!(header, header_new(16));
        assert_eq!(decoded_header, header);
        assert!(records.is_empty());
    }

    #[fuchsia::test]
    fn initialize_slice_preserves_existing_payload_bytes() {
        let mut buffer = [0x5Au8; RING_BUFFER_HEADER_SIZE_BYTES + 16];
        let _header = initialize_slice(&mut buffer).unwrap();
        assert_eq!(&buffer[RING_BUFFER_HEADER_SIZE_BYTES..], &[0x5Au8; 16]);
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
        let mut buffer = vec![0xFFu8; RING_BUFFER_HEADER_SIZE_BYTES + 1];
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
        let mut buffer = vec![0xFFu8; RING_BUFFER_HEADER_SIZE_BYTES + 1];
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
        let mut buffer = vec![0u8; RING_BUFFER_HEADER_SIZE_BYTES + 140];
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
        let mut buffer = vec![0u8; RING_BUFFER_HEADER_SIZE_BYTES + 16];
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
        let mut buffer = vec![0u8; RING_BUFFER_HEADER_SIZE_BYTES + 8];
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
        let mut buffer = vec![0u8; RING_BUFFER_HEADER_SIZE_BYTES + 6];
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
        let mut buffer = vec![0u8; RING_BUFFER_HEADER_SIZE_BYTES + 12];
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
        let mut buffer = vec![0u8; RING_BUFFER_HEADER_SIZE_BYTES + 12];
        let mut header = initialize_slice(&mut buffer).unwrap();
        append_to_slice(&mut header, &mut buffer, b"ABCDEFGH").unwrap();
        append_to_slice(&mut header, &mut buffer, b"xy").unwrap();

        append_to_slice(&mut header, &mut buffer, b"zz").unwrap();
        assert_eq!(
            &buffer[RING_BUFFER_HEADER_SIZE_BYTES + 3..RING_BUFFER_HEADER_SIZE_BYTES + 9],
            b"CDEFGH"
        );
    }

    #[fuchsia::test]
    fn append_evicts_all_records_without_resetting_heads() {
        let mut buffer = vec![0u8; RING_BUFFER_HEADER_SIZE_BYTES + 10];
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
        let mut buffer = vec![0u8; RING_BUFFER_HEADER_SIZE_BYTES + 10];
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
        let mut buffer = vec![0u8; RING_BUFFER_HEADER_SIZE_BYTES + 4];
        let mut header = initialize_slice(&mut buffer).unwrap();
        append_to_slice(&mut header, &mut buffer, b"abc").unwrap();
        header = patch_header_fields(&header, &[(DROPPED_RECORDS_OFFSET, u32::MAX)]);
        buffer[..RING_BUFFER_HEADER_SIZE_BYTES].copy_from_slice(header_as_bytes(&header));

        append_to_slice(&mut header, &mut buffer, b"def").unwrap();
        assert_eq!(header.dropped_records(), u32::MAX);
        let (decoded_header, records) = decode_all_records(&buffer);
        assert_eq!(decoded_header.dropped_records(), u32::MAX);
        assert_eq!(records, vec![b"def".to_vec()]);
    }

    #[fuchsia::test]
    fn append_wraps_write_head_wraparounds_counter_at_u32_max() {
        let mut buffer = vec![0u8; RING_BUFFER_HEADER_SIZE_BYTES + 4];
        let mut header = initialize_slice(&mut buffer).unwrap();
        header = patch_header_fields(&header, &[(WRITE_HEAD_WRAPAROUNDS_OFFSET, u32::MAX)]);
        buffer[..RING_BUFFER_HEADER_SIZE_BYTES].copy_from_slice(header_as_bytes(&header));

        append_to_slice(&mut header, &mut buffer, b"abc").unwrap();
        assert_eq!(header.write_head_wraparounds(), 0);
        let (decoded_header, records) = decode_all_records(&buffer);
        assert_eq!(decoded_header.write_head_wraparounds(), 0);
        assert_eq!(records, vec![b"abc".to_vec()]);
    }

    fn assert_append_rolls_back_on_error(bad_prefix: &[u8], expected_error: WriteError) {
        let mut buffer = vec![0u8; RING_BUFFER_HEADER_SIZE_BYTES + 4];
        let mut header = initialize_slice(&mut buffer).unwrap();
        append_to_slice(&mut header, &mut buffer, b"abc").unwrap();
        buffer[RING_BUFFER_HEADER_SIZE_BYTES..RING_BUFFER_HEADER_SIZE_BYTES + bad_prefix.len()]
            .copy_from_slice(bad_prefix);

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
        let mut buffer = vec![0u8; RING_BUFFER_HEADER_SIZE_BYTES + 4];
        let mut header = initialize_slice(&mut buffer).unwrap();
        append_to_slice(&mut header, &mut buffer, b"abc").unwrap();
        buffer[RING_BUFFER_HEADER_SIZE_BYTES] = 0x00;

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
        let mut buffer = vec![0u8; RING_BUFFER_HEADER_SIZE_BYTES + 4];
        let mut header = initialize_slice(&mut buffer).unwrap();
        append_to_slice(&mut header, &mut buffer, b"a").unwrap();
        append_to_slice(&mut header, &mut buffer, b"b").unwrap();
        buffer[RING_BUFFER_HEADER_SIZE_BYTES] = 0x03;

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
        let mut buffer = vec![0u8; RING_BUFFER_HEADER_SIZE_BYTES + 1];
        let mut header = initialize_slice(&mut buffer).unwrap();
        append_to_slice(&mut header, &mut buffer, b"").unwrap();
        buffer[RING_BUFFER_HEADER_SIZE_BYTES] = 0x80;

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
        let mut buffer = vec![0u8; RING_BUFFER_HEADER_SIZE_BYTES + 4];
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
        let mut buffer = vec![0u8; RING_BUFFER_HEADER_SIZE_BYTES + 4];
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
        let mut short_buffer = vec![0u8; RING_BUFFER_HEADER_SIZE_BYTES - 1];
        let mut header = header_new(4);
        assert_eq!(
            append_encoded_to_slice(&mut header, &mut short_buffer, &[1], b"a"),
            Err(WriteError::BufferTooSmall {
                actual: RING_BUFFER_HEADER_SIZE_BYTES - 1,
                min: MIN_BUFFER_SIZE
            })
        );
    }

    #[fuchsia::test]
    fn append_encoded_to_slice_rejects_header_only_buffer() {
        let mut header_only_buffer = vec![0u8; RING_BUFFER_HEADER_SIZE_BYTES];
        let mut header = header_new(4);
        assert_eq!(
            append_encoded_to_slice(&mut header, &mut header_only_buffer, &[1], b"a"),
            Err(WriteError::BufferTooSmall {
                actual: RING_BUFFER_HEADER_SIZE_BYTES,
                min: MIN_BUFFER_SIZE
            })
        );
    }

    #[fuchsia::test]
    fn append_rejects_mismatched_buffer_length() {
        let mut short_buffer = vec![0u8; RING_BUFFER_HEADER_SIZE_BYTES + 3];
        let mut header = header_new(4);
        assert_eq!(
            append_to_slice(&mut header, &mut short_buffer, b"a"),
            Err(WriteError::CorruptedHeader)
        );
    }

    #[fuchsia::test]
    fn append_rejects_invalid_empty_header_with_nonzero_heads() {
        let mut buffer = vec![0u8; RING_BUFFER_HEADER_SIZE_BYTES + 4];
        let mut invalid_header = header_new(4);
        header_record_append(&mut invalid_header, 2).unwrap();
        header_record_eviction(&mut invalid_header, 2).unwrap();
        assert_eq!(invalid_header.live_records(), 0);
        assert_eq!(invalid_header.read_head(), 2);
        assert_eq!(invalid_header.write_head(), 2);
        assert_eq!(
            append_to_slice(&mut invalid_header, &mut buffer, b"a"),
            Err(WriteError::CorruptedHeader)
        );
    }

    #[fuchsia::test]
    fn append_matches_vec_deque_oracle_across_varied_capacities() {
        let mut rng = XorShiftRng::seed_from_u64(0x2026_1218_CAFE_CAFE);
        for capacity in [1usize, 2, 5, 7, 16, 64, 129, 200] {
            let mut buffer = vec![0xCCu8; RING_BUFFER_HEADER_SIZE_BYTES + capacity];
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

    #[fuchsia::test]
    fn clear_and_zero_slice_on_fresh_empty_buffer_touches_no_payload_bytes() {
        let mut buffer = vec![0xAAu8; RING_BUFFER_HEADER_SIZE_BYTES + 32];
        let mut header = initialize_slice(&mut buffer).unwrap();
        let mut dirty_payload_bytes = 0;

        clear_and_zero_slice(&mut header, &mut dirty_payload_bytes, &mut buffer).unwrap();

        assert_eq!(header, header_new(32));
        assert_eq!(dirty_payload_bytes, 0);
        // Unwritten sentinel bytes prove no payload bytes were touched.
        assert_eq!(&buffer[RING_BUFFER_HEADER_SIZE_BYTES..], &[0xAAu8; 32]);
    }

    #[fuchsia::test]
    fn clear_and_zero_slice_zeroes_only_written_prefix_before_wrap() {
        let mut buffer = vec![0xAAu8; RING_BUFFER_HEADER_SIZE_BYTES + 32];
        let mut header = initialize_slice(&mut buffer).unwrap();
        append_to_slice(&mut header, &mut buffer, b"hello").unwrap(); // 6 bytes framed
        let mut dirty_payload_bytes = header.write_head();
        assert_eq!(dirty_payload_bytes, 6);

        clear_and_zero_slice(&mut header, &mut dirty_payload_bytes, &mut buffer).unwrap();

        assert_eq!(header, header_new(32));
        assert_eq!(dirty_payload_bytes, 0);
        assert_eq!(
            &buffer[RING_BUFFER_HEADER_SIZE_BYTES..RING_BUFFER_HEADER_SIZE_BYTES + 6],
            &[0u8; 6]
        );
        assert_eq!(&buffer[RING_BUFFER_HEADER_SIZE_BYTES + 6..], &[0xAAu8; 26]);
    }

    #[fuchsia::test]
    fn clear_and_zero_slice_zeroes_full_payload_after_wrap_including_dead_gap() {
        // Capacity 12: evicting `"ABCDEFGH"` (9 bytes) to write `"zz"` (3 bytes) leaves non-zero
        // dead-gap bytes in offsets `3..9`.
        let mut buffer = vec![0xAAu8; RING_BUFFER_HEADER_SIZE_BYTES + 12];
        let mut header = initialize_slice(&mut buffer).unwrap();
        append_to_slice(&mut header, &mut buffer, b"ABCDEFGH").unwrap();
        append_to_slice(&mut header, &mut buffer, b"xy").unwrap();
        append_to_slice(&mut header, &mut buffer, b"zz").unwrap();
        assert_eq!(
            &buffer[RING_BUFFER_HEADER_SIZE_BYTES + 3..RING_BUFFER_HEADER_SIZE_BYTES + 9],
            b"CDEFGH"
        );
        let mut dirty_payload_bytes = 12;

        clear_and_zero_slice(&mut header, &mut dirty_payload_bytes, &mut buffer).unwrap();

        assert_eq!(header, header_new(12));
        assert_eq!(dirty_payload_bytes, 0);
        assert_eq!(&buffer[RING_BUFFER_HEADER_SIZE_BYTES..], &[0u8; 12]);
        let (decoded_header, records) = decode_all_records(&buffer);
        assert_eq!(decoded_header, header);
        assert!(records.is_empty());
    }

    #[fuchsia::test]
    fn clear_and_zero_slice_zeroes_full_payload_when_buffer_filled_exactly_to_capacity() {
        let mut buffer = vec![0xAAu8; RING_BUFFER_HEADER_SIZE_BYTES + 8];
        let mut header = initialize_slice(&mut buffer).unwrap();
        append_to_slice(&mut header, &mut buffer, b"abc").unwrap(); // 4 bytes
        append_to_slice(&mut header, &mut buffer, b"def").unwrap(); // 4 bytes -> write_head = 0, wraparounds = 1
        assert_eq!(header.write_head(), 0);
        assert_eq!(header.write_head_wraparounds(), 1);
        let mut dirty_payload_bytes = 0;

        clear_and_zero_slice(&mut header, &mut dirty_payload_bytes, &mut buffer).unwrap();

        assert_eq!(header, header_new(8));
        assert_eq!(dirty_payload_bytes, 0);
        assert_eq!(&buffer[RING_BUFFER_HEADER_SIZE_BYTES..], &[0u8; 8]);
    }

    #[fuchsia::test]
    fn clear_and_zero_slice_zeroes_full_payload_after_wraparound_counter_overflows_to_zero() {
        let mut buffer = vec![0xAAu8; RING_BUFFER_HEADER_SIZE_BYTES + 4];
        let mut header = initialize_slice(&mut buffer).unwrap();
        append_to_slice(&mut header, &mut buffer, b"abc").unwrap();
        header = patch_header_fields(&header, &[(WRITE_HEAD_WRAPAROUNDS_OFFSET, u32::MAX)]);
        buffer[..RING_BUFFER_HEADER_SIZE_BYTES].copy_from_slice(header_as_bytes(&header));
        // Evicts `"abc"` (dropped_records = 1) and wraps `write_head_wraparounds` to 0.
        append_to_slice(&mut header, &mut buffer, b"def").unwrap();
        assert_eq!(header.write_head_wraparounds(), 0);
        assert_eq!(header.dropped_records(), 1);
        let mut dirty_payload_bytes = 0;

        clear_and_zero_slice(&mut header, &mut dirty_payload_bytes, &mut buffer).unwrap();

        assert_eq!(header, header_new(4));
        assert_eq!(dirty_payload_bytes, 0);
        assert_eq!(&buffer[RING_BUFFER_HEADER_SIZE_BYTES..], &[0u8; 4]);
    }

    #[fuchsia::test]
    fn clear_and_zero_slice_zeroes_full_payload_when_assumed_dirty() {
        let mut buffer = vec![0x5Au8; RING_BUFFER_HEADER_SIZE_BYTES + 16];
        let mut header = initialize_slice(&mut buffer).unwrap();
        let mut dirty_payload_bytes = header.capacity();

        clear_and_zero_slice(&mut header, &mut dirty_payload_bytes, &mut buffer).unwrap();

        assert_eq!(header, header_new(16));
        assert_eq!(dirty_payload_bytes, 0);
        assert_eq!(&buffer[RING_BUFFER_HEADER_SIZE_BYTES..], &[0u8; 16]);
    }

    #[fuchsia::test]
    fn clear_and_zero_slice_zeroes_full_payload_when_full_at_zero_write_head_without_wrap_count() {
        let mut buffer = vec![0xAAu8; RING_BUFFER_HEADER_SIZE_BYTES + 8];
        let mut header = initialize_slice(&mut buffer).unwrap();
        append_to_slice(&mut header, &mut buffer, b"1234567").unwrap(); // fills capacity (8 bytes)
        header = patch_header_fields(&header, &[(WRITE_HEAD_WRAPAROUNDS_OFFSET, 0)]);
        assert_eq!(header.live_records(), 1);
        assert_eq!(header.write_head(), 0);
        assert_eq!(header.dropped_records(), 0);
        let mut dirty_payload_bytes = 0;

        clear_and_zero_slice(&mut header, &mut dirty_payload_bytes, &mut buffer).unwrap();

        assert_eq!(header, header_new(8));
        assert_eq!(dirty_payload_bytes, 0);
        assert_eq!(&buffer[RING_BUFFER_HEADER_SIZE_BYTES..], &[0u8; 8]);
    }

    #[fuchsia::test]
    fn clear_and_zero_slice_zeroes_full_payload_on_nonzero_read_head() {
        let mut buffer = vec![0x5Au8; RING_BUFFER_HEADER_SIZE_BYTES + 16];
        let mut header = initialize_slice(&mut buffer).unwrap();
        header = patch_header_fields(
            &header,
            &[(READ_HEAD_OFFSET, 4), (WRITE_HEAD_OFFSET, 5), (LIVE_RECORDS_OFFSET, 1)],
        );
        let mut dirty_payload_bytes = 0;

        clear_and_zero_slice(&mut header, &mut dirty_payload_bytes, &mut buffer).unwrap();

        assert_eq!(header, header_new(16));
        assert_eq!(dirty_payload_bytes, 0);
        assert_eq!(&buffer[RING_BUFFER_HEADER_SIZE_BYTES..], &[0u8; 16]);
    }

    #[fuchsia::test]
    fn clear_and_zero_slice_zeroes_full_payload_on_capacity_mismatch() {
        let mut buffer = vec![0x5Au8; RING_BUFFER_HEADER_SIZE_BYTES + 16];
        let mut header = header_new(8);
        let mut dirty_payload_bytes = 0;

        clear_and_zero_slice(&mut header, &mut dirty_payload_bytes, &mut buffer).unwrap();

        assert_eq!(header, header_new(16));
        assert_eq!(dirty_payload_bytes, 0);
        assert_eq!(&buffer[RING_BUFFER_HEADER_SIZE_BYTES..], &[0u8; 16]);
    }

    #[fuchsia::test]
    fn clear_and_zero_slice_after_full_clear_and_partial_write_only_zeroes_new_prefix() {
        let mut buffer = vec![0xAAu8; RING_BUFFER_HEADER_SIZE_BYTES + 12];
        let mut header = initialize_slice(&mut buffer).unwrap();
        append_to_slice(&mut header, &mut buffer, b"12345678901").unwrap(); // fills capacity (12 bytes)
        let mut dirty_payload_bytes = 12;

        clear_and_zero_slice(&mut header, &mut dirty_payload_bytes, &mut buffer).unwrap();
        assert_eq!(dirty_payload_bytes, 0);
        assert_eq!(&buffer[RING_BUFFER_HEADER_SIZE_BYTES..], &[0u8; 12]);

        // Place sentinels in the tail, write 3 bytes at the start, then clear again: only `0..3`
        // should be zeroed.
        buffer[RING_BUFFER_HEADER_SIZE_BYTES + 3..].fill(0xBB);
        append_to_slice(&mut header, &mut buffer, b"hi").unwrap();
        dirty_payload_bytes = header.write_head();
        clear_and_zero_slice(&mut header, &mut dirty_payload_bytes, &mut buffer).unwrap();

        assert_eq!(dirty_payload_bytes, 0);
        assert_eq!(
            &buffer[RING_BUFFER_HEADER_SIZE_BYTES..RING_BUFFER_HEADER_SIZE_BYTES + 3],
            &[0u8; 3]
        );
        assert_eq!(&buffer[RING_BUFFER_HEADER_SIZE_BYTES + 3..], &[0xBBu8; 9]);
    }

    #[fuchsia::test]
    fn clear_and_zero_slice_rejects_header_only_buffer() {
        let mut buffer = vec![0x5Au8; RING_BUFFER_HEADER_SIZE_BYTES];
        let mut header = header_new(8);
        let mut dirty_payload_bytes = 4;

        assert_eq!(
            clear_and_zero_slice(&mut header, &mut dirty_payload_bytes, &mut buffer),
            Err(WriteError::BufferTooSmall {
                actual: RING_BUFFER_HEADER_SIZE_BYTES,
                min: MIN_BUFFER_SIZE
            })
        );
        assert_eq!(header, header_new(8));
        assert_eq!(dirty_payload_bytes, 4);
        assert_eq!(buffer, vec![0x5Au8; RING_BUFFER_HEADER_SIZE_BYTES]);
    }

    #[fuchsia::test]
    fn clear_and_zero_returns_noop_when_backing_blob_is_noop() {
        let mut ring = RingBuffer {
            blob: BlobProperty::default(),
            header: header_new(8),
            dirty_payload_bytes: 4,
        };
        assert_eq!(ring.clear_and_zero(), Err(WriteError::NoOp));
        assert_eq!(ring.dirty_payload_bytes, 4);
    }

    #[fuchsia::test]
    async fn clear_and_zero_resets_counters_and_zeroes_inspector_payload() {
        let inspector = Inspector::default();
        let mut ring = RingBuffer::new(inspector.root(), "events", 8).unwrap();
        ring.append(b"aa").unwrap();
        ring.append(b"bb").unwrap();
        ring.append(b"cc").unwrap(); // wraps and evicts `"aa"`
        assert_eq!(ring.live_records(), 2);
        assert_eq!(ring.dropped_records(), 1);
        assert_eq!(ring.write_head_wraparounds(), 1);
        assert_eq!(ring.dirty_payload_bytes, 8);

        ring.clear_and_zero().unwrap();

        assert_eq!(ring.capacity(), 8);
        assert_eq!(ring.live_records(), 0);
        assert_eq!(ring.dropped_records(), 0);
        assert_eq!(ring.write_head_wraparounds(), 0);
        assert_eq!(ring.dirty_payload_bytes, 0);

        let buffer = read_blob_bytes(&inspector, "events").await.unwrap();
        let (header, records) = decode_all_records(&buffer);
        assert_eq!(header, header_new(8));
        assert!(records.is_empty());
        assert_eq!(&buffer[RING_BUFFER_HEADER_SIZE_BYTES..], &[0u8; 8]);
    }

    #[fuchsia::test]
    async fn clear_and_zero_allows_subsequent_appends_and_tracks_dirty_bytes() {
        let inspector = Inspector::default();
        let mut ring = RingBuffer::new(inspector.root(), "events", 16).unwrap();
        ring.append(b"first").unwrap();
        assert_eq!(ring.dirty_payload_bytes, 6);

        ring.clear_and_zero().unwrap();
        assert_eq!(ring.dirty_payload_bytes, 0);

        ring.append(b"second").unwrap();
        assert_eq!(ring.dirty_payload_bytes, 7);
        assert_eq!(ring.live_records(), 1);
        assert_eq!(ring.dropped_records(), 0);
        assert_eq!(ring.write_head_wraparounds(), 0);

        let buffer = read_blob_bytes(&inspector, "events").await.unwrap();
        let (header, records) = decode_all_records(&buffer);
        assert_eq!(header, *ring.header());
        assert_eq!(records, vec![b"second".to_vec()]);
    }

    #[fuchsia::test]
    async fn clear_and_zero_wipes_reused_from_blob_payload() {
        let inspector = Inspector::default();
        let blob =
            inspector.root().create_blob_property("reused", RING_BUFFER_HEADER_SIZE_BYTES + 16);
        blob.write_at(0, &[0x5Au8; RING_BUFFER_HEADER_SIZE_BYTES + 16]).unwrap();

        let mut ring = RingBuffer::from_blob(blob).unwrap();
        assert_eq!(ring.dirty_payload_bytes, 16);
        ring.clear_and_zero().unwrap();

        assert_eq!(ring.dirty_payload_bytes, 0);
        let buffer = read_blob_bytes(&inspector, "reused").await.unwrap();
        let (header, records) = decode_all_records(&buffer);
        assert_eq!(header, header_new(16));
        assert!(records.is_empty());
        assert_eq!(&buffer[RING_BUFFER_HEADER_SIZE_BYTES..], &[0u8; 16]);
    }

    #[fuchsia::test]
    fn peek_oldest_empty_ring_returns_none() {
        let inspector = Inspector::default();
        let ring = RingBuffer::new(inspector.root(), "events", 16).unwrap();
        assert_eq!(ring.peek_oldest(), Ok(None));
    }

    #[fuchsia::test]
    fn peek_oldest_single_record_returns_payload() {
        let inspector = Inspector::default();
        let mut ring = RingBuffer::new(inspector.root(), "events", 16).unwrap();
        ring.append(b"only").unwrap();
        assert_eq!(ring.peek_oldest(), Ok(Some(b"only".to_vec())));
        assert_eq!(ring.live_records(), 1);
    }

    #[fuchsia::test]
    fn peek_oldest_single_zero_length_record_in_one_byte_ring() {
        let inspector = Inspector::default();
        let mut ring = RingBuffer::new(inspector.root(), "events", 1).unwrap();
        ring.append(b"").unwrap();
        assert_eq!(ring.peek_oldest(), Ok(Some(vec![])));
    }

    #[fuchsia::test]
    fn peek_oldest_contiguous_records_returns_oldest_without_mutating() {
        let inspector = Inspector::default();
        let mut ring = RingBuffer::new(inspector.root(), "events", 32).unwrap();
        ring.append(b"first").unwrap();
        ring.append(b"second").unwrap();
        ring.append(b"third").unwrap();

        let header_before = *ring.header();
        assert_eq!(ring.peek_oldest(), Ok(Some(b"first".to_vec())));
        assert_eq!(*ring.header(), header_before);
    }

    #[fuchsia::test]
    fn peek_oldest_wrapped_varint_length_prefix() {
        // Capacity 140: append a 137-byte record (2-byte varint + 137 = 139 bytes, leaving
        // `write_head = 139`). Then append a 128-byte record (2-byte varint `[0x80, 0x01]` +
        // 128 bytes = 130 bytes), which evicts the first record so `read_head = 139 = capacity - 1`
        // and the 2-byte varint wraps across offset `139 -> 0`, while the 128-byte payload sits
        // contiguously at `1..129`.
        let inspector = Inspector::default();
        let mut ring = RingBuffer::new(inspector.root(), "events", 140).unwrap();
        ring.append(&[0xAAu8; 137]).unwrap();
        assert_eq!(ring.header().write_head(), 139);

        let wrapped_varint_payload: Vec<u8> = (0u8..128).collect();
        ring.append(&wrapped_varint_payload).unwrap();
        assert_eq!(ring.header().read_head(), 139);
        assert_eq!(ring.live_records(), 1);
        assert_eq!(ring.dropped_records(), 1);

        assert_eq!(ring.peek_oldest(), Ok(Some(wrapped_varint_payload)));
    }

    #[fuchsia::test]
    fn peek_oldest_wrapped_record_payload() {
        // Capacity 10:
        // 1. `"12345"` (6 bytes) -> [0..6], `read_head = 0`, `write_head = 6`
        // 2. `"abcdef"` (7 bytes) -> evicts `"12345"`, writes varint at 6, payload at `7..10` +
        //    `0..3` (`read_head = 6`, `write_head = 3`).
        let inspector = Inspector::default();
        let mut ring = RingBuffer::new(inspector.root(), "events", 10).unwrap();
        ring.append(b"12345").unwrap();
        ring.append(b"abcdef").unwrap();
        assert_eq!(ring.header().read_head(), 6);
        assert_eq!(ring.header().write_head(), 3);
        assert_eq!(ring.live_records(), 1);

        assert_eq!(ring.peek_oldest(), Ok(Some(b"abcdef".to_vec())));
    }

    #[fuchsia::test]
    fn peek_oldest_tracks_oldest_record_across_evictions() {
        let inspector = Inspector::default();
        let mut ring = RingBuffer::new(inspector.root(), "events", 8).unwrap();
        ring.append(b"aa").unwrap(); // 3 bytes -> [0..3]
        ring.append(b"bb").unwrap(); // 3 bytes -> [3..6]
        assert_eq!(ring.peek_oldest(), Ok(Some(b"aa".to_vec())));

        // Evicts `"aa"`, writes `"cc"` wrapped at `[6..8, 0..1]`; oldest is now `"bb"`.
        ring.append(b"cc").unwrap();
        assert_eq!(ring.dropped_records(), 1);
        assert_eq!(ring.peek_oldest(), Ok(Some(b"bb".to_vec())));

        // Evicts `"bb"`, writes `"dddd"` at `[1..6]`; oldest is now wrapped `"cc"`.
        ring.append(b"dddd").unwrap();
        assert_eq!(ring.dropped_records(), 2);
        assert_eq!(ring.peek_oldest(), Ok(Some(b"cc".to_vec())));
    }

    #[fuchsia::test]
    fn peek_oldest_after_clear_and_zero_returns_none_then_new_record() {
        let inspector = Inspector::default();
        let mut ring = RingBuffer::new(inspector.root(), "events", 16).unwrap();
        ring.append(b"before-clear").unwrap();
        assert_eq!(ring.peek_oldest(), Ok(Some(b"before-clear".to_vec())));

        ring.clear_and_zero().unwrap();
        assert_eq!(ring.peek_oldest(), Ok(None));

        ring.append(b"after-clear").unwrap();
        assert_eq!(ring.peek_oldest(), Ok(Some(b"after-clear".to_vec())));
    }

    #[fuchsia::test]
    fn peek_oldest_returns_noop_for_non_empty_noop_blob() {
        let mut header = header_new(8);
        header = patch_header_fields(&header, &[(WRITE_HEAD_OFFSET, 3), (LIVE_RECORDS_OFFSET, 1)]);
        let ring = RingBuffer { blob: BlobProperty::default(), header, dirty_payload_bytes: 3 };
        assert_eq!(ring.peek_oldest(), Err(WriteError::NoOp));
    }

    #[fuchsia::test]
    fn peek_oldest_from_slice_detects_corruption_errors() {
        // Buffer too small.
        let header = header_new(8);
        assert_eq!(
            peek_oldest_from_slice(&header, &[0u8; RING_BUFFER_HEADER_SIZE_BYTES]),
            Err(WriteError::BufferTooSmall {
                actual: RING_BUFFER_HEADER_SIZE_BYTES,
                min: MIN_BUFFER_SIZE,
            })
        );

        // Truncated record payload exceeding `used_bytes`.
        let mut buffer = vec![0u8; RING_BUFFER_HEADER_SIZE_BYTES + 8];
        let mut header = initialize_slice(&mut buffer).unwrap();
        header = patch_header_fields(&header, &[(WRITE_HEAD_OFFSET, 3), (LIVE_RECORDS_OFFSET, 1)]);
        buffer[RING_BUFFER_HEADER_SIZE_BYTES] = 5; // declares 5 payload bytes with only 2 remaining
        assert_eq!(peek_oldest_from_slice(&header, &buffer), Err(WriteError::InvariantFailed));

        // Single live record not consuming all `used_bytes`.
        buffer[RING_BUFFER_HEADER_SIZE_BYTES] = 1; // frame_length = 2, used_bytes = 3
        assert_eq!(peek_oldest_from_slice(&header, &buffer), Err(WriteError::InvariantFailed));

        // Multiple live records leaving fewer remaining bytes than remaining records.
        let multi_header =
            patch_header_fields(&header, &[(WRITE_HEAD_OFFSET, 3), (LIVE_RECORDS_OFFSET, 2)]);
        buffer[RING_BUFFER_HEADER_SIZE_BYTES] = 2; // frame_length = 3, remaining_bytes = 0 < 1
        assert_eq!(
            peek_oldest_from_slice(&multi_header, &buffer),
            Err(WriteError::InvariantFailed)
        );

        // Non-canonical varint.
        buffer[RING_BUFFER_HEADER_SIZE_BYTES] = 0x80;
        buffer[RING_BUFFER_HEADER_SIZE_BYTES + 1] = 0x00;
        assert_eq!(
            peek_oldest_from_slice(&header, &buffer),
            Err(WriteError::InvalidRecordLengthPrefix(ReadError::NonCanonicalVarint))
        );
    }
}
