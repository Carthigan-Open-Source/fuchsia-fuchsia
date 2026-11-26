// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! In-memory buffer reader trait ([`Reader`]) for deserialization.
//!
//! # Design Notes
//! - **In-memory buffers instead of `std::io::Read`**: Fxfs always reads the entire block or
//!   record it is deserializing into memory first, so deserialization never performs streaming I/O
//!   and can operate directly on a contiguous memory range.
//! - **`&'a [u8]` vs [`PtrByteSlice`]**: Standard `&'a [u8]` slices copy directly from memory via
//!   slice operations, whereas [`PtrByteSlice`] may point to shared memory (such as a VMO mapped in
//!   another process) that could be concurrently modified. The [`Reader`] implementation for
//!   [`PtrByteSlice`] delegates all reads to [`PtrByteSlice`]'s safe methods (`read`, `to_vec`)
//!   rather than dereferencing raw pointers directly.

use crate::error::DeserializeError;
use storage_ptr_slice::PtrByteSlice;

/// Source buffer trait for [`crate::FxfsSerialization::deserialize_from`], implemented for `&[u8]`,
/// [`PtrByteSlice`], and `&mut R`.
///
/// Requires `Sized` intentionally so deserialization is always monomorphized via static dispatch
/// rather than `dyn Reader` dynamic dispatch.
pub trait Reader: Sized {
    /// Returns the number of unread bytes remaining in `self`.
    fn remaining(&self) -> usize;

    /// Copies a fixed-size array of `N` bytes out of `self` and advances the cursor by `N`.
    ///
    /// # Errors
    ///
    /// Returns [`DeserializeError::UnexpectedEof`] if fewer than `N` bytes remain in `self`.
    /// Built-in implementations leave the cursor unchanged on error.
    fn read_byte_array<const N: usize>(&mut self) -> Result<[u8; N], DeserializeError>;

    /// Allocates a `Vec<u8>` of length `len`, copies `len` bytes from `self` into it, and advances
    /// the cursor by `len`.
    ///
    /// # Errors
    ///
    /// Returns [`DeserializeError::UnexpectedEof`] if fewer than `len` bytes remain in `self`.
    /// Built-in implementations leave the cursor unchanged on error.
    fn read_bytes(&mut self, len: usize) -> Result<Vec<u8>, DeserializeError>;
}

impl<'a, R: Reader> Reader for &'a mut R {
    #[inline(always)]
    fn remaining(&self) -> usize {
        (**self).remaining()
    }

    #[inline(always)]
    fn read_byte_array<const N: usize>(&mut self) -> Result<[u8; N], DeserializeError> {
        (**self).read_byte_array::<N>()
    }

    #[inline(always)]
    fn read_bytes(&mut self, len: usize) -> Result<Vec<u8>, DeserializeError> {
        (**self).read_bytes(len)
    }
}

impl<'a> Reader for PtrByteSlice<'a> {
    #[inline(always)]
    fn remaining(&self) -> usize {
        self.len()
    }

    #[inline(always)]
    fn read_byte_array<const N: usize>(&mut self) -> Result<[u8; N], DeserializeError> {
        let v = self.read::<[u8; N]>().ok_or(DeserializeError::UnexpectedEof)?;
        *self = self.subslice(N..self.len());
        Ok(v)
    }

    #[inline(always)]
    fn read_bytes(&mut self, len: usize) -> Result<Vec<u8>, DeserializeError> {
        if len > self.len() {
            return Err(DeserializeError::UnexpectedEof);
        }
        let (head, tail) = self.split_at(len);
        let bytes = head.to_vec();
        *self = tail;
        Ok(bytes)
    }
}

impl<'a> Reader for &'a [u8] {
    #[inline(always)]
    fn remaining(&self) -> usize {
        self.len()
    }

