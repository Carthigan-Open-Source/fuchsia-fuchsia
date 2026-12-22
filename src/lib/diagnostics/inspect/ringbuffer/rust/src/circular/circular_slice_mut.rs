// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use super::advance_offset;
use super::circular_slice::CircularSlice;
use crate::error::InternalWriteError;
#[cfg(test)]
use crate::error::ReadError;
#[cfg(test)]
use std::borrow::Cow;

/// Mutable view over a non-empty circular payload byte slice whose length fits in `u32`.
///
/// All offsets are relative to the start of the usable ring data payload (`0..capacity`), keeping
/// framing headers and any trailing page-alignment padding unreachable.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct CircularSliceMut<'a> {
    bytes: &'a mut [u8],
    capacity: u32,
}

impl<'a> CircularSliceMut<'a> {
    /// Creates a new `CircularSliceMut` over `bytes`.
    ///
    /// Returns `None` if `bytes` is empty or longer than `u32::MAX`.
    #[inline]
    pub(crate) fn new(bytes: &'a mut [u8]) -> Option<Self> {
        let capacity = u32::try_from(bytes.len()).ok()?;
        if capacity == 0 {
            return None;
        }
        Some(Self { bytes, capacity })
    }

    /// Borrows this mutable circular slice as a read-only [`CircularSlice`].
    #[inline]
    pub(crate) fn as_circular_slice(&self) -> CircularSlice<'_> {
        CircularSlice::from_validated_parts(self.bytes, self.capacity)
    }

    /// Writes `data` starting at `offset`, wrapping from `capacity` back to `0` if needed.
    ///
    /// Returns `(next_offset, wrapped)` on success (see [`advance_offset`]). Leaves the buffer
    /// unchanged on error.
    ///
    /// # Errors
    ///
    /// - [`InternalWriteError::OffsetOutOfBounds`] if `offset >= capacity`.
    /// - [`InternalWriteError::LengthExceedsCapacity`] if `data.len() > capacity`.
    /// - [`InternalWriteError::ArithmeticOverflow`] if checked offset or length arithmetic
    ///   overflows.
    pub(crate) fn write_at(
        &mut self,
        offset: u32,
        data: &[u8],
    ) -> Result<(u32, bool), InternalWriteError> {
        if offset >= self.capacity {
            return Err(InternalWriteError::OffsetOutOfBounds { offset, capacity: self.capacity });
        }
        let length =
            u32::try_from(data.len()).map_err(|_| InternalWriteError::LengthExceedsCapacity {
                length: data.len(),
                capacity: self.capacity,
            })?;
        if length > self.capacity {
            return Err(InternalWriteError::LengthExceedsCapacity {
                length: data.len(),
                capacity: self.capacity,
            });
        }
        if length == 0 {
            return Ok((offset, false));
        }

        let (next_offset, wrapped) = advance_offset(offset, length, self.capacity)
            .ok_or(InternalWriteError::ArithmeticOverflow)?;
        let start = offset as usize;
        let tail =
            self.capacity.checked_sub(offset).ok_or(InternalWriteError::ArithmeticOverflow)?;

        if length <= tail {
            let end =
                start.checked_add(data.len()).ok_or(InternalWriteError::ArithmeticOverflow)?;
            let destination = self
                .bytes
                .get_mut(start..end)
                .ok_or(InternalWriteError::OffsetOutOfBounds { offset, capacity: self.capacity })?;
            destination.copy_from_slice(data);
        } else {
            let tail_usize = tail as usize;
            let (first_source, second_source) =
                data.split_at_checked(tail_usize).ok_or(InternalWriteError::ArithmeticOverflow)?;
            let (head_region, tail_region) = self
                .bytes
                .split_at_mut_checked(start)
                .ok_or(InternalWriteError::OffsetOutOfBounds { offset, capacity: self.capacity })?;
            let first_destination = tail_region
                .get_mut(..first_source.len())
                .ok_or(InternalWriteError::OffsetOutOfBounds { offset, capacity: self.capacity })?;
            let second_destination = head_region.get_mut(..second_source.len()).ok_or(
                InternalWriteError::LengthExceedsCapacity {
                    length: data.len(),
                    capacity: self.capacity,
                },
            )?;
            first_destination.copy_from_slice(first_source);
            second_destination.copy_from_slice(second_source);
        }

        Ok((next_offset, wrapped))
    }
}

// These convenience wrappers are currently only called from unit tests, so they are gated behind
// `#[cfg(test)]` to avoid `#[allow(dead_code)]`. It is fine to remove `#[cfg(test)]` if non-test
// code needs them.
#[cfg(test)]
impl<'a> CircularSliceMut<'a> {
    /// Returns the usable payload capacity in bytes.
    #[inline]
    pub(crate) const fn capacity(&self) -> u32 {
        self.capacity
    }

