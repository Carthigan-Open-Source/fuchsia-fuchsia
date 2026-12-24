// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use inspect_ringbuffer_format::__internal::{
    CircularSlice, advance_offset, decode_varint, header_parse_from_prefix,
};
use inspect_ringbuffer_format::{ReadError, RingBufferHeader};
use std::borrow::Cow;
use std::iter::FusedIterator;

/// Zero-copy, fallible reader for a validated `"RB01"` Inspect ring buffer.
///
/// The input slice passed to [`Self::new`] starts at offset `0` of the `"RB01"` header (that is,
/// the `Property::Bytes` value exported from a `BlobProperty` after the 32-byte `"BLOB"` header is
/// stripped). Header validation runs in `O(1)` time inside [`Self::new`]; individual records are
/// decoded lazily as the caller iterates over [`Iter`].
///
/// This type and its iterator are written defensively under the assumption that the ring buffer
/// being read may be corrupted or maliciously constructed. All header invariants, varint length
/// prefixes, and record frame bounds are checked before reading or allocating, and
/// [`Iterator::size_hint`] keeps its lower bound at `0` so untrusted `live_records` counts cannot
/// trigger allocation amplification.
///
/// # Warning
///
/// `RingBufferReader` is not intended for in-target reading; the ring buffer format is optimized
/// for in-target write performance rather than reading. If you must read a ring buffer in-target,
/// read from a frozen or deep copy of the backing blob VMO rather than a live mapping. Reading
/// concurrently with writes may result in torn reads and undefined behavior.
///
/// # Reading from a `BlobProperty`
///
/// How you obtain the slice for [`Self::new`] depends on how you read the underlying
/// `BlobProperty`:
///
/// - **Exported Inspect hierarchies (Archivist or `fuchsia_inspect::reader::read`)**: The 32-byte
///   `"BLOB"` header and any trailing VMO page-alignment padding are already stripped, and the ring
///   buffer is exposed as `Property::Bytes`. Pass that slice directly to [`Self::new`].
/// - **Direct blob VMO copies (`Inspector::frozen_blob_vmo_copy`, `Inspector::copy_blob_vmo`)**:
///   These return a page-rounded VMO that still begins with the 32-byte `"BLOB"` header. Strip both
///   the header and trailing padding via `Snapshot::try_from_blob_vmo(&vmo)?.blob_payload()?`
///   before calling [`Self::new`].
/// - **Direct byte copies (`Inspector::copy_blob_vmo_data`)**: These return the 32-byte `"BLOB"`
///   header followed by the exact logical payload (without page-alignment padding). Strip the
///   leading 32 bytes before calling [`Self::new`].
///
/// Passing raw blob bytes without stripping the `"BLOB"` header or trailing VMO padding causes
/// [`Self::new`] to fail with [`ReadError::InvalidMagic`] or [`ReadError::PayloadLengthMismatch`].
///
/// # Examples
///
/// ```no_run
/// use inspect_ringbuffer_reader::{ReadError, RingBufferReader};
///
/// fn read_all(bytes: &[u8]) -> Result<usize, ReadError> {
///     let reader = RingBufferReader::new(bytes)?;
///     let mut count = 0;
///     for record in &reader {
///         let _payload = record?;
///         count += 1;
///     }
///     Ok(count)
/// }
/// ```
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct RingBufferReader<'a> {
    header: RingBufferHeader,
    payload: CircularSlice<'a>,
    used_bytes: u32,
}

impl<'a> RingBufferReader<'a> {
    /// Parses and validates the 32-byte `"RB01"` header at the start of `bytes` and prepares a
    /// reader over its trailing circular payload slice.
    ///
    /// # Errors
    ///
    /// Returns a [`ReadError`] if parsing fails or validation of [`RingBufferHeader`]'s invariants
    /// rejects the header:
    ///
    /// - [`ReadError::BufferTooSmall`] if `bytes` is shorter than [`crate::RING_BUFFER_HEADER_SIZE_BYTES`].
    /// - [`ReadError::CapacityExceedsMax`] if `capacity` exceeds [`crate::MAX_CAPACITY`].
    /// - [`ReadError::InvalidMagic`] if the 4-byte magic does not match [`crate::HEADER_MAGIC`].
    /// - [`ReadError::LiveRecordsExceedsUsedBytes`] if `live_records` exceeds `used_bytes`.
    /// - [`ReadError::NonZeroEmptyHeads`] if `live_records == 0` while `read_head` or `write_head`
    ///   is non-zero.
    /// - [`ReadError::PayloadLengthMismatch`] if the trailing payload length does not equal
    ///   `capacity`.
    /// - [`ReadError::ReadHeadOutOfBounds`] if `read_head >= capacity`.
    /// - [`ReadError::WriteHeadOutOfBounds`] if `write_head >= capacity`.
    /// - [`ReadError::ZeroCapacity`] if `capacity == 0`.
    pub fn new(bytes: &'a [u8]) -> Result<Self, ReadError> {
        let (header, payload_bytes, used_bytes) = header_parse_from_prefix(bytes)?;
        let payload = CircularSlice::new(payload_bytes).ok_or(ReadError::ZeroCapacity)?;
        Ok(Self { header, payload, used_bytes })
    }

