// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::error::ReadError;
use std::borrow::Cow;

/// Read-only view over a non-empty circular payload byte slice whose length fits in `u32`.
///
/// All offsets are relative to the start of the usable ring data payload (`0..capacity`), keeping
/// framing headers and any trailing page-alignment padding unreachable.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct CircularSlice<'a> {
    bytes: &'a [u8],
    capacity: u32,
}

impl<'a> CircularSlice<'a> {
    /// Creates a new `CircularSlice` over `bytes`.
    ///
    /// Returns `None` if `bytes` is empty or longer than `u32::MAX`.
    #[inline]
    pub(crate) fn new(bytes: &'a [u8]) -> Option<Self> {
        let capacity = u32::try_from(bytes.len()).ok()?;
        if capacity == 0 {
            return None;
        }
        Some(Self { bytes, capacity })
    }

    /// Constructs a `CircularSlice` from already-validated `(bytes, capacity)` parts
    /// (`capacity > 0` and `bytes.len() == capacity as usize`).
    #[inline]
    pub(super) const fn from_validated_parts(bytes: &'a [u8], capacity: u32) -> Self {
        Self { bytes, capacity }
    }

    /// Returns the usable payload capacity in bytes.
    #[inline]
    pub(crate) const fn capacity(&self) -> u32 {
        self.capacity
    }

    /// Reads a single byte at `offset`.
    #[inline]
    pub(crate) fn read_byte(&self, offset: u32) -> Result<u8, ReadError> {
        if offset >= self.capacity {
            return Err(ReadError::OffsetOutOfBounds {
                offset,
                length: 1,
                capacity: self.capacity,
            });
        }
        let index = offset as usize;
        self.bytes.get(index).copied().ok_or(ReadError::OffsetOutOfBounds {
            offset,
            length: 1,
            capacity: self.capacity,
        })
    }

    /// Reads `length` bytes starting at `offset`, wrapping from `capacity` back to `0` if needed.
    ///
    /// Returns [`Cow::Borrowed`] without allocating whenever the range is contiguous (including
    /// zero-length reads with `offset < capacity`), and allocates [`Cow::Owned`] only when the
    /// range wraps across the end of the buffer.
    pub(crate) fn read_cow(&self, offset: u32, length: u32) -> Result<Cow<'a, [u8]>, ReadError> {
        if offset >= self.capacity || length > self.capacity {
            return Err(ReadError::OffsetOutOfBounds { offset, length, capacity: self.capacity });
        }
        if length == 0 {
            return Ok(Cow::Borrowed(&[]));
        }

        let start = offset as usize;
        let length_usize = length as usize;
        let tail = self.capacity.checked_sub(offset).ok_or(ReadError::ArithmeticOverflow)?;

        if length <= tail {
            let end = start.checked_add(length_usize).ok_or(ReadError::ArithmeticOverflow)?;
            let slice = self.bytes.get(start..end).ok_or(ReadError::OffsetOutOfBounds {
                offset,
                length,
                capacity: self.capacity,
            })?;
            Ok(Cow::Borrowed(slice))
        } else {
            let head_length = length.checked_sub(tail).ok_or(ReadError::ArithmeticOverflow)?;
            let head_length_usize = head_length as usize;
            let first = self.bytes.get(start..).ok_or(ReadError::OffsetOutOfBounds {
                offset,
                length,
                capacity: self.capacity,
            })?;
            let second = self
                .bytes
                .get(..head_length_usize)
                .ok_or(ReadError::OffsetOutOfBounds { offset, length, capacity: self.capacity })?;
            let mut output = Vec::with_capacity(length_usize);
            output.extend_from_slice(first);
            output.extend_from_slice(second);
            Ok(Cow::Owned(output))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use assert_matches::assert_matches;

    #[fuchsia::test]
    fn circular_slice_rejects_empty_buffer() {
        assert_eq!(CircularSlice::new(&[]), None);
    }

    #[fuchsia::test]
    fn circular_slice_read_byte() {
        let data = [10u8, 20, 30, 40, 50, 60];
        let slice = CircularSlice::new(&data).unwrap();
        assert_eq!(slice.capacity(), 6);
        assert_eq!(slice.read_byte(0), Ok(10));
        assert_eq!(slice.read_byte(5), Ok(60));
    }

    #[fuchsia::test]
    fn circular_slice_read_byte_out_of_bounds() {
        let data = [10u8, 20, 30, 40, 50, 60];
        let slice = CircularSlice::new(&data).unwrap();
        assert_eq!(
            slice.read_byte(6),
            Err(ReadError::OffsetOutOfBounds { offset: 6, length: 1, capacity: 6 })
        );
    }

    #[fuchsia::test]
    fn circular_slice_read_cow_zero_length() {
        let data = [10u8, 20, 30, 40, 50, 60];
        let slice = CircularSlice::new(&data).unwrap();
        assert_matches!(slice.read_cow(0, 0), Ok(Cow::Borrowed([])));
        assert_matches!(slice.read_cow(5, 0), Ok(Cow::Borrowed([])));
        assert_eq!(
            slice.read_cow(6, 0),
            Err(ReadError::OffsetOutOfBounds { offset: 6, length: 0, capacity: 6 })
        );
    }

    #[fuchsia::test]
    fn circular_slice_read_cow_contiguous_borrows() {
        let data = [10u8, 20, 30, 40, 50, 60];
        let slice = CircularSlice::new(&data).unwrap();
        assert_matches!(slice.read_cow(1, 3), Ok(Cow::Borrowed([20, 30, 40])));
        assert_matches!(slice.read_cow(3, 3), Ok(Cow::Borrowed([40, 50, 60])));
        assert_matches!(slice.read_cow(0, 6), Ok(Cow::Borrowed([10, 20, 30, 40, 50, 60])));
    }

    #[fuchsia::test]
    fn circular_slice_read_cow_wrapped_allocates() {
        let data = [10u8, 20, 30, 40, 50, 60];
        let slice = CircularSlice::new(&data).unwrap();

        let wrapped = slice.read_cow(4, 4).unwrap();
        assert_matches!(wrapped, Cow::Owned(_));
        assert_eq!(&*wrapped, &[50, 60, 10, 20]);

        let full_wrapped = slice.read_cow(2, 6).unwrap();
        assert_matches!(full_wrapped, Cow::Owned(_));
        assert_eq!(&*full_wrapped, &[30, 40, 50, 60, 10, 20]);
    }

    #[fuchsia::test]
    fn circular_slice_read_cow_out_of_bounds() {
        let data = [10u8, 20, 30, 40, 50, 60];
        let slice = CircularSlice::new(&data).unwrap();
        assert_eq!(
            slice.read_cow(0, 7),
            Err(ReadError::OffsetOutOfBounds { offset: 0, length: 7, capacity: 6 })
        );
        assert_eq!(
            slice.read_cow(2, u32::MAX),
            Err(ReadError::OffsetOutOfBounds { offset: 2, length: u32::MAX, capacity: 6 })
        );
    }
}
