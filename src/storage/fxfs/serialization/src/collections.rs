// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! [`FxfsSerialization`] implementations for strings, fixed-size byte arrays (`[u8; N]`), wrapper
//! and range types (`Option<T>`, `Range<T>`, `Box<T>`, `Box<[T]>`), standard library collections
//! (`Vec<T>`, `BTreeMap<K, V>`, `HashMap<K, V, S>`, `BTreeSet<T>`, `HashSet<T, S>`), and
//! [`bit_vec::BitVec<u32>`].

use crate::bounded::BoundedLength as _;
use crate::error::{DeserializeError, SerializeError};
use crate::reader::Reader;
use crate::writer::Writer;
use crate::{FxfsSerialization, SerializedSizeBounds};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::hash::Hash;
use std::ops::Range;

/// Maximum number of bytes to pre-allocate upfront when deserializing variable-length collections.
///
/// Checking `len * elem_min <= reader.remaining()` alone does not prevent large allocations when an
/// element's in-memory size far exceeds its minimum wire size. For example, `Option<[u8; 4096]>`
/// can be encoded as a single byte (`None`), so a 1 MiB buffer with a corrupt length prefix could
/// otherwise allocate ~4 GiB upfront. Matching `serde`'s cautious allocation strategy, collections
/// cap initial pre-allocation to 1 MiB and grow as elements are decoded.
pub(crate) const MAX_PREALLOC_BYTES: usize = 1024 * 1024;

/// Returns a bounded initial capacity for a collection claiming `len` elements of type `T`.
///
/// Returns `0` for zero-sized types (which need no element backing buffer and would otherwise
/// divide by zero), and `len.min(MAX_PREALLOC_BYTES / size_of::<T>())` otherwise.
pub(crate) fn prealloc_capacity<T>(len: usize) -> usize {
    let elem_size = std::mem::size_of::<T>();
    if elem_size == 0 { 0 } else { len.min(MAX_PREALLOC_BYTES / elem_size) }
}

impl FxfsSerialization for String {
    const SERIALIZED_SIZE_BOUNDS: SerializedSizeBounds =
        SerializedSizeBounds::unbounded(usize::SERIALIZED_SIZE_BOUNDS.min());

    fn serialize_into<W: Writer>(&self, writer: &mut W) -> Result<(), SerializeError> {
        self.serialize_bounded::<0, { usize::MAX }, _>(writer)
    }

    fn deserialize_from<R: Reader>(reader: &mut R) -> Result<Self, DeserializeError> {
        Self::deserialize_bounded::<0, { usize::MAX }, _>(reader)
    }

    fn serialized_size(&self) -> u64 {
        self.len().serialized_size() + self.len() as u64
    }

    fn fingerprint() -> String {
        "String".to_owned()
    }
}

// Only `[u8; N]` implements `FxfsSerialization` directly. A generic `[T; N]` impl would have to
// serialize multi-byte integers element-by-element as varints to stay compatible with `bincode`,
// whereas fixed-size integer arrays are typically better encoded as fixed-width little-endian
// bytes copied in bulk. Use `#[fxfs_serialize(with = "fixed")]` for fixed-size arrays of
// multi-byte integers.
impl<const N: usize> FxfsSerialization for [u8; N] {
    const SERIALIZED_SIZE_BOUNDS: SerializedSizeBounds = SerializedSizeBounds::fixed(N);

    fn serialize_into<W: Writer>(&self, writer: &mut W) -> Result<(), SerializeError> {
        writer.write_bytes(self)
    }

    fn deserialize_from<R: Reader>(reader: &mut R) -> Result<Self, DeserializeError> {
        reader.read_byte_array::<N>()
    }

    fn serialized_size(&self) -> u64 {
        N as u64
    }

    fn fingerprint() -> String {
        format!("[u8;{N}]")
    }

    #[inline(always)]
    fn serialize_slice<const MIN_LEN: usize, const MAX_LEN: usize, W: Writer>(
        slice: &[Self],
        writer: &mut W,
    ) -> Result<(), SerializeError> {
        crate::bounded::write_len::<MIN_LEN, MAX_LEN, _>(slice.len(), writer)?;
        writer.write_bytes(slice.as_flattened())
    }

    #[inline(always)]
    fn deserialize_vec<const MIN_LEN: usize, const MAX_LEN: usize, R: Reader>(
        reader: &mut R,
    ) -> Result<Vec<Self>, DeserializeError> {
        let len = crate::bounded::read_collection_len::<Self, MIN_LEN, MAX_LEN, _>(reader)?;
        let byte_len = len * N;
        let mut vec = Vec::<[u8; N]>::with_capacity(len);
        // SAFETY: `vec.spare_capacity_mut()` has capacity for at least `len` elements of `[u8; N]`,
        // which has layout compatible with `byte_len = len * N` bytes of `MaybeUninit<u8>`.
        let dst_bytes = unsafe {
            std::slice::from_raw_parts_mut(
                vec.spare_capacity_mut().as_mut_ptr().cast::<std::mem::MaybeUninit<u8>>(),
                byte_len,
            )
        };
        reader.read_bytes_uninit(dst_bytes)?;
        // SAFETY: `read_bytes_uninit` initialized `byte_len = len * N` bytes (`len` elements of
        // `[u8; N]`).
        unsafe {
            vec.set_len(len);
        }
        Ok(vec)
    }
}

