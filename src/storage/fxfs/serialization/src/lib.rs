// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Binary serialization and structural type fingerprinting for Fxfs on-disk structures.
//!
//! By default, [`FxfsSerialization`] produces a wire format backwards-compatible with `bincode`
//! (`bincode::DefaultOptions::new().allow_trailing_bytes()`, using variable-length integer encoding
//! and little-endian byte order) and type fingerprint strings identical to `type-fprint`
//! (`fprint::TypeFingerprint`).

pub mod bounded;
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

/// Serializes `value` into a newly allocated [`Vec<u8>`].
///
/// Pre-allocates `T::SERIALIZED_SIZE_BOUNDS.min()` bytes so fixed-size types allocate once without
/// performing an upfront size traversal or over-allocating on invalid length-bounded fields.
///
/// # Errors
///
/// Returns [`SerializeError`] if `value` (or a nested field) violates a `min_length`/`max_length`
/// bound ([`SerializeError::InvalidLength`]) or contains an enum variant annotated with
/// `#[fxfs_serialize(skip)]` ([`SerializeError::SkippedVariant`]).
#[inline]
pub fn serialize<T: FxfsSerialization>(value: &T) -> Result<Vec<u8>, SerializeError> {
    let mut buf = Vec::with_capacity(T::SERIALIZED_SIZE_BOUNDS.min());
    value.serialize_into(&mut buf)?;
    Ok(buf)
}

/// Serializes `value` into `writer`.
///
/// Accepts `writer` by value so callers can pass wrappers such as [`LimitedWriter`] or
/// [`storage_ptr_slice::MutPtrByteSlice`] directly (e.g. `serialize_into(&val, buf.with_limit(n))`)
/// without an intermediate mutable binding. Because [`Writer`] is implemented for `&mut W`,
/// callers can also pass `&mut buf` or `&mut slice` to keep writing or inspect remaining capacity.
///
/// # Errors
///
/// Returns [`SerializeError::BufferTooSmall`] if a fixed-capacity writer runs out of space,
/// [`SerializeError::LimitExceeded`] if a [`LimitedWriter`] limit is exceeded,
/// [`SerializeError::InvalidLength`] if `value` (or a nested field) violates a
/// `min_length`/`max_length` bound, or [`SerializeError::SkippedVariant`] if `value` is (or
/// contains) an enum variant annotated with `#[fxfs_serialize(skip)]`. On `Err`, partial bytes
/// may already have been written to `writer`.
#[inline(always)]
pub fn serialize_into<T: FxfsSerialization, W: Writer>(
    value: &T,
    mut writer: W,
) -> Result<(), SerializeError> {
    value.serialize_into(&mut writer)
}

/// Deserializes a value of type `T` from a byte slice.
///
/// Trailing unread bytes in `bytes` are ignored on `Ok`. Because `bytes` is a concrete `&[u8]`,
/// callers can pass `&Vec<u8>`, `&Box<[u8]>`, or `&[u8; N]` via deref coercion without repeating
/// a reader type argument in turbofish syntax (e.g. `deserialize::<Foo>(&buf)`). Callers reading
/// from [`storage_ptr_slice::PtrByteSlice`] or needing to inspect trailing bytes should use
/// [`deserialize_from`].
///
/// # Errors
///
/// Returns [`DeserializeError`] if `bytes` ends prematurely ([`DeserializeError::UnexpectedEof`]),
/// contains malformed varints/tags/UTF-8/`BitVec` metadata, violates a length bound
/// ([`DeserializeError::InvalidLength`]), or encodes a variant annotated with
/// `#[fxfs_serialize(skip)]` ([`DeserializeError::SkippedVariant`]).
#[inline(always)]
pub fn deserialize<T: FxfsSerialization>(mut bytes: &[u8]) -> Result<T, DeserializeError> {
    T::deserialize_from(&mut bytes)
}

