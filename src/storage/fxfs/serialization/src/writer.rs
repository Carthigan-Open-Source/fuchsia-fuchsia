// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Destination buffer trait ([`Writer`]) and bounded wrapper ([`LimitedWriter`]) for
//! serialization.

use crate::error::SerializeError;
use std::io::Write as _;
use storage_ptr_slice::MutPtrByteSlice;

/// Destination buffer trait for [`crate::FxfsSerialization::serialize_into`].
///
/// Requires `Sized` intentionally so serialization is always monomorphized via static dispatch
/// rather than `dyn Writer` dynamic dispatch.
pub trait Writer: Sized {
    /// Appends all bytes from `src` into `self`.
    ///
    /// # Errors
    ///
    /// Returns [`SerializeError::BufferTooSmall`] if a fixed-capacity writer does not have enough
    /// space remaining, or [`SerializeError::LimitExceeded`] if a [`LimitedWriter`] byte limit
    /// would be exceeded. Built-in implementations leave `self` unchanged when returning an error.
    fn write_bytes(&mut self, src: &[u8]) -> Result<(), SerializeError>;

    /// Returns a [`LimitedWriter`] wrapper that allows at most `limit` bytes to be written to
    /// `self`, failing with [`SerializeError::LimitExceeded`] if exceeded.
    #[inline(always)]
    fn with_limit(&mut self, limit: usize) -> LimitedWriter<&mut Self> {
        LimitedWriter::new(self, limit)
    }
}

/// A [`Writer`] wrapper that fails with [`SerializeError::LimitExceeded`] once more than `limit`
/// bytes are written.
#[derive(Debug)]
pub struct LimitedWriter<W> {
    inner: W,
    remaining: usize,
}

impl<W> LimitedWriter<W> {
    /// Creates a new [`LimitedWriter`] allowing at most `limit` bytes to be written to `inner`.
    #[inline(always)]
    pub const fn new(inner: W, limit: usize) -> Self {
        Self { inner, remaining: limit }
    }

    /// Returns the number of bytes remaining before the write limit is reached.
    #[inline(always)]
    pub const fn remaining(&self) -> usize {
        self.remaining
    }

    /// Consumes the [`LimitedWriter`] and returns the underlying writer.
    #[inline(always)]
    pub fn into_inner(self) -> W {
        self.inner
    }
}

impl<W: Writer> Writer for LimitedWriter<W> {
    #[inline(always)]
    fn write_bytes(&mut self, src: &[u8]) -> Result<(), SerializeError> {
        if src.len() > self.remaining {
            return Err(SerializeError::LimitExceeded);
        }
        self.inner.write_bytes(src)?;
        self.remaining -= src.len();
        Ok(())
    }
}

impl<W: Writer> Writer for &mut W {
    #[inline(always)]
    fn write_bytes(&mut self, src: &[u8]) -> Result<(), SerializeError> {
        (**self).write_bytes(src)
    }
}

impl Writer for Vec<u8> {
    #[inline(always)]
    fn write_bytes(&mut self, src: &[u8]) -> Result<(), SerializeError> {
        self.extend_from_slice(src);
        Ok(())
    }
}

impl<'a> Writer for MutPtrByteSlice<'a> {
    #[inline(always)]
    fn write_bytes(&mut self, src: &[u8]) -> Result<(), SerializeError> {
        let len = self.len();
        if src.len() > len {
            return Err(SerializeError::BufferTooSmall);
        }
        self.subslice_mut(0..src.len()).copy_from_slice(src);
        *self = self.subslice_mut(src.len()..len);
        Ok(())
    }
}

impl<'a> Writer for storage_ptr_slice::Writer<'a> {
    #[inline(always)]
    fn write_bytes(&mut self, src: &[u8]) -> Result<(), SerializeError> {
        self.write_all(src).map_err(|_| SerializeError::BufferTooSmall)
    }
}

