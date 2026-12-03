// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Fixed-width little-endian slice encoding (`#[fxfs_serialize(with = "fixed_slice")]`).
//!
//! Annotating a `Vec<T>` or `Box<[T]>` field (where `T` implements [`Fixed`]) with
//! `#[fxfs_serialize(with = "fixed_slice")]` encodes the slice as a `usize` varint element-count
//! prefix followed by packed fixed-width little-endian elements.
//!
//! On little-endian targets, the entire slice is serialized and deserialized with a single bulk
//! memory copy (`memcpy`). On big-endian targets, the slice is bulk-copied and its elements are
//! byte-swapped in place.
//!
//! Note: `Vec<u8>`, `Box<[u8]>`, `Vec<[u8; N]>`, and `Box<[[u8; N]]>` already use a single bulk
//! memory copy by default via [`FxfsSerialization::serialize_slice`] and
//! [`FxfsSerialization::deserialize_vec`], so they do not need `with = "fixed_slice"`.

use crate::FxfsSerialization;
use crate::error::{DeserializeError, SerializeError};
use crate::fixed::Fixed;
use crate::reader::Reader;
use crate::writer::Writer;
use std::mem::MaybeUninit;
use zerocopy::IntoBytes as _;

mod private {
    pub trait Sealed {}
}

/// Sealed trait implemented by owned slice containers (`Vec<T>` and `Box<[T]>`) where `T: Fixed`.
pub trait FixedSlice:
    private::Sealed + Sized + AsRef<[Self::Element]> + From<Vec<Self::Element>>
{
    /// The element type stored in the slice.
    type Element: Fixed;

    /// Returns the structural fingerprint string for `Self` under `fixed_slice` encoding.
    fn container_fingerprint() -> String;
}

impl<T: Fixed> private::Sealed for Vec<T> {}
impl<T: Fixed> FixedSlice for Vec<T> {
    type Element = T;

    fn container_fingerprint() -> String {
        format!("Fixed<Vec<{}>>", T::inner_fingerprint())
    }
}

impl<T: Fixed> private::Sealed for Box<[T]> {}
impl<T: Fixed> FixedSlice for Box<[T]> {
    type Element = T;

    fn container_fingerprint() -> String {
        format!("Fixed<Box<[{}]>>", T::inner_fingerprint())
    }
}

/// Serializes `value` (`Vec<T>` or `Box<[T]>`) into `writer` as a `usize` varint length prefix
/// followed by packed fixed-width little-endian elements.
///
/// # Errors
///
/// Returns [`SerializeError::BufferTooSmall`] if a fixed-capacity writer runs out of space or
/// [`SerializeError::LimitExceeded`] if a [`LimitedWriter`](crate::LimitedWriter) limit is
/// exceeded. On `Err`, partial bytes may already have been written to `writer`.
#[inline(always)]
pub fn serialize_into<C: FixedSlice, W: Writer>(
    value: &C,
    writer: &mut W,
) -> Result<(), SerializeError> {
    let slice = value.as_ref();
    slice.len().serialize_into(writer)?;
    #[cfg(target_endian = "little")]
    {
        writer.write_bytes(slice.as_bytes())
    }
    #[cfg(target_endian = "big")]
    {
        let mut copy = slice.to_vec();
        C::Element::swap_bytes_slice(&mut copy);
        writer.write_bytes(copy.as_slice().as_bytes())
    }
}

/// Deserializes `C` (`Vec<T>` or `Box<[T]>`) from `reader`.
///
/// Note: zero-sized element types (such as `[u16; 0]`) are rejected at compile time via a `const`
/// assertion so every element consumes at least 1 wire byte and input length bounds allocation.
///
/// # Errors
///
/// Returns [`DeserializeError::InvalidVarint`] or [`DeserializeError::Overflow`] if the element
/// count prefix is malformed or exceeds `usize::MAX`, or [`DeserializeError::UnexpectedEof`] if
/// `count * size_of::<C::Element>()` overflows or exceeds `reader.remaining()`. On `Err`, the
/// cursor position of `reader` is unspecified.
#[inline(always)]
pub fn deserialize_from<C: FixedSlice, R: Reader>(reader: &mut R) -> Result<C, DeserializeError> {
    // Disallow zero-sized element types (such as `[u16; 0]`) so each element consumes at least 1
    // wire byte and `byte_len > reader.remaining()` bounds the allocation against remaining
    // input.
    const {
        assert!(
            std::mem::size_of::<C::Element>() > 0,
            "fixed_slice cannot deserialize zero-sized element types such as [T; 0]",
        );
    }
    let count = usize::deserialize_from(reader)?;
    let byte_len = count
        .checked_mul(std::mem::size_of::<C::Element>())
        .ok_or(DeserializeError::UnexpectedEof)?;
    if byte_len > reader.remaining() {
        return Err(DeserializeError::UnexpectedEof);
    }
    let mut vec = Vec::<C::Element>::with_capacity(count);
    // SAFETY: `vec.spare_capacity_mut()` has capacity for `count` elements (`byte_len` bytes).
    let dst = unsafe {
        std::slice::from_raw_parts_mut(
            vec.spare_capacity_mut().as_mut_ptr().cast::<MaybeUninit<u8>>(),
            byte_len,
        )
    };
    reader.read_bytes_uninit(dst)?;
    // SAFETY: `read_bytes_uninit` initialized all `byte_len` bytes (`count` elements), and
    // `C::Element: FromBytes` guarantees that every bit pattern is a valid initialized
    // `C::Element`.
    unsafe {
        vec.set_len(count);
    }
    #[cfg(target_endian = "big")]
    C::Element::swap_bytes_slice(&mut vec);
    Ok(C::from(vec))
}