/// Deserializes a value of type `T` from `reader`.
///
/// Accepts `reader` by value so one-shot callers can pass a slice or
/// [`storage_ptr_slice::PtrByteSlice`] directly (e.g. `deserialize_from(bytes.as_slice())`).
/// Because [`Reader`] is implemented for `&mut R`, callers that want to inspect or consume
/// trailing bytes can pass `&mut reader` and read the advanced cursor after returning.
///
/// Trailing unread bytes in `reader` are left unconsumed on `Ok`.
///
/// # Errors
///
/// Returns [`DeserializeError`] if `reader` ends prematurely ([`DeserializeError::UnexpectedEof`]),
/// contains malformed varints/tags/UTF-8/`BitVec` metadata, violates a length bound
/// ([`DeserializeError::InvalidLength`]), or encodes a variant annotated with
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
    /// Compile-time lower and upper bounds on the serialized byte length for any serializable value
    /// of type `Self`.
    ///
    /// A type has a constant serialized byte length when
    /// `Self::SERIALIZED_SIZE_BOUNDS.fixed_size()` is `Some(n)`. Collection deserializers (`Vec`,
    /// `Box<[T]>`, `BTreeSet`, `HashSet`, and `BTreeMap`/`HashMap` entries) require `min() > 0`
    /// via a compile-time `const` assertion so remaining input always bounds element counts.
    const SERIALIZED_SIZE_BOUNDS: SerializedSizeBounds;

    /// Serializes `self` into `writer`.
    ///
    /// # Errors
    ///
    /// Returns [`SerializeError::BufferTooSmall`] if a fixed-capacity writer runs out of space,
    /// [`SerializeError::LimitExceeded`] if a [`LimitedWriter`] limit is exceeded,
    /// [`SerializeError::InvalidLength`] if `self` (or a length-bounded field) violates a
    /// `min_length`/`max_length` bound, or [`SerializeError::SkippedVariant`] if `self` is (or
    /// contains) an enum variant annotated with `#[fxfs_serialize(skip)]`. On `Err`, partial bytes
    /// may already have been written to `writer`.
    fn serialize_into<W: Writer>(&self, writer: &mut W) -> Result<(), SerializeError>;

    /// Deserializes an instance of `Self` from `reader`.
    ///
    /// On `Ok`, `reader` is advanced past the encoded value and any trailing bytes remain
    /// unconsumed.
    ///
    /// Collection implementations (`Vec`, `Box<[T]>`, `BTreeMap`, `HashMap`, `BTreeSet`, `HashSet`)
    /// reject element/entry types whose minimum serialized size is `0` at compile time via a
    /// `const` assertion, reject length prefixes requiring more bytes than `reader.remaining()`
    /// with [`DeserializeError::UnexpectedEof`], and cap upfront capacity pre-allocation to 1 MiB
    /// to prevent memory amplification from corrupt length prefixes.
    ///
    /// # Errors
    ///
    /// Returns [`DeserializeError`] if `reader` reaches EOF before decoding completes, encounters
    /// invalid data (such as an invalid varint, `bool`, `Option`, enum tag, UTF-8 sequence, zero
    /// value for `NonZeroU64`, or malformed `BitVec`), overflows the target integer type, violates
    /// a `min_length`/`max_length` bound ([`DeserializeError::InvalidLength`]), or decodes an enum
    /// variant annotated with `#[fxfs_serialize(skip)]`. On `Err`, the cursor position of `reader`
    /// is unspecified.
    fn deserialize_from<R: Reader>(reader: &mut R) -> Result<Self, DeserializeError>;

    /// Returns the exact number of bytes that [`Self::serialize_into`] will write for `self`.
    ///
    /// Note: for values that are (or contain) an enum variant annotated with
    /// `#[fxfs_serialize(skip)]`, or a length-bounded field whose runtime length violates its
    /// `min_length`/`max_length` bound, [`Self::serialize_into`] returns an error and the return
    /// value of `serialized_size` is unspecified.
    fn serialized_size(&self) -> u64;

    /// Returns a structural fingerprint string representing the serialized layout of `Self`.
    ///
    /// Fingerprints are used in host-side tests to detect unintended on-disk format changes to
    /// versioned Fxfs structures without a corresponding version bump.
    fn fingerprint() -> String;

    /// Serializes a slice of `Self` into `writer` by writing its length as a `usize` varint
    /// followed by each element in order, while enforcing `MIN_LEN <= slice.len() <= MAX_LEN`.
    ///
    /// Pass `0` and `{ usize::MAX }` for unbounded slices. Types whose in-memory representation
    /// matches their wire format (such as `u8` and `[u8; N]`) override this method so both
    /// unbounded and bounded (`#[fxfs_serialize(min_length = ..., max_length = ...)]`) slices
    /// share the same bulk-copy implementation.
    ///
    /// # Errors
    ///
    /// Returns [`SerializeError::InvalidLength`] if `slice.len()` is outside `MIN_LEN..=MAX_LEN`
    /// or an element violates a `min_length`/`max_length` bound, [`SerializeError::BufferTooSmall`]
    /// if a fixed-capacity writer runs out of space, [`SerializeError::LimitExceeded`] if a
    /// [`LimitedWriter`] limit is exceeded, or [`SerializeError::SkippedVariant`] if any element
    /// is (or contains) an enum variant annotated with `#[fxfs_serialize(skip)]`. On `Err`,
    /// partial bytes may already have been written to `writer`.
    #[inline(always)]
    fn serialize_slice<const MIN_LEN: usize, const MAX_LEN: usize, W: Writer>(
        slice: &[Self],
        writer: &mut W,
    ) -> Result<(), SerializeError> {
        crate::bounded::write_len::<MIN_LEN, MAX_LEN, _>(slice.len(), writer)?;
        for item in slice {
            item.serialize_into(writer)?;
        }
        Ok(())
    }

    /// Deserializes a length-prefixed sequence of `Self` elements from `reader` into a `Vec<Self>`
    /// while enforcing `MIN_LEN <= len <= MAX_LEN`.
    ///
    /// Pass `0` and `{ usize::MAX }` for unbounded sequences. Types whose in-memory representation
    /// matches their wire format (such as `u8` and `[u8; N]`) override this method so both
    /// unbounded and bounded (`#[fxfs_serialize(min_length = ..., max_length = ...)]`) slices
    /// share the same bulk-copy implementation.
    ///
    /// Note: elements with `SERIALIZED_SIZE_BOUNDS.min() == 0` (such as `()`, unit structs, and
    /// `[u8; 0]`) are rejected at compile time via a `const` assertion so remaining input always
    /// bounds element counts.
    ///
    /// # Errors
    ///
    /// Returns [`DeserializeError::InvalidLength`] if the decoded length is outside
    /// `MIN_LEN..=MAX_LEN`, [`DeserializeError::UnexpectedEof`] if the length prefix requires more
    /// bytes than `reader.remaining()` or `reader` ends before all elements are decoded, or any
    /// other [`DeserializeError`] produced by decoding the length prefix or an element. On `Err`,
    /// the cursor position of `reader` is unspecified.
    #[inline(always)]
    fn deserialize_vec<const MIN_LEN: usize, const MAX_LEN: usize, R: Reader>(
        reader: &mut R,
    ) -> Result<Vec<Self>, DeserializeError> {
        let len = crate::bounded::read_collection_len::<Self, MIN_LEN, MAX_LEN, _>(reader)?;
        // Cap upfront capacity to `MAX_PREALLOC_BYTES` to avoid OOM from corrupt length prefixes.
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
        let prefix = slice.len().serialized_size();
        if let Some(fixed) = Self::SERIALIZED_SIZE_BOUNDS.fixed_size() {
            prefix + (slice.len() as u64) * (fixed as u64)
        } else {
            let mut size = prefix;
            for item in slice {
                size += item.serialized_size();
            }
            size
        }
    }
}

