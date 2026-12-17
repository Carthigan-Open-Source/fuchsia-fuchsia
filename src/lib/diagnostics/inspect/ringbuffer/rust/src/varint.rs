// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Canonical unsigned LEB128 varint encoding and circular decoding tailored specifically for the
//! Inspect `"RB01"` ring buffer.
//!
//! This is not a general-purpose integer varint codec: by design, the ring buffer caps record
//! length prefixes at [`MAX_VARINT_BYTES`] (4 bytes), bounding single-record payloads to
//! [`MAX_RECORD_SIZE`] (`2^28 - 1` bytes, ~256 MiB). Zero-length records (`0x00`) are permitted,
//! and non-canonical (overlong) multi-byte encodings are rejected.

use crate::circular::{CircularSlice, advance_offset};
use crate::error::ReadError;

const CONTINUATION_BIT: u8 = 0x80;
const VALUE_MASK: u8 = 0x7F;
const BITS_PER_BYTE: u32 = 7;
const MAX_VARINT_BYTES_U32: u32 = 4;
const MAX_RECORD_SIZE_U32: u32 = (1 << (MAX_VARINT_BYTES_U32 * BITS_PER_BYTE)) - 1;

/// Maximum number of bytes allowed in a record's unsigned LEB128 length prefix.
pub const MAX_VARINT_BYTES: usize = MAX_VARINT_BYTES_U32 as usize;

/// Maximum single-record payload length in bytes (`2^28 - 1 = 268,435,455`, ~256 MiB).
///
/// This is set to the full maximum value representable by a [`MAX_VARINT_BYTES`]-byte unsigned
/// LEB128 varint. Individual ring buffers further bound every record so that
/// `varint_length + payload_length <= capacity` (and, when reading, `<= remaining_used_bytes`).
///
/// Zero-length records (`0`) are allowed and encode as a single `0x00` byte.
pub const MAX_RECORD_SIZE: usize = MAX_RECORD_SIZE_U32 as usize;

const _: () = assert!(MAX_RECORD_SIZE == 268_435_455);

/// Encodes `value` into a canonical (minimal-width) unsigned LEB128 varint of at most
/// [`MAX_VARINT_BYTES`] bytes without allocating.
///
/// Returns `(bytes, length)` where `bytes[..length]` holds the encoded varint (`1 <= length <= 4`),
/// or `None` if `value > MAX_RECORD_SIZE`.
pub(crate) fn encode_varint(mut value: u32) -> Option<([u8; MAX_VARINT_BYTES], usize)> {
    if value > MAX_RECORD_SIZE_U32 {
        return None;
    }

    let mut encoded = [0u8; MAX_VARINT_BYTES];
    for (index, slot) in encoded[..MAX_VARINT_BYTES - 1].iter_mut().enumerate() {
        let mut byte = (value & u32::from(VALUE_MASK)) as u8;
        value >>= BITS_PER_BYTE;
        if value == 0 {
            *slot = byte;
            return Some((encoded, index + 1));
        }
        byte |= CONTINUATION_BIT;
        *slot = byte;
    }
    // `value <= 2^28 - 1` guarantees at most 7 bits remain after 3 shifts of 7.
    encoded[MAX_VARINT_BYTES - 1] = value as u8;
    Some((encoded, MAX_VARINT_BYTES))
}