/// Returns the serialized byte size of `value` (`Vec<T>` or `Box<[T]>`).
#[inline(always)]
pub fn serialized_size<C: FixedSlice>(value: &C) -> u64 {
    let len = value.as_ref().len();
    len.serialized_size() + (len as u64) * (std::mem::size_of::<C::Element>() as u64)
}

/// Returns the structural fingerprint string (`Fixed<Vec<T>>` or `Fixed<Box<[T]>>`) for `C`.
pub fn fingerprint<C: FixedSlice>() -> String {
    C::container_fingerprint()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_fixed_slice_roundtrip<C: FixedSlice + PartialEq + std::fmt::Debug>(
        val: C,
        expected_fp: &str,
    ) -> Vec<u8> {
        let mut buf = Vec::new();
        serialize_into(&val, &mut buf).unwrap();
        assert_eq!(serialized_size(&val), buf.len() as u64);
        assert_eq!(fingerprint::<C>(), expected_fp);

        let mut slice = buf.as_slice();
        assert_eq!(deserialize_from::<C, _>(&mut slice).unwrap(), val);
        assert_eq!(slice.remaining(), 0);

        for prefix_len in 0..buf.len() {
            let mut prefix_slice = &buf[..prefix_len];
            assert_eq!(
                deserialize_from::<C, _>(&mut prefix_slice),
                Err(DeserializeError::UnexpectedEof)
            );
        }
        buf
    }

    #[test]
    fn test_fixed_slice_vec_and_box() {
        assert_eq!(assert_fixed_slice_roundtrip(Vec::<u64>::new(), "Fixed<Vec<u64>>"), vec![0]);
        assert_eq!(
            assert_fixed_slice_roundtrip(vec![0x1234u16, 0x5678], "Fixed<Vec<u16>>"),
            vec![2, 0x34, 0x12, 0x78, 0x56],
        );
        assert_fixed_slice_roundtrip(vec![0x1234_5678u32, 0x9abc_def0], "Fixed<Vec<u32>>");
        assert_fixed_slice_roundtrip(
            vec![0x0102_0304_0506_0708u64, 0xf1f2_f3f4_f5f6_f7f8],
            "Fixed<Vec<u64>>",
        );
        assert_fixed_slice_roundtrip(
            vec![0x0102_0304_0506_0708_090a_0b0c_0d0e_0f10u128],
            "Fixed<Vec<u128>>",
        );
        assert_fixed_slice_roundtrip(vec![-1i64, i64::MIN, i64::MAX], "Fixed<Vec<i64>>");
        assert_fixed_slice_roundtrip(
            vec![[0x1234u16, 0x5678], [0x9abc, 0xdef0]],
            "Fixed<Vec<[u16;2]>>",
        );

        let empty_boxed: Box<[u64]> = Vec::new().into_boxed_slice();
        assert_eq!(assert_fixed_slice_roundtrip(empty_boxed, "Fixed<Box<[u64]>>"), vec![0]);

        let boxed: Box<[u64]> = vec![0x1122_3344_5566_7788u64, u64::MAX].into_boxed_slice();
        assert_fixed_slice_roundtrip(boxed, "Fixed<Box<[u64]>>");

        let boxed_arrays: Box<[[u32; 2]]> = vec![[0x1122_3344u32, 0x5566_7788]].into_boxed_slice();
        assert_eq!(
            assert_fixed_slice_roundtrip(boxed_arrays, "Fixed<Box<[[u32;2]]>>"),
            vec![1, 0x44, 0x33, 0x22, 0x11, 0x88, 0x77, 0x66, 0x55],
        );

        // Corrupt u64::MAX length prefix must fail with UnexpectedEof before allocating.
        let mut corrupt_len = Vec::new();
        u64::MAX.serialize_into(&mut corrupt_len).unwrap();
        assert_eq!(
            deserialize_from::<Vec<u64>, _>(&mut corrupt_len.as_slice()),
            Err(DeserializeError::UnexpectedEof)
        );
        assert_eq!(
            deserialize_from::<Box<[u64]>, _>(&mut corrupt_len.as_slice()),
            Err(DeserializeError::UnexpectedEof)
        );
    }
}
