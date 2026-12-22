// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::circular::advance_offset;
use crate::error::{InternalWriteError, ReadError};
use std::cmp::Ordering;
use std::mem::{offset_of, size_of};
use zerocopy::little_endian::U32;
use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout, Unaligned};

/// Size in bytes of the underlying Inspect `"BLOB"` VMO header stripped by Archivist.
///
/// Kept coupled to `BlobProperty`'s 32-byte `"BLOB"` header because `BlobProperty` is the only
/// planned backing implementation for this crate.
const BLOB_HEADER_SIZE: usize = 32;

/// 4-byte magic identifier and format version for Inspect ring buffers.
///
/// The header starts with this exact 4-byte ASCII sequence (`"RB01"`).
pub const HEADER_MAGIC: [u8; 4] = *b"RB01";

/// Size in bytes of [`RingBufferHeader`].
pub const RING_BUFFER_HEADER_SIZE_BYTES: usize = 32;

/// Maximum usable ring payload capacity in bytes.
///
/// The backing `"BLOB"` VMO stores its logical size (`32 + RING_BUFFER_HEADER_SIZE_BYTES + capacity`) in a `u32`,
/// leaving at most `u32::MAX - 64` bytes for the usable ring data payload. This bound is
/// intentionally coupled to `BLOB_HEADER_SIZE` because `BlobProperty` is currently the only
/// planned backing implementation, and header validation enforces it to reject malformed or
/// malicious headers declaring impossible capacities.
pub const MAX_CAPACITY: usize =
    (u32::MAX as usize) - BLOB_HEADER_SIZE - RING_BUFFER_HEADER_SIZE_BYTES;

/// Raw 32-byte little-endian wire representation of the `"RB01"` framing header.
///
/// All integer fields use explicit little-endian byte order with alignment `1` and no implicit
/// padding bytes (statically guaranteed by [`IntoBytes`] and [`Unaligned`]). Kept private behind
/// [`RingBufferHeader`] so `zerocopy` traits are not exposed in the crate's public API and
/// external callers cannot construct unvalidated headers.
#[repr(C)]
#[derive(
    Copy, Clone, Debug, PartialEq, Eq, FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned,
)]
struct RawHeader {
    // Kept as `[u8; 4]` rather than `zerocopy::little_endian::U32` for readability (ASCII bytes
    // without endianness conversion and clearer `InvalidMagic` formatting). The two types are
    // functionally equivalent on the wire and both implement all `zerocopy` traits with align 1.
    magic: [u8; 4],
    capacity: U32,
    read_head: U32,
    write_head: U32,
    live_records: U32,
    dropped_records: U32,
    write_head_wraparounds: U32,
    reserved: U32,
}

// These assertions run at compile time, leaving zero runtime code or overhead while serving as a
// check of our wire-layout invariants.
const _: () = {
    assert!(size_of::<RawHeader>() == RING_BUFFER_HEADER_SIZE_BYTES);
    assert!(offset_of!(RawHeader, magic) == 0);
    assert!(offset_of!(RawHeader, capacity) == 4);
    assert!(offset_of!(RawHeader, read_head) == 8);
    assert!(offset_of!(RawHeader, write_head) == 12);
    assert!(offset_of!(RawHeader, live_records) == 16);
    assert!(offset_of!(RawHeader, dropped_records) == 20);
    assert!(offset_of!(RawHeader, write_head_wraparounds) == 24);
    assert!(offset_of!(RawHeader, reserved) == 28);
};

/// Read-only view of the 32-byte framing header stored at offset `0..32` of an Inspect ring buffer
/// `BlobProperty` payload (VMO offset `32..64`, immediately after the 32-byte `"BLOB"` header).
///
/// Wraps the private wire-layout struct so external callers can inspect header fields without
/// depending on `zerocopy` or constructing unvalidated headers.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct RingBufferHeader(RawHeader);

impl RingBufferHeader {
    /// Returns the 4-byte magic identifier (expected to be [`HEADER_MAGIC`]).
    #[inline]
    pub const fn magic(&self) -> [u8; 4] {
        self.0.magic
    }

    /// Returns the usable payload capacity in bytes (excluding the `"BLOB"` and `"RB01"` headers).
    #[inline]
    pub const fn capacity(&self) -> u32 {
        self.0.capacity.get()
    }

    /// Returns the byte offset within the usable payload where the oldest valid record starts.
    #[inline]
    pub const fn read_head(&self) -> u32 {
        self.0.read_head.get()
    }

    /// Returns the byte offset within the usable payload where the next record will be written.
    #[inline]
    pub const fn write_head(&self) -> u32 {
        self.0.write_head.get()
    }

    /// Returns the number of live (non-evicted) records currently stored in the ring buffer.
    ///
    /// When `read_head() == write_head()`, `live_records() == 0` indicates an empty buffer and
    /// `live_records() > 0` indicates a completely full buffer (`used_bytes == capacity`).
    #[inline]
    pub const fn live_records(&self) -> u32 {
        self.0.live_records.get()
    }

    /// Returns the count of records evicted due to capacity (saturating at `u32::MAX`).
    #[inline]
    pub const fn dropped_records(&self) -> u32 {
        self.0.dropped_records.get()
    }

    /// Returns the number of times `write_head` has wrapped around the end of the payload
    /// (wrapping modulo `2^32`).
    ///
    /// Total bytes written since initialization (or the last clear) is
    /// `write_head_wraparounds * capacity + write_head` modulo `2^32 * capacity`. Because
    /// `write_head_wraparounds` wraps rather than saturates, readers can track deltas across
    /// overflow using `new_wraparounds.wrapping_sub(old_wraparounds)` as long as fewer than `2^32`
    /// wraparounds occurred between reads.
    #[inline]
    pub const fn write_head_wraparounds(&self) -> u32 {
        self.0.write_head_wraparounds.get()
    }

    /// Returns the reserved header word (always written as `0`; ignored by readers for forward
    /// compatibility).
    #[inline]
    pub const fn reserved(&self) -> u32 {
        self.0.reserved.get()
    }
}