    /// Returns the validated, read-only `"RB01"` header.
    #[inline]
    pub const fn header(&self) -> &RingBufferHeader {
        &self.header
    }

    /// Returns the number of occupied payload bytes currently bounded by `read_head` and
    /// `write_head`.
    #[inline]
    pub const fn used_bytes(&self) -> u32 {
        self.used_bytes
    }

    /// Returns a lazy, fused iterator over the live records from oldest to newest.
    ///
    /// Contiguous records (including zero-length records) are returned as [`Cow::Borrowed`]
    /// without allocating. Only a record whose payload wraps across the end of the ring buffer
    /// allocates [`Cow::Owned`], at most once per pass over the ring buffer.
    #[inline]
    pub const fn iter(&self) -> Iter<'a> {
        Iter {
            payload: self.payload,
            cursor: self.header.read_head(),
            used_bytes: self.used_bytes,
            bytes_read: 0,
            live_records: self.header.live_records(),
            records_read: 0,
            failed: false,
        }
    }
}

impl<'a> IntoIterator for &RingBufferReader<'a> {
    type Item = Result<Cow<'a, [u8]>, ReadError>;
    type IntoIter = Iter<'a>;

    #[inline]
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl<'a> IntoIterator for RingBufferReader<'a> {
    type Item = Result<Cow<'a, [u8]>, ReadError>;
    type IntoIter = Iter<'a>;

    #[inline]
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

/// Fused iterator yielding records from oldest to newest in a [`RingBufferReader`].
///
/// Each item is `Ok(Cow::Borrowed(_))` when the record's payload is contiguous in the ring buffer
/// (including zero-length records) and `Ok(Cow::Owned(_))` only when the payload wraps across the
/// end of the circular buffer.
///
/// On any decode or framing error, the iterator yields `Some(Err(error))` once and then yields
/// `None` on every subsequent call. When decoding the final expected record (`live_records`), any
/// mismatch between total consumed bytes and the header's `used_bytes` is reported as
/// [`ReadError::UsedBytesMismatch`] instead of returning the final record.
///
/// # Errors
///
/// Yielded `Err` items may contain any of the following [`ReadError`] variants:
///
/// - [`ReadError::ArithmeticOverflow`] if checked offset or length arithmetic overflows; this
///   should not happen given the reader's defensive bounds checks, and encountering it indicates
///   a bug in this crate that should be reported.
/// - [`ReadError::NonCanonicalVarint`] if a record's varint length prefix is non-canonical
///   (overlong).
/// - [`ReadError::RecordTruncated`] if a record's declared payload length exceeds the remaining
///   used bytes.
/// - [`ReadError::TruncatedVarint`] if remaining used bytes end before a varint length prefix
///   terminates.
/// - [`ReadError::UsedBytesMismatch`] if decoding all `live_records` frames does not consume the
///   exact `used_bytes` implied by the header.
/// - [`ReadError::VarintTooLong`] if a record's varint length prefix exceeds
///   [`crate::MAX_VARINT_BYTES`].
#[derive(Clone, Debug)]
pub struct Iter<'a> {
    payload: CircularSlice<'a>,
    cursor: u32,
    used_bytes: u32,
    bytes_read: u32,
    live_records: u32,
    records_read: u32,
    failed: bool,
}

impl<'a> Iter<'a> {
    fn next_record(&mut self) -> Result<Cow<'a, [u8]>, ReadError> {
        let remaining_bytes =
            self.used_bytes.checked_sub(self.bytes_read).ok_or(ReadError::ArithmeticOverflow)?;
        let (record_length, varint_length) =
            decode_varint(self.payload, self.cursor, remaining_bytes)?;
        let frame_length =
            varint_length.checked_add(record_length).ok_or(ReadError::ArithmeticOverflow)?;
        // `RingBufferReader::new` enforces `used_bytes <= capacity`, so
        // `remaining_bytes <= capacity - self.bytes_read`. Checking `frame_length > remaining_bytes`
        // first therefore overtakes the case where cumulative bytes read would exceed `capacity`
        // and wrap past the initial `read_head` (covered by
        // `iter_rejects_malicious_payload_wrapping_past_initial_read_head`), while guaranteeing
        // `self.bytes_read + frame_length` cannot overflow `u32`.
        if frame_length > remaining_bytes {
            let remaining_payload_bytes =
                remaining_bytes.checked_sub(varint_length).ok_or(ReadError::ArithmeticOverflow)?;
            return Err(ReadError::RecordTruncated {
                record_length,
                remaining_bytes: remaining_payload_bytes,
            });
        }