impl<'a> Writer for &'a mut [u8] {
    #[inline(always)]
    fn write_bytes(&mut self, src: &[u8]) -> Result<(), SerializeError> {
        let Some(dest) = self.split_off_mut(..src.len()) else {
            return Err(SerializeError::BufferTooSmall);
        };
        dest.copy_from_slice(src);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_write_bytes_to_vec() {
        let mut buf = Vec::new();
        buf.write_bytes(&[0x12]).unwrap();
        buf.write_bytes(&[0x34, 0x56, 0x78]).unwrap();
        assert_eq!(buf, vec![0x12, 0x34, 0x56, 0x78]);
    }

    #[test]
    fn test_slice_writer() {
        let mut backing = [0u8; 5];
        let mut writer = backing.as_mut_slice();
        writer.write_bytes(&[1, 2]).unwrap();
        assert_eq!(writer.len(), 3);
        writer.write_bytes(&[3, 4, 5]).unwrap();
        assert_eq!(writer.len(), 0);
        assert_eq!(writer.write_bytes(&[6]), Err(SerializeError::BufferTooSmall));
        assert_eq!(backing, [1, 2, 3, 4, 5]);

        let mut backing = [0u8; 10];
        let mut writer = backing.as_mut_slice();
        {
            let mut limited = writer.with_limit(3);
            limited.write_bytes(&[1, 2]).unwrap();
            assert_eq!(limited.write_bytes(&[3, 4]), Err(SerializeError::LimitExceeded));
            limited.write_bytes(&[3]).unwrap();
        }
        assert_eq!(writer.len(), 7);
        writer.write_bytes(&[4]).unwrap();
        assert_eq!(writer.len(), 6);
        assert_eq!(&backing[..4], &[1, 2, 3, 4]);
    }

    #[test]
    fn test_mut_ptr_byte_slice_writer() {
        let mut backing = [0u8; 4];
        let mut writer = MutPtrByteSlice::from(backing.as_mut_slice());
        writer.write_bytes(&[10, 20]).unwrap();
        assert_eq!(writer.len(), 2);
        assert_eq!(writer.write_bytes(&[30, 40, 50]), Err(SerializeError::BufferTooSmall));
        assert_eq!(writer.len(), 2);
        writer.write_bytes(&[30, 40]).unwrap();
        assert_eq!(writer.len(), 0);
        assert_eq!(backing, [10, 20, 30, 40]);

        let mut backing = [0u8; 10];
        let mut writer = MutPtrByteSlice::from(backing.as_mut_slice());
        {
            let mut limited = writer.with_limit(3);
            limited.write_bytes(&[10, 20]).unwrap();
            assert_eq!(limited.write_bytes(&[30, 40]), Err(SerializeError::LimitExceeded));
            limited.write_bytes(&[30]).unwrap();
        }
        assert_eq!(writer.len(), 7);
        writer.write_bytes(&[40]).unwrap();
        assert_eq!(writer.len(), 6);
        assert_eq!(&backing[..4], &[10, 20, 30, 40]);
    }

    #[test]
    fn test_storage_ptr_slice_writer() {
        let mut backing = [0u8; 4];
        let mut writer = MutPtrByteSlice::from(backing.as_mut_slice()).writer();
        writer.write_bytes(&[1, 2, 3]).unwrap();
        assert_eq!(writer.write_bytes(&[4, 5]), Err(SerializeError::BufferTooSmall));
        assert_eq!(writer.position(), 3);
        assert_eq!(backing, [1, 2, 3, 0]);
        let mut backing = [0u8; 4];
        let mut writer = MutPtrByteSlice::from(backing.as_mut_slice()).writer();
        writer.write_bytes(&[1, 2, 3, 4]).unwrap();
        assert_eq!(backing, [1, 2, 3, 4]);
    }

    #[test]
    fn test_mut_ref_writer() {
        let mut vec = Vec::new();
        let mut writer_ref = &mut vec;
        <&mut Vec<u8> as Writer>::write_bytes(&mut writer_ref, &[7, 8, 9]).unwrap();
        assert_eq!(vec, vec![7, 8, 9]);
    }

    #[test]
    fn test_limited_writer() {
        let mut limited = LimitedWriter::new(Vec::new(), 5);
        assert_eq!(limited.remaining(), 5);
        limited.write_bytes(&[1, 2]).unwrap();
        assert_eq!(limited.remaining(), 3);
        assert_eq!(limited.write_bytes(&[3, 4, 5, 6]), Err(SerializeError::LimitExceeded));
        assert_eq!(limited.remaining(), 3);
        limited.write_bytes(&[3, 4, 5]).unwrap();
        assert_eq!(limited.remaining(), 0);
        assert_eq!(limited.write_bytes(&[6]), Err(SerializeError::LimitExceeded));
        assert_eq!(limited.into_inner(), vec![1, 2, 3, 4, 5]);

        let mut buf = Vec::new();
        {
            let mut ref_limited = buf.with_limit(2);
            assert_eq!(ref_limited.remaining(), 2);
            assert!(!format!("{ref_limited:?}").is_empty());
            ref_limited.write_bytes(&[0xaa]).unwrap();
            assert_eq!(ref_limited.remaining(), 1);
            ref_limited.write_bytes(&[0xbb]).unwrap();
            assert_eq!(ref_limited.remaining(), 0);
            assert_eq!(ref_limited.write_bytes(&[0xcc]), Err(SerializeError::LimitExceeded));
            let inner: &mut Vec<u8> = ref_limited.into_inner();
            assert_eq!(*inner, vec![0xaa, 0xbb]);
        }
        assert_eq!(buf, vec![0xaa, 0xbb]);

        // When wrapping a fixed-size writer whose capacity is smaller than `limit`,
        // `BufferTooSmall` must propagate without decrementing `remaining()`.
        let mut backing = [0u8; 3];
        let mut slice_writer = backing.as_mut_slice();
        let mut limited_slice = slice_writer.with_limit(10);
        limited_slice.write_bytes(&[1, 2]).unwrap();
        assert_eq!(limited_slice.remaining(), 8);
        assert_eq!(limited_slice.write_bytes(&[3, 4]), Err(SerializeError::BufferTooSmall));
        assert_eq!(limited_slice.remaining(), 8);
        limited_slice.write_bytes(&[3]).unwrap();
        assert_eq!(limited_slice.remaining(), 7);
        assert_eq!(backing, [1, 2, 3]);

        let mut ptr_backing = [0u8; 2];
        let mut ptr_writer = MutPtrByteSlice::from(ptr_backing.as_mut_slice());
        let mut limited_ptr = ptr_writer.with_limit(10);
        assert_eq!(limited_ptr.write_bytes(&[1, 2, 3]), Err(SerializeError::BufferTooSmall));
        assert_eq!(limited_ptr.remaining(), 10);
        limited_ptr.write_bytes(&[9, 8]).unwrap();
        assert_eq!(limited_ptr.remaining(), 8);
        assert_eq!(ptr_backing, [9, 8]);

        // Nested `with_limit` does not permanently shrink the outer `LimitedWriter`'s remaining
        // budget once dropped.
        let mut outer = LimitedWriter::new(Vec::new(), 5);
        {
            let mut inner = outer.with_limit(2);
            inner.write_bytes(&[1]).unwrap();
            assert_eq!(inner.write_bytes(&[2, 3]), Err(SerializeError::LimitExceeded));
        }
        assert_eq!(outer.remaining(), 4);
        outer.write_bytes(&[2, 3, 4, 5]).unwrap();
        assert_eq!(outer.into_inner(), vec![1, 2, 3, 4, 5]);
    }
}
