// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Binary serialization and structural type fingerprinting for Fxfs on-disk structures.
//!
//! By default, [`FxfsSerialization`] produces a wire format backwards-compatible with `bincode`
//! (`bincode::DefaultOptions::new().allow_trailing_bytes()`, using variable-length integer encoding
//! and little-endian byte order) and type fingerprint strings identical to `type-fprint`
//! (`fprint::TypeFingerprint`).

mod collections;
pub mod error;
pub mod fixed;
pub mod fixed_slice;
mod primitives;
pub mod reader;
mod tuples;
mod varint;
pub mod writer;

pub use crate::error::{DeserializeError, SerializeError};
pub use crate::reader::Reader;
pub use crate::writer::{LimitedWriter, Writer};

/// Derive macro generating an implementation of the [`FxfsSerialization`] trait for structs and
/// enums.
pub use fxfs_serialization_macros::FxfsSerialization;

/// Deserializes a value of type `T` from `reader`.
///
/// Accepts `reader` by value so one-shot callers can pass a slice or [`storage_ptr_slice::PtrByteSlice`]
/// directly (e.g. `deserialize_from(bytes.as_slice())`). Because [`Reader`] is implemented for
/// `&mut R`, callers that want to inspect or consume trailing bytes can pass `&mut reader` and read
/// the advanced cursor after returning.
///
/// Trailing unread bytes in `reader` are left unconsumed on `Ok`.
///
/// # Errors
///
/// Returns [`DeserializeError`] if `reader` ends prematurely ([`DeserializeError::UnexpectedEof`]),
/// contains malformed varints/tags/UTF-8/`BitVec` metadata, or encodes a variant annotated with
/// `#[fxfs_serialize(skip)]` ([`DeserializeError::SkippedVariant`]). On `Err`, the cursor position
/// of `reader` is unspecified.
#[inline(always)]
pub fn deserialize_from<T: FxfsSerialization, R: Reader>(
    mut reader: R,
) -> Result<T, DeserializeError> {
    T::deserialize_from(&mut reader)
}

/// Trait for binary serialization, deserialization, size calculation, and structural type
/// fingerprinting of Fxfs on-disk types.
pub trait FxfsSerialization: Sized {
    /// Serializes `self` into `writer`.
    ///
    /// # Errors
    ///
    /// Returns [`SerializeError::BufferTooSmall`] if a fixed-capacity writer runs out of space,
    /// [`SerializeError::LimitExceeded`] if a [`LimitedWriter`] limit is exceeded, or
    /// [`SerializeError::SkippedVariant`] if `self` is (or contains) an enum variant annotated with
    /// `#[fxfs_serialize(skip)]`. On `Err`, partial bytes may already have been written to
    /// `writer`.
    fn serialize_into<W: Writer>(&self, writer: &mut W) -> Result<(), SerializeError>;

    /// Deserializes an instance of `Self` from `reader`.
    ///
    /// On `Ok`, `reader` is advanced past the encoded value and any trailing bytes remain
    /// unconsumed.
    ///
    /// Collection implementations (`Vec`, `Box<[T]>`, `BTreeMap`, `HashMap`, `BTreeSet`, `HashSet`)
    /// reject length prefixes exceeding `reader.remaining()` with
    /// [`DeserializeError::UnexpectedEof`] to prevent unbounded loops on zero-wire-byte element
    /// types (note that non-empty collections of zero-wire-byte elements without trailing bytes
    /// therefore fail to deserialize), and cap upfront capacity pre-allocation to 1 MiB to prevent
    /// memory amplification from corrupt length prefixes.
    ///
    /// # Errors
    ///
    /// Returns [`DeserializeError`] if `reader` reaches EOF before decoding completes, encounters
    /// invalid data (such as an invalid varint, `bool`, `Option`, enum tag, UTF-8 sequence, zero
    /// value for `NonZeroU64`, or malformed `BitVec`), overflows the target integer type, or
    /// decodes an enum variant annotated with `#[fxfs_serialize(skip)]`. On `Err`, the cursor
    /// position of `reader` is unspecified.
    fn deserialize_from<R: Reader>(reader: &mut R) -> Result<Self, DeserializeError>;

    /// Returns the exact number of bytes that [`Self::serialize_into`] will write for `self`.
    ///
    /// Note: for enum variants annotated with `#[fxfs_serialize(skip)]`, the derived implementation
    /// returns `0` even though [`Self::serialize_into`] returns
    /// [`SerializeError::SkippedVariant`].
    fn serialized_size(&self) -> u64;

    /// Returns a structural fingerprint string representing the serialized layout of `Self`.
    ///
    /// Fingerprints are used in host-side tests to detect unintended on-disk format changes to
    /// versioned Fxfs structures without a corresponding version bump.
    fn fingerprint() -> String;

