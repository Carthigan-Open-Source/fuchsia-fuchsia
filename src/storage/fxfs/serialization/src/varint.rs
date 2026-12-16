// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Variable-length integer (`varint`) tag constants, encoding/decoding helpers, encoded size
//! helpers, and zigzag signed integer encoding matching `bincode`'s `VarintEncoding`.
//!
//! # Wire Format
//! Unsigned integers (`u16`, `u32`, `u64`, `u128`, `usize`) are encoded as:
//! - Values `< 0xfb` (`251`): a single byte containing the value directly.
//! - Values `0xfb..=u16::MAX`: tag byte [`VARINT_TAG_U16`] (`0xfb`) followed by 2 little-endian
//!   bytes.
//! - Values `(u16::MAX + 1)..=u32::MAX`: tag byte [`VARINT_TAG_U32`] (`0xfc`) followed by 4
//!   little-endian bytes.
//! - Values `(u32::MAX + 1)..=u64::MAX`: tag byte [`VARINT_TAG_U64`] (`0xfd`) followed by 8
//!   little-endian bytes.
//! - Values `> u64::MAX`: tag byte [`VARINT_TAG_U128`] (`0xfe`) followed by 16 little-endian
//!   bytes.
//!
//! Signed integers (`i16`, `i32`, `i64`, `i128`, `isize`) are first mapped to unsigned integers via
//! zigzag encoding (`0 -> 0`, `-1 -> 1`, `1 -> 2`, `-2 -> 3`, ...) so that small-magnitude negative
//! numbers also encode compactly, and then written using the unsigned varint format above.

use crate::FxfsSerialization;
use crate::error::{DeserializeError, SerializeError};
use crate::reader::Reader;
use crate::writer::Writer;

/// Varint prefix tag indicating that a 2-byte little-endian `u16` follows.
pub(crate) const VARINT_TAG_U16: u8 = 0xfb;

/// Varint prefix tag indicating that a 4-byte little-endian `u32` follows.
pub(crate) const VARINT_TAG_U32: u8 = 0xfc;

/// Varint prefix tag indicating that an 8-byte little-endian `u64` follows.
pub(crate) const VARINT_TAG_U64: u8 = 0xfd;

/// Varint prefix tag indicating that a 16-byte little-endian `u128` follows.
pub(crate) const VARINT_TAG_U128: u8 = 0xfe;

/// Writes a `u16` in `bincode` varint format (`1` or `3` bytes).
pub(crate) fn write_varint_u16<W: Writer>(writer: &mut W, v: u16) -> Result<(), SerializeError> {
    write_varint_u64(writer, v as u64)
}

/// Writes a `u32` in `bincode` varint format (`1`, `3`, or `5` bytes).
pub(crate) fn write_varint_u32<W: Writer>(writer: &mut W, v: u32) -> Result<(), SerializeError> {
    write_varint_u64(writer, v as u64)
}

/// Writes a `u64` in `bincode` varint format (`1`, `3`, `5`, or `9` bytes).
pub(crate) fn write_varint_u64<W: Writer>(writer: &mut W, v: u64) -> Result<(), SerializeError> {
    if v < VARINT_TAG_U16 as u64 {
        (v as u8).serialize_into(writer)
    } else if v <= u16::MAX as u64 {
        let [b0, b1] = (v as u16).to_le_bytes();
        writer.write_bytes(&[VARINT_TAG_U16, b0, b1])
    } else if v <= u32::MAX as u64 {
        let [b0, b1, b2, b3] = (v as u32).to_le_bytes();
        writer.write_bytes(&[VARINT_TAG_U32, b0, b1, b2, b3])
    } else {
        let mut buf = [0u8; 9];
        buf[0] = VARINT_TAG_U64;
        buf[1..9].copy_from_slice(&v.to_le_bytes());
        writer.write_bytes(&buf)
    }
}

