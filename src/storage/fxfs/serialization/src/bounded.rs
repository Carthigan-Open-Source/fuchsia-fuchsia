// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Length-bounded serialization and deserialization
//! (`#[fxfs_serialize(min_length = ..., max_length = ...)]`).
//!
//! Annotating a variable-length field (`String`, `Vec<T>`, `Box<[T]>`, or any custom type
//! implementing [`BoundedLength`]) with `min_length` and/or `max_length` enforces
//! `MIN_LEN <= len <= MAX_LEN` during serialization and deserialization while preserving the
//! standard varint wire format and recording the bounds in the structural fingerprint
//! (`Bounded<T,MIN..=MAX>`, `Bounded<T,MIN..>`, or `Bounded<T,..=MAX>`).
//!
//! Enforcing compile-time `MIN_LEN` / `MAX_LEN` bounds:
//! - Rejects corrupted or out-of-range lengths with [`DeserializeError::InvalidLength`] before
//!   allocating or reading payload bytes, and rejects invalid writes with
//!   [`SerializeError::InvalidLength`].
//! - Tightens [`SerializedSizeBounds`] on both ends (raising `min()` when `MIN_LEN > 0`, and
//!   providing a finite `max()` when `MAX_LEN < usize::MAX` and the element type is bounded).
//! - Records the length bounds in the type fingerprint so tightening or loosening bounds on a
//!   versioned on-disk type is caught by golden fingerprint tests.
//! - Lets varint length decoding skip wider tag arms (`u32`/`u64`) and check `MIN_LEN <= b0 < 251`
//!   in a single unsigned range comparison on the common 1-byte varint path.

use crate::error::{DeserializeError, SerializeError};
use crate::reader::Reader;
use crate::varint::{
    VARINT_TAG_U16, VARINT_TAG_U32, VARINT_TAG_U64, varint_u64_size, write_varint_u16,
    write_varint_u32, write_varint_u64,
};
use crate::writer::Writer;
use crate::{FxfsSerialization, SerializedSizeBounds};

/// Trait for variable-length types that support enforcing compile-time minimum and maximum length
/// bounds via `#[fxfs_serialize(min_length = ..., max_length = ...)]`.
///
/// Length is measured in bytes for string types and in elements for sequence types (matching
/// `.len()`). Wire encoding stays identical to [`FxfsSerialization`] (varint length prefix), and
/// bounded fields wrap [`FxfsSerialization::fingerprint`] via [`format_fingerprint`].
pub trait BoundedLength: FxfsSerialization {
    /// Serialized size bounds of a single element (or a single byte for string types).
    const ELEMENT_SERIALIZED_SIZE_BOUNDS: SerializedSizeBounds;

    /// Serializes `self` into `writer` while enforcing `MIN_LEN <= len <= MAX_LEN`.
    ///
    /// # Errors
    ///
    /// Returns [`SerializeError::InvalidLength`] if `self`'s length is outside `MIN_LEN..=MAX_LEN`,
    /// or any underlying [`SerializeError`] from writing to `writer`.
    fn serialize_bounded<const MIN_LEN: usize, const MAX_LEN: usize, W: Writer>(
        &self,
        writer: &mut W,
    ) -> Result<(), SerializeError>;

    /// Deserializes `Self` from `reader` while enforcing `MIN_LEN <= len <= MAX_LEN`.
    ///
    /// # Errors
    ///
    /// Returns [`DeserializeError::InvalidLength`] if the decoded length is outside
    /// `MIN_LEN..=MAX_LEN`, or any underlying [`DeserializeError`] from decoding the length or
    /// payload.
    fn deserialize_bounded<const MIN_LEN: usize, const MAX_LEN: usize, R: Reader>(
        reader: &mut R,
    ) -> Result<Self, DeserializeError>;
}

