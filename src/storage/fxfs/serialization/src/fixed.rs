// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Fixed-width little-endian integer and array encoding (`#[fxfs_serialize(with = "fixed")]`).
//!
//! By default, [`FxfsSerialization`](crate::FxfsSerialization) encodes multi-byte integer types
//! (`u16`, `u32`, `u64`, `u128`, `i16`, `i32`, `i64`, `i128`) using `bincode` variable-length
//! integers, and does not implement [`FxfsSerialization`](crate::FxfsSerialization) directly for
//! fixed-size arrays of multi-byte integers (`[T; N]`). Annotating a multi-byte integer or
//! fixed-size array field with `#[fxfs_serialize(with = "fixed")]` encodes it as fixed-width
//! little-endian bytes (`size_of::<T>()` bytes with no length prefix), which is more compact and
//! faster when values frequently have upper bits set (such as checksums, nanosecond timestamps, or
//! hashes) or when bulk-copying fixed-size integer arrays.

use crate::SerializedSizeBounds;
use crate::error::{DeserializeError, SerializeError};
use crate::reader::Reader;
use crate::writer::Writer;
use std::mem::MaybeUninit;
use zerocopy::{FromBytes, Immutable, IntoBytes};

mod private {
    pub trait Sealed {}
}

/// Sealed trait implemented by multi-byte primitive integer types (`u16`, `u32`, `u64`, `u128`,
/// `i16`, `i32`, `i64`, `i128`) and fixed-size arrays `[T; N]` thereof that support
/// `#[fxfs_serialize(with = "fixed")]` and `#[fxfs_serialize(with = "fixed_slice")]`.
///
/// Single-byte integers (`u8`, `i8`) and `[u8; N]` are intentionally excluded because their default
/// [`FxfsSerialization`](crate::FxfsSerialization) encoding already uses raw bytes.
///
/// The [`FromBytes`], [`IntoBytes`], and [`Immutable`] supertraits guarantee that `Self` has no
/// uninitialized padding bytes (so `&Self` and `&[Self]` can be viewed directly as `&[u8]` via
/// [`IntoBytes::as_bytes`]) and is valid for all bit patterns (so arbitrary bytes read from a
/// [`Reader`] can initialize `Self` via `MaybeUninit::assume_init` or `Vec::set_len`).
pub trait Fixed: private::Sealed + Copy + FromBytes + IntoBytes + Immutable {
    /// Reorders the bytes of every scalar element in `slice` in place.
    ///
    /// On big-endian targets, calling this before writing or after reading converts between native
    /// endianness and little-endian wire order.
    fn swap_bytes_slice(slice: &mut [Self]);

    /// Returns the structural fingerprint string for `Self` without the outer `Fixed<...>` wrapper.
    fn inner_fingerprint() -> String;
}

macro_rules! impl_fixed_scalar {
    ($($t:ty),* $(,)?) => {
        $(
            impl private::Sealed for $t {}
            impl Fixed for $t {
                #[inline(always)]
                fn swap_bytes_slice(slice: &mut [Self]) {
                    for elem in slice {
                        *elem = elem.swap_bytes();
                    }
                }

                fn inner_fingerprint() -> String {
                    stringify!($t).to_owned()
                }
            }
        )*
    };
}

impl_fixed_scalar!(u16, u32, u64, u128, i16, i32, i64, i128);

impl<T: Fixed, const N: usize> private::Sealed for [T; N] {}
impl<T: Fixed, const N: usize> Fixed for [T; N] {
    #[inline(always)]
    fn swap_bytes_slice(slice: &mut [Self]) {
        T::swap_bytes_slice(slice.as_flattened_mut());
    }

    fn inner_fingerprint() -> String {
        format!("[{};{N}]", T::inner_fingerprint())
    }
}

/// Returns the fixed serialized size bounds (`size_of::<T>()`) for a `with = "fixed"` field.
pub const fn serialized_size_bounds<T: Fixed>() -> SerializedSizeBounds {
    SerializedSizeBounds::fixed(std::mem::size_of::<T>())
}

/// Serializes `value` as fixed-width little-endian bytes (`size_of::<T>()` bytes with no length
/// prefix) into `writer`.
///
/// # Errors
///
/// Returns [`SerializeError::BufferTooSmall`] if a fixed-capacity writer runs out of space or
/// [`SerializeError::LimitExceeded`] if a [`LimitedWriter`](crate::LimitedWriter) limit is
/// exceeded. On `Err`, partial bytes may already have been written to `writer`.
#[inline(always)]
pub fn serialize_into<T: Fixed, W: Writer>(
    value: &T,
    writer: &mut W,
) -> Result<(), SerializeError> {
    #[cfg(target_endian = "little")]
    {
        writer.write_bytes(value.as_bytes())
    }
    #[cfg(target_endian = "big")]
    {
        let mut copy = *value;
        T::swap_bytes_slice(std::slice::from_mut(&mut copy));
        writer.write_bytes(copy.as_bytes())
    }
}