impl<T: FxfsSerialization> FxfsSerialization for Option<T> {
    const SERIALIZED_SIZE_BOUNDS: SerializedSizeBounds = SerializedSizeBounds::fixed(1)
        .add(SerializedSizeBounds::ZERO.union(T::SERIALIZED_SIZE_BOUNDS));

    fn serialize_into<W: Writer>(&self, writer: &mut W) -> Result<(), SerializeError> {
        match self {
            None => 0u8.serialize_into(writer),
            Some(v) => {
                1u8.serialize_into(writer)?;
                v.serialize_into(writer)
            }
        }
    }

    fn deserialize_from<R: Reader>(reader: &mut R) -> Result<Self, DeserializeError> {
        match u8::deserialize_from(reader)? {
            0 => Ok(None),
            1 => Ok(Some(T::deserialize_from(reader)?)),
            _ => Err(DeserializeError::InvalidOptionTag),
        }
    }

    fn serialized_size(&self) -> u64 {
        match self {
            None => 1,
            Some(v) => 1 + v.serialized_size(),
        }
    }

    fn fingerprint() -> String {
        format!("Option<{}>", T::fingerprint())
    }
}

impl<T: FxfsSerialization> FxfsSerialization for Range<T> {
    const SERIALIZED_SIZE_BOUNDS: SerializedSizeBounds = T::SERIALIZED_SIZE_BOUNDS.mul(2);

    fn serialize_into<W: Writer>(&self, writer: &mut W) -> Result<(), SerializeError> {
        self.start.serialize_into(writer)?;
        self.end.serialize_into(writer)
    }

    fn deserialize_from<R: Reader>(reader: &mut R) -> Result<Self, DeserializeError> {
        let start = T::deserialize_from(reader)?;
        let end = T::deserialize_from(reader)?;
        Ok(start..end)
    }

    fn serialized_size(&self) -> u64 {
        if let Some(fixed) = Self::SERIALIZED_SIZE_BOUNDS.fixed_size() {
            fixed as u64
        } else {
            self.start.serialized_size() + self.end.serialized_size()
        }
    }

    fn fingerprint() -> String {
        format!("Range<{}>", T::fingerprint())
    }
}

impl<T: FxfsSerialization> FxfsSerialization for Vec<T> {
    const SERIALIZED_SIZE_BOUNDS: SerializedSizeBounds =
        SerializedSizeBounds::unbounded(usize::SERIALIZED_SIZE_BOUNDS.min());

    fn serialize_into<W: Writer>(&self, writer: &mut W) -> Result<(), SerializeError> {
        T::serialize_slice::<0, { usize::MAX }, _>(self, writer)
    }

    fn deserialize_from<R: Reader>(reader: &mut R) -> Result<Self, DeserializeError> {
        T::deserialize_vec::<0, { usize::MAX }, _>(reader)
    }

    fn serialized_size(&self) -> u64 {
        T::slice_serialized_size(self)
    }

    fn fingerprint() -> String {
        format!("Vec<{}>", T::fingerprint())
    }
}

impl<T: FxfsSerialization> FxfsSerialization for Box<[T]> {
    const SERIALIZED_SIZE_BOUNDS: SerializedSizeBounds =
        SerializedSizeBounds::unbounded(usize::SERIALIZED_SIZE_BOUNDS.min());

    fn serialize_into<W: Writer>(&self, writer: &mut W) -> Result<(), SerializeError> {
        T::serialize_slice::<0, { usize::MAX }, _>(self, writer)
    }

    fn deserialize_from<R: Reader>(reader: &mut R) -> Result<Self, DeserializeError> {
        Ok(T::deserialize_vec::<0, { usize::MAX }, _>(reader)?.into_boxed_slice())
    }

    fn serialized_size(&self) -> u64 {
        T::slice_serialized_size(self)
    }

    fn fingerprint() -> String {
        format!("Box<[{}]>", T::fingerprint())
    }
}

impl<T: FxfsSerialization> FxfsSerialization for Box<T> {
    const SERIALIZED_SIZE_BOUNDS: SerializedSizeBounds = T::SERIALIZED_SIZE_BOUNDS;

    fn serialize_into<W: Writer>(&self, writer: &mut W) -> Result<(), SerializeError> {
        (**self).serialize_into(writer)
    }

    fn deserialize_from<R: Reader>(reader: &mut R) -> Result<Self, DeserializeError> {
        Ok(Box::new(T::deserialize_from(reader)?))
    }

    fn serialized_size(&self) -> u64 {
        (**self).serialized_size()
    }

    fn fingerprint() -> String {
        format!("Box<{}>", T::fingerprint())
    }
}

/// Computes the serialized byte size of a length-prefixed collection of `len` elements, avoiding
/// iteration in O(1) when `Elem` has a fixed serialized size.
#[inline(always)]
fn collection_serialized_size<Elem: FxfsSerialization>(
    len: usize,
    items_size: impl FnOnce() -> u64,
) -> u64 {
    let prefix = len.serialized_size();
    if let Some(fixed) = Elem::SERIALIZED_SIZE_BOUNDS.fixed_size() {
        prefix + (len as u64) * (fixed as u64)
    } else {
        prefix + items_size()
    }
}