/// Writes a sequence or string length `len` as a canonical `bincode` varint while enforcing
/// `MIN_LEN <= len <= MAX_LEN`.
///
/// Specializes the varint encoder on `MAX_LEN` at compile time so wider integer arms are omitted
/// when `MAX_LEN` is small.
///
/// # Errors
///
/// Returns [`SerializeError::InvalidLength`] if `len < MIN_LEN || len > MAX_LEN`, or any
/// underlying [`SerializeError`] from writing to `writer`.
#[inline(always)]
pub fn write_len<const MIN_LEN: usize, const MAX_LEN: usize, W: Writer>(
    len: usize,
    writer: &mut W,
) -> Result<(), SerializeError> {
    const {
        assert!(MIN_LEN <= MAX_LEN, "fxfs_serialize min_length must be <= max_length");
    }
    if MIN_LEN == 0 && MAX_LEN == usize::MAX {
        return len.serialize_into(writer);
    }
    if len < MIN_LEN || len > MAX_LEN {
        return Err(SerializeError::InvalidLength);
    }
    if MAX_LEN < VARINT_TAG_U16 as usize {
        (len as u8).serialize_into(writer)
    } else if MAX_LEN <= u16::MAX as usize {
        write_varint_u16(writer, len as u16)
    } else if MAX_LEN <= u32::MAX as usize {
        write_varint_u32(writer, len as u32)
    } else {
        write_varint_u64(writer, len as u64)
    }
}

/// Reads a varint length prefix from `reader` while enforcing `MIN_LEN <= len <= MAX_LEN`.
///
/// Note: Like `varint::read_varint_u16`/`read_varint_u32`, canonical varint tags that can only
/// represent values strictly greater than `MAX_LEN` (for example, `VARINT_TAG_U32` when
/// `MAX_LEN <= u16::MAX`, or `VARINT_TAG_U16` when `MAX_LEN < 251`) are rejected immediately with
/// [`DeserializeError::InvalidLength`] without decoding wider varint arms.
///
/// # Errors
///
/// Returns [`DeserializeError::InvalidLength`] if the decoded length is outside
/// `MIN_LEN..=MAX_LEN`, [`DeserializeError::InvalidVarint`] on an unrecognized tag byte, or
/// [`DeserializeError::UnexpectedEof`] if `reader` ends prematurely.
#[inline(always)]
pub fn read_len<const MIN_LEN: usize, const MAX_LEN: usize, R: Reader>(
    reader: &mut R,
) -> Result<usize, DeserializeError> {
    const {
        assert!(MIN_LEN <= MAX_LEN, "fxfs_serialize min_length must be <= max_length");
    }
    if MIN_LEN == 0 && MAX_LEN == usize::MAX {
        return usize::deserialize_from(reader);
    }
    let b0 = u8::deserialize_from(reader)?;
    let single_byte_max = const {
        let max_single = (VARINT_TAG_U16 - 1) as usize;
        if MAX_LEN < max_single { MAX_LEN } else { max_single }
    };
    if (b0 as usize) >= MIN_LEN && (b0 as usize) <= single_byte_max {
        return Ok(b0 as usize);
    }
    let len = match b0 {
        VARINT_TAG_U16 if MAX_LEN >= VARINT_TAG_U16 as usize => {
            u16::from_le_bytes(reader.read_byte_array::<2>()?) as usize
        }
        VARINT_TAG_U32 if MAX_LEN > u16::MAX as usize => {
            u32::from_le_bytes(reader.read_byte_array::<4>()?) as usize
        }
        VARINT_TAG_U64 if MAX_LEN > u32::MAX as usize => {
            let v = u64::from_le_bytes(reader.read_byte_array::<8>()?);
            usize::try_from(v).map_err(|_| DeserializeError::Overflow)?
        }
        0..=VARINT_TAG_U64 => return Err(DeserializeError::InvalidLength),
        _ => return Err(DeserializeError::InvalidVarint),
    };
    if len < MIN_LEN || len > MAX_LEN {
        return Err(DeserializeError::InvalidLength);
    }
    Ok(len)
}

