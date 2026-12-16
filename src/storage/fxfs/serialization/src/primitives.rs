// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! [`FxfsSerialization`] implementations for primitive scalar types.
//!
//! # Encoding Summary
//! To match `bincode` (`DefaultOptions`):
//! - `bool` is encoded as a single byte (`0` for `false`, `1` for `true`; any other byte fails with
//!   [`DeserializeError::InvalidBool`]).
//! - `u8` and `i8` are encoded as a single raw byte.
//! - `u16`, `u32`, `u64`, and `u128` are encoded using `bincode` variable-length integer encoding
//!   (see [`crate::varint`]).
//! - `i16`, `i32`, `i64`, and `i128` are zigzag-encoded into their unsigned counterparts and then
//!   written as varints.
//! - `usize` and `isize` are widened to `u64` and `i64` (zigzag) varints so that the on-disk wire
//!   format is independent of the target pointer width.
//! - `f32` and `f64` are encoded as fixed 4-byte and 8-byte little-endian IEEE 754 bit patterns.
//! - [`NonZeroU64`] is encoded as a `u64` varint and rejects `0` during deserialization with
//!   [`DeserializeError::InvalidNonZero`].

use crate::error::{DeserializeError, SerializeError};
use crate::reader::Reader;
use crate::varint::{
    read_varint_u16, read_varint_u32, read_varint_u64, read_varint_u128, varint_u16_size,
    varint_u32_size, varint_u64_size, varint_u128_size, write_varint_u16, write_varint_u32,
    write_varint_u64, write_varint_u128, zigzag_decode_i16, zigzag_decode_i32, zigzag_decode_i64,
    zigzag_decode_i128, zigzag_encode_i16, zigzag_encode_i32, zigzag_encode_i64,
    zigzag_encode_i128,
};
use crate::writer::Writer;
use crate::{FxfsSerialization, SerializedSizeBounds};
use std::num::NonZeroU64;

impl FxfsSerialization for bool {
    const SERIALIZED_SIZE_BOUNDS: SerializedSizeBounds = SerializedSizeBounds::fixed(1);

    #[inline(always)]
    fn serialize_into<W: Writer>(&self, writer: &mut W) -> Result<(), SerializeError> {
        u8::from(*self).serialize_into(writer)
    }

    #[inline(always)]
    fn deserialize_from<R: Reader>(reader: &mut R) -> Result<Self, DeserializeError> {
        match u8::deserialize_from(reader)? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(DeserializeError::InvalidBool),
        }
    }

    #[inline(always)]
    fn serialized_size(&self) -> u64 {
        1
    }

    fn fingerprint() -> String {
        "bool".to_owned()
    }
}

impl FxfsSerialization for u8 {
    const SERIALIZED_SIZE_BOUNDS: SerializedSizeBounds = SerializedSizeBounds::fixed(1);

    #[inline(always)]
    fn serialize_into<W: Writer>(&self, writer: &mut W) -> Result<(), SerializeError> {
        writer.write_bytes(&[*self])
    }

    #[inline(always)]
    fn deserialize_from<R: Reader>(reader: &mut R) -> Result<Self, DeserializeError> {
        reader.read_byte_array::<1>().map(|[b]| b)
    }

    #[inline(always)]
    fn serialized_size(&self) -> u64 {
        1
    }

    fn fingerprint() -> String {
        "u8".to_owned()
    }

    #[inline(always)]
    fn serialize_slice<const MIN_LEN: usize, const MAX_LEN: usize, W: Writer>(
        slice: &[Self],
        writer: &mut W,
    ) -> Result<(), SerializeError> {
        crate::bounded::write_len::<MIN_LEN, MAX_LEN, _>(slice.len(), writer)?;
        writer.write_bytes(slice)
    }

    #[inline(always)]
    fn deserialize_vec<const MIN_LEN: usize, const MAX_LEN: usize, R: Reader>(
        reader: &mut R,
    ) -> Result<Vec<Self>, DeserializeError> {
        let len = crate::bounded::read_len::<MIN_LEN, MAX_LEN, _>(reader)?;
        reader.read_bytes(len)
    }
}

impl FxfsSerialization for i8 {
    const SERIALIZED_SIZE_BOUNDS: SerializedSizeBounds = SerializedSizeBounds::fixed(1);

    #[inline(always)]
    fn serialize_into<W: Writer>(&self, writer: &mut W) -> Result<(), SerializeError> {
        (*self as u8).serialize_into(writer)
    }