        let capacity = self.payload.capacity();
        let next_bytes_read =
            self.bytes_read.checked_add(frame_length).ok_or(ReadError::ArithmeticOverflow)?;

        let next_records_read =
            self.records_read.checked_add(1).ok_or(ReadError::ArithmeticOverflow)?;
        // Check trailing-byte corruption before calling `read_cow` so a malformed final wrapped
        // record is rejected without allocating a copy of its payload.
        if next_records_read == self.live_records && next_bytes_read != self.used_bytes {
            return Err(ReadError::UsedBytesMismatch {
                expected: self.used_bytes,
                actual: next_bytes_read,
            });
        }

        let (payload_offset, _) = advance_offset(self.cursor, varint_length, capacity)
            .ok_or(ReadError::ArithmeticOverflow)?;
        let record = self.payload.read_cow(payload_offset, record_length)?;
        let (next_cursor, _) = advance_offset(self.cursor, frame_length, capacity)
            .ok_or(ReadError::ArithmeticOverflow)?;

        self.cursor = next_cursor;
        self.bytes_read = next_bytes_read;
        self.records_read = next_records_read;
        Ok(record)
    }
}

impl<'a> Iterator for Iter<'a> {
    type Item = Result<Cow<'a, [u8]>, ReadError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.failed || self.records_read == self.live_records {
            return None;
        }
        match self.next_record() {
            Ok(record) => Some(Ok(record)),
            Err(error) => {
                self.failed = true;
                Some(Err(error))
            }
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        if self.failed {
            return (0, Some(0));
        }
        let remaining_records = self.live_records.saturating_sub(self.records_read) as usize;
        // Keep the lower bound at 0 so callers running `.collect::<Result<Vec<_>, _>>()` on an
        // untrusted buffer cannot be forced to preallocate `live_records` slots before decoding
        // validates each record.
        (0, Some(remaining_records))
    }
}

impl FusedIterator for Iter<'_> {}

#[cfg(test)]
mod tests {
    use super::*;
    use assert_matches::assert_matches;
    use inspect_ringbuffer_format::__internal::{CircularSliceMut, encode_varint};
    use inspect_ringbuffer_format::{
        HEADER_MAGIC, MAX_CAPACITY, MAX_RECORD_SIZE, RING_BUFFER_HEADER_SIZE_BYTES,
    };

    struct RawTestHeader {
        magic: [u8; 4],
        capacity: u32,
        read_head: u32,
        write_head: u32,
        live_records: u32,
        dropped_records: u32,
        write_head_wraparounds: u32,
        reserved: u32,
    }

    impl RawTestHeader {
        fn empty(capacity: u32) -> Self {
            Self {
                magic: HEADER_MAGIC,
                capacity,
                read_head: 0,
                write_head: 0,
                live_records: 0,
                dropped_records: 0,
                write_head_wraparounds: 0,
                reserved: 0,
            }
        }

        fn to_bytes(&self) -> [u8; RING_BUFFER_HEADER_SIZE_BYTES] {
            let mut bytes = [0u8; RING_BUFFER_HEADER_SIZE_BYTES];
            bytes[0..4].copy_from_slice(&self.magic);
            bytes[4..8].copy_from_slice(&self.capacity.to_le_bytes());
            bytes[8..12].copy_from_slice(&self.read_head.to_le_bytes());
            bytes[12..16].copy_from_slice(&self.write_head.to_le_bytes());
            bytes[16..20].copy_from_slice(&self.live_records.to_le_bytes());
            bytes[20..24].copy_from_slice(&self.dropped_records.to_le_bytes());
            bytes[24..28].copy_from_slice(&self.write_head_wraparounds.to_le_bytes());
            bytes[28..32].copy_from_slice(&self.reserved.to_le_bytes());
            bytes
        }
    }

    fn build_buffer(header: RawTestHeader, payload: &[u8]) -> Vec<u8> {
        let mut buffer = Vec::with_capacity(RING_BUFFER_HEADER_SIZE_BYTES + payload.len());
        buffer.extend_from_slice(&header.to_bytes());
        buffer.extend_from_slice(payload);
        buffer
    }

    fn write_records_buffer(
        capacity: u32,
        read_head: u32,
        records: &[&[u8]],
        gap_fill: u8,
    ) -> Vec<u8> {
        let mut payload = vec![gap_fill; capacity as usize];
        let mut cursor = read_head;
        let mut wraparounds: u32 = 0;
        {
            let mut circular = CircularSliceMut::new(&mut payload).unwrap();
            for &record in records {
                let record_length = u32::try_from(record.len()).unwrap();
                let (encoded_length, varint_length) = encode_varint(record_length).unwrap();
                let (after_prefix, prefix_wrapped) =
                    circular.write_at(cursor, &encoded_length[..varint_length]).unwrap();
                let (after_payload, payload_wrapped) =
                    circular.write_at(after_prefix, record).unwrap();
                cursor = after_payload;
                if prefix_wrapped || payload_wrapped {
                    wraparounds = wraparounds.wrapping_add(1);
                }
            }
        }
        build_buffer(
            RawTestHeader {
                read_head,
                write_head: cursor,
                live_records: u32::try_from(records.len()).unwrap(),
                write_head_wraparounds: wraparounds,
                ..RawTestHeader::empty(capacity)
            },
            &payload,
        )
    }