    /// Serializes a slice of `Self` into `writer` by writing its length as a `usize` varint
    /// followed by each element in order.
    ///
    /// Types whose in-memory representation matches their wire format (such as `u8` and `[u8; N]`)
    /// override this method to write the slice with a single bulk copy rather than looping element
    /// by element.
    ///
    /// # Errors
    ///
    /// Returns [`SerializeError::BufferTooSmall`] if a fixed-capacity writer runs out of space,
    /// [`SerializeError::LimitExceeded`] if a [`LimitedWriter`] limit is exceeded, or
    /// [`SerializeError::SkippedVariant`] if any element is (or contains) an enum variant annotated
    /// with `#[fxfs_serialize(skip)]`. On `Err`, partial bytes may already have been written to
    /// `writer`.
    #[inline(always)]
    fn serialize_slice<W: Writer>(slice: &[Self], writer: &mut W) -> Result<(), SerializeError> {
        slice.len().serialize_into(writer)?;
        for item in slice {
            item.serialize_into(writer)?;
        }
        Ok(())
    }

    /// Deserializes a length-prefixed sequence of `Self` elements from `reader` into a
    /// `Vec<Self>`.
    ///
    /// Types whose in-memory representation matches their wire format (such as `u8` and `[u8; N]`)
    /// override this method to read the elements with a single bulk copy rather than looping
    /// element by element.
    ///
    /// Note: the `[u8; N]` specialization rejects zero-length arrays (`[u8; 0]`) at compile time
    /// via a `const` assertion rather than failing at runtime.
    ///
    /// # Errors
    ///
    /// Returns [`DeserializeError::UnexpectedEof`] if the length prefix exceeds
    /// `reader.remaining()` or `reader` ends before all elements are decoded, or any other
    /// [`DeserializeError`] produced by decoding the length prefix or an element. On `Err`, the
    /// cursor position of `reader` is unspecified.
    #[inline(always)]
    fn deserialize_vec<R: Reader>(reader: &mut R) -> Result<Vec<Self>, DeserializeError> {
        let len = usize::deserialize_from(reader)?;
        // Reject length prefixes that exceed remaining input bytes so corrupt varints (such as
        // `u64::MAX`) fail immediately without looping unboundedly on zero-wire-byte types (e.g.
        // `()`). Cap upfront capacity to `MAX_PREALLOC_BYTES` to avoid OOM from corrupt length
        // prefixes.
        if len > reader.remaining() {
            return Err(DeserializeError::UnexpectedEof);
        }
        let mut vec = Vec::with_capacity(crate::collections::prealloc_capacity::<Self>(len));
        for _ in 0..len {
            vec.push(Self::deserialize_from(reader)?);
        }
        Ok(vec)
    }

    /// Returns the exact number of bytes that [`Self::serialize_slice`] will write for `slice`
    /// (varint length prefix plus the sum of each element's serialized size).
    #[inline(always)]
    fn slice_serialized_size(slice: &[Self]) -> u64 {
        let mut size = slice.len().serialized_size();
        for item in slice {
            size += item.serialized_size();
        }
        size
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_limited_writer() {
        // Variable-length Vec<u64> where actual encoded size is 1 + 10 * 1 = 11 <= 20
        let vec_small: Vec<u64> = vec![1; 10];
        let mut buf = Vec::new();
        {
            let mut limited = buf.with_limit(20);
            vec_small.serialize_into(&mut limited).unwrap();
        }
        assert_eq!(buf.len(), 11);

        // Same Vec<u64> (actual size 11) with limit = 10: must fail with LimitExceeded.
        let mut buf = Vec::new();
        assert_eq!(
            vec_small.serialize_into(&mut buf.with_limit(10)),
            Err(SerializeError::LimitExceeded)
        );
    }

    #[test]
    fn test_deserialize_from() {
        let val = (0x1234u32, "hello".to_owned());
        let mut buf = Vec::new();
        val.serialize_into(&mut buf).unwrap();
        buf.extend_from_slice(&[0xde, 0xad, 0xbe, 0xef]);

        // deserialize_from leaves trailing bytes intact when passed &mut slice.
        let mut slice = buf.as_slice();
        let decoded: (u32, String) = deserialize_from(&mut slice).unwrap();
        assert_eq!(decoded, val);
        assert_eq!(slice, &[0xde, 0xad, 0xbe, 0xef]);

        // One-shot callers can also pass a reader by value directly.
        let decoded_by_val: (u32, String) = deserialize_from(buf.as_slice()).unwrap();
        assert_eq!(decoded_by_val, val);
    }

    /// Serializes `val`, checks `serialized_size` and `T::fingerprint()`, verifies roundtrip
    /// deserialization consumes the entire buffer, and confirms every proper prefix fails with
    /// [`DeserializeError::UnexpectedEof`]. Returns the serialized bytes.
    pub(crate) fn assert_roundtrip<T: FxfsSerialization + PartialEq + std::fmt::Debug>(
        val: &T,
        expected_fp: &str,
    ) -> Vec<u8> {
        let mut buf = Vec::new();
        val.serialize_into(&mut buf).unwrap();
        assert_eq!(val.serialized_size(), buf.len() as u64);
        assert_eq!(T::fingerprint(), expected_fp);

        let mut slice = buf.as_slice();
        let decoded: T = deserialize_from(&mut slice).unwrap();
        assert_eq!(&decoded, val);
        assert!(slice.is_empty());

        for prefix_len in 0..buf.len() {
            let mut prefix = &buf[..prefix_len];
            assert_eq!(
                deserialize_from::<T, _>(&mut prefix),
                Err(DeserializeError::UnexpectedEof),
                "expected UnexpectedEof on truncated input of len {prefix_len}/{} for {val:?}",
                buf.len()
            );
        }

        buf
    }
}
