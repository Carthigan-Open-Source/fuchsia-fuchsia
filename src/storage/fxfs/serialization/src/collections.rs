// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! [`FxfsSerialization`] implementations for strings, fixed-size byte arrays (`[u8; N]`), wrapper
//! and range types (`Option<T>`, `Range<T>`, `Box<T>`, `Box<[T]>`), standard library collections
//! (`Vec<T>`, `BTreeMap<K, V>`, `HashMap<K, V, S>`, `BTreeSet<T>`, `HashSet<T, S>`), and
//! [`bit_vec::BitVec<u32>`].

use crate::FxfsSerialization;
use crate::error::{DeserializeError, SerializeError};
use crate::reader::Reader;
use crate::writer::Writer;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::hash::Hash;
use std::ops::Range;

/// Maximum number of bytes to pre-allocate upfront when deserializing variable-length collections.
///
/// Even after verifying `len <= reader.remaining()`, a corrupt length prefix could otherwise
/// request `len * size_of::<T>()` bytes upfront before decoding a single element (for example,
/// `Vec<[u8; 4096]>` on a 1 MiB buffer requesting ~4 GiB upfront). Matching `serde`'s cautious
/// allocation strategy, collections cap initial pre-allocation to 1 MiB and grow lazily as
/// elements are actually decoded from the input.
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
    fn serialize_into<W: Writer>(&self, writer: &mut W) -> Result<(), SerializeError> {
        self.len().serialize_into(writer)?;
        writer.write_bytes(self.as_bytes())
    }

    fn deserialize_from<R: Reader>(reader: &mut R) -> Result<Self, DeserializeError> {
        let len = usize::deserialize_from(reader)?;
        // Copy the bytes into an owned `Vec<u8>` via `read_bytes` *before* validating UTF-8.
        // `reader` may be a `PtrByteSlice` pointing to shared memory that could be modified
        // concurrently by another process, so validating UTF-8 in place before copying would allow
        // a TOCTOU bug.
        String::from_utf8(reader.read_bytes(len)?).map_err(|_| DeserializeError::InvalidUtf8)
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
    fn serialize_slice<W: Writer>(slice: &[Self], writer: &mut W) -> Result<(), SerializeError> {
        slice.len().serialize_into(writer)?;
        writer.write_bytes(slice.as_flattened())
    }

    #[inline(always)]
    fn deserialize_vec<R: Reader>(reader: &mut R) -> Result<Vec<Self>, DeserializeError> {
        // Disallow zero-length arrays in `Vec<[u8; N]>` because `[u8; 0]` is a zero-sized type and
        // consumes 0 bytes per element, which would allow a corrupt `u64::MAX` length prefix to
        // claim an unbounded length from 0 input bytes.
        const {
            assert!(
                N > 0,
                "FxfsSerialization cannot deserialize Vec<[u8; 0]> because [u8; 0] consumes 0 bytes"
            );
        }
        let len = usize::deserialize_from(reader)?;
        let byte_len = len.checked_mul(N).ok_or(DeserializeError::UnexpectedEof)?;
        if byte_len > reader.remaining() {
            return Err(DeserializeError::UnexpectedEof);
        }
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

    #[inline(always)]
    fn slice_serialized_size(slice: &[Self]) -> u64 {
        slice.len().serialized_size() + (slice.len() as u64) * (N as u64)
    }
}

impl<T: FxfsSerialization> FxfsSerialization for Option<T> {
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
        self.start.serialized_size() + self.end.serialized_size()
    }

    fn fingerprint() -> String {
        format!("Range<{}>", T::fingerprint())
    }
}

impl<T: FxfsSerialization> FxfsSerialization for Vec<T> {
    fn serialize_into<W: Writer>(&self, writer: &mut W) -> Result<(), SerializeError> {
        T::serialize_slice(self, writer)
    }

    fn deserialize_from<R: Reader>(reader: &mut R) -> Result<Self, DeserializeError> {
        T::deserialize_vec(reader)
    }

    fn serialized_size(&self) -> u64 {
        T::slice_serialized_size(self)
    }

    fn fingerprint() -> String {
        format!("Vec<{}>", T::fingerprint())
    }
}

impl<T: FxfsSerialization> FxfsSerialization for Box<[T]> {
    fn serialize_into<W: Writer>(&self, writer: &mut W) -> Result<(), SerializeError> {
        T::serialize_slice(self, writer)
    }

    fn deserialize_from<R: Reader>(reader: &mut R) -> Result<Self, DeserializeError> {
        Ok(T::deserialize_vec(reader)?.into_boxed_slice())
    }

    fn serialized_size(&self) -> u64 {
        T::slice_serialized_size(self)
    }

    fn fingerprint() -> String {
        format!("Box<[{}]>", T::fingerprint())
    }
}

impl<T: FxfsSerialization> FxfsSerialization for Box<T> {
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

impl<K: FxfsSerialization + Ord, V: FxfsSerialization> FxfsSerialization for BTreeMap<K, V> {
    fn serialize_into<W: Writer>(&self, writer: &mut W) -> Result<(), SerializeError> {
        self.len().serialize_into(writer)?;
        for (k, v) in self.iter() {
            k.serialize_into(writer)?;
            v.serialize_into(writer)?;
        }
        Ok(())
    }

    fn deserialize_from<R: Reader>(reader: &mut R) -> Result<Self, DeserializeError> {
        let len = usize::deserialize_from(reader)?;
        // Bound the loop count by `reader.remaining()` so corrupt length prefixes fail immediately
        // instead of looping unboundedly if both `K` and `V` consume 0 wire bytes. Using `len`
        // (rather than `2 * len`) still allows maps where one side is zero-wire-byte (such as
        // `BTreeMap<u64, ()>`).
        if len > reader.remaining() {
            return Err(DeserializeError::UnexpectedEof);
        }
        let mut map = Self::new();
        for _ in 0..len {
            map.insert(K::deserialize_from(reader)?, V::deserialize_from(reader)?);
        }
        Ok(map)
    }