    #[fuchsia::test]
    fn new_rejects_empty_slice() {
        assert_eq!(
            RingBufferReader::new(&[]),
            Err(ReadError::BufferTooSmall { actual: 0, min: RING_BUFFER_HEADER_SIZE_BYTES })
        );
    }

    #[fuchsia::test]
    fn new_rejects_slice_shorter_than_header() {
        assert_eq!(
            RingBufferReader::new(&[0u8; RING_BUFFER_HEADER_SIZE_BYTES - 1]),
            Err(ReadError::BufferTooSmall {
                actual: RING_BUFFER_HEADER_SIZE_BYTES - 1,
                min: RING_BUFFER_HEADER_SIZE_BYTES
            })
        );
    }

    #[fuchsia::test]
    fn new_rejects_invalid_magic() {
        let buffer =
            build_buffer(RawTestHeader { magic: *b"RB02", ..RawTestHeader::empty(8) }, &[0; 8]);
        assert_eq!(
            RingBufferReader::new(&buffer),
            Err(ReadError::InvalidMagic { actual: *b"RB02" })
        );
    }

    #[fuchsia::test]
    fn new_rejects_payload_shorter_than_capacity() {
        let buffer = build_buffer(RawTestHeader::empty(8), &[0; 7]);
        assert_eq!(
            RingBufferReader::new(&buffer),
            Err(ReadError::PayloadLengthMismatch { expected: 8, actual: 7 })
        );
    }

    #[fuchsia::test]
    fn new_rejects_capacity_exceeding_max() {
        let buffer = build_buffer(RawTestHeader::empty(u32::MAX), &[0; 8]);
        assert_eq!(
            RingBufferReader::new(&buffer),
            Err(ReadError::CapacityExceedsMax { capacity: u32::MAX, max: MAX_CAPACITY })
        );
    }

    #[fuchsia::test]
    fn new_rejects_live_records_exceeding_used_bytes() {
        let buffer = build_buffer(
            RawTestHeader { write_head: 3, live_records: 4, ..RawTestHeader::empty(8) },
            &[0; 8],
        );
        assert_eq!(
            RingBufferReader::new(&buffer),
            Err(ReadError::LiveRecordsExceedsUsedBytes { live_records: 4, used_bytes: 3 })
        );
    }

    #[fuchsia::test]
    fn new_rejects_nonzero_heads_when_empty() {
        let buffer = build_buffer(
            RawTestHeader { read_head: 2, write_head: 2, ..RawTestHeader::empty(8) },
            &[0; 8],
        );
        assert_eq!(
            RingBufferReader::new(&buffer),
            Err(ReadError::NonZeroEmptyHeads { read_head: 2, write_head: 2 })
        );
    }

    #[fuchsia::test]
    fn new_accepts_nonzero_reserved_field() {
        let buffer = build_buffer(
            RawTestHeader { reserved: 0xCAFE_CAFE, ..RawTestHeader::empty(8) },
            &[0; 8],
        );
        let reader = RingBufferReader::new(&buffer).expect("valid buffer");
        assert_eq!(reader.header().reserved(), 0xCAFE_CAFE);
    }

    #[fuchsia::test]
    fn new_preserves_header_counters() {
        let buffer = build_buffer(
            RawTestHeader {
                dropped_records: 11,
                write_head_wraparounds: 4,
                ..RawTestHeader::empty(8)
            },
            &[0; 8],
        );
        let reader = RingBufferReader::new(&buffer).expect("valid buffer");
        assert_eq!(reader.header().magic(), HEADER_MAGIC);
        assert_eq!(reader.header().capacity(), 8);
        assert_eq!(reader.header().dropped_records(), 11);
        assert_eq!(reader.header().write_head_wraparounds(), 4);
        assert_eq!(reader.used_bytes(), 0);
    }

    #[fuchsia::test]
    fn reads_records_from_unaligned_buffer_slice() {
        let buffer = write_records_buffer(12, 0, &[b"hi", b"bye"], 0);
        let mut backing = vec![0xAAu8; 1 + buffer.len()];
        backing[1..].copy_from_slice(&buffer);

        let reader = RingBufferReader::new(&backing[1..]).expect("unaligned buffer");
        let records: Vec<Cow<'_, [u8]>> = reader.iter().collect::<Result<_, _>>().unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(&*records[0], b"hi");
        assert_eq!(&*records[1], b"bye");
    }