/// Reads a collection element count prefix while enforcing `MIN_LEN <= len <= MAX_LEN` and
/// verifying that at least `len * T::SERIALIZED_SIZE_BOUNDS.min()` bytes remain in `reader`.
///
/// Rejects element types with `min() == 0` at compile time via a `const` assertion so every
/// element consumes at least 1 wire byte and remaining input always bounds the element count
/// against corrupt length prefixes. Maps pass `(K, V)` as `T` so entries where one side is
/// zero-wire-byte (such as `BTreeMap<u64, ()>`) remain allowed while zero-byte entries are
/// rejected.
#[inline(always)]
pub(crate) fn read_collection_len<
    T: FxfsSerialization,
    const MIN_LEN: usize,
    const MAX_LEN: usize,
    R: Reader,
>(
    reader: &mut R,
) -> Result<usize, DeserializeError> {
    const {
        assert!(
            T::SERIALIZED_SIZE_BOUNDS.min() > 0,
            "cannot deserialize collections whose elements can serialize to 0 bytes",
        );
    }
    let len = read_len::<MIN_LEN, MAX_LEN, _>(reader)?;
    let min_bytes =
        len.checked_mul(T::SERIALIZED_SIZE_BOUNDS.min()).ok_or(DeserializeError::UnexpectedEof)?;
    if min_bytes > reader.remaining() {
        return Err(DeserializeError::UnexpectedEof);
    }
    Ok(len)
}

/// Returns the compile-time [`SerializedSizeBounds`] for a varint-length-prefixed sequence of
/// `MIN_LEN..=MAX_LEN` elements whose individual serialized size bounds are `elem_bounds`.
///
/// The lower bound is `varint_size(MIN_LEN) + elem_bounds.min() * MIN_LEN`. If `MAX_LEN == 0`, the
/// upper bound is `varint_size(0)` (`1`) even when `elem_bounds` is unbounded. Otherwise, if
/// `MAX_LEN < usize::MAX`, `elem_bounds` has a finite maximum, and `elem_max * MAX_LEN` does not
/// overflow `usize`, the upper bound is `varint_size(MAX_LEN) + elem_max * MAX_LEN`; otherwise it
/// remains unbounded.
pub(crate) const fn sequence_size_bounds<const MIN_LEN: usize, const MAX_LEN: usize>(
    elem_bounds: SerializedSizeBounds,
) -> SerializedSizeBounds {
    const {
        assert!(MIN_LEN <= MAX_LEN, "fxfs_serialize min_length must be <= max_length");
    }
    let len_bounds = SerializedSizeBounds::bounded(
        varint_u64_size(MIN_LEN as u64) as usize,
        varint_u64_size(MAX_LEN as u64) as usize,
    );
    let payload_min = elem_bounds.min().saturating_mul(MIN_LEN);
    let payload_bounds = if MAX_LEN == usize::MAX {
        SerializedSizeBounds::unbounded(payload_min)
    } else {
        match elem_bounds.mul(MAX_LEN).max() {
            Some(max) => SerializedSizeBounds::bounded(payload_min, max),
            None => SerializedSizeBounds::unbounded(payload_min),
        }
    };
    len_bounds.add(payload_bounds)
}

/// Returns the compile-time [`SerializedSizeBounds`] for a [`BoundedLength`] type `T` whose
/// length is bounded to `MIN_LEN..=MAX_LEN`.
///
/// The lower bound is `varint_size(MIN_LEN) + elem_min * MIN_LEN`. If `MAX_LEN == 0`, the upper
/// bound is `varint_size(0)` (`1`) even when `T::ELEMENT_SERIALIZED_SIZE_BOUNDS` is unbounded.
/// Otherwise, if `MAX_LEN < usize::MAX`, `T::ELEMENT_SERIALIZED_SIZE_BOUNDS` has a finite maximum,
/// and `elem_max * MAX_LEN` does not overflow `usize`, the upper bound is
/// `varint_size(MAX_LEN) + elem_max * MAX_LEN`; otherwise it remains unbounded.
pub const fn serialized_size_bounds<
    T: BoundedLength,
    const MIN_LEN: usize,
    const MAX_LEN: usize,