impl RingBufferHeader {
    /// Constructs a fresh, empty header for a ring buffer with `capacity` usable payload bytes.
    ///
    /// Does not validate `capacity`; callers must ensure `1 <= capacity <= MAX_CAPACITY` (enforced
    /// by the public writer constructors and [`Self::validate`]).
    #[inline]
    pub(crate) const fn new(capacity: u32) -> Self {
        Self(RawHeader {
            magic: HEADER_MAGIC,
            capacity: U32::new(capacity),
            read_head: U32::new(0),
            write_head: U32::new(0),
            live_records: U32::new(0),
            dropped_records: U32::new(0),
            write_head_wraparounds: U32::new(0),
            reserved: U32::new(0),
        })
    }

    /// Returns the 32-byte wire representation of this header.
    #[inline]
    pub(crate) fn as_bytes(&self) -> &[u8] {
        self.0.as_bytes()
    }

    /// Validates header invariants required before mutating via [`Self::record_eviction`] or
    /// [`Self::record_append`], returning `used_bytes`.
    ///
    /// Unlike [`Self::validate`], this permits the transient empty state (`live_records == 0`
    /// with equal non-zero `read_head` and `write_head`) between draining eviction and the
    /// subsequent append.
    fn validate_transition_header(&self) -> Result<u32, InternalWriteError> {
        if self.magic() != HEADER_MAGIC || (self.capacity() as usize) > MAX_CAPACITY {
            return Err(InternalWriteError::CorruptedHeader);
        }
        let used_bytes = self.used_bytes().map_err(|_| InternalWriteError::CorruptedHeader)?;
        if self.live_records() > used_bytes {
            return Err(InternalWriteError::CorruptedHeader);
        }
        Ok(used_bytes)
    }

    /// Advances `read_head` past an evicted record of `evicted_bytes`, decrements `live_records`,
    /// and increments `dropped_records` (saturating at `u32::MAX`).
    ///
    /// Returns `(remaining_used_bytes, remaining_free_bytes)` after the eviction. Does not reset
    /// `read_head` and `write_head` to `0` when eviction transiently drains all live records, so
    /// total-bytes-written accounting stays accurate when the subsequent append restores
    /// `live_records == 1`. Leaves `self` unchanged on error.
    ///
    /// # Errors
    ///
    /// - [`InternalWriteError::CorruptedHeader`] if the header itself is invalid or evicting leaves
    ///   more live records than remaining occupied bytes.
    /// - [`InternalWriteError::AttemptedToEvictZeroBytes`] if `evicted_bytes == 0`.
    /// - [`InternalWriteError::NoLiveRecords`] if the header has no live records to evict.
    /// - [`InternalWriteError::EvictionExceedsUsedBytes`] if `evicted_bytes` exceeds occupied
    ///   bytes.
    /// - [`InternalWriteError::DroppingLastRecordLeftUsedBytes`] if evicting the last live record
    ///   still leaves non-zero occupied bytes.
    /// - [`InternalWriteError::ArithmeticOverflow`] if checked offset or length arithmetic
    ///   overflows.
    pub(crate) fn record_eviction(
        &mut self,
        evicted_bytes: u32,
    ) -> Result<(u32, u32), InternalWriteError> {
        let capacity = self.capacity();
        let used_bytes = self.validate_transition_header()?;
        if evicted_bytes == 0 {
            return Err(InternalWriteError::AttemptedToEvictZeroBytes);
        }
        let next_live_records =
            self.live_records().checked_sub(1).ok_or(InternalWriteError::NoLiveRecords)?;
        if evicted_bytes > used_bytes {
            return Err(InternalWriteError::EvictionExceedsUsedBytes { evicted_bytes, used_bytes });
        }
        let next_used_bytes =
            used_bytes.checked_sub(evicted_bytes).ok_or(InternalWriteError::ArithmeticOverflow)?;
        if next_live_records == 0 && next_used_bytes != 0 {
            return Err(InternalWriteError::DroppingLastRecordLeftUsedBytes {
                remaining_used_bytes: next_used_bytes,
            });
        }
        if next_live_records > next_used_bytes {
            return Err(InternalWriteError::CorruptedHeader);
        }
        let (next_read_head, _) = advance_offset(self.read_head(), evicted_bytes, capacity)
            .ok_or(InternalWriteError::ArithmeticOverflow)?;
        let next_free_bytes =
            capacity.checked_sub(next_used_bytes).ok_or(InternalWriteError::ArithmeticOverflow)?;

        self.0.read_head = U32::new(next_read_head);
        self.0.live_records = U32::new(next_live_records);
        self.0.dropped_records = U32::new(self.dropped_records().saturating_add(1));
        Ok((next_used_bytes, next_free_bytes))
    }