    #[fuchsia::test]
    fn iter_empty_buffer_yields_none() {
        let buffer = build_buffer(RawTestHeader::empty(8), &[0xFF; 8]);
        let reader = RingBufferReader::new(&buffer).unwrap();
        let mut records = reader.iter();
        assert_eq!(records.next(), None);
        assert_eq!(records.next(), None);
    }

    #[fuchsia::test]
    fn size_hint_is_zero_for_empty_buffer() {
        let buffer = build_buffer(RawTestHeader::empty(8), &[0xFF; 8]);
        let reader = RingBufferReader::new(&buffer).unwrap();
        assert_eq!(reader.iter().size_hint(), (0, Some(0)));
    }

    #[fuchsia::test]
    fn iter_contiguous_records_borrow_without_allocating() {
        let buffer = write_records_buffer(16, 2, &[b"abc", b"de", b"f"], 0);
        let reader = RingBufferReader::new(&buffer).unwrap();
        assert_eq!(reader.used_bytes(), 9);

        let mut records = reader.iter();
        assert_matches!(records.next(), Some(Ok(Cow::Borrowed(b"abc"))));
        assert_matches!(records.next(), Some(Ok(Cow::Borrowed(b"de"))));
        assert_matches!(records.next(), Some(Ok(Cow::Borrowed(b"f"))));
        assert_eq!(records.next(), None);
    }

    #[fuchsia::test]
    fn size_hint_decrements_upper_bound_with_zero_lower_bound() {
        let buffer = write_records_buffer(16, 2, &[b"abc", b"de", b"f"], 0);
        let reader = RingBufferReader::new(&buffer).unwrap();

        let mut records = reader.iter();
        assert_eq!(records.size_hint(), (0, Some(3)));
        assert!(records.next().unwrap().is_ok());
        assert_eq!(records.size_hint(), (0, Some(2)));
        assert!(records.next().unwrap().is_ok());
        assert_eq!(records.size_hint(), (0, Some(1)));
        assert!(records.next().unwrap().is_ok());
        assert_eq!(records.size_hint(), (0, Some(0)));
    }

    #[fuchsia::test]
    fn iter_wrapped_payload_allocates_owned() {
        // Capacity 12, starting at offset 6:
        // "ab" -> [2, 'a', 'b'] at 6..9 (contiguous)
        // "wxyz" -> [4, 'w', 'x', 'y', 'z'] at 9..12 + 0..2 (payload wraps -> Owned)
        // "q" -> [1, 'q'] at 2..4 (contiguous)
        let buffer = write_records_buffer(12, 6, &[b"ab", b"wxyz", b"q"], 0xFF);
        let reader = RingBufferReader::new(&buffer).unwrap();
        assert_eq!(reader.used_bytes(), 10);

        let mut records = reader.iter();
        assert_matches!(records.next(), Some(Ok(Cow::Borrowed(b"ab"))));
        let wrapped = records.next().unwrap().unwrap();
        assert_matches!(wrapped, Cow::Owned(_));
        assert_eq!(&*wrapped, b"wxyz");
        assert_matches!(records.next(), Some(Ok(Cow::Borrowed(b"q"))));
        assert_eq!(records.next(), None);
    }

    #[fuchsia::test]
    fn iter_wrapped_varint_with_contiguous_payload_borrows() {
        // 128-byte payload uses 2-byte varint [0x80, 0x01]. Place `read_head` at `capacity - 1`
        // so the varint splits across the end boundary while the payload stays contiguous at 1..129.
        let payload = vec![0x42u8; 128];
        let capacity: u32 = 140;
        let buffer = write_records_buffer(capacity, capacity - 1, &[payload.as_slice()], 0xEE);
        let reader = RingBufferReader::new(&buffer).unwrap();
        assert_eq!(reader.used_bytes(), 130);

        let mut records = reader.iter();
        let record = records.next().unwrap().unwrap();
        assert_matches!(record, Cow::Borrowed(_));
        assert_eq!(&*record, payload.as_slice());
        assert_eq!(records.next(), None);
    }

    #[fuchsia::test]
    fn iter_multi_byte_varint_with_wrapped_payload() {
        let mut payload = vec![0u8; 130];
        for (index, byte) in payload.iter_mut().enumerate() {
            *byte = (index % 251) as u8;
        }
        let buffer = write_records_buffer(150, 120, &[payload.as_slice()], 0);
        let reader = RingBufferReader::new(&buffer).unwrap();
        assert_eq!(reader.used_bytes(), 132);

        let mut records = reader.iter();
        let record = records.next().unwrap().unwrap();
        assert_matches!(record, Cow::Owned(_));
        assert_eq!(&*record, payload.as_slice());
        assert_eq!(records.next(), None);
    }