/// Decodes a canonical unsigned LEB128 varint of at most [`MAX_VARINT_BYTES`] bytes starting at
/// `offset` in `slice`, wrapping around `slice.capacity()` and reading at most `max_bytes` bytes.
///
/// Returns `(value, bytes_read)` where `1 <= bytes_read <= 4` and `value <= MAX_RECORD_SIZE`.
///
/// # Errors
///
/// - [`ReadError::OffsetOutOfBounds`] if `offset >= slice.capacity()` or
///   `max_bytes > slice.capacity()`.
/// - [`ReadError::TruncatedVarint`] if `max_bytes` is exhausted before a terminating byte
///   (MSB `0`) is encountered.
/// - [`ReadError::NonCanonicalVarint`] if a multi-byte varint (within the 4-byte limit)
///   unnecessarily uses more bytes than needed, as evidenced by its final (most-significant) byte
///   being `0x00` (for example, `[0x85, 0x00]` for `5` or `[0x80, 0x00]` for `0`).
/// - [`ReadError::VarintTooLong`] if the 4th byte still has the continuation bit (`0x80`) set.
pub(crate) fn decode_varint(
    slice: CircularSlice<'_>,
    offset: u32,
    max_bytes: u32,
) -> Result<(u32, u32), ReadError> {
    let capacity = slice.capacity();
    if offset >= capacity || max_bytes > capacity {
        return Err(ReadError::OffsetOutOfBounds { offset, length: max_bytes, capacity });
    }

    let mut value: u32 = 0;
    let mut cursor = offset;
    for byte_index in 0..MAX_VARINT_BYTES_U32 {
        if byte_index >= max_bytes {
            return Err(ReadError::TruncatedVarint);
        }
        let byte = slice.read_byte(cursor)?;
        let low_bits = u32::from(byte & VALUE_MASK);
        let has_continuation = (byte & CONTINUATION_BIT) != 0;

        // In unsigned LEB128, the final byte holds the most-significant 7 payload bits, so a
        // multi-byte varint uses more bytes than necessary iff its final byte is 0x00.
        if !has_continuation && byte_index > 0 && low_bits == 0 {
            return Err(ReadError::NonCanonicalVarint);
        }

        let shift = byte_index.checked_mul(BITS_PER_BYTE).ok_or(ReadError::ArithmeticOverflow)?;
        value |= low_bits << shift;
        let bytes_read = byte_index.checked_add(1).ok_or(ReadError::ArithmeticOverflow)?;

        if !has_continuation {
            return Ok((value, bytes_read));
        }

        let (next_cursor, _) =
            advance_offset(cursor, 1, capacity).ok_or(ReadError::ArithmeticOverflow)?;
        cursor = next_cursor;
    }

    Err(ReadError::VarintTooLong)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::circular::CircularSliceMut;

    #[fuchsia::test]
    fn encode_and_decode_canonical_boundaries() {
        let cases: &[(u32, &[u8])] = &[
            (0, &[0x00]),
            (1, &[0x01]),
            (127, &[0x7F]),
            (128, &[0x80, 0x01]),
            (16_383, &[0xFF, 0x7F]),
            (16_384, &[0x80, 0x80, 0x01]),
            (2_097_151, &[0xFF, 0xFF, 0x7F]),
            (2_097_152, &[0x80, 0x80, 0x80, 0x01]),
            (MAX_RECORD_SIZE_U32, &[0xFF, 0xFF, 0xFF, 0x7F]),
        ];

        for &(value, expected_bytes) in cases {
            let (encoded, length) = encode_varint(value).expect("within MAX_RECORD_SIZE");
            assert_eq!(&encoded[..length], expected_bytes, "value={value}");

            let slice = CircularSlice::new(expected_bytes).unwrap();
            let expected_length = u32::try_from(expected_bytes.len()).unwrap();
            assert_eq!(
                decode_varint(slice, 0, expected_length),
                Ok((value, expected_length)),
                "value={value}"
            );
        }
    }

    #[fuchsia::test]
    fn encode_varint_zeroes_unused_trailing_bytes() {
        for (value, expected_length) in [(0, 1), (127, 1), (128, 2), (16_384, 3), (2_097_152, 4)] {
            let (encoded, length) = encode_varint(value).expect("within MAX_RECORD_SIZE");
            assert_eq!(length, expected_length, "value={value}");
            assert!(
                encoded[length..].iter().all(|&byte| byte == 0),
                "expected zeroed trailing bytes for value={value}, got {encoded:?}"
            );
        }
    }

    #[fuchsia::test]
    fn encode_and_decode_powers_of_two_and_neighbors() {
        for bit in 0..28u32 {
            let power = 1u32 << bit;
            for value in [power.saturating_sub(1), power, power + 1] {
                let expected_length = match value {
                    0..=127 => 1,
                    128..=16_383 => 2,
                    16_384..=2_097_151 => 3,
                    _ => 4,
                };
                let (encoded, length) = encode_varint(value).expect("within MAX_RECORD_SIZE");
                assert_eq!(length, expected_length, "value={value:#x}");

                let slice = CircularSlice::new(&encoded[..length]).unwrap();
                let length_u32 = u32::try_from(length).unwrap();
                assert_eq!(
                    decode_varint(slice, 0, length_u32),
                    Ok((value, length_u32)),
                    "value={value:#x}"
                );
            }
        }
    }

    #[fuchsia::test]
    fn encode_varint_rejects_above_max_record_size() {
        for value in [MAX_RECORD_SIZE_U32 + 1, 1 << 29, 1 << 30, 1 << 31, u32::MAX - 1, u32::MAX] {
            assert_eq!(encode_varint(value), None, "value={value:#x}");
        }
    }

    #[fuchsia::test]
    fn decode_varint_exhaustive_single_byte() {
        for byte in 0x00u8..=0xFF {
            let buffer = [byte];
            let slice = CircularSlice::new(&buffer).unwrap();
            if byte < CONTINUATION_BIT {
                let expected = u32::from(byte);
                assert_eq!(decode_varint(slice, 0, 1), Ok((expected, 1)), "byte={byte:#04x}");
                let (encoded, length) = encode_varint(expected).unwrap();
                assert_eq!((encoded[0], length), (byte, 1), "byte={byte:#04x}");
            } else {
                assert_eq!(
                    decode_varint(slice, 0, 1),
                    Err(ReadError::TruncatedVarint),
                    "byte={byte:#04x}"
                );
            }
        }
    }

    #[fuchsia::test]
    fn decode_varint_exhaustive_two_byte_contiguous_and_wrapped() {
        for b0 in 0x00u8..=0xFF {
            for b1 in 0x00u8..=0xFF {
                let expected = if b0 < CONTINUATION_BIT {
                    Ok((u32::from(b0), 1))
                } else if b1 == 0x00 {
                    Err(ReadError::NonCanonicalVarint)
                } else if b1 < CONTINUATION_BIT {
                    Ok((u32::from(b0 & VALUE_MASK) | (u32::from(b1) << BITS_PER_BYTE), 2))
                } else {
                    Err(ReadError::TruncatedVarint)
                };

                // Contiguous (`start = 0`).
                let contiguous = [b0, b1];
                let contiguous_slice = CircularSlice::new(&contiguous).unwrap();
                assert_eq!(
                    decode_varint(contiguous_slice, 0, 2),
                    expected,
                    "contiguous=[{b0:#04x}, {b1:#04x}]"
                );

                // Wrapped (`start = 1`).
                let wrapped = [b1, b0];
                let wrapped_slice = CircularSlice::new(&wrapped).unwrap();
                assert_eq!(
                    decode_varint(wrapped_slice, 1, 2),
                    expected,
                    "wrapped=[{b0:#04x}, {b1:#04x}]"
                );

                if let Ok((value, 2)) = expected {
                    let (encoded, length) = encode_varint(value).unwrap();
                    assert_eq!((&encoded[..length], length), (&[b0, b1][..], 2));
                }
            }
        }
    }

    #[fuchsia::test]
    fn decode_varint_accepts_non_final_zero_payload_bytes() {
        // Intermediate `0x80` bytes (zero payload bits with continuation set) are valid as long as
        // the final terminating byte is non-zero.
        let cases: &[(&[u8], u32)] = &[
            (&[0x80, 0x01], 1 << 7),
            (&[0x85, 0x80, 0x01], (1 << 14) | 0x05),
            (&[0x80, 0x80, 0x01], 1 << 14),
            (&[0x85, 0x80, 0x80, 0x01], (1 << 21) | 0x05),
            (&[0x80, 0x80, 0x80, 0x01], 1 << 21),
        ];

        for &(bytes, expected_value) in cases {
            let slice = CircularSlice::new(bytes).unwrap();
            let length = u32::try_from(bytes.len()).unwrap();
            assert_eq!(decode_varint(slice, 0, length), Ok((expected_value, length)));
        }
    }

    #[fuchsia::test]
    fn decode_varint_wrapping_across_boundary() {
        // Test both MAX_RECORD_SIZE and an asymmetric 4-byte value whose encoded bytes are all
        // distinct ([0x92, 0xB4, 0xD6, 0x78]) so byte-order bugs across wraps are caught.
        let asymmetric_value: u32 = (0x78 << 21) | (0x56 << 14) | (0x34 << 7) | 0x12;
        let (asymmetric_encoded, asymmetric_length) = encode_varint(asymmetric_value).unwrap();
        assert_eq!(&asymmetric_encoded[..asymmetric_length], &[0x92, 0xB4, 0xD6, 0x78]);

        let mut buffer = [0xAAu8; 5];
        for value in [MAX_RECORD_SIZE_U32, asymmetric_value] {
            let (encoded, length) = encode_varint(value).unwrap();
            assert_eq!(length, 4);

            // Test every possible wrap split across a 5-byte circular buffer, with both exact
            // `max_bytes` and full-capacity `max_bytes` (leaving a trailing 0xAA byte unread).
            for start in 0..5u32 {
                buffer.fill(0xAA);
                let mut mutable_slice = CircularSliceMut::new(&mut buffer).unwrap();
                mutable_slice.write_at(start, &encoded[..length]).unwrap();

                let slice = mutable_slice.as_circular_slice();
                assert_eq!(decode_varint(slice, start, 4), Ok((value, 4)), "start={start}");
                assert_eq!(decode_varint(slice, start, 5), Ok((value, 4)), "start={start}");
            }
        }
    }

    #[fuchsia::test]
    fn decode_varint_stops_at_terminating_byte_with_trailing_data() {
        // Verify decoding stops at the first byte with MSB 0 across 1- to 3-byte varints even when
        // `max_bytes` extends into trailing bytes (including continuation-bit bytes like 0xFF).
        let cases: &[(u32, u32)] =
            &[(0, 1), (42, 1), ((0x5A << 7) | 0x23, 2), ((0x3C << 14) | (0x5A << 7) | 0x23, 3)];

        let mut buffer = [0xFFu8; 6];
        for &(value, expected_length) in cases {
            let (encoded, length) = encode_varint(value).unwrap();
            assert_eq!(u32::try_from(length).unwrap(), expected_length);

            for start in 0..6u32 {
                buffer.fill(0xFF);
                let mut mutable_slice = CircularSliceMut::new(&mut buffer).unwrap();
                mutable_slice.write_at(start, &encoded[..length]).unwrap();

                let slice = mutable_slice.as_circular_slice();
                assert_eq!(
                    decode_varint(slice, start, 6),
                    Ok((value, expected_length)),
                    "value={value}, start={start}"
                );
            }
        }
    }

    #[fuchsia::test]
    fn decode_varint_exact_four_byte_capacity_wrapping() {
        let valid_value: u32 = (0x78 << 21) | (0x56 << 14) | (0x34 << 7) | 0x12;
        let (valid_bytes, valid_length) = encode_varint(valid_value).unwrap();
        assert_eq!(valid_length, 4);

        let cases = [
            (valid_bytes, Ok((valid_value, 4))),
            ([0x85, 0x80, 0x80, 0x00], Err(ReadError::NonCanonicalVarint)),
            ([0x80, 0x80, 0x80, 0x80], Err(ReadError::VarintTooLong)),
        ];

        let mut buffer = [0u8; 4];
        for (input, expected) in cases {
            for start in 0..4u32 {
                let mut mutable_slice = CircularSliceMut::new(&mut buffer).unwrap();
                mutable_slice.write_at(start, &input).unwrap();
                assert_eq!(
                    decode_varint(mutable_slice.as_circular_slice(), start, 4),
                    expected,
                    "input={input:02x?}, start={start}"
                );
            }
        }
    }

    #[fuchsia::test]
    fn decode_varint_rejects_non_canonical_overlong_encodings() {
        let overlong_cases: &[&[u8]] = &[
            &[0x80, 0x00],             // 0 in 2 bytes
            &[0x85, 0x00],             // 5 in 2 bytes
            &[0xFF, 0x00],             // 127 in 2 bytes
            &[0x80, 0x80, 0x00],       // 0 in 3 bytes
            &[0x80, 0x81, 0x00],       // 128 in 3 bytes
            &[0x80, 0x80, 0x80, 0x00], // 0 in 4 bytes
            &[0xFF, 0xFF, 0xFF, 0x00], // 2_097_151 in 4 bytes
        ];

        for bytes in overlong_cases {
            let slice = CircularSlice::new(bytes).unwrap();
            let length = u32::try_from(bytes.len()).unwrap();
            assert_eq!(decode_varint(slice, 0, length), Err(ReadError::NonCanonicalVarint));
        }

        // Trailing non-zero bytes after a terminating 0x00 do not mask a non-canonical encoding.
        let with_trailing = [0x85, 0x00, 0x01];
        let slice = CircularSlice::new(&with_trailing).unwrap();
        assert_eq!(decode_varint(slice, 0, 3), Err(ReadError::NonCanonicalVarint));
    }

    #[fuchsia::test]
    fn decode_varint_rejects_non_canonical_wrapping() {
        let overlong_cases: &[&[u8]] =
            &[&[0x85, 0x00], &[0x85, 0x80, 0x00], &[0x85, 0x80, 0x80, 0x00]];
        for &bytes in overlong_cases {
            let capacity = bytes.len() + 1;
            let mut buffer = vec![0x99u8; capacity];
            for start in 0..u32::try_from(capacity).unwrap() {
                buffer.fill(0x99);
                let mut mutable_slice = CircularSliceMut::new(&mut buffer).unwrap();
                mutable_slice.write_at(start, bytes).unwrap();
                let max_bytes = u32::try_from(bytes.len()).unwrap();
                assert_eq!(
                    decode_varint(mutable_slice.as_circular_slice(), start, max_bytes),
                    Err(ReadError::NonCanonicalVarint),
                    "bytes={bytes:02x?}, start={start}"
                );
            }
        }
    }

    #[fuchsia::test]
    fn decode_varint_rejects_too_long() {
        // 4th byte still carries the continuation bit (5-byte varint).
        let cases: &[[u8; 5]] = &[
            [0x80, 0x80, 0x80, 0x80, 0x01],
            [0xFF, 0xFF, 0xFF, 0x80, 0x01],
            [0xFF, 0xFF, 0xFF, 0xFF, 0x01],
        ];
        let mut buffer = [0u8; 5];
        for &five_byte in cases {
            for start in 0..5u32 {
                let mut mutable_slice = CircularSliceMut::new(&mut buffer).unwrap();
                mutable_slice.write_at(start, &five_byte).unwrap();
                let slice = mutable_slice.as_circular_slice();
                assert_eq!(decode_varint(slice, start, 5), Err(ReadError::VarintTooLong));
                assert_eq!(decode_varint(slice, start, 4), Err(ReadError::VarintTooLong));
            }
        }
    }

    #[fuchsia::test]
    fn decode_varint_rejects_truncated() {
        // Zero `max_bytes` is truncated even on a valid 1-byte varint.
        let valid_one = [0x05];
        assert_eq!(
            decode_varint(CircularSlice::new(&valid_one).unwrap(), 0, 0),
            Err(ReadError::TruncatedVarint)
        );

        let five_byte = [0x80, 0x80, 0x80, 0x80, 0x01];
        let slice = CircularSlice::new(&five_byte).unwrap();
        for max_bytes in 0..=3 {
            assert_eq!(decode_varint(slice, 0, max_bytes), Err(ReadError::TruncatedVarint));
        }

        // Valid 4-byte varint truncated before its terminating byte.
        let valid_four = [0xFF, 0xFF, 0xFF, 0x7F];
        let valid_four_slice = CircularSlice::new(&valid_four).unwrap();
        for max_bytes in 0..=3 {
            assert_eq!(
                decode_varint(valid_four_slice, 0, max_bytes),
                Err(ReadError::TruncatedVarint)
            );
        }

        // Short buffers filled with continuation bytes must stop at `max_bytes` instead of
        // re-reading earlier bytes across the wrap boundary.
        for length in 1..=3usize {
            let buffer = vec![0x80u8; length];
            let short_slice = CircularSlice::new(&buffer).unwrap();
            let max_bytes = u32::try_from(length).unwrap();
            assert_eq!(decode_varint(short_slice, 0, max_bytes), Err(ReadError::TruncatedVarint));
        }
    }

    #[fuchsia::test]
    fn decode_varint_rejects_truncated_wrapping() {
        let valid_four = [0xFF, 0xFF, 0xFF, 0x7F];
        let mut buffer = [0xAAu8; 5];
        for start in 1..5u32 {
            buffer.fill(0xAA);
            let mut mutable_slice = CircularSliceMut::new(&mut buffer).unwrap();
            mutable_slice.write_at(start, &valid_four).unwrap();
            let slice = mutable_slice.as_circular_slice();
            for max_bytes in 1..=3 {
                assert_eq!(
                    decode_varint(slice, start, max_bytes),
                    Err(ReadError::TruncatedVarint),
                    "start={start}, max_bytes={max_bytes}"
                );
            }
        }
    }

    #[fuchsia::test]
    fn decode_varint_error_precedence() {
        // 5-byte overlong varint fails as `VarintTooLong` at byte 4, not `NonCanonicalVarint`.
        let five_byte_overlong = [0x80, 0x80, 0x80, 0x80, 0x00];
        let slice = CircularSlice::new(&five_byte_overlong).unwrap();
        assert_eq!(decode_varint(slice, 0, 5), Err(ReadError::VarintTooLong));
        assert_eq!(decode_varint(slice, 0, 4), Err(ReadError::VarintTooLong));
        assert_eq!(decode_varint(slice, 0, 3), Err(ReadError::TruncatedVarint));

        // 4-byte overlong varint truncated before the terminating 0x00 fails as `TruncatedVarint`.
        let four_byte_overlong = [0x80, 0x80, 0x80, 0x00];
        let four_slice = CircularSlice::new(&four_byte_overlong).unwrap();
        assert_eq!(decode_varint(four_slice, 0, 3), Err(ReadError::TruncatedVarint));
        assert_eq!(decode_varint(four_slice, 0, 4), Err(ReadError::NonCanonicalVarint));
    }

    #[fuchsia::test]
    fn decode_varint_rejects_out_of_bounds() {
        let five_byte = [0x80, 0x80, 0x80, 0x80, 0x01];
        let slice = CircularSlice::new(&five_byte).unwrap();
        assert_eq!(
            decode_varint(slice, 5, 1),
            Err(ReadError::OffsetOutOfBounds { offset: 5, length: 1, capacity: 5 })
        );
        assert_eq!(
            decode_varint(slice, 5, 0),
            Err(ReadError::OffsetOutOfBounds { offset: 5, length: 0, capacity: 5 })
        );
        assert_eq!(
            decode_varint(slice, u32::MAX, 1),
            Err(ReadError::OffsetOutOfBounds { offset: u32::MAX, length: 1, capacity: 5 })
        );

        let one_byte = [0x05];
        let one_slice = CircularSlice::new(&one_byte).unwrap();
        assert_eq!(
            decode_varint(one_slice, 0, 2),
            Err(ReadError::OffsetOutOfBounds { offset: 0, length: 2, capacity: 1 })
        );
        assert_eq!(
            decode_varint(one_slice, 0, u32::MAX),
            Err(ReadError::OffsetOutOfBounds { offset: 0, length: u32::MAX, capacity: 1 })
        );
    }
}