    /// Advances `write_head` past an appended record frame of `written_bytes`, increments
    /// `write_head_wraparounds` (wrapping modulo `2^32`) if `write_head` wrapped across `capacity`,
    /// and increments `live_records`.
    ///
    /// Leaves `self` unchanged on error.
    ///
    /// # Errors
    ///
    /// - [`InternalWriteError::CorruptedHeader`] if the header itself is invalid.
    /// - [`InternalWriteError::AttemptedToAppendZeroBytes`] if `written_bytes == 0`.
    /// - [`InternalWriteError::LengthExceedsCapacity`] if `written_bytes` exceeds
    ///   [`Self::capacity`].
    /// - [`InternalWriteError::InsufficientSpace`] if `written_bytes` exceeds available free bytes.
    /// - [`InternalWriteError::ArithmeticOverflow`] if checked offset, length, or record-count
    ///   arithmetic overflows.
    pub(crate) fn record_append(&mut self, written_bytes: u32) -> Result<(), InternalWriteError> {
        let capacity = self.capacity();
        let used_bytes = self.validate_transition_header()?;
        if written_bytes == 0 {
            return Err(InternalWriteError::AttemptedToAppendZeroBytes);
        }
        if written_bytes > capacity {
            return Err(InternalWriteError::LengthExceedsCapacity {
                length: written_bytes as usize,
                capacity,
            });
        }
        let free_bytes =
            capacity.checked_sub(used_bytes).ok_or(InternalWriteError::ArithmeticOverflow)?;
        if written_bytes > free_bytes {
            return Err(InternalWriteError::InsufficientSpace {
                needed: written_bytes,
                available: free_bytes,
            });
        }
        let (next_write_head, wrapped) = advance_offset(self.write_head(), written_bytes, capacity)
            .ok_or(InternalWriteError::ArithmeticOverflow)?;
        let next_live_records =
            self.live_records().checked_add(1).ok_or(InternalWriteError::ArithmeticOverflow)?;

        self.0.write_head = U32::new(next_write_head);
        if wrapped {
            self.0.write_head_wraparounds = U32::new(self.write_head_wraparounds().wrapping_add(1));
        }
        self.0.live_records = U32::new(next_live_records);
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn set_read_head(&mut self, read_head: u32) {
        self.0.read_head = U32::new(read_head);
    }

    #[cfg(test)]
    pub(crate) fn set_write_head(&mut self, write_head: u32) {
        self.0.write_head = U32::new(write_head);
    }

    #[cfg(test)]
    pub(crate) fn set_dropped_records(&mut self, dropped_records: u32) {
        self.0.dropped_records = U32::new(dropped_records);
    }

    #[cfg(test)]
    pub(crate) fn set_write_head_wraparounds(&mut self, write_head_wraparounds: u32) {
        self.0.write_head_wraparounds = U32::new(write_head_wraparounds);
    }

    /// Parses and validates the header at the start of `bytes`, returning
    /// `(header, payload_slice, used_bytes)`.
    // TODO(https://fxbug.dev/573704688): Remove once the reader module is added.
    #[allow(dead_code)]
    pub(crate) fn parse_from_prefix(bytes: &[u8]) -> Result<(Self, &[u8], u32), ReadError> {
        let (raw, payload) = RawHeader::read_from_prefix(bytes).map_err(|_| {
            ReadError::BufferTooSmall { actual: bytes.len(), min: RING_BUFFER_HEADER_SIZE_BYTES }
        })?;
        let header = Self(raw);
        let used_bytes = header.validate(payload.len())?;
        Ok((header, payload, used_bytes))
    }

    /// Validates all header invariants against a trailing payload of `payload_length` bytes and
    /// returns the number of currently occupied payload bytes (`used_bytes`).
    ///
    /// The `reserved` field is intentionally ignored for forward compatibility.
    pub(crate) fn validate(&self, payload_length: usize) -> Result<u32, ReadError> {
        let magic = self.magic();
        if magic != HEADER_MAGIC {
            return Err(ReadError::InvalidMagic { actual: magic });
        }

        let capacity = self.capacity();
        if capacity == 0 {
            return Err(ReadError::ZeroCapacity);
        }
        // Reject capacities larger than a `BlobProperty` can legally hold as a security check
        // against malformed or malicious `"RB01"` headers (e.g. mistakenly or adversarially
        // encoding a larger size). This is intentionally coupled to `BLOB_HEADER_SIZE` because
        // `BlobProperty` is currently the only planned backing implementation.
        if capacity as usize > MAX_CAPACITY {
            return Err(ReadError::CapacityExceedsMax { capacity, max: MAX_CAPACITY });
        }
        if usize::try_from(capacity) != Ok(payload_length) {
            return Err(ReadError::PayloadLengthMismatch {
                expected: capacity,
                actual: payload_length,
            });
        }

        // `used_bytes()` enforces `read_head < capacity`, `write_head < capacity`, and
        // `read_head == write_head` when `live_records == 0`.
        let used_bytes = self.used_bytes()?;
        let live_records = self.live_records();
        let read_head = self.read_head();
        let write_head = self.write_head();
        if live_records == 0 && (read_head != 0 || write_head != 0) {
            return Err(ReadError::NonZeroEmptyHeads { read_head, write_head });
        }

        // Every record (including zero-length records) requires at least a 1-byte varint prefix,
        // so `live_records <= used_bytes` holds and is strictly stronger than `<= capacity`.
        if live_records > used_bytes {
            return Err(ReadError::LiveRecordsExceedsUsedBytes { live_records, used_bytes });
        }

        Ok(used_bytes)
    }

    /// Computes the number of bytes currently occupied between `read_head` and `write_head` using
    /// overflow-free checked arithmetic.
    ///
    /// Unlike [`Self::validate`], when `live_records == 0` this permits `read_head == write_head`
    /// at a non-zero offset so the writer's eviction loop can transiently drain all records in
    /// place before writing a new record.
    pub(crate) fn used_bytes(&self) -> Result<u32, ReadError> {
        // `validate()` delegates these bounds checks here, and callers may also invoke
        // `used_bytes()` directly on untrusted or unvalidated headers.
        let capacity = self.capacity();
        if capacity == 0 {
            return Err(ReadError::ZeroCapacity);
        }
        let read_head = self.read_head();
        if read_head >= capacity {
            return Err(ReadError::ReadHeadOutOfBounds { read_head, capacity });
        }
        let write_head = self.write_head();
        if write_head >= capacity {
            return Err(ReadError::WriteHeadOutOfBounds { write_head, capacity });
        }

        if self.live_records() == 0 {
            if read_head != write_head {
                return Err(ReadError::NonZeroEmptyHeads { read_head, write_head });
            }
            return Ok(0);
        }

        match write_head.cmp(&read_head) {
            Ordering::Equal => Ok(capacity),
            Ordering::Greater => {
                write_head.checked_sub(read_head).ok_or(ReadError::ArithmeticOverflow)
            }
            Ordering::Less => capacity
                .checked_sub(read_head)
                .and_then(|tail| tail.checked_add(write_head))
                .ok_or(ReadError::ArithmeticOverflow),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[fuchsia::test]
    fn header_wire_layout_and_little_endian_encoding() {
        let header = RingBufferHeader(RawHeader {
            magic: HEADER_MAGIC,
            capacity: U32::new(0x0102_0304),
            read_head: U32::new(0x0000_0010),
            write_head: U32::new(0x0000_0020),
            live_records: U32::new(0x0000_0003),
            dropped_records: U32::new(0x0000_0007),
            write_head_wraparounds: U32::new(0x0000_0009),
            reserved: U32::new(0xDEAD_BEEF),
        });
        let bytes = header.as_bytes();
        assert_eq!(bytes.len(), RING_BUFFER_HEADER_SIZE_BYTES);
        assert_eq!(&bytes[0..4], b"RB01");
        assert_eq!(&bytes[4..8], &[0x04, 0x03, 0x02, 0x01]);
        assert_eq!(&bytes[8..12], &0x10u32.to_le_bytes());
        assert_eq!(&bytes[12..16], &0x20u32.to_le_bytes());
        assert_eq!(&bytes[16..20], &3u32.to_le_bytes());
        assert_eq!(&bytes[20..24], &7u32.to_le_bytes());
        assert_eq!(&bytes[24..28], &9u32.to_le_bytes());
        assert_eq!(&bytes[28..32], &0xDEAD_BEEFu32.to_le_bytes());

        assert_eq!(header.magic(), *b"RB01");
        assert_eq!(header.capacity(), 0x0102_0304);
        assert_eq!(header.read_head(), 0x10);
        assert_eq!(header.write_head(), 0x20);
        assert_eq!(header.live_records(), 3);
        assert_eq!(header.dropped_records(), 7);
        assert_eq!(header.write_head_wraparounds(), 9);
        assert_eq!(header.reserved(), 0xDEAD_BEEF);
    }

    #[fuchsia::test]
    fn parse_from_prefix_unaligned_slice() {
        let header = RingBufferHeader::new(16);
        // Place the buffer at an unaligned offset (+1) to confirm unaligned parsing works.
        let mut backing = [0xFFu8; 1 + RING_BUFFER_HEADER_SIZE_BYTES + 16];
        backing[1..1 + RING_BUFFER_HEADER_SIZE_BYTES].copy_from_slice(header.as_bytes());
        backing[1 + RING_BUFFER_HEADER_SIZE_BYTES..].fill(0x5A);

        let (parsed, payload, used_bytes) = RingBufferHeader::parse_from_prefix(&backing[1..])
            .expect("valid empty ring buffer header");
        assert_eq!(parsed, header);
        assert_eq!(payload, &[0x5A; 16]);
        assert_eq!(used_bytes, 0);
    }

    #[fuchsia::test]
    fn parse_from_prefix_rejects_buffer_too_small() {
        assert_eq!(
            RingBufferHeader::parse_from_prefix(&[]),
            Err(ReadError::BufferTooSmall { actual: 0, min: 32 })
        );
        assert_eq!(
            RingBufferHeader::parse_from_prefix(&[0u8; 31]),
            Err(ReadError::BufferTooSmall { actual: 31, min: 32 })
        );
    }

    #[fuchsia::test]
    fn parse_from_prefix_non_empty_buffer() {
        let header = RingBufferHeader(RawHeader {
            read_head: U32::new(12),
            write_head: U32::new(5),
            live_records: U32::new(3),
            write_head_wraparounds: U32::new(1),
            ..RingBufferHeader::new(16).0
        });
        let mut bytes = [0xA5u8; RING_BUFFER_HEADER_SIZE_BYTES + 16];
        bytes[..RING_BUFFER_HEADER_SIZE_BYTES].copy_from_slice(header.as_bytes());

        let (parsed, payload, used_bytes) =
            RingBufferHeader::parse_from_prefix(&bytes).expect("valid non-empty ring buffer");
        assert_eq!(parsed, header);
        assert_eq!(payload, &[0xA5; 16]);
        assert_eq!(used_bytes, 9);
    }

    #[fuchsia::test]
    fn parse_from_prefix_validates_header() {
        let bad_magic =
            RingBufferHeader(RawHeader { magic: *b"RB02", ..RingBufferHeader::new(16).0 });
        let mut bad_magic_bytes = [0u8; RING_BUFFER_HEADER_SIZE_BYTES + 16];
        bad_magic_bytes[..RING_BUFFER_HEADER_SIZE_BYTES].copy_from_slice(bad_magic.as_bytes());
        assert_eq!(
            RingBufferHeader::parse_from_prefix(&bad_magic_bytes),
            Err(ReadError::InvalidMagic { actual: *b"RB02" })
        );

        let header = RingBufferHeader::new(16);
        let mut short_payload = [0u8; RING_BUFFER_HEADER_SIZE_BYTES + 15];
        short_payload[..RING_BUFFER_HEADER_SIZE_BYTES].copy_from_slice(header.as_bytes());
        assert_eq!(
            RingBufferHeader::parse_from_prefix(&short_payload),
            Err(ReadError::PayloadLengthMismatch { expected: 16, actual: 15 })
        );
    }

    #[fuchsia::test]
    fn parse_from_prefix_rejects_capacity_exceeding_max() {
        let oversized = RingBufferHeader::new(u32::MAX);
        let mut bytes = [0u8; RING_BUFFER_HEADER_SIZE_BYTES + 16];
        bytes[..RING_BUFFER_HEADER_SIZE_BYTES].copy_from_slice(oversized.as_bytes());
        assert_eq!(
            RingBufferHeader::parse_from_prefix(&bytes),
            Err(ReadError::CapacityExceedsMax { capacity: u32::MAX, max: MAX_CAPACITY })
        );
    }

    #[fuchsia::test]
    fn validate_empty_buffer() {
        assert_eq!(RingBufferHeader::new(16).validate(16), Ok(0));
        assert_eq!(RingBufferHeader::new(1).validate(1), Ok(0));
    }

    #[fuchsia::test]
    fn validate_ignores_nonzero_reserved() {
        let with_reserved = RingBufferHeader(RawHeader {
            reserved: U32::new(0xCAFE_CAFE),
            ..RingBufferHeader::new(16).0
        });
        assert_eq!(with_reserved.validate(16), Ok(0));
    }

    #[fuchsia::test]
    fn validate_contiguous_used_region() {
        let contiguous = RingBufferHeader(RawHeader {
            read_head: U32::new(2),
            write_head: U32::new(10),
            live_records: U32::new(3),
            dropped_records: U32::new(5),
            write_head_wraparounds: U32::new(1),
            ..RingBufferHeader::new(16).0
        });
        assert_eq!(contiguous.validate(16), Ok(8));
    }

    #[fuchsia::test]
    fn validate_wrapped_used_region() {
        // Wrapped used region (write_head < read_head): (16 - 12) + 5 = 9 bytes used.
        let wrapped = RingBufferHeader(RawHeader {
            read_head: U32::new(12),
            write_head: U32::new(5),
            live_records: U32::new(9),
            dropped_records: U32::new(4),
            write_head_wraparounds: U32::new(2),
            ..RingBufferHeader::new(16).0
        });
        assert_eq!(wrapped.validate(16), Ok(9));
    }

    #[fuchsia::test]
    fn validate_full_buffer() {
        // 100% full buffer (read_head == write_head && live_records > 0), including filled with
        // 1-byte zero-length records (live_records == used_bytes == capacity).
        let full_empty_records = RingBufferHeader(RawHeader {
            live_records: U32::new(16),
            write_head_wraparounds: U32::new(1),
            ..RingBufferHeader::new(16).0
        });
        assert_eq!(full_empty_records.validate(16), Ok(16));

        let full_at_offset = RingBufferHeader(RawHeader {
            read_head: U32::new(7),
            write_head: U32::new(7),
            live_records: U32::new(1),
            dropped_records: U32::new(10),
            write_head_wraparounds: U32::new(3),
            ..RingBufferHeader::new(16).0
        });
        assert_eq!(full_at_offset.validate(16), Ok(16));

        let full_single_byte = RingBufferHeader(RawHeader {
            live_records: U32::new(1),
            write_head_wraparounds: U32::new(1),
            ..RingBufferHeader::new(1).0
        });
        assert_eq!(full_single_byte.validate(1), Ok(1));
    }

    #[fuchsia::test]
    fn validate_rejects_invalid_magic() {
        assert_eq!(
            RingBufferHeader(RawHeader { magic: *b"RB02", ..RingBufferHeader::new(16).0 })
                .validate(16),
            Err(ReadError::InvalidMagic { actual: *b"RB02" })
        );
        assert_eq!(
            RingBufferHeader(RawHeader { magic: [0; 4], ..RingBufferHeader::new(16).0 })
                .validate(16),
            Err(ReadError::InvalidMagic { actual: [0; 4] })
        );
    }

    #[fuchsia::test]
    fn validate_rejects_zero_capacity() {
        assert_eq!(RingBufferHeader::new(0).validate(0), Err(ReadError::ZeroCapacity));
    }

    #[fuchsia::test]
    fn validate_checks_zero_capacity_before_payload_length() {
        assert_eq!(RingBufferHeader::new(0).validate(16), Err(ReadError::ZeroCapacity));
    }

    #[fuchsia::test]
    fn validate_rejects_capacity_exceeding_max() {
        let one_over = (MAX_CAPACITY as u32) + 1;
        assert_eq!(
            RingBufferHeader::new(one_over).validate(one_over as usize),
            Err(ReadError::CapacityExceedsMax { capacity: one_over, max: MAX_CAPACITY })
        );
        assert_eq!(
            RingBufferHeader::new(u32::MAX).validate(u32::MAX as usize),
            Err(ReadError::CapacityExceedsMax { capacity: u32::MAX, max: MAX_CAPACITY })
        );
        // `CapacityExceedsMax` is checked before `PayloadLengthMismatch`.
        assert_eq!(
            RingBufferHeader::new(u32::MAX).validate(16),
            Err(ReadError::CapacityExceedsMax { capacity: u32::MAX, max: MAX_CAPACITY })
        );
    }

    #[fuchsia::test]
    fn validate_accepts_max_capacity() {
        let max_cap = MAX_CAPACITY as u32;
        assert_eq!(RingBufferHeader::new(max_cap).validate(MAX_CAPACITY), Ok(0));

        let wrapped_at_max = RingBufferHeader(RawHeader {
            read_head: U32::new(max_cap - 1),
            write_head: U32::new(max_cap - 2),
            live_records: U32::new(1),
            write_head_wraparounds: U32::new(1),
            ..RingBufferHeader::new(max_cap).0
        });
        assert_eq!(wrapped_at_max.validate(MAX_CAPACITY), Ok(max_cap - 1));

        let full_at_max = RingBufferHeader(RawHeader {
            read_head: U32::new(100),
            write_head: U32::new(100),
            live_records: U32::new(max_cap),
            write_head_wraparounds: U32::new(1),
            ..RingBufferHeader::new(max_cap).0
        });
        assert_eq!(full_at_max.validate(MAX_CAPACITY), Ok(max_cap));
    }

    #[fuchsia::test]
    fn validate_rejects_payload_length_mismatch() {
        assert_eq!(
            RingBufferHeader::new(16).validate(15),
            Err(ReadError::PayloadLengthMismatch { expected: 16, actual: 15 })
        );
        assert_eq!(
            RingBufferHeader::new(16).validate(17),
            Err(ReadError::PayloadLengthMismatch { expected: 16, actual: 17 })
        );
    }

    #[fuchsia::test]
    fn validate_rejects_read_head_out_of_bounds() {
        assert_eq!(
            RingBufferHeader(RawHeader {
                read_head: U32::new(16),
                live_records: U32::new(1),
                ..RingBufferHeader::new(16).0
            })
            .validate(16),
            Err(ReadError::ReadHeadOutOfBounds { read_head: 16, capacity: 16 })
        );
    }

    #[fuchsia::test]
    fn validate_rejects_write_head_out_of_bounds() {
        assert_eq!(
            RingBufferHeader(RawHeader {
                write_head: U32::new(16),
                live_records: U32::new(1),
                ..RingBufferHeader::new(16).0
            })
            .validate(16),
            Err(ReadError::WriteHeadOutOfBounds { write_head: 16, capacity: 16 })
        );
    }

    #[fuchsia::test]
    fn validate_rejects_nonzero_heads_when_empty() {
        assert_eq!(
            RingBufferHeader(RawHeader {
                read_head: U32::new(4),
                write_head: U32::new(4),
                dropped_records: U32::new(1),
                ..RingBufferHeader::new(16).0
            })
            .validate(16),
            Err(ReadError::NonZeroEmptyHeads { read_head: 4, write_head: 4 })
        );
        assert_eq!(
            RingBufferHeader(RawHeader { write_head: U32::new(4), ..RingBufferHeader::new(16).0 })
                .validate(16),
            Err(ReadError::NonZeroEmptyHeads { read_head: 0, write_head: 4 })
        );
        assert_eq!(
            RingBufferHeader(RawHeader { read_head: U32::new(4), ..RingBufferHeader::new(16).0 })
                .validate(16),
            Err(ReadError::NonZeroEmptyHeads { read_head: 4, write_head: 0 })
        );
    }

    #[fuchsia::test]
    fn validate_checks_read_head_before_nonzero_empty_heads() {
        assert_eq!(
            RingBufferHeader(RawHeader { read_head: U32::new(16), ..RingBufferHeader::new(16).0 })
                .validate(16),
            Err(ReadError::ReadHeadOutOfBounds { read_head: 16, capacity: 16 })
        );
    }

    #[fuchsia::test]
    fn validate_checks_write_head_before_nonzero_empty_heads() {
        assert_eq!(
            RingBufferHeader(RawHeader { write_head: U32::new(16), ..RingBufferHeader::new(16).0 })
                .validate(16),
            Err(ReadError::WriteHeadOutOfBounds { write_head: 16, capacity: 16 })
        );
    }

    #[fuchsia::test]
    fn validate_rejects_live_records_exceeding_used_bytes() {
        // Rejected even when `live_records <= capacity`.
        assert_eq!(
            RingBufferHeader(RawHeader {
                write_head: U32::new(4),
                live_records: U32::new(5),
                ..RingBufferHeader::new(16).0
            })
            .validate(16),
            Err(ReadError::LiveRecordsExceedsUsedBytes { live_records: 5, used_bytes: 4 })
        );
        assert_eq!(
            RingBufferHeader(RawHeader {
                live_records: U32::new(17),
                write_head_wraparounds: U32::new(1),
                ..RingBufferHeader::new(16).0
            })
            .validate(16),
            Err(ReadError::LiveRecordsExceedsUsedBytes { live_records: 17, used_bytes: 16 })
        );
    }

    #[fuchsia::test]
    fn used_bytes_allows_transient_empty_equal_heads() {
        // Transient empty state with equal non-zero heads is allowed by `used_bytes()` for writer
        // eviction, while rejected by `validate()`.
        let transient_empty = RingBufferHeader(RawHeader {
            read_head: U32::new(7),
            write_head: U32::new(7),
            dropped_records: U32::new(3),
            ..RingBufferHeader::new(16).0
        });
        assert_eq!(transient_empty.used_bytes(), Ok(0));
        assert_eq!(
            transient_empty.validate(16),
            Err(ReadError::NonZeroEmptyHeads { read_head: 7, write_head: 7 })
        );
    }

    #[fuchsia::test]
    fn used_bytes_wraps_to_zero_write_head() {
        let wrapped = RingBufferHeader(RawHeader {
            read_head: U32::new(15),
            write_head: U32::new(0),
            live_records: U32::new(1),
            write_head_wraparounds: U32::new(1),
            ..RingBufferHeader::new(16).0
        });
        assert_eq!(wrapped.used_bytes(), Ok(1));
        assert_eq!(wrapped.validate(16), Ok(1));
    }

    #[fuchsia::test]
    fn used_bytes_rejects_mismatched_empty_heads() {
        let mismatched_empty = RingBufferHeader(RawHeader {
            read_head: U32::new(3),
            write_head: U32::new(7),
            ..RingBufferHeader::new(16).0
        });
        assert_eq!(
            mismatched_empty.used_bytes(),
            Err(ReadError::NonZeroEmptyHeads { read_head: 3, write_head: 7 })
        );
    }

    #[fuchsia::test]
    fn used_bytes_rejects_zero_capacity_and_out_of_bounds_heads() {
        assert_eq!(RingBufferHeader::new(0).used_bytes(), Err(ReadError::ZeroCapacity));
        assert_eq!(
            RingBufferHeader(RawHeader {
                read_head: U32::new(16),
                live_records: U32::new(1),
                ..RingBufferHeader::new(16).0
            })
            .used_bytes(),
            Err(ReadError::ReadHeadOutOfBounds { read_head: 16, capacity: 16 })
        );
        assert_eq!(
            RingBufferHeader(RawHeader {
                write_head: U32::new(16),
                live_records: U32::new(1),
                ..RingBufferHeader::new(16).0
            })
            .used_bytes(),
            Err(ReadError::WriteHeadOutOfBounds { write_head: 16, capacity: 16 })
        );
    }

    #[fuchsia::test]
    fn used_bytes_near_u32_max_no_overflow() {
        // Capacities above u32::MAX / 2 must not overflow `write_head + capacity`.
        let wrapped_near_max = RingBufferHeader(RawHeader {
            read_head: U32::new(u32::MAX - 1),
            write_head: U32::new(u32::MAX - 2),
            live_records: U32::new(1),
            write_head_wraparounds: U32::new(1),
            ..RingBufferHeader::new(u32::MAX).0
        });
        assert_eq!(wrapped_near_max.used_bytes(), Ok(u32::MAX - 1));

        let full_max = RingBufferHeader(RawHeader {
            read_head: U32::new(100),
            write_head: U32::new(100),
            live_records: U32::new(u32::MAX),
            write_head_wraparounds: U32::new(1),
            ..RingBufferHeader::new(u32::MAX).0
        });
        assert_eq!(full_max.used_bytes(), Ok(u32::MAX));
    }

    #[fuchsia::test]
    fn record_eviction_advances_read_head_and_increments_dropped_records() {
        let mut header = RingBufferHeader(RawHeader {
            read_head: U32::new(2),
            write_head: U32::new(10),
            live_records: U32::new(3),
            ..RingBufferHeader::new(16).0
        });
        assert_eq!(header.record_eviction(3), Ok((5, 11)));
        assert_eq!(header.read_head(), 5);
        assert_eq!(header.write_head(), 10);
        assert_eq!(header.live_records(), 2);
        assert_eq!(header.dropped_records(), 1);
    }

    #[fuchsia::test]
    fn record_eviction_wraps_read_head_across_capacity() {
        let mut header = RingBufferHeader(RawHeader {
            read_head: U32::new(14),
            write_head: U32::new(4),
            live_records: U32::new(2),
            ..RingBufferHeader::new(16).0
        });
        assert_eq!(header.record_eviction(4), Ok((2, 14)));
        assert_eq!(header.read_head(), 2);
        assert_eq!(header.live_records(), 1);
        assert_eq!(header.dropped_records(), 1);
    }

    #[fuchsia::test]
    fn record_eviction_draining_last_record_preserves_nonzero_heads() {
        let mut header = RingBufferHeader(RawHeader {
            read_head: U32::new(3),
            write_head: U32::new(7),
            live_records: U32::new(1),
            ..RingBufferHeader::new(16).0
        });
        assert_eq!(header.record_eviction(4), Ok((0, 16)));
        assert_eq!(header.read_head(), 7);
        assert_eq!(header.write_head(), 7);
        assert_eq!(header.live_records(), 0);
        assert_eq!(header.dropped_records(), 1);
    }

    #[fuchsia::test]
    fn record_eviction_from_full_buffer_at_nonzero_equal_heads() {
        let mut header = RingBufferHeader(RawHeader {
            read_head: U32::new(6),
            write_head: U32::new(6),
            live_records: U32::new(2),
            ..RingBufferHeader::new(10).0
        });
        assert_eq!(header.record_eviction(5), Ok((5, 5)));
        assert_eq!(header.read_head(), 1);
        assert_eq!(header.write_head(), 6);
        assert_eq!(header.live_records(), 1);
        assert_eq!(header.dropped_records(), 1);
    }

    #[fuchsia::test]
    fn record_eviction_single_full_record_at_nonzero_equal_heads() {
        let mut header = RingBufferHeader(RawHeader {
            read_head: U32::new(6),
            write_head: U32::new(6),
            live_records: U32::new(1),
            ..RingBufferHeader::new(10).0
        });
        assert_eq!(header.record_eviction(10), Ok((0, 10)));
        assert_eq!(header.read_head(), 6);
        assert_eq!(header.write_head(), 6);
        assert_eq!(header.live_records(), 0);
        assert_eq!(header.dropped_records(), 1);
    }

    #[fuchsia::test]
    fn record_eviction_rejects_transient_empty_nonzero_equal_heads() {
        let mut header = RingBufferHeader(RawHeader {
            read_head: U32::new(6),
            write_head: U32::new(6),
            live_records: U32::new(0),
            ..RingBufferHeader::new(10).0
        });
        let original = header;
        assert_eq!(header.record_eviction(1), Err(InternalWriteError::NoLiveRecords));
        assert_eq!(header, original);
    }

    #[fuchsia::test]
    fn record_eviction_saturates_dropped_records_at_u32_max() {
        let mut header = RingBufferHeader(RawHeader {
            read_head: U32::new(0),
            write_head: U32::new(4),
            live_records: U32::new(1),
            dropped_records: U32::new(u32::MAX),
            ..RingBufferHeader::new(8).0
        });
        assert_eq!(header.record_eviction(4), Ok((0, 8)));
        assert_eq!(header.dropped_records(), u32::MAX);
    }

    #[fuchsia::test]
    fn record_eviction_rejects_empty_header() {
        let mut header = RingBufferHeader::new(8);
        let original = header;
        assert_eq!(header.record_eviction(1), Err(InternalWriteError::NoLiveRecords));
        assert_eq!(header, original);
    }

    #[fuchsia::test]
    fn record_eviction_rejects_zero_evicted_bytes() {
        let mut header = RingBufferHeader(RawHeader {
            read_head: U32::new(0),
            write_head: U32::new(4),
            live_records: U32::new(2),
            ..RingBufferHeader::new(8).0
        });
        let original = header;
        assert_eq!(header.record_eviction(0), Err(InternalWriteError::AttemptedToEvictZeroBytes));
        assert_eq!(header, original);
    }

    #[fuchsia::test]
    fn record_eviction_rejects_evicted_bytes_exceeding_used_bytes() {
        let mut header = RingBufferHeader(RawHeader {
            read_head: U32::new(0),
            write_head: U32::new(4),
            live_records: U32::new(1),
            ..RingBufferHeader::new(8).0
        });
        let original = header;
        assert_eq!(
            header.record_eviction(5),
            Err(InternalWriteError::EvictionExceedsUsedBytes { evicted_bytes: 5, used_bytes: 4 })
        );
        assert_eq!(header, original);
    }

    #[fuchsia::test]
    fn record_eviction_rejects_draining_last_record_with_remaining_used_bytes() {
        let mut header = RingBufferHeader(RawHeader {
            read_head: U32::new(0),
            write_head: U32::new(4),
            live_records: U32::new(1),
            ..RingBufferHeader::new(8).0
        });
        let original = header;
        assert_eq!(
            header.record_eviction(3),
            Err(InternalWriteError::DroppingLastRecordLeftUsedBytes { remaining_used_bytes: 1 })
        );
        assert_eq!(header, original);
    }

    #[fuchsia::test]
    fn record_eviction_rejects_remaining_live_records_exceeding_used_bytes() {
        let mut header = RingBufferHeader(RawHeader {
            read_head: U32::new(0),
            write_head: U32::new(4),
            live_records: U32::new(3),
            ..RingBufferHeader::new(8).0
        });
        let original = header;
        assert_eq!(header.record_eviction(3), Err(InternalWriteError::CorruptedHeader));
        assert_eq!(header, original);
    }

    #[fuchsia::test]
    fn record_eviction_rejects_invalid_header() {
        let mut header = RingBufferHeader::new(0);
        let original = header;
        assert_eq!(header.record_eviction(1), Err(InternalWriteError::CorruptedHeader));
        assert_eq!(header, original);
    }

    #[fuchsia::test]
    fn record_append_advances_write_head_without_wraparound() {
        let mut header = RingBufferHeader::new(16);
        assert_eq!(header.record_append(5), Ok(()));
        assert_eq!(header.read_head(), 0);
        assert_eq!(header.write_head(), 5);
        assert_eq!(header.live_records(), 1);
        assert_eq!(header.write_head_wraparounds(), 0);
    }

    #[fuchsia::test]
    fn record_append_wraps_write_head_and_increments_wraparounds() {
        let mut header = RingBufferHeader(RawHeader {
            read_head: U32::new(10),
            write_head: U32::new(14),
            live_records: U32::new(1),
            ..RingBufferHeader::new(16).0
        });
        assert_eq!(header.record_append(5), Ok(()));
        assert_eq!(header.write_head(), 3);
        assert_eq!(header.live_records(), 2);
        assert_eq!(header.write_head_wraparounds(), 1);
    }

    #[fuchsia::test]
    fn record_append_exact_end_increments_wraparounds() {
        let mut header = RingBufferHeader(RawHeader {
            read_head: U32::new(0),
            write_head: U32::new(4),
            live_records: U32::new(1),
            ..RingBufferHeader::new(8).0
        });
        assert_eq!(header.record_append(4), Ok(()));
        assert_eq!(header.write_head(), 0);
        assert_eq!(header.live_records(), 2);
        assert_eq!(header.write_head_wraparounds(), 1);
    }

    #[fuchsia::test]
    fn record_append_after_transient_empty_nonzero_heads() {
        let mut header = RingBufferHeader(RawHeader {
            read_head: U32::new(6),
            write_head: U32::new(6),
            live_records: U32::new(0),
            ..RingBufferHeader::new(10).0
        });
        assert_eq!(header.record_append(10), Ok(()));
        assert_eq!(header.read_head(), 6);
        assert_eq!(header.write_head(), 6);
        assert_eq!(header.live_records(), 1);
        assert_eq!(header.write_head_wraparounds(), 1);
    }

    #[fuchsia::test]
    fn record_append_non_wrapping_after_transient_empty_nonzero_heads() {
        let mut header = RingBufferHeader(RawHeader {
            read_head: U32::new(6),
            write_head: U32::new(6),
            live_records: U32::new(0),
            ..RingBufferHeader::new(10).0
        });
        assert_eq!(header.record_append(3), Ok(()));
        assert_eq!(header.read_head(), 6);
        assert_eq!(header.write_head(), 9);
        assert_eq!(header.live_records(), 1);
        assert_eq!(header.write_head_wraparounds(), 0);
    }

    #[fuchsia::test]
    fn record_append_rejects_full_buffer_at_nonzero_equal_heads() {
        let mut header = RingBufferHeader(RawHeader {
            read_head: U32::new(6),
            write_head: U32::new(6),
            live_records: U32::new(2),
            ..RingBufferHeader::new(10).0
        });
        let original = header;
        assert_eq!(
            header.record_append(1),
            Err(InternalWriteError::InsufficientSpace { needed: 1, available: 0 })
        );
        assert_eq!(header, original);
    }

    #[fuchsia::test]
    fn record_append_wraps_write_head_wraparounds_at_u32_max() {
        let mut header = RingBufferHeader(RawHeader {
            write_head_wraparounds: U32::new(u32::MAX),
            ..RingBufferHeader::new(4).0
        });
        assert_eq!(header.record_append(4), Ok(()));
        assert_eq!(header.write_head(), 0);
        assert_eq!(header.write_head_wraparounds(), 0);
        assert_eq!(header.live_records(), 1);
    }

    #[fuchsia::test]
    fn record_append_rejects_zero_written_bytes() {
        let mut header = RingBufferHeader::new(8);
        let original = header;
        assert_eq!(header.record_append(0), Err(InternalWriteError::AttemptedToAppendZeroBytes));
        assert_eq!(header, original);
    }

    #[fuchsia::test]
    fn record_append_rejects_written_bytes_exceeding_capacity() {
        let mut header = RingBufferHeader(RawHeader {
            read_head: U32::new(0),
            write_head: U32::new(5),
            live_records: U32::new(1),
            ..RingBufferHeader::new(8).0
        });
        let original = header;
        assert_eq!(
            header.record_append(9),
            Err(InternalWriteError::LengthExceedsCapacity { length: 9, capacity: 8 })
        );
        assert_eq!(header, original);
    }

    #[fuchsia::test]
    fn record_append_rejects_written_bytes_exceeding_free_bytes() {
        let mut header = RingBufferHeader(RawHeader {
            read_head: U32::new(0),
            write_head: U32::new(5),
            live_records: U32::new(1),
            ..RingBufferHeader::new(8).0
        });
        let original = header;
        assert_eq!(
            header.record_append(4),
            Err(InternalWriteError::InsufficientSpace { needed: 4, available: 3 })
        );
        assert_eq!(header, original);
    }

    #[fuchsia::test]
    fn record_append_rejects_invalid_header() {
        let mut header = RingBufferHeader::new(0);
        let original = header;
        assert_eq!(header.record_append(1), Err(InternalWriteError::CorruptedHeader));
        assert_eq!(header, original);
    }

    #[fuchsia::test]
    fn record_append_rejects_live_records_exceeding_used_bytes() {
        let mut header = RingBufferHeader(RawHeader {
            read_head: U32::new(0),
            write_head: U32::new(2),
            live_records: U32::new(5),
            ..RingBufferHeader::new(8).0
        });
        let original = header;
        assert_eq!(header.record_append(1), Err(InternalWriteError::CorruptedHeader));
        assert_eq!(header, original);
    }

    #[fuchsia::test]
    fn record_eviction_rejects_live_records_exceeding_used_bytes() {
        let mut header = RingBufferHeader(RawHeader {
            read_head: U32::new(0),
            write_head: U32::new(2),
            live_records: U32::new(5),
            ..RingBufferHeader::new(8).0
        });
        let original = header;
        assert_eq!(header.record_eviction(0), Err(InternalWriteError::CorruptedHeader));
        assert_eq!(header, original);
    }

    #[fuchsia::test]
    fn record_append_rejects_invalid_magic() {
        let mut header =
            RingBufferHeader(RawHeader { magic: *b"NOPE", ..RingBufferHeader::new(8).0 });
        let original = header;
        assert_eq!(header.record_append(1), Err(InternalWriteError::CorruptedHeader));
        assert_eq!(header, original);
    }

    #[fuchsia::test]
    fn record_append_rejects_capacity_exceeding_max() {
        let mut header = RingBufferHeader::new((MAX_CAPACITY + 1) as u32);
        let original = header;
        assert_eq!(header.record_append(1), Err(InternalWriteError::CorruptedHeader));
        assert_eq!(header, original);
    }
}