impl<K: FxfsSerialization + Ord, V: FxfsSerialization> FxfsSerialization for BTreeMap<K, V> {
    const SERIALIZED_SIZE_BOUNDS: SerializedSizeBounds =
        SerializedSizeBounds::unbounded(usize::SERIALIZED_SIZE_BOUNDS.min());

    fn serialize_into<W: Writer>(&self, writer: &mut W) -> Result<(), SerializeError> {
        self.len().serialize_into(writer)?;
        for (k, v) in self.iter() {
            k.serialize_into(writer)?;
            v.serialize_into(writer)?;
        }
        Ok(())
    }

    fn deserialize_from<R: Reader>(reader: &mut R) -> Result<Self, DeserializeError> {
        let len = crate::bounded::read_collection_len::<(K, V), 0, { usize::MAX }, _>(reader)?;
        let mut map = Self::new();
        for _ in 0..len {
            map.insert(K::deserialize_from(reader)?, V::deserialize_from(reader)?);
        }
        Ok(map)
    }

    fn serialized_size(&self) -> u64 {
        collection_serialized_size::<(K, V)>(self.len(), || {
            self.iter().map(|(k, v)| k.serialized_size() + v.serialized_size()).sum()
        })
    }

    fn fingerprint() -> String {
        format!("BTreeMap<{},{}>", K::fingerprint(), V::fingerprint())
    }
}

impl<K: FxfsSerialization + Eq + Hash, V: FxfsSerialization, S: std::hash::BuildHasher + Default>
    FxfsSerialization for HashMap<K, V, S>
{
    const SERIALIZED_SIZE_BOUNDS: SerializedSizeBounds =
        SerializedSizeBounds::unbounded(usize::SERIALIZED_SIZE_BOUNDS.min());

    fn serialize_into<W: Writer>(&self, writer: &mut W) -> Result<(), SerializeError> {
        self.len().serialize_into(writer)?;
        for (k, v) in self.iter() {
            k.serialize_into(writer)?;
            v.serialize_into(writer)?;
        }
        Ok(())
    }

    fn deserialize_from<R: Reader>(reader: &mut R) -> Result<Self, DeserializeError> {
        let len = crate::bounded::read_collection_len::<(K, V), 0, { usize::MAX }, _>(reader)?;
        // Cap upfront capacity via `prealloc_capacity` to avoid OOM from corrupt length prefixes.
        let mut map =
            Self::with_capacity_and_hasher(prealloc_capacity::<(K, V)>(len), Default::default());
        for _ in 0..len {
            map.insert(K::deserialize_from(reader)?, V::deserialize_from(reader)?);
        }
        Ok(map)
    }

    fn serialized_size(&self) -> u64 {
        collection_serialized_size::<(K, V)>(self.len(), || {
            self.iter().map(|(k, v)| k.serialized_size() + v.serialized_size()).sum()
        })
    }

    fn fingerprint() -> String {
        format!("HashMap<{},{}>", K::fingerprint(), V::fingerprint())
    }
}

impl<T: FxfsSerialization + Ord> FxfsSerialization for BTreeSet<T> {
    const SERIALIZED_SIZE_BOUNDS: SerializedSizeBounds =
        SerializedSizeBounds::unbounded(usize::SERIALIZED_SIZE_BOUNDS.min());

    fn serialize_into<W: Writer>(&self, writer: &mut W) -> Result<(), SerializeError> {
        self.len().serialize_into(writer)?;
        for i in self.iter() {
            i.serialize_into(writer)?;
        }
        Ok(())
    }

    fn deserialize_from<R: Reader>(reader: &mut R) -> Result<Self, DeserializeError> {
        let len = crate::bounded::read_collection_len::<T, 0, { usize::MAX }, _>(reader)?;
        let mut set = Self::new();
        for _ in 0..len {
            set.insert(T::deserialize_from(reader)?);
        }
        Ok(set)
    }

    fn serialized_size(&self) -> u64 {
        collection_serialized_size::<T>(self.len(), || {
            self.iter().map(FxfsSerialization::serialized_size).sum()
        })
    }

    fn fingerprint() -> String {
        format!("BTreeSet<{}>", T::fingerprint())
    }
}

impl<T: FxfsSerialization + Eq + Hash, S: std::hash::BuildHasher + Default> FxfsSerialization
    for HashSet<T, S>
{
    const SERIALIZED_SIZE_BOUNDS: SerializedSizeBounds =
        SerializedSizeBounds::unbounded(usize::SERIALIZED_SIZE_BOUNDS.min());

    fn serialize_into<W: Writer>(&self, writer: &mut W) -> Result<(), SerializeError> {
        self.len().serialize_into(writer)?;
        for k in self.iter() {
            k.serialize_into(writer)?;
        }
        Ok(())
    }

    fn deserialize_from<R: Reader>(reader: &mut R) -> Result<Self, DeserializeError> {
        let len = crate::bounded::read_collection_len::<T, 0, { usize::MAX }, _>(reader)?;
        // Cap upfront capacity via `prealloc_capacity` to avoid OOM from corrupt length prefixes.
        let mut set =
            Self::with_capacity_and_hasher(prealloc_capacity::<T>(len), Default::default());
        for _ in 0..len {
            set.insert(T::deserialize_from(reader)?);
        }
        Ok(set)
    }

    fn serialized_size(&self) -> u64 {
        collection_serialized_size::<T>(self.len(), || {
            self.iter().map(FxfsSerialization::serialized_size).sum()
        })
    }

    fn fingerprint() -> String {
        format!("HashSet<{}>", T::fingerprint())
    }
}