    #[inline(always)]
    fn deserialize_from<R: Reader>(reader: &mut R) -> Result<Self, DeserializeError> {
        Ok(u8::deserialize_from(reader)? as i8)
    }

    #[inline(always)]
    fn serialized_size(&self) -> u64 {
        1
    }

    fn fingerprint() -> String {
        "i8".to_owned()
    }
}

/// Implements [`FxfsSerialization`] for unsigned integer types (`u16`, `u32`, `u64`, `u128`) using
/// variable-length integer encoding.
macro_rules! impl_unsigned_varint {
    ($(($t:ty, $write:ident, $read:ident, $size:ident)),* $(,)?) => {
        $(
            impl FxfsSerialization for $t {
                const SERIALIZED_SIZE_BOUNDS: SerializedSizeBounds =
                    SerializedSizeBounds::bounded(1, 1 + std::mem::size_of::<$t>());

                #[inline(always)]
                fn serialize_into<W: Writer>(&self, writer: &mut W) -> Result<(), SerializeError> {
                    $write(writer, *self)
                }

                #[inline(always)]
                fn deserialize_from<R: Reader>(
                    reader: &mut R,
                ) -> Result<Self, DeserializeError> {
                    $read(reader)
                }

                #[inline(always)]
                fn serialized_size(&self) -> u64 {
                    $size(*self)
                }

                fn fingerprint() -> String {
                    stringify!($t).to_owned()
                }
            }
        )*
    };
}

impl_unsigned_varint!(
    (u16, write_varint_u16, read_varint_u16, varint_u16_size),
    (u32, write_varint_u32, read_varint_u32, varint_u32_size),
    (u64, write_varint_u64, read_varint_u64, varint_u64_size),
    (u128, write_varint_u128, read_varint_u128, varint_u128_size),
);

/// Implements [`FxfsSerialization`] for signed integer types (`i16`, `i32`, `i64`, `i128`) using
/// zigzag + variable-length integer encoding.
macro_rules! impl_signed_varint {
    ($(($t:ty, $write:ident, $read:ident, $size:ident, $enc:ident, $dec:ident)),* $(,)?) => {
        $(
            impl FxfsSerialization for $t {
                const SERIALIZED_SIZE_BOUNDS: SerializedSizeBounds =
                    SerializedSizeBounds::bounded(1, 1 + std::mem::size_of::<$t>());

                #[inline(always)]
                fn serialize_into<W: Writer>(&self, writer: &mut W) -> Result<(), SerializeError> {
                    $write(writer, $enc(*self))
                }

                #[inline(always)]
                fn deserialize_from<R: Reader>(
                    reader: &mut R,
                ) -> Result<Self, DeserializeError> {
                    Ok($dec($read(reader)?))
                }

                #[inline(always)]
                fn serialized_size(&self) -> u64 {
                    $size($enc(*self))
                }

                fn fingerprint() -> String {
                    stringify!($t).to_owned()
                }
            }
        )*
    };
}

impl_signed_varint!(
    (i16, write_varint_u16, read_varint_u16, varint_u16_size, zigzag_encode_i16, zigzag_decode_i16),
    (i32, write_varint_u32, read_varint_u32, varint_u32_size, zigzag_encode_i32, zigzag_decode_i32),
    (i64, write_varint_u64, read_varint_u64, varint_u64_size, zigzag_encode_i64, zigzag_decode_i64),
    (
        i128,
        write_varint_u128,
        read_varint_u128,
        varint_u128_size,
        zigzag_encode_i128,
        zigzag_decode_i128
    ),
);

// `usize` is always serialized as a 64-bit unsigned varint (matching `bincode`) so that the wire
// format does not depend on the target architecture's pointer width.
impl FxfsSerialization for usize {
    const SERIALIZED_SIZE_BOUNDS: SerializedSizeBounds = u64::SERIALIZED_SIZE_BOUNDS;

    #[inline(always)]
    fn serialize_into<W: Writer>(&self, writer: &mut W) -> Result<(), SerializeError> {
        (*self as u64).serialize_into(writer)
    }

    #[inline(always)]
    fn deserialize_from<R: Reader>(reader: &mut R) -> Result<Self, DeserializeError> {
        let v = u64::deserialize_from(reader)?;
        usize::try_from(v).map_err(|_| DeserializeError::Overflow)
    }

    #[inline(always)]
    fn serialized_size(&self) -> u64 {
        (*self as u64).serialized_size()
    }

