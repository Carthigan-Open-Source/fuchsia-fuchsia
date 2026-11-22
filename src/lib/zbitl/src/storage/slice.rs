// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use super::Storage;

impl<'a> Storage for &'a [u8] {
    type Error = !;

    /// The payload bytes, borrowed from the underlying buffer for its full
    /// lifetime (rather than that of the storage borrow).
    type Payload<'storage>
        = &'a [u8]
    where
        Self: 'storage;

    fn capacity(&self) -> Result<u32, Self::Error> {
        Ok(u32::try_from(self.len()).unwrap_or(u32::MAX))
    }

    fn read_exact(&self, offset: u32, buf: &mut [u8]) -> Result<(), Self::Error> {
        let offset = offset as usize;
        buf.copy_from_slice(&self[offset..offset + buf.len()]);
        Ok(())
    }

    fn payload(&self, offset: u32, length: u32) -> Result<Self::Payload<'_>, Self::Error> {
        let offset = offset as usize;
        let length = length as usize;
        Ok(&(*self)[offset..offset + length])
    }
}

impl<'a> Storage for &'a mut [u8] {
    type Error = !;

    /// The payload bytes, borrowed from the underlying buffer.
    type Payload<'storage>
        = &'storage [u8]
    where
        Self: 'storage;

    fn capacity(&self) -> Result<u32, Self::Error> {
        Ok(u32::try_from(self.len()).unwrap_or(u32::MAX))
    }

    fn read_exact(&self, offset: u32, buf: &mut [u8]) -> Result<(), Self::Error> {
        let offset = offset as usize;
        buf.copy_from_slice(&self[offset..offset + buf.len()]);
        Ok(())
    }

    fn payload(&self, offset: u32, length: u32) -> Result<Self::Payload<'_>, Self::Error> {
        let offset = offset as usize;
        let length = length as usize;
        Ok(&self[offset..offset + length])
    }
}

impl<const N: usize> Storage for [u8; N] {
    type Error = !;

    /// The payload bytes, borrowed from the underlying buffer.
    type Payload<'storage>
        = &'storage [u8]
    where
        Self: 'storage;

    fn capacity(&self) -> Result<u32, Self::Error> {
        Ok(u32::try_from(N).unwrap_or(u32::MAX))
    }

    fn read_exact(&self, offset: u32, buf: &mut [u8]) -> Result<(), Self::Error> {
        self.as_slice().read_exact(offset, buf)
    }

    fn payload(&self, offset: u32, length: u32) -> Result<Self::Payload<'_>, Self::Error> {
        let offset = offset as usize;
        let length = length as usize;
        Ok(&self[offset..offset + length])
    }
}