// `bit_vec::BitVec<u32>` is used in Fxfs on-disk structures and is implemented here due to Rust's
// orphan rules.
//
// Its serialized representation matches `bit_vec`'s `serde` implementation: the backing `Vec<u32>`
// storage blocks followed by the bit count `nbits: usize`.
impl FxfsSerialization for bit_vec::BitVec<u32> {
    const SERIALIZED_SIZE_BOUNDS: SerializedSizeBounds =
        Vec::<u32>::SERIALIZED_SIZE_BOUNDS.add(usize::SERIALIZED_SIZE_BOUNDS);
    fn serialize_into<W: Writer>(&self, writer: &mut W) -> Result<(), SerializeError> {
        u32::serialize_slice::<0, { usize::MAX }, _>(self.storage(), writer)?;
        self.len().serialize_into(writer)
    }

    fn deserialize_from<R: Reader>(reader: &mut R) -> Result<Self, DeserializeError> {
        let storage = u32::deserialize_vec::<0, { usize::MAX }, _>(reader)?;
        let nbits = usize::deserialize_from(reader)?;

        // `BitVec` requires that the backing `Vec<u32>` has exact length `nbits.div_ceil(32)` and
        // that any trailing unused bits in the final `u32` block are zeroed. Validating these
        // invariants upfront lets us move `storage` directly into `BitVec` in O(1) rather than
        // rebuilding it bit-by-bit.
        if storage.len() != nbits.div_ceil(32) {
            return Err(DeserializeError::InvalidBitVec);
        }
        let extra_bits = nbits % 32;
        if extra_bits > 0 {
            let mask = (1u32 << extra_bits) - 1;
            if storage[storage.len() - 1] & !mask != 0 {
                return Err(DeserializeError::InvalidBitVec);
            }
        }

        let mut bv = bit_vec::BitVec::default();
        // SAFETY: We verified above that `storage.len()` equals `nbits.div_ceil(32)`
        // and that any unused bits in the final block are zero, upholding BitVec's internal
        // invariants.
        unsafe {
            *bv.storage_mut() = storage;
            bv.set_len(nbits);
        }
        Ok(bv)
    }

    fn serialized_size(&self) -> u64 {
        u32::slice_serialized_size(self.storage()) + self.len().serialized_size()
    }