    fn fingerprint() -> String {
        "usize".to_owned()
    }
}

// `isize` is always serialized as a 64-bit zigzag-encoded varint (matching `bincode`) so that the
// wire format does not depend on the target architecture's pointer width.
impl FxfsSerialization for isize {
    const SERIALIZED_SIZE_BOUNDS: SerializedSizeBounds = i64::SERIALIZED_SIZE_BOUNDS;

    #[inline(always)]
    fn serialize_into<W: Writer>(&self, writer: &mut W) -> Result<(), SerializeError> {
        (*self as i64).serialize_into(writer)
    }

    #[inline(always)]
    fn deserialize_from<R: Reader>(reader: &mut R) -> Result<Self, DeserializeError> {
        let v = i64::deserialize_from(reader)?;
        isize::try_from(v).map_err(|_| DeserializeError::Overflow)
    }

    #[inline(always)]
    fn serialized_size(&self) -> u64 {
        (*self as i64).serialized_size()
    }

    fn fingerprint() -> String {
        "isize".to_owned()
    }
}

/// Implements [`FxfsSerialization`] for IEEE 754 floating-point types (`f32`, `f64`) using fixed
/// little-endian byte encoding.
macro_rules! impl_float {
    ($($t:ty),* $(,)?) => {
        $(
            impl FxfsSerialization for $t {
                const SERIALIZED_SIZE_BOUNDS: SerializedSizeBounds =
                    SerializedSizeBounds::fixed(std::mem::size_of::<$t>());

                #[inline(always)]
                fn serialize_into<W: Writer>(&self, writer: &mut W) -> Result<(), SerializeError> {
                    writer.write_bytes(&self.to_le_bytes())
                }

                #[inline(always)]
                fn deserialize_from<R: Reader>(
                    reader: &mut R,
                ) -> Result<Self, DeserializeError> {
                    let bytes = reader.read_byte_array::<{ std::mem::size_of::<$t>() }>()?;
                    Ok(<$t>::from_le_bytes(bytes))
                }

                #[inline(always)]
                fn serialized_size(&self) -> u64 {
                    std::mem::size_of::<$t>() as u64
                }

                fn fingerprint() -> String {
                    stringify!($t).to_owned()
                }
            }
        )*
    };
}

impl_float!(f32, f64);

impl FxfsSerialization for NonZeroU64 {
    const SERIALIZED_SIZE_BOUNDS: SerializedSizeBounds = u64::SERIALIZED_SIZE_BOUNDS;
    #[inline(always)]
    fn serialize_into<W: Writer>(&self, writer: &mut W) -> Result<(), SerializeError> {
        self.get().serialize_into(writer)
    }

    #[inline(always)]
    fn deserialize_from<R: Reader>(reader: &mut R) -> Result<Self, DeserializeError> {
        let v = u64::deserialize_from(reader)?;
        NonZeroU64::new(v).ok_or(DeserializeError::InvalidNonZero)
    }

    #[inline(always)]
    fn serialized_size(&self) -> u64 {
        self.get().serialized_size()
    }