    #[fuchsia::test]
    fn iter_full_buffer_at_nonzero_offset() {
        // 3 records totaling (1+2) + (1+3) + (1+1) = 9 bytes in capacity 9 starting at offset 5.
        let buffer = write_records_buffer(9, 5, &[b"aa", b"bbb", b"c"], 0);
        let reader = RingBufferReader::new(&buffer).unwrap();
        assert_eq!(reader.header().read_head(), 5);
        assert_eq!(reader.header().write_head(), 5);
        assert_eq!(reader.used_bytes(), 9);

        let records: Vec<Vec<u8>> = reader.iter().map(|item| item.unwrap().into_owned()).collect();
        assert_eq!(records, vec![b"aa".to_vec(), b"bbb".to_vec(), b"c".to_vec()]);
    }

    #[fuchsia::test]
    fn iter_single_record_filling_entire_capacity() {
        let buffer = write_records_buffer(6, 4, &[b"12345"], 0);
        let reader = RingBufferReader::new(&buffer).unwrap();
        assert_eq!(reader.used_bytes(), 6);

        let mut records = reader.iter();
        let record = records.next().unwrap().unwrap();
        assert_matches!(record, Cow::Owned(_));
        assert_eq!(&*record, b"12345");
        assert_eq!(records.next(), None);
    }

    #[fuchsia::test]
    fn iter_record_ending_exactly_at_capacity() {
        let buffer = write_records_buffer(8, 4, &[b"xyz"], 0xFF);
        let reader = RingBufferReader::new(&buffer).unwrap();
        assert_eq!(reader.header().read_head(), 4);
        assert_eq!(reader.header().write_head(), 0);
        assert_eq!(reader.used_bytes(), 4);

        let mut records = reader.iter();
        assert_matches!(records.next(), Some(Ok(Cow::Borrowed(b"xyz"))));
        assert_eq!(records.next(), None);
    }

    #[fuchsia::test]
    fn iter_zero_length_records() {
        let buffer = write_records_buffer(8, 5, &[b"", b"a", b"", b""], 0xFF);
        let reader = RingBufferReader::new(&buffer).unwrap();
        assert_eq!(reader.used_bytes(), 5);

        let mut records = reader.iter();
        assert_matches!(records.next(), Some(Ok(Cow::Borrowed(b""))));
        assert_matches!(records.next(), Some(Ok(Cow::Borrowed(b"a"))));
        assert_matches!(records.next(), Some(Ok(Cow::Borrowed(b""))));
        assert_matches!(records.next(), Some(Ok(Cow::Borrowed(b""))));
        assert_eq!(records.next(), None);
    }

    #[fuchsia::test]
    fn iter_full_single_byte_zero_length_record() {
        let buffer = write_records_buffer(1, 0, &[b""], 0xFF);
        let reader = RingBufferReader::new(&buffer).unwrap();
        assert_eq!(reader.used_bytes(), 1);
        assert_eq!(reader.header().read_head(), 0);
        assert_eq!(reader.header().write_head(), 0);

        let mut records = reader.iter();
        assert_matches!(records.next(), Some(Ok(Cow::Borrowed(b""))));
        assert_eq!(records.next(), None);
    }

    #[fuchsia::test]
    fn iter_ignores_corrupted_dead_gap_bytes() {
        // Fill dead gap (offsets 0..4) with 0x80 continuation bytes; live region is 4..8 (`"ok"`).
        let buffer = write_records_buffer(10, 4, &[b"ok"], 0x80);
        let reader = RingBufferReader::new(&buffer).unwrap();
        let records: Vec<Vec<u8>> = reader.iter().map(|item| item.unwrap().into_owned()).collect();
        assert_eq!(records, vec![b"ok".to_vec()]);
    }

    #[fuchsia::test]
    fn iter_rejects_truncated_varint() {
        let mut payload = [0u8; 8];
        payload[0] = 0x80;
        let buffer = build_buffer(
            RawTestHeader { write_head: 1, live_records: 1, ..RawTestHeader::empty(8) },
            &payload,
        );
        let reader = RingBufferReader::new(&buffer).unwrap();
        assert_eq!(reader.iter().next(), Some(Err(ReadError::TruncatedVarint)));
    }

    #[fuchsia::test]
    fn iter_rejects_live_records_exceeding_actual_frames() {
        // Header claims 2 live records in 2 bytes, but the first frame consumes all 2 bytes.
        let mut payload = [0u8; 8];
        payload[0] = 1;
        payload[1] = b'a';
        let buffer = build_buffer(
            RawTestHeader { write_head: 2, live_records: 2, ..RawTestHeader::empty(8) },
            &payload,
        );
        let reader = RingBufferReader::new(&buffer).unwrap();
        let mut records = reader.iter();
        assert_matches!(records.next(), Some(Ok(Cow::Borrowed(b"a"))));
        assert_eq!(records.next(), Some(Err(ReadError::TruncatedVarint)));
    }