/// Writes a `u128` in `bincode` varint format (`1`, `3`, `5`, `9`, or `17` bytes).
pub(crate) fn write_varint_u128<W: Writer>(writer: &mut W, v: u128) -> Result<(), SerializeError> {
    if v <= u64::MAX as u128 {
        write_varint_u64(writer, v as u64)
    } else {
        let mut buf = [0u8; 17];
        buf[0] = VARINT_TAG_U128;
        buf[1..17].copy_from_slice(&v.to_le_bytes());
        writer.write_bytes(&buf)
    }
}

/// Reads a `u16` encoded in `bincode` varint format.
///
/// Note: Does not reject non-canonical varints whose tag fits within `u16` (e.g. a value `< 0xfb`
/// preceded by [`VARINT_TAG_U16`]). Unlike `bincode`'s `VarintEncoding`, tags wider than `u16`
/// (`VARINT_TAG_U32`/`VARINT_TAG_U64`) are rejected with [`DeserializeError::InvalidVarint`] even
/// if the encoded value would fit in `u16`.
pub(crate) fn read_varint_u16<R: Reader>(reader: &mut R) -> Result<u16, DeserializeError> {
    let b0 = u8::deserialize_from(reader)?;
    if b0 < VARINT_TAG_U16 {
        return Ok(b0 as u16);
    }
    if b0 == VARINT_TAG_U16 {
        Ok(u16::from_le_bytes(reader.read_byte_array::<2>()?))
    } else {
        Err(DeserializeError::InvalidVarint)
    }
}

/// Reads a `u32` encoded in `bincode` varint format.
///
/// Note: Does not reject non-canonical varints whose tag fits within `u32` (e.g. a value `< 0xfb`
/// preceded by [`VARINT_TAG_U16`] or [`VARINT_TAG_U32`]). Unlike `bincode`'s `VarintEncoding`,
/// tags wider than `u32` (`VARINT_TAG_U64`) are rejected with [`DeserializeError::InvalidVarint`]
/// even if the encoded value would fit in `u32`.
pub(crate) fn read_varint_u32<R: Reader>(reader: &mut R) -> Result<u32, DeserializeError> {
    let b0 = u8::deserialize_from(reader)?;
    if b0 < VARINT_TAG_U16 {
        return Ok(b0 as u32);
    }
    match b0 {
        VARINT_TAG_U16 => Ok(u16::from_le_bytes(reader.read_byte_array::<2>()?) as u32),
        VARINT_TAG_U32 => Ok(u32::from_le_bytes(reader.read_byte_array::<4>()?)),
        _ => Err(DeserializeError::InvalidVarint),
    }
}

/// Reads a `u64` encoded in `bincode` varint format.
///
/// Note: Like `bincode`'s `VarintEncoding`, this does not reject non-canonical varints.
pub(crate) fn read_varint_u64<R: Reader>(reader: &mut R) -> Result<u64, DeserializeError> {
    let b0 = u8::deserialize_from(reader)?;
    if b0 < VARINT_TAG_U16 {
        return Ok(b0 as u64);
    }
    match b0 {
        VARINT_TAG_U16 => Ok(u16::from_le_bytes(reader.read_byte_array::<2>()?) as u64),
        VARINT_TAG_U32 => Ok(u32::from_le_bytes(reader.read_byte_array::<4>()?) as u64),
        VARINT_TAG_U64 => Ok(u64::from_le_bytes(reader.read_byte_array::<8>()?)),
        _ => Err(DeserializeError::InvalidVarint),
    }
}

/// Reads a `u128` encoded in `bincode` varint format.
///
/// Note: Like `bincode`'s `VarintEncoding`, this does not reject non-canonical varints.
pub(crate) fn read_varint_u128<R: Reader>(reader: &mut R) -> Result<u128, DeserializeError> {
    let b0 = u8::deserialize_from(reader)?;
    if b0 < VARINT_TAG_U16 {
        return Ok(b0 as u128);
    }
    match b0 {
        VARINT_TAG_U16 => Ok(u16::from_le_bytes(reader.read_byte_array::<2>()?) as u128),
        VARINT_TAG_U32 => Ok(u32::from_le_bytes(reader.read_byte_array::<4>()?) as u128),
        VARINT_TAG_U64 => Ok(u64::from_le_bytes(reader.read_byte_array::<8>()?) as u128),
        VARINT_TAG_U128 => Ok(u128::from_le_bytes(reader.read_byte_array::<16>()?)),
        _ => Err(DeserializeError::InvalidVarint),
    }
}