    fn fingerprint() -> String {
        "NonZeroU64".to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deserialize_from;
    use crate::tests::assert_roundtrip;
    use crate::varint::{VARINT_TAG_U16, VARINT_TAG_U32, VARINT_TAG_U64, VARINT_TAG_U128};

    #[test]
    fn test_bool() {
        assert_eq!(assert_roundtrip(&false, "bool"), vec![0]);
        assert_eq!(assert_roundtrip(&true, "bool"), vec![1]);

        for invalid in 2u8..=255u8 {
            assert_eq!(
                deserialize_from::<bool, _>(&mut [invalid].as_slice()),
                Err(DeserializeError::InvalidBool)
            );
        }
    }

    #[test]
    fn test_u8_and_i8() {
        for v in 0u8..=255u8 {
            assert_eq!(assert_roundtrip(&v, "u8"), vec![v]);
        }
        for v in i8::MIN..=i8::MAX {
            assert_eq!(assert_roundtrip(&v, "i8"), vec![v as u8]);
        }
    }

    #[test]
    fn test_unsigned_integers() {
        for v in [0u16, 1, 250, 251, 252, 1024, u16::MAX] {
            assert_roundtrip(&v, "u16");
        }
        for v in [0u32, 1, 250, 251, u16::MAX as u32, u16::MAX as u32 + 1, 0x0102_0304, u32::MAX] {
            assert_roundtrip(&v, "u32");
        }
        for v in [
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
            assert_roundtrip(&v, "u64");
        }
        for v in [
            0u128,
            1,
            250,
            251,
            u16::MAX as u128,
            u32::MAX as u128,
            u64::MAX as u128,
            u64::MAX as u128 + 1,
            (1u128 << 96) + 0x1234_5678,
            u128::MAX,
        ] {
            assert_roundtrip(&v, "u128");
        }
        for v in [0usize, 1, 250, 251, u16::MAX as usize, u32::MAX as usize, usize::MAX] {
            assert_roundtrip(&v, "usize");
        }

        // Invalid varint tags for narrower integer types
        assert_eq!(
            deserialize_from::<u16, _>(&mut [VARINT_TAG_U32, 0, 0, 1, 0].as_slice()),
            Err(DeserializeError::InvalidVarint)
        );
        assert_eq!(
            deserialize_from::<u32, _>(&mut [VARINT_TAG_U64, 0, 0, 0, 0, 1, 0, 0, 0].as_slice()),
            Err(DeserializeError::InvalidVarint)
        );
        assert_eq!(
            deserialize_from::<u64, _>(&mut [VARINT_TAG_U128; 17].as_slice()),
            Err(DeserializeError::InvalidVarint)
        );
        assert_eq!(
            deserialize_from::<u128, _>(&mut [0xffu8; 17].as_slice()),
            Err(DeserializeError::InvalidVarint)
        );
    }

    #[test]
    fn test_signed_integers() {
        // Small negative numbers use 1 byte due to zigzag encoding (-1 -> 1, 1 -> 2, -125 -> 249, 125 -> 250).
        assert_eq!(assert_roundtrip(&0i64, "i64"), vec![0]);
        assert_eq!(assert_roundtrip(&-1i64, "i64"), vec![1]);
        assert_eq!(assert_roundtrip(&1i64, "i64"), vec![2]);
        assert_eq!(assert_roundtrip(&-125i64, "i64"), vec![249]);
        assert_eq!(assert_roundtrip(&125i64, "i64"), vec![250]);
        assert_eq!(assert_roundtrip(&-126i64, "i64"), vec![VARINT_TAG_U16, 251, 0]);

        for v in [i16::MIN, i16::MIN + 1, -256, -126, -125, -1, 0, 1, 125, 126, 256, i16::MAX] {
            assert_roundtrip(&v, "i16");
        }
        for v in [
            i32::MIN,
            i16::MIN as i32 - 1,
            i16::MIN as i32,
            -126,
            -125,
            -1,
            0,
            1,
            125,
            126,
            i16::MAX as i32,
            i16::MAX as i32 + 1,
            i32::MAX,
        ] {
            assert_roundtrip(&v, "i32");
        }
        for v in [
            i64::MIN,
            i32::MIN as i64 - 1,
            i32::MIN as i64,
            -126,
            -125,
            -1,
            0,
            1,
            125,
            126,
            i32::MAX as i64,
            i32::MAX as i64 + 1,
            i64::MAX,
        ] {
            assert_roundtrip(&v, "i64");
        }
        for v in [
            i128::MIN,
            i64::MIN as i128 - 1,
            i64::MIN as i128,
            -126,
            -125,
            -1,
            0,
            1,
            125,
            126,
            i64::MAX as i128,
            i64::MAX as i128 + 1,
            i128::MAX,
        ] {
            assert_roundtrip(&v, "i128");
        }
        for v in [isize::MIN, i32::MIN as isize, -126, -125, -1, 0, 1, 125, 126, isize::MAX] {
            assert_roundtrip(&v, "isize");
        }
    }

    #[test]
    fn test_floats() {
        for v in [
            0.0f32,
            -0.0f32,
            1.0f32,
            -1.0f32,
            std::f32::consts::PI,
            f32::MIN,
            f32::MAX,
            f32::MIN_POSITIVE,
            f32::EPSILON,
            f32::INFINITY,
            f32::NEG_INFINITY,
        ] {
            let bytes = assert_roundtrip(&v, "f32");
            assert_eq!(bytes, v.to_le_bytes());
            // Verify bit-exact roundtrip (IEEE 754 PartialEq considers -0.0 == 0.0).
            let decoded: f32 = deserialize_from(bytes.as_slice()).unwrap();
            assert_eq!(decoded.to_bits(), v.to_bits());
        }

        // NaN bit patterns cannot use `assert_roundtrip` because `NaN != NaN`.
        for v in [f32::NAN, -f32::NAN, f32::from_bits(0x7fc0_1234)] {
            let mut buf = Vec::new();
            v.serialize_into(&mut buf).unwrap();
            assert_eq!(v.serialized_size(), 4);
            assert_eq!(buf, v.to_le_bytes());
            let decoded: f32 = deserialize_from(buf.as_slice()).unwrap();
            assert_eq!(decoded.to_bits(), v.to_bits());
        }

        for v in [
            0.0f64,
            -0.0f64,
            1.0f64,
            -1.0f64,
            std::f64::consts::PI,
            f64::MIN,
            f64::MAX,
            f64::MIN_POSITIVE,
            f64::EPSILON,
            f64::INFINITY,
            f64::NEG_INFINITY,
        ] {
            let bytes = assert_roundtrip(&v, "f64");
            assert_eq!(bytes, v.to_le_bytes());
            // Verify bit-exact roundtrip (IEEE 754 PartialEq considers -0.0 == 0.0).
            let decoded: f64 = deserialize_from(bytes.as_slice()).unwrap();
            assert_eq!(decoded.to_bits(), v.to_bits());
        }

        // NaN bit patterns cannot use `assert_roundtrip` because `NaN != NaN`.
        for v in [f64::NAN, -f64::NAN, f64::from_bits(0x7ff8_1234_5678_9abc)] {
            let mut buf = Vec::new();
            v.serialize_into(&mut buf).unwrap();
            assert_eq!(v.serialized_size(), 8);
            assert_eq!(buf, v.to_le_bytes());
            let decoded: f64 = deserialize_from(buf.as_slice()).unwrap();
            assert_eq!(decoded.to_bits(), v.to_bits());
        }
    }

    #[test]
    fn test_nonzero_u64() {
        for v in [1u64, 2, 250, 251, u16::MAX as u64, u32::MAX as u64, u64::MAX] {
            let nz = NonZeroU64::new(v).unwrap();
            assert_roundtrip(&nz, "NonZeroU64");
        }

        assert_eq!(
            deserialize_from::<NonZeroU64, _>(&mut [0u8].as_slice()),
            Err(DeserializeError::InvalidNonZero)
        );
    }

    #[test]
    fn test_primitive_size_bounds() {
        assert_eq!(bool::SERIALIZED_SIZE_BOUNDS, SerializedSizeBounds::fixed(1));
        assert_eq!(u8::SERIALIZED_SIZE_BOUNDS, SerializedSizeBounds::fixed(1));
        assert_eq!(i8::SERIALIZED_SIZE_BOUNDS, SerializedSizeBounds::fixed(1));

        assert_eq!(u16::SERIALIZED_SIZE_BOUNDS, SerializedSizeBounds::bounded(1, 3));
        assert_eq!(i16::SERIALIZED_SIZE_BOUNDS, SerializedSizeBounds::bounded(1, 3));

        assert_eq!(u32::SERIALIZED_SIZE_BOUNDS, SerializedSizeBounds::bounded(1, 5));
        assert_eq!(i32::SERIALIZED_SIZE_BOUNDS, SerializedSizeBounds::bounded(1, 5));

        assert_eq!(u64::SERIALIZED_SIZE_BOUNDS, SerializedSizeBounds::bounded(1, 9));
        assert_eq!(i64::SERIALIZED_SIZE_BOUNDS, SerializedSizeBounds::bounded(1, 9));
        assert_eq!(usize::SERIALIZED_SIZE_BOUNDS, SerializedSizeBounds::bounded(1, 9));
        assert_eq!(isize::SERIALIZED_SIZE_BOUNDS, SerializedSizeBounds::bounded(1, 9));
        assert_eq!(NonZeroU64::SERIALIZED_SIZE_BOUNDS, SerializedSizeBounds::bounded(1, 9));

        assert_eq!(u128::SERIALIZED_SIZE_BOUNDS, SerializedSizeBounds::bounded(1, 17));
        assert_eq!(i128::SERIALIZED_SIZE_BOUNDS, SerializedSizeBounds::bounded(1, 17));

        assert_eq!(f32::SERIALIZED_SIZE_BOUNDS, SerializedSizeBounds::fixed(4));
        assert_eq!(f64::SERIALIZED_SIZE_BOUNDS, SerializedSizeBounds::fixed(8));
    }
}