/// Compile-time lower and upper bounds on the serialized byte length of a type implementing
/// [`FxfsSerialization`].
///
/// Always maintains the invariant `min <= max` whenever an upper bound is present.
///
/// Fixed-size and bounded types (such as primitives, `[u8; N]`, fixed-width fields, structs, and
/// enums whose variants are all bounded) have a finite upper bound (`max() == Some(n)`).
/// Dynamically sized types (such as `String`, `Vec`, maps, sets, and structs or enums containing
/// them) have an unbounded upper bound (`max() == None`).
///
/// These are structural bounds derived from the wire format, distinct from runtime serialization
/// limits enforced by [`LimitedWriter`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SerializedSizeBounds {
    min: usize,
    max: Option<usize>,
}

impl SerializedSizeBounds {
    /// Bounds for a zero-byte wire representation (`min == 0`, `max == Some(0)`).
    pub const ZERO: Self = Self::fixed(0);

    /// Constructs bounds for a type with a constant serialized byte length (`min == max == size`).
    #[inline(always)]
    pub const fn fixed(size: usize) -> Self {
        Self { min: size, max: Some(size) }
    }

    /// Constructs bounds for a type whose serialized byte length is always in `min..=max`.
    ///
    /// # Panics
    ///
    /// Panics (or fails to compile in a `const` context) if `min > max`.
    #[inline(always)]
    pub const fn bounded(min: usize, max: usize) -> Self {
        assert!(min <= max, "SerializedSizeBounds min must be <= max");
        Self { min, max: Some(max) }
    }