    #[fuchsia::test]
    fn iter_rejects_non_canonical_varint() {
        let mut payload = [0u8; 8];
        payload[0..2].copy_from_slice(&[0x80, 0x00]);
        let buffer = build_buffer(
            RawTestHeader { write_head: 2, live_records: 1, ..RawTestHeader::empty(8) },
            &payload,
        );
        let reader = RingBufferReader::new(&buffer).unwrap();
        assert_eq!(reader.iter().next(), Some(Err(ReadError::NonCanonicalVarint)));
    }

    #[fuchsia::test]
    fn iter_rejects_varint_too_long() {
        let mut payload = [0u8; 8];
        payload[0..5].copy_from_slice(&[0x80, 0x80, 0x80, 0x80, 0x01]);
        let buffer = build_buffer(
            RawTestHeader { write_head: 5, live_records: 1, ..RawTestHeader::empty(8) },
            &payload,
        );
        let reader = RingBufferReader::new(&buffer).unwrap();
        assert_eq!(reader.iter().next(), Some(Err(ReadError::VarintTooLong)));
    }

    #[fuchsia::test]
    fn iter_rejects_truncated_record_payload_after_valid_record() {
        // First record `"a"` is valid (2 bytes); second declares length 4 with only 2 payload bytes
        // remaining inside `used_bytes = 5` (even though `capacity` is 8).
        let mut payload = [0u8; 8];
        payload[0..5].copy_from_slice(&[1, b'a', 4, b'x', b'y']);
        let buffer = build_buffer(
            RawTestHeader { write_head: 5, live_records: 2, ..RawTestHeader::empty(8) },
            &payload,
        );
        let reader = RingBufferReader::new(&buffer).unwrap();
        let mut records = reader.iter();
        assert_matches!(records.next(), Some(Ok(Cow::Borrowed(b"a"))));
        assert_eq!(
            records.next(),
            Some(Err(ReadError::RecordTruncated { record_length: 4, remaining_bytes: 2 }))
        );
    }

    #[fuchsia::test]
    fn iter_rejects_malicious_payload_wrapping_past_initial_read_head() {
        // Malicious full-capacity buffer (`read_head == write_head == 5`, `capacity == 8`):
        // - Record 1 at offsets 5..7: `[1, b'a']` (2 bytes).
        // - Record 2 starts at offset 7 with declared length 6 (7 bytes total), which would wrap
        //   around the buffer and overwrite/re-read offset 5 (the initial `read_head`), exceeding
        //   both `capacity` (`2 + 7 = 9 > 8`) and the remaining 6 used bytes (5 payload bytes
        //   remaining after the 1-byte varint).
        let mut payload = [b'x'; 8];
        payload[5] = 1;
        payload[6] = b'a';
        payload[7] = 6;
        let buffer = build_buffer(
            RawTestHeader {
                read_head: 5,
                write_head: 5,
                live_records: 2,
                ..RawTestHeader::empty(8)
            },
            &payload,
        );
        let reader = RingBufferReader::new(&buffer).unwrap();
        let mut records = reader.iter();
        assert_matches!(records.next(), Some(Ok(Cow::Borrowed(b"a"))));
        assert_eq!(
            records.next(),
            Some(Err(ReadError::RecordTruncated { record_length: 6, remaining_bytes: 5 }))
        );
        assert_eq!(records.next(), None);
    }

    #[fuchsia::test]
    fn iter_rejects_max_record_size_frame_as_truncated() {
        // A malicious record declaring `MAX_RECORD_SIZE` (`0x0FFF_FFFF`) in a partial buffer
        // (`used_bytes = 5`, `capacity = 8`) exceeds both `remaining_bytes` and `capacity`, and
        // must be rejected as `RecordTruncated` rather than overflowing cumulative byte counts.
        let mut payload = [0u8; 8];
        payload[0..4].copy_from_slice(&[0xFF, 0xFF, 0xFF, 0x7F]);
        let buffer = build_buffer(
            RawTestHeader { write_head: 5, live_records: 1, ..RawTestHeader::empty(8) },
            &payload,
        );
        let reader = RingBufferReader::new(&buffer).unwrap();
        assert_eq!(
            reader.iter().next(),
            Some(Err(ReadError::RecordTruncated {
                record_length: MAX_RECORD_SIZE as u32,
                remaining_bytes: 1,
            }))
        );
    }