>() -> SerializedSizeBounds {
    sequence_size_bounds::<MIN_LEN, MAX_LEN>(T::ELEMENT_SERIALIZED_SIZE_BOUNDS)
}

/// Formats a structural fingerprint for a length-bounded sequence, string, or custom type whose
/// unbounded fingerprint is `inner` and whose length is restricted to `MIN_LEN..=MAX_LEN`.
///
/// Returns `inner` unchanged when both bounds are the unconstrained defaults (`0..=usize::MAX`);
/// otherwise wraps `inner` using Rust range syntax (`Bounded<inner,MIN..=MAX>`,
/// `Bounded<inner,MIN..>`, or `Bounded<inner,..=MAX>`).
pub fn format_fingerprint<const MIN_LEN: usize, const MAX_LEN: usize>(inner: String) -> String {
    const {
        assert!(MIN_LEN <= MAX_LEN, "fxfs_serialize min_length must be <= max_length");
    }
    match (MIN_LEN, MAX_LEN) {
        (0, usize::MAX) => inner,
        (min, usize::MAX) => format!("Bounded<{inner},{min}..>"),
        (0, max) => format!("Bounded<{inner},..={max}>"),
        (min, max) => format!("Bounded<{inner},{min}..={max}>"),
    }
}

/// Returns the structural fingerprint of `T` with length restricted to `MIN_LEN..=MAX_LEN`
/// (`Bounded<T,MIN..=MAX>`, `Bounded<T,MIN..>`, `Bounded<T,..=MAX>`, or `T` when unbounded).
pub fn fingerprint<T: BoundedLength, const MIN_LEN: usize, const MAX_LEN: usize>() -> String {
    format_fingerprint::<MIN_LEN, MAX_LEN>(T::fingerprint())
}

impl BoundedLength for String {
    const ELEMENT_SERIALIZED_SIZE_BOUNDS: SerializedSizeBounds = u8::SERIALIZED_SIZE_BOUNDS;

    #[inline(always)]
    fn serialize_bounded<const MIN_LEN: usize, const MAX_LEN: usize, W: Writer>(
        &self,
        writer: &mut W,
    ) -> Result<(), SerializeError> {
        write_len::<MIN_LEN, MAX_LEN, _>(self.len(), writer)?;
        writer.write_bytes(self.as_bytes())
    }

    #[inline(always)]
    fn deserialize_bounded<const MIN_LEN: usize, const MAX_LEN: usize, R: Reader>(
        reader: &mut R,
    ) -> Result<Self, DeserializeError> {
        let len = read_len::<MIN_LEN, MAX_LEN, _>(reader)?;
        // Copy the bytes into an owned `Vec<u8>` via `read_bytes` *before* validating UTF-8.
        // `reader` may be a `PtrByteSlice` pointing to shared memory that could be modified
        // concurrently by another process, so validating UTF-8 in place before copying would allow
        // a TOCTOU bug.
        String::from_utf8(reader.read_bytes(len)?).map_err(|_| DeserializeError::InvalidUtf8)
    }
}

impl<T: FxfsSerialization> BoundedLength for Vec<T> {
    const ELEMENT_SERIALIZED_SIZE_BOUNDS: SerializedSizeBounds = T::SERIALIZED_SIZE_BOUNDS;

    #[inline(always)]
    fn serialize_bounded<const MIN_LEN: usize, const MAX_LEN: usize, W: Writer>(
        &self,
        writer: &mut W,
    ) -> Result<(), SerializeError> {
        T::serialize_slice::<MIN_LEN, MAX_LEN, _>(self, writer)
    }

