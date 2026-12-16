// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use super::{Storage, StorageBytes, StorageBytesMut, StorageMut};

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
        buf.copy_from_slice(&self[offset as usize..][..buf.len()]);
        Ok(())
    }

    fn payload(&self, offset: u32, length: u32) -> Result<Self::Payload<'_>, Self::Error> {
        Ok(&(*self)[offset as usize..][..length as usize])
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
        buf.copy_from_slice(&self[offset as usize..][..buf.len()]);
        Ok(())
    }

    fn payload(&self, offset: u32, length: u32) -> Result<Self::Payload<'_>, Self::Error> {
        Ok(&self[offset as usize..][..length as usize])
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
        Ok(&self[offset as usize..][..length as usize])
    }
}

impl<'a> StorageMut for &'a mut [u8] {
    fn write_exact(&mut self, offset: u32, buf: &[u8]) -> Result<(), Self::Error> {
        self[offset as usize..][..buf.len()].copy_from_slice(buf);
        Ok(())
    }
}

impl<const N: usize> StorageMut for [u8; N] {
    fn write_exact(&mut self, offset: u32, buf: &[u8]) -> Result<(), Self::Error> {
        self[offset as usize..][..buf.len()].copy_from_slice(buf);
        Ok(())
    }
}

impl<'a> StorageBytes for &'a [u8] {
    /// The bytes, borrowed from the underlying buffer for its full lifetime
    /// (rather than that of the storage borrow).
    type Bytes<'storage>
        = &'a [u8]
    where
        Self: 'storage;

    fn bytes(&self, offset: u32, length: u32) -> Result<Self::Bytes<'_>, Self::Error> {
        Ok(&(*self)[offset as usize..][..length as usize])
    }
}

impl<'a> StorageBytes for &'a mut [u8] {
    type Bytes<'storage>
        = &'storage [u8]
    where
        Self: 'storage;

    fn bytes(&self, offset: u32, length: u32) -> Result<Self::Bytes<'_>, Self::Error> {
        Ok(&self[offset as usize..][..length as usize])
    }
}

impl<const N: usize> StorageBytes for [u8; N] {
    type Bytes<'storage>
        = &'storage [u8]
    where
        Self: 'storage;

    fn bytes(&self, offset: u32, length: u32) -> Result<Self::Bytes<'_>, Self::Error> {
        Ok(&self[offset as usize..][..length as usize])
    }
}

impl<'a> StorageBytesMut for &'a mut [u8] {
    type BytesMut<'storage>
        = &'storage mut [u8]
    where
        Self: 'storage;

    fn bytes_mut(&mut self, offset: u32, length: u32) -> Result<Self::BytesMut<'_>, Self::Error> {
        Ok(&mut self[offset as usize..][..length as usize])
    }
}

impl<const N: usize> StorageBytesMut for [u8; N] {
    type BytesMut<'storage>
        = &'storage mut [u8]
    where
        Self: 'storage;

    fn bytes_mut(&mut self, offset: u32, length: u32) -> Result<Self::BytesMut<'_>, Self::Error> {
        Ok(&mut self[offset as usize..][..length as usize])
    }
}