/// Deserializes `T` from fixed-width little-endian bytes in `reader`.
///
/// # Errors
///
/// Returns [`DeserializeError::UnexpectedEof`] if fewer than `size_of::<T>()` bytes remain in
/// `reader`. Built-in readers leave the cursor unchanged on error.
#[inline(always)]
pub fn deserialize_from<T: Fixed, R: Reader>(reader: &mut R) -> Result<T, DeserializeError> {
    let mut uninit = MaybeUninit::<T>::uninit();
    // SAFETY: `uninit` has size `size_of::<T>()` and can be written as a slice of
    // `MaybeUninit<u8>`.
    let dst = unsafe {
        std::slice::from_raw_parts_mut(
            uninit.as_mut_ptr().cast::<MaybeUninit<u8>>(),
            std::mem::size_of::<T>(),
        )
    };
    reader.read_bytes_uninit(dst)?;
    // SAFETY: `read_bytes_uninit` initialized all `size_of::<T>()` bytes of `uninit`, and
    // `T: FromBytes` guarantees that every bit pattern is a valid initialized `T`.
    #[allow(unused_mut)]
    let mut val = unsafe { uninit.assume_init() };
    #[cfg(target_endian = "big")]
    T::swap_bytes_slice(std::slice::from_mut(&mut val));
    Ok(val)
}

/// Returns the fixed serialized size (`size_of::<T>()`) of `value`.
#[inline(always)]
pub fn serialized_size<T: Fixed>(_value: &T) -> u64 {
    std::mem::size_of::<T>() as u64
}

/// Returns the structural fingerprint string (`Fixed<T>`) for a `with = "fixed"` field.
pub fn fingerprint<T: Fixed>() -> String {
    format!("Fixed<{}>", T::inner_fingerprint())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_fixed_roundtrip<T: Fixed + PartialEq + std::fmt::Debug>(
        val: T,
        expected_bytes: &[u8],
        expected_fp: &str,
    ) {
        assert_eq!(
            serialized_size_bounds::<T>(),
            SerializedSizeBounds::fixed(expected_bytes.len())
        );
        let mut buf = Vec::new();
        serialize_into(&val, &mut buf).unwrap();
        assert_eq!(buf, expected_bytes);
        assert_eq!(serialized_size(&val), expected_bytes.len() as u64);
        assert_eq!(fingerprint::<T>(), expected_fp);

        let mut slice = buf.as_slice();
        assert_eq!(deserialize_from::<T, _>(&mut slice).unwrap(), val);
        assert_eq!(slice.remaining(), 0);

        for prefix_len in 0..buf.len() {
            let mut prefix_slice = &buf[..prefix_len];
            assert_eq!(
                deserialize_from::<T, _>(&mut prefix_slice),
                Err(DeserializeError::UnexpectedEof)
            );
        }
    }

    #[test]
    fn test_fixed_scalars_and_arrays() {
        assert_fixed_roundtrip(0x1234u16, &[0x34, 0x12], "Fixed<u16>");
        assert_fixed_roundtrip(0x1234_5678u32, &[0x78, 0x56, 0x34, 0x12], "Fixed<u32>");
        assert_fixed_roundtrip(
            0x0102_0304_0506_0708u64,
            &[0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01],
            "Fixed<u64>",
        );
        assert_fixed_roundtrip(
            0x0102_0304_0506_0708_090a_0b0c_0d0e_0f10u128,
            &[
                0x10, 0x0f, 0x0e, 0x0d, 0x0c, 0x0b, 0x0a, 0x09, 0x08, 0x07, 0x06, 0x05, 0x04, 0x03,
                0x02, 0x01,
            ],
            "Fixed<u128>",
        );

        assert_fixed_roundtrip(-2i16, &(-2i16).to_le_bytes(), "Fixed<i16>");
        assert_fixed_roundtrip(-0x1234_5678i32, &(-0x1234_5678i32).to_le_bytes(), "Fixed<i32>");
        assert_fixed_roundtrip(
            -0x0102_0304_0506_0708i64,
            &(-0x0102_0304_0506_0708i64).to_le_bytes(),
            "Fixed<i64>",
        );
        assert_fixed_roundtrip(i128::MIN, &i128::MIN.to_le_bytes(), "Fixed<i128>");

        assert_fixed_roundtrip([0x1234u16, 0x5678], &[0x34, 0x12, 0x78, 0x56], "Fixed<[u16;2]>");
        assert_fixed_roundtrip(
            [0x0102_0304u32, 0x0506_0708],
            &[0x04, 0x03, 0x02, 0x01, 0x08, 0x07, 0x06, 0x05],
            "Fixed<[u32;2]>",
        );
        assert_fixed_roundtrip(
            [[0x0102u16, 0x0304], [0x0506, 0x0708]],
            &[0x02, 0x01, 0x04, 0x03, 0x06, 0x05, 0x08, 0x07],
            "Fixed<[[u16;2];2]>",
        );
    }

    #[test]
    fn test_swap_bytes_slice() {
        let mut scalars = [0x0102_0304u32, 0x0506_0708];
        u32::swap_bytes_slice(&mut scalars);
        assert_eq!(scalars, [0x0403_0201, 0x0807_0605]);

        let mut nested = [[[0x0102u16, 0x0304], [0x0506, 0x0708]]];
        <[[u16; 2]; 2]>::swap_bytes_slice(&mut nested);
        assert_eq!(nested, [[[0x0201, 0x0403], [0x0605, 0x0807]]]);
    }
}