    #[inline(always)]
    fn deserialize_bounded<const MIN_LEN: usize, const MAX_LEN: usize, R: Reader>(
        reader: &mut R,
    ) -> Result<Self, DeserializeError> {
        T::deserialize_vec::<MIN_LEN, MAX_LEN, _>(reader)
    }
}

impl<T: FxfsSerialization> BoundedLength for Box<[T]> {
    const ELEMENT_SERIALIZED_SIZE_BOUNDS: SerializedSizeBounds = T::SERIALIZED_SIZE_BOUNDS;

    #[inline(always)]
    fn serialize_bounded<const MIN_LEN: usize, const MAX_LEN: usize, W: Writer>(
        &self,
        writer: &mut W,
    ) -> Result<(), SerializeError> {
        T::serialize_slice::<MIN_LEN, MAX_LEN, _>(self, writer)
    }

    #[inline(always)]
    fn deserialize_bounded<const MIN_LEN: usize, const MAX_LEN: usize, R: Reader>(
        reader: &mut R,
    ) -> Result<Self, DeserializeError> {
        Ok(T::deserialize_vec::<MIN_LEN, MAX_LEN, _>(reader)?.into_boxed_slice())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::varint::VARINT_TAG_U128;

    #[test]
    fn test_serialized_size_bounds() {
        assert_eq!(serialized_size_bounds::<String, 0, 0>(), SerializedSizeBounds::fixed(1));
        assert_eq!(
            serialized_size_bounds::<String, 0, 250>(),
            SerializedSizeBounds::bounded(1, 251)
        );
        assert_eq!(
            serialized_size_bounds::<String, 1, 255>(),
            SerializedSizeBounds::bounded(2, 258)
        );
        assert_eq!(
            serialized_size_bounds::<Vec<u8>, 16, 255>(),
            SerializedSizeBounds::bounded(17, 258)
        );
        assert_eq!(
            serialized_size_bounds::<Vec<u8>, 0, 256>(),
            SerializedSizeBounds::bounded(1, 259)
        );
        assert_eq!(
            serialized_size_bounds::<Box<[u8]>, 1, 4095>(),
            SerializedSizeBounds::bounded(2, 4098)
        );
        assert_eq!(
            serialized_size_bounds::<Vec<u8>, 300, 400>(),
            SerializedSizeBounds::bounded(303, 403)
        );
        assert_eq!(
            serialized_size_bounds::<String, 1, { usize::MAX }>(),
            SerializedSizeBounds::unbounded(2)
        );
        assert_eq!(
            serialized_size_bounds::<Vec<u64>, 2, 10>(),
            SerializedSizeBounds::bounded(1 + 2, 1 + 90)
        );
        assert_eq!(
            serialized_size_bounds::<Vec<String>, 1, 10>(),
            SerializedSizeBounds::unbounded(2)
        );
        assert_eq!(serialized_size_bounds::<Vec<String>, 0, 0>(), SerializedSizeBounds::fixed(1));
    }

    #[test]
    fn test_read_write_len_thresholds() {
        fn assert_len_bounds<const MIN: usize, const MAX: usize>(
            valid: &[usize],
            invalid: &[usize],
        ) {
            for &len in valid {
                let mut buf = Vec::new();
                write_len::<MIN, MAX, _>(len, &mut buf).unwrap();
                let mut expected = Vec::new();
                len.serialize_into(&mut expected).unwrap();
                assert_eq!(buf, expected);
                let mut slice = buf.as_slice();
                assert_eq!(read_len::<MIN, MAX, _>(&mut slice).unwrap(), len);
                assert!(slice.is_empty());
            }
            for &bad in invalid {
                assert_eq!(
                    write_len::<MIN, MAX, _>(bad, &mut Vec::new()),
                    Err(SerializeError::InvalidLength)
                );
                let mut buf = Vec::new();
                bad.serialize_into(&mut buf).unwrap();
                assert_eq!(
                    read_len::<MIN, MAX, _>(&mut buf.as_slice()),
                    Err(DeserializeError::InvalidLength)
                );
            }
            assert_eq!(
                read_len::<MIN, MAX, _>(&mut [VARINT_TAG_U128].as_slice()),
                Err(DeserializeError::InvalidVarint)
            );
            assert_eq!(
                read_len::<MIN, MAX, _>(&mut [0xff].as_slice()),
                Err(DeserializeError::InvalidVarint)
            );
        }

        // 0..=0 (only empty length permitted)
        assert_len_bounds::<0, 0>(&[0], &[1, 250, 251, 70_000, u64::MAX as usize]);

        // 1 <= len <= 100 (MAX_LEN < 251)
        assert_len_bounds::<1, 100>(&[1, 50, 100], &[0, 101, 250, 251, 70_000]);

        // 1 <= len <= 255 (251 <= MAX_LEN <= u16::MAX)
        assert_len_bounds::<1, 255>(&[1, 250, 251, 255], &[0, 256, 70_000, u64::MAX as usize]);
        // Non-canonical u16 varint encoding 0 is also rejected when MIN_LEN = 1.
        assert_eq!(
            read_len::<1, 255, _>(&mut [VARINT_TAG_U16, 0, 0].as_slice()),
            Err(DeserializeError::InvalidLength)
        );

        // MIN_LEN >= 251 (no single-byte valid values)
        assert_len_bounds::<300, 400>(&[300, 400], &[0, 250, 299, 401]);

        // u16::MAX < MAX_LEN <= u32::MAX
        assert_len_bounds::<1, 70_000>(&[1, 250, 300, 70_000], &[0, 70_001, u64::MAX as usize]);

        // min_length only (MAX_LEN == usize::MAX)
        assert_len_bounds::<2, { usize::MAX }>(&[2, 250, 251, 70_000], &[0, 1]);

        // Truncated multi-byte varint prefixes fail with UnexpectedEof.
        assert_eq!(
            read_len::<1, 255, _>(&mut [VARINT_TAG_U16, 1].as_slice()),
            Err(DeserializeError::UnexpectedEof)
        );
        assert_eq!(
            read_len::<1, 70_000, _>(&mut [VARINT_TAG_U32, 1, 2, 3].as_slice()),
            Err(DeserializeError::UnexpectedEof)
        );
        #[cfg(target_pointer_width = "64")]
        assert_eq!(
            read_len::<2, { usize::MAX }, _>(&mut [VARINT_TAG_U64, 1, 2, 3, 4, 5, 6, 7].as_slice()),
            Err(DeserializeError::UnexpectedEof)
        );
    }

    #[test]
    fn test_bounded_string_vec_and_boxed_slice() {
        let s = "hello".to_owned();
        let mut buf = Vec::new();
        s.serialize_bounded::<1, 5, _>(&mut buf).unwrap();
        let mut unbounded_buf = Vec::new();
        s.serialize_into(&mut unbounded_buf).unwrap();
        assert_eq!(buf, unbounded_buf);
        assert_eq!(String::deserialize_bounded::<1, 5, _>(&mut buf.as_slice()).unwrap(), s);
        assert_eq!(
            String::deserialize_bounded::<1, 4, _>(&mut buf.as_slice()),
            Err(DeserializeError::InvalidLength)
        );
        assert_eq!(
            String::deserialize_bounded::<6, 10, _>(&mut buf.as_slice()),
            Err(DeserializeError::InvalidLength)
        );
        assert_eq!(
            s.serialize_bounded::<1, 4, _>(&mut Vec::new()),
            Err(SerializeError::InvalidLength)
        );
        assert_eq!(
            String::new().serialize_bounded::<1, 5, _>(&mut Vec::new()),
            Err(SerializeError::InvalidLength)
        );
        assert_eq!(fingerprint::<String, 0, { usize::MAX }>(), "String");
        assert_eq!(fingerprint::<String, 1, 5>(), "Bounded<String,1..=5>");
        assert_eq!(fingerprint::<String, 0, 5>(), "Bounded<String,..=5>");
        assert_eq!(fingerprint::<String, 0, 0>(), "Bounded<String,..=0>");
        assert_eq!(fingerprint::<String, 1, { usize::MAX }>(), "Bounded<String,1..>");
        assert_eq!(fingerprint::<Vec<u8>, 2, 4>(), "Bounded<Vec<u8>,2..=4>");
        assert_eq!(fingerprint::<Box<[u8]>, 0, 16>(), "Bounded<Box<[u8]>,..=16>");

        let v = vec![1u8, 2, 3, 4];
        let mut vbuf = Vec::new();
        v.serialize_bounded::<2, 4, _>(&mut vbuf).unwrap();
        assert_eq!(Vec::<u8>::deserialize_bounded::<2, 4, _>(&mut vbuf.as_slice()).unwrap(), v);
        assert_eq!(
            Vec::<u8>::deserialize_bounded::<2, 3, _>(&mut vbuf.as_slice()),
            Err(DeserializeError::InvalidLength)
        );
        assert_eq!(
            Vec::<u8>::deserialize_bounded::<5, 10, _>(&mut vbuf.as_slice()),
            Err(DeserializeError::InvalidLength)
        );

        let b: Box<[u8]> = v.clone().into_boxed_slice();
        assert_eq!(Box::<[u8]>::deserialize_bounded::<2, 4, _>(&mut vbuf.as_slice()).unwrap(), b);
        assert_eq!(
            Box::<[u8]>::deserialize_bounded::<2, 3, _>(&mut vbuf.as_slice()),
            Err(DeserializeError::InvalidLength)
        );

        let arr_vec = vec![[1u8, 2], [3, 4]];
        let mut abuf = Vec::new();
        arr_vec.serialize_bounded::<1, 2, _>(&mut abuf).unwrap();
        assert_eq!(
            Vec::<[u8; 2]>::deserialize_bounded::<1, 2, _>(&mut abuf.as_slice()).unwrap(),
            arr_vec
        );
        assert_eq!(
            Vec::<[u8; 2]>::deserialize_bounded::<1, 1, _>(&mut abuf.as_slice()),
            Err(DeserializeError::InvalidLength)
        );

        let u64_vec = vec![10u64, 20, 30];
        let mut ubuf = Vec::new();
        u64_vec.serialize_bounded::<1, 3, _>(&mut ubuf).unwrap();
        assert_eq!(
            Vec::<u64>::deserialize_bounded::<1, 3, _>(&mut ubuf.as_slice()).unwrap(),
            u64_vec
        );
        assert_eq!(
            Vec::<u64>::deserialize_bounded::<1, 2, _>(&mut ubuf.as_slice()),
            Err(DeserializeError::InvalidLength)
        );

        // Out-of-range length prefixes must fail with `InvalidLength` before checking payload EOF
        // or allocating.
        for prefix in [0u8, 5u8] {
            assert_eq!(
                String::deserialize_bounded::<1, 4, _>(&mut [prefix].as_slice()),
                Err(DeserializeError::InvalidLength)
            );
            assert_eq!(
                Vec::<u8>::deserialize_bounded::<1, 4, _>(&mut [prefix].as_slice()),
                Err(DeserializeError::InvalidLength)
            );
            assert_eq!(
                Box::<[u8]>::deserialize_bounded::<1, 4, _>(&mut [prefix].as_slice()),
                Err(DeserializeError::InvalidLength)
            );
            assert_eq!(
                Vec::<[u8; 2]>::deserialize_bounded::<1, 4, _>(&mut [prefix].as_slice()),
                Err(DeserializeError::InvalidLength)
            );
            assert_eq!(
                Vec::<u64>::deserialize_bounded::<1, 4, _>(&mut [prefix].as_slice()),
                Err(DeserializeError::InvalidLength)
            );
        }
    }
}
