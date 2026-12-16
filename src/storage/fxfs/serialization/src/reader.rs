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
//!   [`PtrByteSlice`] delegates all reads to [`PtrByteSlice`]'s safe methods (`read`,
//!   `copy_to_uninit_slice`) rather than dereferencing raw pointers directly.

use crate::error::DeserializeError;
use std::mem::MaybeUninit;
use storage_ptr_slice::PtrByteSlice;

/// Source buffer trait for [`crate::FxfsSerialization::deserialize_from`], implemented for `&[u8]`,
/// [`PtrByteSlice`], and `&mut R`.
///
/// Requires `Sized` intentionally so deserialization is always monomorphized via static dispatch
/// rather than `dyn Reader` dynamic dispatch.
///
/// # Safety
///
/// When [`Reader::read_bytes_uninit`] returns `Ok(())`, the implementation must have initialized
/// every byte in `dst`. Safe callers (such as [`Reader::read_bytes`] and slice deserializers) rely
/// on this guarantee to pass uninitialized destination buffers (`Vec::spare_capacity_mut()` or
/// `MaybeUninit<T>`) and subsequently call `Vec::set_len` or `MaybeUninit::assume_init`.
pub unsafe trait Reader: Sized {
    /// Returns the number of unread bytes remaining in `self`.
    fn remaining(&self) -> usize;

    /// Copies a fixed-size array of `N` bytes out of `self` and advances the cursor by `N`.
    ///
    /// # Errors
    ///
    /// Returns [`DeserializeError::UnexpectedEof`] if fewer than `N` bytes remain in `self`.
    /// Built-in implementations leave the cursor unchanged on error.
    fn read_byte_array<const N: usize>(&mut self) -> Result<[u8; N], DeserializeError>;

    /// Copies `dst.len()` bytes from `self` into an uninitialized destination buffer `dst` and
    /// advances the cursor by `dst.len()`.
    ///
    /// # Errors
    ///
    /// Returns [`DeserializeError::UnexpectedEof`] if fewer than `dst.len()` bytes remain in
    /// `self`. Built-in implementations leave the cursor unchanged on error.
    fn read_bytes_uninit(&mut self, dst: &mut [MaybeUninit<u8>]) -> Result<(), DeserializeError>;

    /// Allocates a `Vec<u8>` of length `len`, copies `len` bytes from `self` into it, and advances
    /// the cursor by `len`.
    ///
    /// # Errors
    ///
    /// Returns [`DeserializeError::UnexpectedEof`] if fewer than `len` bytes remain in `self`.
    /// Built-in implementations leave the cursor unchanged on error.
    fn read_bytes(&mut self, len: usize) -> Result<Vec<u8>, DeserializeError> {
        if len > self.remaining() {
            return Err(DeserializeError::UnexpectedEof);
        }
        let mut vec = Vec::<u8>::with_capacity(len);
        self.read_bytes_uninit(&mut vec.spare_capacity_mut()[..len])?;
        // SAFETY: `Reader`'s safety contract guarantees that `read_bytes_uninit` initialized all
        // `len` bytes of `dst` before returning `Ok(())`.
        unsafe {
            vec.set_len(len);
        }
        Ok(vec)
    }
}

// SAFETY: Delegates directly to `R::read_bytes_uninit`, which upholds `Reader`'s safety contract.
unsafe impl<'a, R: Reader> Reader for &'a mut R {
    #[inline(always)]
    fn remaining(&self) -> usize {
        (**self).remaining()
    }

    #[inline(always)]
    fn read_byte_array<const N: usize>(&mut self) -> Result<[u8; N], DeserializeError> {
        (**self).read_byte_array::<N>()
    }

    #[inline(always)]
    fn read_bytes_uninit(&mut self, dst: &mut [MaybeUninit<u8>]) -> Result<(), DeserializeError> {
        (**self).read_bytes_uninit(dst)
    }

    #[inline]
    fn read_bytes(&mut self, len: usize) -> Result<Vec<u8>, DeserializeError> {
        (**self).read_bytes(len)
    }
}

// SAFETY: `read_bytes_uninit` initializes all `dst.len()` bytes of `dst` via
// `PtrByteSlice::copy_to_uninit_slice` before returning `Ok(())`.
unsafe impl<'a> Reader for PtrByteSlice<'a> {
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
    fn read_bytes_uninit(&mut self, dst: &mut [MaybeUninit<u8>]) -> Result<(), DeserializeError> {
        let byte_len = dst.len();
        if byte_len > self.len() {
            return Err(DeserializeError::UnexpectedEof);
        }
        let (head, tail) = self.split_at(byte_len);
        head.copy_to_uninit_slice(dst);
        *self = tail;
        Ok(())
    }
}

// SAFETY: `read_bytes_uninit` initializes all `dst.len()` bytes of `dst` via
// `write_copy_of_slice` before returning `Ok(())`.
unsafe impl<'a> Reader for &'a [u8] {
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
    fn read_bytes_uninit(&mut self, dst: &mut [MaybeUninit<u8>]) -> Result<(), DeserializeError> {
        let Some((head, tail)) = self.split_at_checked(dst.len()) else {
            return Err(DeserializeError::UnexpectedEof);
        };
        dst.write_copy_of_slice(head);
        *self = tail;
        Ok(())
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
    fn test_read_bytes_and_uninit() {
        let data = [1u8, 2, 3, 4, 5, 6];
        let mut d = data.as_slice();
        assert_eq!(d.read_bytes(0).unwrap(), Vec::<u8>::new());
        assert_eq!(d.read_bytes(3).unwrap(), vec![1, 2, 3]);
        assert_eq!(d.remaining(), 3);
        assert_eq!(d.read_bytes(4), Err(DeserializeError::UnexpectedEof));
        assert_eq!(d.remaining(), 3);

        let mut uninit = [MaybeUninit::<u8>::uninit(); 4];
        assert_eq!(d.read_bytes_uninit(&mut uninit), Err(DeserializeError::UnexpectedEof));
        assert_eq!(d.remaining(), 3);
        d.read_bytes_uninit(&mut uninit[..3]).unwrap();
        assert_eq!(d.remaining(), 0);
        // SAFETY: `read_bytes_uninit` initialized the first 3 elements.
        let initialized =
            unsafe { [uninit[0].assume_init(), uninit[1].assume_init(), uninit[2].assume_init()] };
        assert_eq!(initialized, [4, 5, 6]);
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
        let mut uninit = [MaybeUninit::<u8>::uninit(); 3];
        assert_eq!(ptr_slice.read_bytes_uninit(&mut uninit), Err(DeserializeError::UnexpectedEof));
        assert_eq!(ptr_slice.remaining(), 2);
        ptr_slice.read_bytes_uninit(&mut uninit[..1]).unwrap();
        // SAFETY: `read_bytes_uninit` initialized `uninit[0]`.
        assert_eq!(unsafe { uninit[0].assume_init() }, 40);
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