    #[inline(always)]
    fn read_byte_array<const N: usize>(&mut self) -> Result<[u8; N], DeserializeError> {
        let Some((head, tail)) = self.split_first_chunk::<N>() else {
            return Err(DeserializeError::UnexpectedEof);
        };
        *self = tail;
        Ok(*head)
    }

    #[inline(always)]
    fn read_bytes(&mut self, len: usize) -> Result<Vec<u8>, DeserializeError> {
        let Some((head, tail)) = self.split_at_checked(len) else {
            return Err(DeserializeError::UnexpectedEof);
        };
        let bytes = head.to_vec();
        *self = tail;
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_read_byte_array() {
        let data = [10u8, 20, 30, 40, 50];
        let mut d = data.as_slice();
        assert_eq!(d.remaining(), 5);
        assert_eq!(d.read_byte_array::<0>().unwrap(), []);
        assert_eq!(d.remaining(), 5);
        assert_eq!(d.read_byte_array::<1>().unwrap(), [10]);
        assert_eq!(d.remaining(), 4);
        assert_eq!(d.read_byte_array::<3>().unwrap(), [20, 30, 40]);
        assert_eq!(d.remaining(), 1);
        assert_eq!(d.read_byte_array::<2>(), Err(DeserializeError::UnexpectedEof));
        assert_eq!(d.remaining(), 1);
        assert_eq!(d.read_byte_array::<1>().unwrap(), [50]);
        assert_eq!(d.remaining(), 0);
        assert_eq!(d.read_byte_array::<1>(), Err(DeserializeError::UnexpectedEof));
    }

    #[test]
    fn test_read_bytes() {
        let data = [1u8, 2, 3, 4, 5, 6];
        let mut d = data.as_slice();
        assert_eq!(d.read_bytes(0).unwrap(), Vec::<u8>::new());
        assert_eq!(d.read_bytes(3).unwrap(), vec![1, 2, 3]);
        assert_eq!(d.remaining(), 3);
        assert_eq!(d.read_bytes(4), Err(DeserializeError::UnexpectedEof));
        assert_eq!(d.remaining(), 3);
        assert_eq!(d.read_bytes(3).unwrap(), vec![4, 5, 6]);
        assert_eq!(d.remaining(), 0);
        assert_eq!(d.read_bytes(1), Err(DeserializeError::UnexpectedEof));
    }

    #[test]
    fn test_reader_implementations() {
        let bytes = [10u8, 20, 30, 40, 50];

        // PtrByteSlice
        let mut ptr_slice = PtrByteSlice::from(bytes.as_slice());
        assert_eq!(ptr_slice.remaining(), 5);
        assert_eq!(ptr_slice.read_byte_array::<1>().unwrap(), [10]);
        assert_eq!(ptr_slice.read_bytes(2).unwrap(), vec![20, 30]);
        assert_eq!(ptr_slice.remaining(), 2);
        assert_eq!(ptr_slice.read_bytes(3), Err(DeserializeError::UnexpectedEof));
        assert_eq!(ptr_slice.remaining(), 2);
        assert_eq!(ptr_slice.read_byte_array::<1>().unwrap(), [40]);
        assert_eq!(ptr_slice.read_byte_array::<1>().unwrap(), [50]);
        assert_eq!(ptr_slice.remaining(), 0);
        assert_eq!(ptr_slice.read_byte_array::<1>(), Err(DeserializeError::UnexpectedEof));

        // &mut R
        let mut inner: &[u8] = &bytes;
        let mut reader_ref = &mut inner;
        assert_eq!(<&mut &[u8] as Reader>::remaining(&reader_ref), 5);
        assert_eq!(<&mut &[u8] as Reader>::read_byte_array::<1>(&mut reader_ref).unwrap(), [10]);
        assert_eq!(inner, &[20, 30, 40, 50]);
        let mut reader_ref = &mut inner;
        assert_eq!(<&mut &[u8] as Reader>::read_bytes(&mut reader_ref, 2).unwrap(), vec![20, 30]);
        assert_eq!(inner, &[40, 50]);
    }
}