/// Returns the encoded byte length (`1` or `3`) of `v` in `bincode` varint format.
pub(crate) const fn varint_u16_size(v: u16) -> u64 {
    varint_u64_size(v as u64)
}

/// Returns the encoded byte length (`1`, `3`, or `5`) of `v` in `bincode` varint format.
pub(crate) const fn varint_u32_size(v: u32) -> u64 {
    varint_u64_size(v as u64)
}

/// Returns the encoded byte length (`1`, `3`, `5`, or `9`) of `v` in `bincode` varint format.
pub(crate) const fn varint_u64_size(v: u64) -> u64 {
    if v < VARINT_TAG_U16 as u64 {
        1
    } else if v <= u16::MAX as u64 {
        3
    } else if v <= u32::MAX as u64 {
        5
    } else {
        9
    }
}

/// Returns the encoded byte length (`1`, `3`, `5`, `9`, or `17`) of `v` in `bincode` varint format.
pub(crate) const fn varint_u128_size(v: u128) -> u64 {
    if v <= u64::MAX as u128 { varint_u64_size(v as u64) } else { 17 }
}

/// Generates `const fn` zigzag encode and decode pairs mapping signed integers to unsigned integers
/// (`0 -> 0`, `-1 -> 1`, `1 -> 2`, `-2 -> 3`, ...).
macro_rules! impl_zigzag {
    ($(($enc:ident, $dec:ident, $signed:ty, $unsigned:ty)),* $(,)?) => {
        $(
            /// Zigzag-encodes a signed integer into its unsigned representation for varint
            /// serialization.
            pub(crate) const fn $enc(v: $signed) -> $unsigned {
                ((v << 1) ^ (v >> (<$signed>::BITS - 1))) as $unsigned
            }

            /// Decodes a zigzag-encoded unsigned integer back into its signed value.
            pub(crate) const fn $dec(u: $unsigned) -> $signed {
                ((u >> 1) as $signed) ^ (-((u & 1) as $signed))
            }
        )*
    };
}