    fn fingerprint() -> String {
        "bit_vec::BitVec<u32>".to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deserialize_from;
    use crate::tests::assert_roundtrip;

    #[test]
    fn test_string() {
        for s in [
            String::new(),
            "a".to_owned(),
            "hello world".to_owned(),
            "fxfs_serialization 🚀✨🎉".to_owned(),
            "x".repeat(250),
            "y".repeat(251),
            "z".repeat(1024),
        ] {
            assert_roundtrip(&s, "String");
        }

        // Invalid UTF-8 bytes after length prefix must fail with InvalidUtf8.
        let invalid_utf8 = [2u8, 0xff, 0xfe];
        assert_eq!(
            deserialize_from::<String, _>(invalid_utf8.as_slice()),
            Err(DeserializeError::InvalidUtf8)
        );

        // Corrupt u64::MAX length prefix must fail with UnexpectedEof before allocating.
        let mut corrupt_len = Vec::new();
        u64::MAX.serialize_into(&mut corrupt_len).unwrap();
        assert_eq!(
            deserialize_from::<String, _>(corrupt_len.as_slice()),
            Err(DeserializeError::UnexpectedEof)
        );
    }

    #[test]
    fn test_u8_arrays() {
        assert_eq!(assert_roundtrip(&[0u8; 0], "[u8;0]"), Vec::<u8>::new());
        assert_eq!(assert_roundtrip(&[42u8; 1], "[u8;1]"), vec![42]);
        assert_eq!(assert_roundtrip(&[1u8, 2, 3, 4], "[u8;4]"), vec![1, 2, 3, 4]);
        assert_eq!(assert_roundtrip(&[0xabu8; 32], "[u8;32]"), vec![0xab; 32]);
    }

    #[test]
    fn test_option() {
        assert_eq!(assert_roundtrip(&None::<u64>, "Option<u64>"), vec![0]);
        assert_eq!(assert_roundtrip(&Some(42u64), "Option<u64>"), vec![1, 42]);
        assert_roundtrip(&Some("nested".to_owned()), "Option<String>");
        assert_roundtrip(&Some(Some(vec![1u32, 2, 3])), "Option<Option<Vec<u32>>>");

        for invalid_tag in 2u8..=255u8 {
            assert_eq!(
                deserialize_from::<Option<u8>, _>(&mut [invalid_tag, 0].as_slice()),
                Err(DeserializeError::InvalidOptionTag)
            );
        }
    }

    #[test]
    fn test_range() {
        assert_roundtrip(&(0u64..0u64), "Range<u64>");
        assert_roundtrip(&(10u64..1000u64), "Range<u64>");
        assert_roundtrip(&(-500i64..500i64), "Range<i64>");
    }

    #[test]
    fn test_vec_and_box() {
        assert_roundtrip(&Vec::<u8>::new(), "Vec<u8>");
        assert_roundtrip(&vec![0u8, 1, 250, 251, 255], "Vec<u8>");
        assert_roundtrip(&Vec::<[u8; 4]>::new(), "Vec<[u8;4]>");
        assert_roundtrip(&vec![[1u8, 2, 3, 4], [5, 6, 7, 8]], "Vec<[u8;4]>");
        assert_roundtrip(&(0..300u32).collect::<Vec<u32>>(), "Vec<u32>");
        assert_roundtrip(&vec![vec![1u16, 2], vec![], vec![251, u16::MAX]], "Vec<Vec<u16>>");

        let empty_boxed_slice: Box<[u64]> = Vec::new().into_boxed_slice();
        assert_roundtrip(&empty_boxed_slice, "Box<[u64]>");
        let boxed_slice: Box<[u64]> = vec![0u64, 1, 250, 251, u64::MAX].into_boxed_slice();
        assert_roundtrip(&boxed_slice, "Box<[u64]>");
        let boxed_u8_arrays: Box<[[u8; 4]]> = vec![[1u8, 2, 3, 4], [9, 8, 7, 6]].into_boxed_slice();
        assert_roundtrip(&boxed_u8_arrays, "Box<[[u8;4]]>");

        assert_roundtrip(&Box::new(42u64), "Box<u64>");
        assert_roundtrip(&Box::new("boxed string".to_owned()), "Box<String>");

        assert_roundtrip(&Box::new(()), "Box<()>");

        // Corrupt u64::MAX length prefix must fail with UnexpectedEof before allocating.
        let mut corrupt_len = Vec::new();
        u64::MAX.serialize_into(&mut corrupt_len).unwrap();
        assert_eq!(
            deserialize_from::<Vec<u8>, _>(&mut corrupt_len.as_slice()),
            Err(DeserializeError::UnexpectedEof)
        );
        assert_eq!(
            deserialize_from::<Box<[u8]>, _>(&mut corrupt_len.as_slice()),
            Err(DeserializeError::UnexpectedEof)
        );
        assert_eq!(
            deserialize_from::<Vec<[u8; 4]>, _>(&mut corrupt_len.as_slice()),
            Err(DeserializeError::UnexpectedEof)
        );
        assert_eq!(
            deserialize_from::<Box<[[u8; 4]]>, _>(&mut corrupt_len.as_slice()),
            Err(DeserializeError::UnexpectedEof)
        );
        assert_eq!(
            deserialize_from::<Vec<u64>, _>(&mut corrupt_len.as_slice()),
            Err(DeserializeError::UnexpectedEof)
        );
    }

    #[test]
    fn test_prealloc_capacity_bounds() {
        assert_eq!(prealloc_capacity::<()>(usize::MAX), 0);
        assert_eq!(prealloc_capacity::<u8>(0), 0);
        assert_eq!(prealloc_capacity::<u8>(100), 100);
        assert_eq!(prealloc_capacity::<u8>(usize::MAX), MAX_PREALLOC_BYTES);
        assert_eq!(prealloc_capacity::<[u8; 4096]>(10), 10);
        assert_eq!(prealloc_capacity::<[u8; 4096]>(1_000_000), MAX_PREALLOC_BYTES / 4096);
        assert_eq!(prealloc_capacity::<[u8; 2 * 1024 * 1024]>(10), 0);

        // Fixed-size 4 KiB elements have `elem_min >= 4096`, so a 1 MiB buffer claiming
        // `len = 1_048_576` elements is rejected upfront in `read_collection_len` before
        // allocating. Include `(u8, [u8; 4096])` alongside `[u8; 4096]` so both the generic
        // `FxfsSerialization::deserialize_vec` path and the `[u8; N]` specialization are checked.
        const LEN: usize = 1024 * 1024;
        let mut buf = Vec::with_capacity(LEN + 9);
        LEN.serialize_into(&mut buf).unwrap();
        buf.resize(buf.len() + LEN, 0);

        assert_eq!(
            deserialize_from::<Vec<[u8; 4096]>, _>(buf.as_slice()),
            Err(DeserializeError::UnexpectedEof)
        );
        assert_eq!(
            deserialize_from::<Box<[[u8; 4096]]>, _>(buf.as_slice()),
            Err(DeserializeError::UnexpectedEof)
        );
        assert_eq!(
            deserialize_from::<Vec<(u8, [u8; 4096])>, _>(buf.as_slice()),
            Err(DeserializeError::UnexpectedEof)
        );
        assert_eq!(
            deserialize_from::<Box<[(u8, [u8; 4096])]>, _>(buf.as_slice()),
            Err(DeserializeError::UnexpectedEof)
        );
        assert_eq!(
            deserialize_from::<HashMap<u8, [u8; 4096]>, _>(buf.as_slice()),
            Err(DeserializeError::UnexpectedEof)
        );
        assert_eq!(
            deserialize_from::<HashSet<[u8; 4096]>, _>(buf.as_slice()),
            Err(DeserializeError::UnexpectedEof)
        );

        // `Option<[u8; 4096]>` has `min() == 1` (due to `None`), so `len = 1 MiB` passes the
        // `len * elem_min <= reader.remaining()` check on a 1 MiB buffer. Filling the body with
        // invalid `Option` tag `2u8` exercises `prealloc_capacity` (1 MiB cap instead of ~4 GiB)
        // and fails immediately on element 0.
        let mut opt_buf = Vec::with_capacity(LEN + 9);
        LEN.serialize_into(&mut opt_buf).unwrap();
        opt_buf.resize(opt_buf.len() + LEN, 2u8);
        assert_eq!(
            deserialize_from::<Vec<Option<[u8; 4096]>>, _>(opt_buf.as_slice()),
            Err(DeserializeError::InvalidOptionTag)
        );
        assert_eq!(
            deserialize_from::<Box<[Option<[u8; 4096]>]>, _>(opt_buf.as_slice()),
            Err(DeserializeError::InvalidOptionTag)
        );
        assert_eq!(
            deserialize_from::<HashSet<Option<[u8; 4096]>>, _>(opt_buf.as_slice()),
            Err(DeserializeError::InvalidOptionTag)
        );

        // For `HashMap<u8, Option<[u8; 4096]>>`, `elem_min == 2`, so `LEN / 2` entries pass the
        // remaining-byte check on a 1 MiB buffer (~2 GiB without `prealloc_capacity`).
        let map_len = LEN / 2;
        let mut opt_map_buf = Vec::with_capacity(LEN + 9);
        map_len.serialize_into(&mut opt_map_buf).unwrap();
        opt_map_buf.resize(opt_map_buf.len() + LEN, 2u8);
        assert_eq!(
            deserialize_from::<HashMap<u8, Option<[u8; 4096]>>, _>(opt_map_buf.as_slice()),
            Err(DeserializeError::InvalidOptionTag)
        );
    }

    #[test]
    fn test_maps_and_sets() {
        let mut bmap = BTreeMap::<u64, String>::new();
        assert_roundtrip(&bmap, "BTreeMap<u64,String>");
        bmap.insert(1, "one".to_owned());
        bmap.insert(251, "two-fifty-one".to_owned());
        bmap.insert(u64::MAX, "max".to_owned());
        assert_roundtrip(&bmap, "BTreeMap<u64,String>");

        let mut bset = BTreeSet::<i64>::new();
        assert_roundtrip(&bset, "BTreeSet<i64>");
        bset.extend([i64::MIN, -251, -1, 0, 1, 251, i64::MAX]);
        assert_roundtrip(&bset, "BTreeSet<i64>");

        let mut hmap = HashMap::<u32, String>::new();
        assert_roundtrip(&hmap, "HashMap<u32,String>");
        for k in 0..20u32 {
            hmap.insert(k, format!("val_{k}"));
        }
        assert_roundtrip(&hmap, "HashMap<u32,String>");

        let mut hset = HashSet::<u64>::new();
        assert_roundtrip(&hset, "HashSet<u64>");
        for k in 0..20u64 {
            hset.insert(k * 300);
        }
        assert_roundtrip(&hset, "HashSet<u64>");

        // Maps with zero-sized value types (e.g. `()`) roundtrip cleanly because the key still
        // consumes >= 1 byte per entry.
        let mut unit_bmap = BTreeMap::<u64, ()>::new();
        unit_bmap.insert(1, ());
        unit_bmap.insert(42, ());
        assert_roundtrip(&unit_bmap, "BTreeMap<u64,()>");

        let mut unit_hmap = HashMap::<u64, ()>::new();
        unit_hmap.insert(1, ());
        unit_hmap.insert(42, ());
        assert_roundtrip(&unit_hmap, "HashMap<u64,()>");

        // Non-default BuildHasher for HashMap and HashSet.
        #[derive(Default)]
        struct SimpleBuildHasher;
        impl std::hash::BuildHasher for SimpleBuildHasher {
            type Hasher = std::collections::hash_map::DefaultHasher;
            fn build_hasher(&self) -> Self::Hasher {
                std::collections::hash_map::DefaultHasher::new()
            }
        }
        let mut custom_hmap = HashMap::<u32, String, SimpleBuildHasher>::default();
        custom_hmap.insert(10, "ten".to_owned());
        custom_hmap.insert(20, "twenty".to_owned());
        assert_roundtrip(&custom_hmap, "HashMap<u32,String>");

        let mut custom_hset = HashSet::<u64, SimpleBuildHasher>::default();
        custom_hset.insert(100);
        custom_hset.insert(200);
        assert_roundtrip(&custom_hset, "HashSet<u64>");

        // Duplicate keys on the wire: last value wins for maps, duplicates deduplicate for sets.
        let mut dup_map_buf = Vec::new();
        2usize.serialize_into(&mut dup_map_buf).unwrap();
        1u64.serialize_into(&mut dup_map_buf).unwrap();
        "first".to_owned().serialize_into(&mut dup_map_buf).unwrap();
        1u64.serialize_into(&mut dup_map_buf).unwrap();
        "second".to_owned().serialize_into(&mut dup_map_buf).unwrap();

        let decoded_bmap: BTreeMap<u64, String> = deserialize_from(dup_map_buf.as_slice()).unwrap();
        assert_eq!(decoded_bmap.len(), 1);
        assert_eq!(decoded_bmap.get(&1).map(String::as_str), Some("second"));

        let decoded_hmap: HashMap<u64, String> = deserialize_from(dup_map_buf.as_slice()).unwrap();
        assert_eq!(decoded_hmap.len(), 1);
        assert_eq!(decoded_hmap.get(&1).map(String::as_str), Some("second"));

        let mut dup_set_buf = Vec::new();
        2usize.serialize_into(&mut dup_set_buf).unwrap();
        7i64.serialize_into(&mut dup_set_buf).unwrap();
        7i64.serialize_into(&mut dup_set_buf).unwrap();

        let decoded_bset: BTreeSet<i64> = deserialize_from(dup_set_buf.as_slice()).unwrap();
        assert_eq!(decoded_bset, BTreeSet::from([7i64]));

        let decoded_hset: HashSet<i64> = deserialize_from(dup_set_buf.as_slice()).unwrap();
        assert_eq!(decoded_hset, HashSet::from([7i64]));

        // Corrupt u64::MAX length prefix must fail with UnexpectedEof before allocating or looping.
        let mut corrupt_len = Vec::new();
        u64::MAX.serialize_into(&mut corrupt_len).unwrap();
        assert_eq!(
            deserialize_from::<BTreeMap<u64, String>, _>(&mut corrupt_len.as_slice()),
            Err(DeserializeError::UnexpectedEof)
        );
        assert_eq!(
            deserialize_from::<BTreeSet<i64>, _>(&mut corrupt_len.as_slice()),
            Err(DeserializeError::UnexpectedEof)
        );
        assert_eq!(
            deserialize_from::<HashMap<u32, String>, _>(&mut corrupt_len.as_slice()),
            Err(DeserializeError::UnexpectedEof)
        );
        assert_eq!(
            deserialize_from::<HashSet<u64>, _>(&mut corrupt_len.as_slice()),
            Err(DeserializeError::UnexpectedEof)
        );
    }

    #[test]
    fn test_bitvec() {
        for len in [0usize, 1, 7, 8, 31, 32, 33, 63, 64, 65, 130] {
            let mut bv = bit_vec::BitVec::<u32>::from_elem(len, false);
            for i in (0..len).step_by(3) {
                bv.set(i, true);
            }
            assert_roundtrip(&bv, "bit_vec::BitVec<u32>");

            let all_ones = bit_vec::BitVec::<u32>::from_elem(len, true);
            assert_roundtrip(&all_ones, "bit_vec::BitVec<u32>");
        }

        // Storage block count mismatch (1 block for nbits = 0) must fail with InvalidBitVec.
        let mut bad_len_buf = Vec::new();
        vec![0u32].serialize_into(&mut bad_len_buf).unwrap();
        0usize.serialize_into(&mut bad_len_buf).unwrap();
        assert_eq!(
            deserialize_from::<bit_vec::BitVec<u32>, _>(&mut bad_len_buf.as_slice()),
            Err(DeserializeError::InvalidBitVec)
        );

        // Storage block count mismatch (0 blocks for nbits = 5) must fail with InvalidBitVec.
        let mut too_few_blocks_buf = Vec::new();
        Vec::<u32>::new().serialize_into(&mut too_few_blocks_buf).unwrap();
        5usize.serialize_into(&mut too_few_blocks_buf).unwrap();
        assert_eq!(
            deserialize_from::<bit_vec::BitVec<u32>, _>(&mut too_few_blocks_buf.as_slice()),
            Err(DeserializeError::InvalidBitVec)
        );

        // Non-zero trailing unused bits in final u32 block (bit 5 set when nbits = 5) must fail.
        let mut dirty_trailing_buf = Vec::new();
        vec![1u32 << 5].serialize_into(&mut dirty_trailing_buf).unwrap();
        5usize.serialize_into(&mut dirty_trailing_buf).unwrap();
        assert_eq!(
            deserialize_from::<bit_vec::BitVec<u32>, _>(&mut dirty_trailing_buf.as_slice()),
            Err(DeserializeError::InvalidBitVec)
        );

        // Non-zero trailing unused bits in a multi-block BitVec (nbits = 33, bit 1 of block 1 set).
        let mut dirty_multi_block_buf = Vec::new();
        vec![u32::MAX, 1u32 << 1].serialize_into(&mut dirty_multi_block_buf).unwrap();
        33usize.serialize_into(&mut dirty_multi_block_buf).unwrap();
        assert_eq!(
            deserialize_from::<bit_vec::BitVec<u32>, _>(dirty_multi_block_buf.as_slice()),
            Err(DeserializeError::InvalidBitVec)
        );

        // nbits = usize::MAX must exercise `div_ceil(32)` without overflowing and fail cleanly.
        let mut max_nbits_buf = Vec::new();
        vec![0u32].serialize_into(&mut max_nbits_buf).unwrap();
        usize::MAX.serialize_into(&mut max_nbits_buf).unwrap();
        assert_eq!(
            deserialize_from::<bit_vec::BitVec<u32>, _>(max_nbits_buf.as_slice()),
            Err(DeserializeError::InvalidBitVec)
        );
    }

    #[test]
    fn test_collection_size_bounds() {
        assert_eq!(String::SERIALIZED_SIZE_BOUNDS, SerializedSizeBounds::unbounded(1));

        assert_eq!(<[u8; 0]>::SERIALIZED_SIZE_BOUNDS, SerializedSizeBounds::ZERO);
        assert_eq!(<[u8; 16]>::SERIALIZED_SIZE_BOUNDS, SerializedSizeBounds::fixed(16));

        assert_eq!(Option::<()>::SERIALIZED_SIZE_BOUNDS, SerializedSizeBounds::fixed(1));
        assert_eq!(Option::<u64>::SERIALIZED_SIZE_BOUNDS, SerializedSizeBounds::bounded(1, 10));
        assert_eq!(Option::<String>::SERIALIZED_SIZE_BOUNDS, SerializedSizeBounds::unbounded(1));

        assert_eq!(Range::<u8>::SERIALIZED_SIZE_BOUNDS, SerializedSizeBounds::fixed(2));
        assert_eq!(Range::<u64>::SERIALIZED_SIZE_BOUNDS, SerializedSizeBounds::bounded(2, 18));
        assert_eq!(Range::<String>::SERIALIZED_SIZE_BOUNDS, SerializedSizeBounds::unbounded(2));
        assert_eq!((1u8..5u8).serialized_size(), 2);

        assert_eq!(Box::<[u8; 8]>::SERIALIZED_SIZE_BOUNDS, SerializedSizeBounds::fixed(8));
        assert_eq!(Box::<u64>::SERIALIZED_SIZE_BOUNDS, SerializedSizeBounds::bounded(1, 9));
        assert_eq!(Box::<String>::SERIALIZED_SIZE_BOUNDS, SerializedSizeBounds::unbounded(1));

        assert_eq!(Vec::<u8>::SERIALIZED_SIZE_BOUNDS, SerializedSizeBounds::unbounded(1));
        assert_eq!(Box::<[u8]>::SERIALIZED_SIZE_BOUNDS, SerializedSizeBounds::unbounded(1));
        assert_eq!(
            BTreeMap::<u64, u64>::SERIALIZED_SIZE_BOUNDS,
            SerializedSizeBounds::unbounded(1)
        );
        assert_eq!(HashMap::<u64, u64>::SERIALIZED_SIZE_BOUNDS, SerializedSizeBounds::unbounded(1));
        assert_eq!(BTreeSet::<u64>::SERIALIZED_SIZE_BOUNDS, SerializedSizeBounds::unbounded(1));
        assert_eq!(HashSet::<u64>::SERIALIZED_SIZE_BOUNDS, SerializedSizeBounds::unbounded(1));
        assert_eq!(
            bit_vec::BitVec::<u32>::SERIALIZED_SIZE_BOUNDS,
            SerializedSizeBounds::unbounded(2)
        );

        // Fixed-size maps and sets compute `serialized_size()` in O(1) via `fixed_size()`.
        let fixed_bmap = BTreeMap::from([(1u8, [0xaa; 4]), (2u8, [0xbb; 4])]);
        assert_roundtrip(&fixed_bmap, "BTreeMap<u8,[u8;4]>");
        let fixed_hmap = HashMap::from([(1u8, [0xaa; 4]), (2u8, [0xbb; 4])]);
        assert_roundtrip(&fixed_hmap, "HashMap<u8,[u8;4]>");
        let fixed_bset = BTreeSet::from([[1u8; 4], [2u8; 4]]);
        assert_roundtrip(&fixed_bset, "BTreeSet<[u8;4]>");
        let fixed_hset = HashSet::from([[1u8; 4], [2u8; 4]]);
        assert_roundtrip(&fixed_hset, "HashSet<[u8;4]>");
    }

    #[test]
    fn test_collection_len_rejects_early_using_min_elem_size() {
        // Claim 2 elements of a 9-byte minimum type (`(bool, [u8; 8])`, or key `bool` + value
        // `[u8; 8]` for maps) with only 10 remaining bytes filled with invalid `bool` byte `2u8`.
        // Because `len (2) <= remaining (10) < len * elem_min (18)`, `read_collection_len`
        // must fail upfront with `UnexpectedEof` before decoding element 0 (which would otherwise
        // fail with `InvalidBool`).
        let mut buf = vec![2u8; 1 + 10];
        buf[0] = 2;

        assert_eq!(
            deserialize_from::<Vec<(bool, [u8; 8])>, _>(buf.as_slice()),
            Err(DeserializeError::UnexpectedEof)
        );
        assert_eq!(
            deserialize_from::<Box<[(bool, [u8; 8])]>, _>(buf.as_slice()),
            Err(DeserializeError::UnexpectedEof)
        );
        assert_eq!(
            deserialize_from::<BTreeMap<bool, [u8; 8]>, _>(buf.as_slice()),
            Err(DeserializeError::UnexpectedEof)
        );
        assert_eq!(
            deserialize_from::<HashMap<bool, [u8; 8]>, _>(buf.as_slice()),
            Err(DeserializeError::UnexpectedEof)
        );
        assert_eq!(
            deserialize_from::<BTreeSet<(bool, [u8; 8])>, _>(buf.as_slice()),
            Err(DeserializeError::UnexpectedEof)
        );
        assert_eq!(
            deserialize_from::<HashSet<(bool, [u8; 8])>, _>(buf.as_slice()),
            Err(DeserializeError::UnexpectedEof)
        );
    }
}