    /// Constructs bounds for a type whose serialized byte length is at least `min` with no
    /// compile-time upper bound.
    #[inline(always)]
    pub const fn unbounded(min: usize) -> Self {
        Self { min, max: None }
    }

    /// Returns the minimum possible serialized byte length.
    #[inline(always)]
    pub const fn min(self) -> usize {
        self.min
    }

    /// Returns `Some(max)` if the serialized byte length is statically bounded, or `None` if
    /// unbounded.
    #[inline(always)]
    pub const fn max(self) -> Option<usize> {
        self.max
    }

    /// Returns the upper bound in bytes, panicking if `self` is unbounded.
    ///
    /// When evaluated in a `const` context, panicking produces a compile-time error if a type
    /// expected to have a bounded serialized size becomes unbounded.
    #[inline(always)]
    pub const fn expect_max(self) -> usize {
        match self.max {
            Some(max) => max,
            None => panic!("expected bounded SerializedSizeBounds"),
        }
    }

    /// Returns `Some(n)` if every serializable value has the exact same serialized length `n`
    /// (`min == n` and `max == Some(n)`), or `None` if the size varies or is unbounded.
    #[inline(always)]
    pub const fn fixed_size(self) -> Option<usize> {
        match self.max {
            Some(max) if self.min == max => Some(max),
            _ => None,
        }
    }

    /// Combines two bounds sequentially (e.g. fields of a struct or tuple).
    ///
    /// Lower bounds are added with saturation; upper bounds use checked addition and become
    /// unbounded if either operand is unbounded or the sum overflows `usize`.
    #[inline(always)]
    pub const fn add(self, other: Self) -> Self {
        let min = self.min.saturating_add(other.min);
        let max = match (self.max, other.max) {
            (Some(a), Some(b)) => a.checked_add(b),
            _ => None,
        };
        Self { min, max }
    }

    /// Combines two bounds by alternation (e.g. variants of an enum).
    ///
    /// Takes the smaller lower bound and the larger upper bound, with unbounded dominating any
    /// bounded upper bound.
    #[inline(always)]
    pub const fn union(self, other: Self) -> Self {
        let min = if self.min < other.min { self.min } else { other.min };
        let max = match (self.max, other.max) {
            (Some(a), Some(b)) => Some(if a > b { a } else { b }),
            _ => None,
        };
        Self { min, max }
    }