impl_zigzag!(
    (zigzag_encode_i16, zigzag_decode_i16, i16, u16),
    (zigzag_encode_i32, zigzag_decode_i32, i32, u32),
    (zigzag_encode_i64, zigzag_decode_i64, i64, u64),
    (zigzag_encode_i128, zigzag_decode_i128, i128, u128),
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_varint_u16_size() {
        assert_eq!(varint_u16_size(0), 1);
        assert_eq!(varint_u16_size(1), 1);
        assert_eq!(varint_u16_size(250), 1);
        assert_eq!(varint_u16_size(251), 3);
        assert_eq!(varint_u16_size(252), 3);
        assert_eq!(varint_u16_size(u16::MAX), 3);
    }

    #[test]
    fn test_varint_u32_size() {
        assert_eq!(varint_u32_size(0), 1);
        assert_eq!(varint_u32_size(250), 1);
        assert_eq!(varint_u32_size(251), 3);
        assert_eq!(varint_u32_size(u16::MAX as u32), 3);
        assert_eq!(varint_u32_size(u16::MAX as u32 + 1), 5);
        assert_eq!(varint_u32_size(u32::MAX), 5);
    }

    #[test]
    fn test_varint_u64_size() {
        assert_eq!(varint_u64_size(0), 1);
        assert_eq!(varint_u64_size(250), 1);
        assert_eq!(varint_u64_size(251), 3);
        assert_eq!(varint_u64_size(u16::MAX as u64), 3);
        assert_eq!(varint_u64_size(u16::MAX as u64 + 1), 5);
        assert_eq!(varint_u64_size(u32::MAX as u64), 5);
        assert_eq!(varint_u64_size(u32::MAX as u64 + 1), 9);
        assert_eq!(varint_u64_size(u64::MAX), 9);
    }

    #[test]
    fn test_varint_u128_size() {
        assert_eq!(varint_u128_size(0), 1);
        assert_eq!(varint_u128_size(250), 1);
        assert_eq!(varint_u128_size(251), 3);
        assert_eq!(varint_u128_size(u16::MAX as u128), 3);
        assert_eq!(varint_u128_size(u16::MAX as u128 + 1), 5);
        assert_eq!(varint_u128_size(u32::MAX as u128), 5);
        assert_eq!(varint_u128_size(u32::MAX as u128 + 1), 9);
        assert_eq!(varint_u128_size(u64::MAX as u128), 9);
        assert_eq!(varint_u128_size(u64::MAX as u128 + 1), 17);
        assert_eq!(varint_u128_size(u128::MAX), 17);
    }

    #[test]
    fn test_zigzag_i16() {
        let pairs = [
            (0i16, 0u16),
            (-1, 1),
            (1, 2),
            (-2, 3),
            (2, 4),
            (-125, 249),
            (125, 250),
            (-126, 251),
            (126, 252),
            (i16::MAX, (i16::MAX as u16) * 2),
            (i16::MIN, u16::MAX),
        ];
        for (signed, unsigned) in pairs {
            assert_eq!(zigzag_encode_i16(signed), unsigned);
            assert_eq!(zigzag_decode_i16(unsigned), signed);
        }
    }

    #[test]
    fn test_zigzag_i32() {
        let pairs = [
            (0i32, 0u32),
            (-1, 1),
            (1, 2),
            (-2, 3),
            (2, 4),
            (-125, 249),
            (125, 250),
            (-126, 251),
            (126, 252),
            (i32::MAX, (i32::MAX as u32) * 2),
            (i32::MIN, u32::MAX),
        ];
        for (signed, unsigned) in pairs {
            assert_eq!(zigzag_encode_i32(signed), unsigned);
            assert_eq!(zigzag_decode_i32(unsigned), signed);
        }
    }

    #[test]
    fn test_zigzag_i64() {
        let pairs = [
            (0i64, 0u64),
            (-1, 1),
            (1, 2),
            (-2, 3),
            (2, 4),
            (-125, 249),
            (125, 250),
            (-126, 251),
            (126, 252),
            (i64::MAX, (i64::MAX as u64) * 2),
            (i64::MIN, u64::MAX),
        ];
        for (signed, unsigned) in pairs {
            assert_eq!(zigzag_encode_i64(signed), unsigned);
            assert_eq!(zigzag_decode_i64(unsigned), signed);
        }
    }

    #[test]
    fn test_zigzag_i128() {
        let pairs = [
            (0i128, 0u128),
            (-1, 1),
            (1, 2),
            (-2, 3),
            (2, 4),
            (-125, 249),
            (125, 250),
            (-126, 251),
            (126, 252),
            (i128::MAX, (i128::MAX as u128) * 2),
            (i128::MIN, u128::MAX),
        ];
        for (signed, unsigned) in pairs {
            assert_eq!(zigzag_encode_i128(signed), unsigned);
            assert_eq!(zigzag_decode_i128(unsigned), signed);
        }
    }

    #[test]
    fn test_write_varint_u16() {
        let cases: &[(u16, &[u8])] = &[
            (0, &[0]),
            (1, &[1]),
            (250, &[250]),
            (251, &[VARINT_TAG_U16, 251, 0]),
            (252, &[VARINT_TAG_U16, 252, 0]),
            (0x1234, &[VARINT_TAG_U16, 0x34, 0x12]),
            (u16::MAX, &[VARINT_TAG_U16, 0xff, 0xff]),
        ];
        for &(val, expected) in cases {
            let mut buf = Vec::new();
            write_varint_u16(&mut buf, val).unwrap();
            assert_eq!(buf, expected);
            assert_eq!(buf.len() as u64, varint_u16_size(val));
        }
    }

    #[test]
    fn test_write_varint_u32() {
        let cases: &[(u32, &[u8])] = &[
            (0, &[0]),
            (250, &[250]),
            (251, &[VARINT_TAG_U16, 251, 0]),
            (u16::MAX as u32, &[VARINT_TAG_U16, 0xff, 0xff]),
            (u16::MAX as u32 + 1, &[VARINT_TAG_U32, 0x00, 0x00, 0x01, 0x00]),
            (0x1234_5678, &[VARINT_TAG_U32, 0x78, 0x56, 0x34, 0x12]),
            (u32::MAX, &[VARINT_TAG_U32, 0xff, 0xff, 0xff, 0xff]),
        ];
        for &(val, expected) in cases {
            let mut buf = Vec::new();
            write_varint_u32(&mut buf, val).unwrap();
            assert_eq!(buf, expected);
            assert_eq!(buf.len() as u64, varint_u32_size(val));
        }
    }

    #[test]
    fn test_write_varint_u64() {
        let cases: &[(u64, &[u8])] = &[
            (0, &[0]),
            (250, &[250]),
            (251, &[VARINT_TAG_U16, 251, 0]),
            (u16::MAX as u64, &[VARINT_TAG_U16, 0xff, 0xff]),
            (u16::MAX as u64 + 1, &[VARINT_TAG_U32, 0x00, 0x00, 0x01, 0x00]),
            (u32::MAX as u64, &[VARINT_TAG_U32, 0xff, 0xff, 0xff, 0xff]),
            (
                u32::MAX as u64 + 1,
                &[VARINT_TAG_U64, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00],
            ),
            (
                0x0102_0304_0506_0708,
                &[VARINT_TAG_U64, 0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01],
            ),
            (u64::MAX, &[VARINT_TAG_U64, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff]),
        ];
        for &(val, expected) in cases {
            let mut buf = Vec::new();
            write_varint_u64(&mut buf, val).unwrap();
            assert_eq!(buf, expected);
            assert_eq!(buf.len() as u64, varint_u64_size(val));
        }
    }

    #[test]
    fn test_write_varint_u128() {
        let cases: &[(u128, &[u8])] = &[
            (0, &[0]),
            (250, &[250]),
            (251, &[VARINT_TAG_U16, 251, 0]),
            (u16::MAX as u128, &[VARINT_TAG_U16, 0xff, 0xff]),
            (u32::MAX as u128, &[VARINT_TAG_U32, 0xff, 0xff, 0xff, 0xff]),
            (u64::MAX as u128, &[VARINT_TAG_U64, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff]),
            (
                u64::MAX as u128 + 1,
                &[
                    VARINT_TAG_U128,
                    0x00,
                    0x00,
                    0x00,
                    0x00,
                    0x00,
                    0x00,
                    0x00,
                    0x00,
                    0x01,
                    0x00,
                    0x00,
                    0x00,
                    0x00,
                    0x00,
                    0x00,
                    0x00,
                ],
            ),
            (
                u128::MAX,
                &[
                    VARINT_TAG_U128,
                    0xff,
                    0xff,
                    0xff,
                    0xff,
                    0xff,
                    0xff,
                    0xff,
                    0xff,
                    0xff,
                    0xff,
                    0xff,
                    0xff,
                    0xff,
                    0xff,
                    0xff,
                    0xff,
                ],
            ),
        ];
        for &(val, expected) in cases {
            let mut buf = Vec::new();
            write_varint_u128(&mut buf, val).unwrap();
            assert_eq!(buf, expected);
            assert_eq!(buf.len() as u64, varint_u128_size(val));
        }
    }

    #[test]
    fn test_read_varint_u16() {
        for val in [0u16, 1, 250, 251, 252, 0x1234, u16::MAX] {
            let mut buf = Vec::new();
            write_varint_u16(&mut buf, val).unwrap();
            let mut d = buf.as_slice();
            assert_eq!(read_varint_u16(&mut d).unwrap(), val);
            assert_eq!(d.remaining(), 0);
        }

        // Non-canonical varint (value < 251 encoded with VARINT_TAG_U16) is accepted.
        let mut d = [VARINT_TAG_U16, 42, 0].as_slice();
        assert_eq!(read_varint_u16(&mut d).unwrap(), 42);

        // Tags wider than u16 or unrecognized tags fail with InvalidVarint.
        for bad_tag in [VARINT_TAG_U32, VARINT_TAG_U64, VARINT_TAG_U128, 0xff] {
            let mut buf = vec![bad_tag];
            buf.extend_from_slice(&[0u8; 16]);
            let mut d = buf.as_slice();
            assert_eq!(read_varint_u16(&mut d), Err(DeserializeError::InvalidVarint));
        }

        // Truncated input fails with UnexpectedEof.
        assert_eq!(read_varint_u16(&mut [].as_slice()), Err(DeserializeError::UnexpectedEof));
        assert_eq!(
            read_varint_u16(&mut [VARINT_TAG_U16, 1].as_slice()),
            Err(DeserializeError::UnexpectedEof)
        );
    }

    #[test]
    fn test_read_varint_u32() {
        for val in [0u32, 1, 250, 251, u16::MAX as u32, u16::MAX as u32 + 1, 0x1234_5678, u32::MAX]
        {
            let mut buf = Vec::new();
            write_varint_u32(&mut buf, val).unwrap();
            let mut d = buf.as_slice();
            assert_eq!(read_varint_u32(&mut d).unwrap(), val);
            assert_eq!(d.remaining(), 0);
        }

        for bad_tag in [VARINT_TAG_U64, VARINT_TAG_U128, 0xff] {
            let mut buf = vec![bad_tag];
            buf.extend_from_slice(&[0u8; 16]);
            let mut d = buf.as_slice();
            assert_eq!(read_varint_u32(&mut d), Err(DeserializeError::InvalidVarint));
        }

        assert_eq!(
            read_varint_u32(&mut [VARINT_TAG_U32, 1, 2, 3].as_slice()),
            Err(DeserializeError::UnexpectedEof)
        );
    }

    #[test]
    fn test_read_varint_u64() {
        for val in [
            0u64,
            1,
            250,
            251,
            u16::MAX as u64,
            u16::MAX as u64 + 1,
            u32::MAX as u64,
            u32::MAX as u64 + 1,
            0x0102_0304_0506_0708,
            u64::MAX,
        ] {
            let mut buf = Vec::new();
            write_varint_u64(&mut buf, val).unwrap();
            let mut d = buf.as_slice();
            assert_eq!(read_varint_u64(&mut d).unwrap(), val);
            assert_eq!(d.remaining(), 0);
        }

        for bad_tag in [VARINT_TAG_U128, 0xff] {
            let mut buf = vec![bad_tag];
            buf.extend_from_slice(&[0u8; 16]);
            let mut d = buf.as_slice();
            assert_eq!(read_varint_u64(&mut d), Err(DeserializeError::InvalidVarint));
        }

        assert_eq!(
            read_varint_u64(&mut [VARINT_TAG_U64, 1, 2, 3, 4, 5, 6, 7].as_slice()),
            Err(DeserializeError::UnexpectedEof)
        );
    }

    #[test]
    fn test_read_varint_u128() {
        for val in [
            0u128,
            1,
            250,
            251,
            u16::MAX as u128,
            u32::MAX as u128,
            u64::MAX as u128,
            u64::MAX as u128 + 1,
            (1u128 << 96) | 0x1234_5678,
            u128::MAX,
        ] {
            let mut buf = Vec::new();
            write_varint_u128(&mut buf, val).unwrap();
            let mut d = buf.as_slice();
            assert_eq!(read_varint_u128(&mut d).unwrap(), val);
            assert_eq!(d.remaining(), 0);
        }

        let mut bad_buf = vec![0xffu8];
        bad_buf.extend_from_slice(&[0u8; 16]);
        assert_eq!(read_varint_u128(&mut bad_buf.as_slice()), Err(DeserializeError::InvalidVarint));
        assert_eq!(
            read_varint_u128(&mut [VARINT_TAG_U128; 16].as_slice()),
            Err(DeserializeError::UnexpectedEof)
        );
    }
}