    #[fuchsia::test]
    fn iter_rejects_malicious_live_records_looping_past_initial_read_head() {
        // Malicious full-capacity buffer (`read_head == write_head == 4`, `capacity == 6`)
        // containing 2 valid 3-byte frames (`"ab"` at 4,5,0 and `"cd"` at 1,2,3) that fill the
        // entire buffer, but declaring `live_records = 3` so an unbounded cursor would loop back
        // to offset 4 and re-read `"ab"`.
        let payload = [b'b', 2, b'c', b'd', 2, b'a'];
        let buffer = build_buffer(
            RawTestHeader {
                read_head: 4,
                write_head: 4,
                live_records: 3,
                ..RawTestHeader::empty(6)
            },
            &payload,
        );
        let reader = RingBufferReader::new(&buffer).unwrap();
        let mut records = reader.iter();
        assert_eq!(records.next().unwrap().unwrap().as_ref(), b"ab");
        assert_matches!(records.next(), Some(Ok(Cow::Borrowed(b"cd"))));
        assert_eq!(records.next(), Some(Err(ReadError::TruncatedVarint)));
        assert_eq!(records.next(), None);
    }

    fn build_wrapped_trailing_bytes_buffer() -> Vec<u8> {
        // Wrapped final record `"xy"` consumes 3 bytes starting at offset 6, but `used_bytes` is 5.
        let mut payload = [0u8; 8];
        payload[6] = 2;
        payload[7] = b'x';
        payload[0] = b'y';
        build_buffer(
            RawTestHeader {
                read_head: 6,
                write_head: 3,
                live_records: 1,
                ..RawTestHeader::empty(8)
            },
            &payload,
        )
    }

    #[fuchsia::test]
    fn iter_rejects_trailing_unused_bytes_on_final_record() {
        let buffer = build_wrapped_trailing_bytes_buffer();
        let reader = RingBufferReader::new(&buffer).unwrap();
        assert_eq!(
            reader.iter().next(),
            Some(Err(ReadError::UsedBytesMismatch { expected: 5, actual: 3 }))
        );
    }

    #[fuchsia::test]
    fn iter_reports_trailing_unused_bytes_within_take_live_records() {
        let buffer = build_wrapped_trailing_bytes_buffer();
        let reader = RingBufferReader::new(&buffer).unwrap();
        let mut records = reader.iter().take(1);
        assert_eq!(
            records.next(),
            Some(Err(ReadError::UsedBytesMismatch { expected: 5, actual: 3 }))
        );
    }

    #[fuchsia::test]
    fn iter_fuses_after_error_with_remaining_live_records() {
        // Two live records declared; the first fails with `NonCanonicalVarint` so `records_read` is
        // still below `live_records`, verifying the iterator fuses rather than exhausting normally.
        let mut payload = [0u8; 8];
        payload[0..4].copy_from_slice(&[0x80, 0x00, 1, b'a']);
        let buffer = build_buffer(
            RawTestHeader { write_head: 4, live_records: 2, ..RawTestHeader::empty(8) },
            &payload,
        );
        let reader = RingBufferReader::new(&buffer).unwrap();
        let mut records = reader.iter();
        assert_eq!(records.next(), Some(Err(ReadError::NonCanonicalVarint)));
        assert_eq!(records.next(), None);
        assert_eq!(records.next(), None);
    }

    #[fuchsia::test]
    fn size_hint_returns_zero_after_error() {
        let mut payload = [0u8; 8];
        payload[0..4].copy_from_slice(&[0x80, 0x00, 1, b'a']);
        let buffer = build_buffer(
            RawTestHeader { write_head: 4, live_records: 2, ..RawTestHeader::empty(8) },
            &payload,
        );
        let reader = RingBufferReader::new(&buffer).unwrap();
        let mut records = reader.iter();
        assert!(records.next().unwrap().is_err());
        assert_eq!(records.size_hint(), (0, Some(0)));
    }

    #[fuchsia::test]
    fn into_iterator_for_shared_ref_outlives_reader_borrow() {
        let buffer = write_records_buffer(8, 0, &[b"a", b"b"], 0);
        let borrowed_iter = {
            let reader = RingBufferReader::new(&buffer).unwrap();
            (&reader).into_iter()
        };
        let records: Vec<Vec<u8>> = borrowed_iter.map(|item| item.unwrap().into_owned()).collect();
        assert_eq!(records, vec![b"a".to_vec(), b"b".to_vec()]);
    }

    #[fuchsia::test]
    fn into_iterator_for_owned_reader() {
        let buffer = write_records_buffer(8, 0, &[b"a", b"b"], 0);
        let reader = RingBufferReader::new(&buffer).unwrap();
        let records: Vec<Vec<u8>> =
            reader.into_iter().map(|item| item.unwrap().into_owned()).collect();
        assert_eq!(records, vec![b"a".to_vec(), b"b".to_vec()]);
    }

    #[fuchsia::test]
    fn size_hint_lower_bound_is_zero_for_large_live_records() {
        let buffer = build_buffer(
            RawTestHeader {
                read_head: 0,
                write_head: 0,
                live_records: 64,
                ..RawTestHeader::empty(64)
            },
            &[0x80; 64],
        );
        let reader = RingBufferReader::new(&buffer).unwrap();
        assert_eq!(reader.iter().size_hint(), (0, Some(64)));
    }
}