    /// Repeats `self` `count` times sequentially (e.g. a fixed-length array `[T; N]`).
    ///
    /// Multiplying by `0` always yields [`Self::ZERO`], even if `self` is unbounded. For
    /// `count > 0`, lower bounds use saturating multiplication and upper bounds use checked
    /// multiplication (becoming unbounded on overflow or if `self` is unbounded).
    #[inline(always)]
    pub const fn mul(self, count: usize) -> Self {
        if count == 0 {
            return Self::ZERO;
        }
        let min = self.min.saturating_mul(count);
        let max = match self.max {
            Some(max) => max.checked_mul(count),
            None => None,
        };
        Self { min, max }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_serialized_size_bounds_helpers() {
        assert_eq!(SerializedSizeBounds::ZERO, SerializedSizeBounds::fixed(0));

        assert_eq!(SerializedSizeBounds::fixed(4).min(), 4);
        assert_eq!(SerializedSizeBounds::fixed(4).max(), Some(4));
        assert_eq!(SerializedSizeBounds::fixed(4).expect_max(), 4);
        assert_eq!(SerializedSizeBounds::fixed(4).fixed_size(), Some(4));

        assert_eq!(SerializedSizeBounds::bounded(1, 9).min(), 1);
        assert_eq!(SerializedSizeBounds::bounded(1, 9).max(), Some(9));
        assert_eq!(SerializedSizeBounds::bounded(1, 9).expect_max(), 9);
        assert_eq!(SerializedSizeBounds::bounded(1, 9).fixed_size(), None);

        assert_eq!(SerializedSizeBounds::unbounded(2).min(), 2);
        assert_eq!(SerializedSizeBounds::unbounded(2).max(), None);
        assert_eq!(SerializedSizeBounds::unbounded(2).fixed_size(), None);

        // add
        assert_eq!(
            SerializedSizeBounds::bounded(1, 3).add(SerializedSizeBounds::bounded(2, 5)),
            SerializedSizeBounds::bounded(3, 8)
        );
        assert_eq!(
            SerializedSizeBounds::bounded(1, usize::MAX).add(SerializedSizeBounds::fixed(1)),
            SerializedSizeBounds::unbounded(2)
        );
        assert_eq!(
            SerializedSizeBounds::fixed(usize::MAX).add(SerializedSizeBounds::fixed(1)),
            SerializedSizeBounds::unbounded(usize::MAX)
        );
        assert_eq!(
            SerializedSizeBounds::bounded(1, 3).add(SerializedSizeBounds::unbounded(2)),
            SerializedSizeBounds::unbounded(3)
        );
        assert_eq!(
            SerializedSizeBounds::unbounded(2).add(SerializedSizeBounds::fixed(3)),
            SerializedSizeBounds::unbounded(5)
        );
        assert_eq!(
            SerializedSizeBounds::unbounded(2).add(SerializedSizeBounds::unbounded(3)),
            SerializedSizeBounds::unbounded(5)
        );

        // union
        assert_eq!(
            SerializedSizeBounds::bounded(2, 5).union(SerializedSizeBounds::bounded(1, 3)),
            SerializedSizeBounds::bounded(1, 5)
        );
        assert_eq!(
            SerializedSizeBounds::fixed(4).union(SerializedSizeBounds::fixed(4)),
            SerializedSizeBounds::fixed(4)
        );
        assert_eq!(
            SerializedSizeBounds::bounded(2, 5).union(SerializedSizeBounds::unbounded(1)),
            SerializedSizeBounds::unbounded(1)
        );
        assert_eq!(
            SerializedSizeBounds::unbounded(3).union(SerializedSizeBounds::fixed(1)),
            SerializedSizeBounds::unbounded(1)
        );
        assert_eq!(
            SerializedSizeBounds::unbounded(3).union(SerializedSizeBounds::unbounded(5)),
            SerializedSizeBounds::unbounded(3)
        );

        // mul
        assert_eq!(SerializedSizeBounds::unbounded(4).mul(0), SerializedSizeBounds::ZERO);
        assert_eq!(SerializedSizeBounds::bounded(1, 9).mul(0), SerializedSizeBounds::ZERO);
        assert_eq!(SerializedSizeBounds::fixed(4).mul(3), SerializedSizeBounds::fixed(12));
        assert_eq!(
            SerializedSizeBounds::bounded(1, 9).mul(2),
            SerializedSizeBounds::bounded(2, 18)
        );
        assert_eq!(SerializedSizeBounds::unbounded(2).mul(3), SerializedSizeBounds::unbounded(6));
        assert_eq!(
            SerializedSizeBounds::bounded(1, usize::MAX).mul(2),
            SerializedSizeBounds::unbounded(2)
        );
        assert_eq!(
            SerializedSizeBounds::fixed(usize::MAX).mul(2),
            SerializedSizeBounds::unbounded(usize::MAX)
        );
    }

    #[test]
    #[should_panic(expected = "expected bounded SerializedSizeBounds")]
    fn test_expect_max_panics_on_unbounded() {
        let _ = SerializedSizeBounds::unbounded(1).expect_max();
    }

    #[test]
    #[should_panic(expected = "SerializedSizeBounds min must be <= max")]
    fn test_bounded_panics_when_min_exceeds_max() {
        let _ = SerializedSizeBounds::bounded(5, 4);
    }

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
    fn test_serialize_and_deserialize() {
        let val = (0x1234u32, "hello".to_owned());
        let mut buf = serialize(&val).unwrap();
        assert_eq!(buf.len() as u64, val.serialized_size());
        let mut into_buf = Vec::new();
        serialize_into(&val, &mut into_buf).unwrap();
        assert_eq!(into_buf, buf);
        let mut limited_buf = Vec::new();
        serialize_into(&val, limited_buf.with_limit(buf.len())).unwrap();
        assert_eq!(limited_buf, buf);
        assert_eq!(deserialize::<(u32, String)>(&buf).unwrap(), val);
        buf.extend_from_slice(&[0xde, 0xad, 0xbe, 0xef]);

        // deserialize_from leaves trailing bytes intact when passed &mut slice.
        let mut slice = buf.as_slice();
        let decoded: (u32, String) = deserialize_from(&mut slice).unwrap();
        assert_eq!(decoded, val);
        assert_eq!(slice, &[0xde, 0xad, 0xbe, 0xef]);

        // deserialize accepts slices, Vec, and Box<[u8]> via deref coercion and ignores trailing
        // bytes; deserialize_from also accepts a Reader by value.
        let decoded_slice: (u32, String) = deserialize_from(buf.as_slice()).unwrap();
        assert_eq!(decoded_slice, val);
        let decoded_vec: (u32, String) = deserialize(&buf).unwrap();
        assert_eq!(decoded_vec, val);
        let boxed: Box<[u8]> = buf.clone().into_boxed_slice();
        let decoded_box: (u32, String) = deserialize(&boxed).unwrap();
        assert_eq!(decoded_box, val);

        // Fixed-size types pre-allocate their exact size without reallocating.
        let fixed_buf = serialize(&[0x55u8; 32]).unwrap();
        assert_eq!(fixed_buf, vec![0x55u8; 32]);
        assert_eq!(fixed_buf.capacity(), 32);
    }

    /// Serializes `val`, checks `serialized_size` and `T::fingerprint()`, verifies roundtrip
    /// deserialization consumes the entire buffer, and confirms every proper prefix fails with
    /// [`DeserializeError::UnexpectedEof`]. Returns the serialized bytes.
    pub(crate) fn assert_roundtrip<T: FxfsSerialization + PartialEq + std::fmt::Debug>(
        val: &T,
        expected_fp: &str,
    ) -> Vec<u8> {
        let buf = serialize(val).unwrap();
        assert_eq!(val.serialized_size(), buf.len() as u64);
        assert!(
            buf.len() >= T::SERIALIZED_SIZE_BOUNDS.min(),
            "serialized len {} < min bound {} for {val:?}",
            buf.len(),
            T::SERIALIZED_SIZE_BOUNDS.min()
        );
        if let Some(max) = T::SERIALIZED_SIZE_BOUNDS.max() {
            assert!(buf.len() <= max, "serialized len {} > max bound {max} for {val:?}", buf.len());
        }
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