    fn serialized_size(&self) -> u64 {
        let mut size = self.len().serialized_size();
        for (k, v) in self.iter() {
            size += k.serialized_size() + v.serialized_size()
        }
        size
    }

    fn fingerprint() -> String {
        format!("BTreeMap<{},{}>", K::fingerprint(), V::fingerprint())
    }
}

impl<K: FxfsSerialization + Eq + Hash, V: FxfsSerialization, S: std::hash::BuildHasher + Default>
    FxfsSerialization for HashMap<K, V, S>
{
    fn serialize_into<W: Writer>(&self, writer: &mut W) -> Result<(), SerializeError> {
        self.len().serialize_into(writer)?;
        for (k, v) in self.iter() {
            k.serialize_into(writer)?;
            v.serialize_into(writer)?;
        }
        Ok(())
    }

    fn deserialize_from<R: Reader>(reader: &mut R) -> Result<Self, DeserializeError> {
        let len = usize::deserialize_from(reader)?;
        // Bound the loop count by `reader.remaining()` (still allowing `HashMap<K, ()>`) and cap
        // upfront capacity via `prealloc_capacity` to avoid OOM from corrupt length prefixes.
        if len > reader.remaining() {
            return Err(DeserializeError::UnexpectedEof);
        }
        let mut map =
            Self::with_capacity_and_hasher(prealloc_capacity::<(K, V)>(len), Default::default());
        for _ in 0..len {
            map.insert(K::deserialize_from(reader)?, V::deserialize_from(reader)?);
        }
        Ok(map)
    }

    fn serialized_size(&self) -> u64 {
        let mut size = self.len().serialized_size();
        for (k, v) in self.iter() {
            size += k.serialized_size() + v.serialized_size()
        }
        size
    }

    fn fingerprint() -> String {
        format!("HashMap<{},{}>", K::fingerprint(), V::fingerprint())
    }
}

impl<T: FxfsSerialization + Ord> FxfsSerialization for BTreeSet<T> {
    fn serialize_into<W: Writer>(&self, writer: &mut W) -> Result<(), SerializeError> {
        self.len().serialize_into(writer)?;
        for i in self.iter() {
            i.serialize_into(writer)?;
        }
        Ok(())
    }

    fn deserialize_from<R: Reader>(reader: &mut R) -> Result<Self, DeserializeError> {
        let len = usize::deserialize_from(reader)?;
        // Bound the loop count by `reader.remaining()` so corrupt length prefixes fail immediately
        // instead of looping unboundedly on zero-wire-byte types.
        if len > reader.remaining() {
            return Err(DeserializeError::UnexpectedEof);
        }
        let mut set = Self::new();
        for _ in 0..len {
            set.insert(T::deserialize_from(reader)?);
        }
        Ok(set)
    }

    fn serialized_size(&self) -> u64 {
        let mut size = self.len().serialized_size();
        for k in self.iter() {
            size += k.serialized_size()
        }
        size
    }

    fn fingerprint() -> String {
        format!("BTreeSet<{}>", T::fingerprint())
    }
}

impl<T: FxfsSerialization + Eq + Hash, S: std::hash::BuildHasher + Default> FxfsSerialization
    for HashSet<T, S>
{
    fn serialize_into<W: Writer>(&self, writer: &mut W) -> Result<(), SerializeError> {
        self.len().serialize_into(writer)?;
        for k in self.iter() {
            k.serialize_into(writer)?;
        }
        Ok(())
    }

    fn deserialize_from<R: Reader>(reader: &mut R) -> Result<Self, DeserializeError> {
        let len = usize::deserialize_from(reader)?;
        // Bound the loop count by `reader.remaining()` and cap upfront capacity via
        // `prealloc_capacity` to avoid OOM from corrupt length prefixes.
        if len > reader.remaining() {
            return Err(DeserializeError::UnexpectedEof);
        }
        let mut set =
            Self::with_capacity_and_hasher(prealloc_capacity::<T>(len), Default::default());
        for _ in 0..len {
            set.insert(T::deserialize_from(reader)?);
        }
        Ok(set)
    }

    fn serialized_size(&self) -> u64 {
        let mut size = self.len().serialized_size();
        for i in self.iter() {
            size += i.serialized_size()
        }
        size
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
    fn serialize_into<W: Writer>(&self, writer: &mut W) -> Result<(), SerializeError> {
        u32::serialize_slice(self.storage(), writer)?;
        self.len().serialize_into(writer)
    }

    fn deserialize_from<R: Reader>(reader: &mut R) -> Result<Self, DeserializeError> {
        let storage = u32::deserialize_vec(reader)?;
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
        assert_roundtrip(&Vec::<()>::new(), "Vec<()>");
        // Non-empty `Vec<()>` with exact wire encoding (0 bytes per element) fails the
        // `len <= reader.remaining()` loop-bound check rather than risking an unbounded loop.
        assert_eq!(
            deserialize_from::<Vec<()>, _>([3u8].as_slice()),
            Err(DeserializeError::UnexpectedEof)
        );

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
            deserialize_from::<Vec<()>, _>(corrupt_len.as_slice()),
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

        // A 1 MiB buffer claiming `len = 1_048_576` elements passes `len <= reader.remaining()`,
        // and without `prealloc_capacity` would request ~4 GiB upfront for 4 KiB elements.
        // Include `(u8, [u8; 4096])` so the default `FxfsSerialization::deserialize_vec` loop is
        // exercised alongside the specialized `[u8; N]::deserialize_vec` fast path.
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
}