    /// Reads a single byte at `offset`.
    ///
    /// Convenience wrapper around [`CircularSlice::read_byte`].
    #[inline]
    pub(crate) fn read_byte(&self, offset: u32) -> Result<u8, ReadError> {
        self.as_circular_slice().read_byte(offset)
    }

    /// Reads `length` bytes starting at `offset`, wrapping from `capacity` back to `0` if needed.
    ///
    /// Convenience wrapper around [`CircularSlice::read_cow`].
    #[inline]
    pub(crate) fn read_cow(&self, offset: u32, length: u32) -> Result<Cow<'_, [u8]>, ReadError> {
        self.as_circular_slice().read_cow(offset, length)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[fuchsia::test]
    fn circular_slice_mut_rejects_empty_buffer() {
        let mut empty: [u8; 0] = [];
        assert_eq!(CircularSliceMut::new(&mut empty), None);
    }

    #[fuchsia::test]
    fn circular_slice_mut_read_convenience_methods() {
        let mut buffer = [10u8, 20, 30, 40, 50, 60];
        let slice = CircularSliceMut::new(&mut buffer).unwrap();
        assert_eq!(slice.capacity(), 6);
        assert_eq!(slice.read_byte(1), Ok(20));
        assert_eq!(
            slice.read_byte(6),
            Err(ReadError::OffsetOutOfBounds { offset: 6, length: 1, capacity: 6 })
        );
        assert_eq!(&*slice.read_cow(4, 4).unwrap(), &[50, 60, 10, 20]);
    }

    #[fuchsia::test]
    fn circular_slice_mut_write_at_zero_length() {
        let mut buffer = [0u8; 6];
        let mut slice = CircularSliceMut::new(&mut buffer).unwrap();
        assert_eq!(slice.write_at(4, &[]), Ok((4, false)));
        assert_eq!(buffer, [0; 6]);
    }

    #[fuchsia::test]
    fn circular_slice_mut_write_at_contiguous() {
        let mut buffer = [0u8; 6];
        let mut slice = CircularSliceMut::new(&mut buffer).unwrap();
        assert_eq!(slice.write_at(1, &[1, 2, 3]), Ok((4, false)));
        assert_eq!(&*slice.read_cow(0, 6).unwrap(), &[0, 1, 2, 3, 0, 0]);
    }

    #[fuchsia::test]
    fn circular_slice_mut_write_at_exact_end_wraps_to_zero() {
        let mut buffer = [0u8, 1, 2, 3, 0, 0];
        let mut slice = CircularSliceMut::new(&mut buffer).unwrap();
        assert_eq!(slice.write_at(4, &[4, 5]), Ok((0, true)));
        assert_eq!(&*slice.read_cow(0, 6).unwrap(), &[0, 1, 2, 3, 4, 5]);
    }

    #[fuchsia::test]
    fn circular_slice_mut_write_at_wrapping() {
        let mut buffer = [0u8, 1, 2, 3, 4, 5];
        let mut slice = CircularSliceMut::new(&mut buffer).unwrap();

        assert_eq!(slice.write_at(4, &[0xA, 0xB, 0xC, 0xD]), Ok((2, true)));
        assert_eq!(&*slice.read_cow(0, 6).unwrap(), &[0xC, 0xD, 2, 3, 0xA, 0xB]);

        // Full-capacity wrapped write.
        assert_eq!(slice.write_at(3, &[11, 12, 13, 14, 15, 16]), Ok((3, true)));
        assert_eq!(&*slice.read_cow(0, 6).unwrap(), &[14, 15, 16, 11, 12, 13]);
    }

    #[fuchsia::test]
    fn circular_slice_mut_write_at_rejects_out_of_bounds_offset() {
        let mut buffer = [14u8, 15, 16, 11, 12, 13];
        let mut slice = CircularSliceMut::new(&mut buffer).unwrap();
        assert_eq!(
            slice.write_at(6, &[]),
            Err(InternalWriteError::OffsetOutOfBounds { offset: 6, capacity: 6 })
        );
        assert_eq!(
            slice.write_at(6, &[0xFF]),
            Err(InternalWriteError::OffsetOutOfBounds { offset: 6, capacity: 6 })
        );
        assert_eq!(buffer, [14, 15, 16, 11, 12, 13]);
    }

    #[fuchsia::test]
    fn circular_slice_mut_write_at_rejects_length_exceeding_capacity() {
        let mut buffer = [14u8, 15, 16, 11, 12, 13];
        let mut slice = CircularSliceMut::new(&mut buffer).unwrap();
        assert_eq!(
            slice.write_at(0, &[0xFF; 7]),
            Err(InternalWriteError::LengthExceedsCapacity { length: 7, capacity: 6 })
        );
        assert_eq!(buffer, [14, 15, 16, 11, 12, 13]);
    }
}
