// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use std::alloc::Allocator;
use std::boxed::Box;

use super::{Storage, StorageBytes, StorageBytesMut, StorageMut};

impl<S: Storage, A: Allocator> Storage for Box<S, A> {
    type Error = S::Error;

    type Payload<'storage>
        = S::Payload<'storage>
    where
        Self: 'storage;

    fn capacity(&self) -> Result<u32, Self::Error> {
        S::capacity(self)
    }

    fn read_exact(&self, offset: u32, buf: &mut [u8]) -> Result<(), Self::Error> {
        S::read_exact(self, offset, buf)
    }

    fn payload(&self, offset: u32, length: u32) -> Result<Self::Payload<'_>, Self::Error> {
        S::payload(self, offset, length)
    }
}

impl<S: StorageMut, A: Allocator> StorageMut for Box<S, A> {
    fn write_exact(&mut self, offset: u32, buf: &[u8]) -> Result<(), Self::Error> {
        S::write_exact(self, offset, buf)
    }

    fn ensure_capacity(&mut self, capacity: u32) -> Result<(), Self::Error> {
        S::ensure_capacity(self, capacity)
    }
}

impl<S: StorageBytes, A: Allocator> StorageBytes for Box<S, A> {
    type Bytes<'storage>
        = S::Bytes<'storage>
    where
        Self: 'storage;

    fn bytes(&self, offset: u32, length: u32) -> Result<Self::Bytes<'_>, Self::Error> {
        S::bytes(self, offset, length)
    }
}

impl<S: StorageBytesMut, A: Allocator> StorageBytesMut for Box<S, A> {
    type BytesMut<'storage>
        = S::BytesMut<'storage>
    where
        Self: 'storage;

    fn bytes_mut(&mut self, offset: u32, length: u32) -> Result<Self::BytesMut<'_>, Self::Error> {
        S::bytes_mut(self, offset, length)
    }
}

impl Storage for Vec<u8> {
    type Error = !;

    /// The payload bytes, borrowed from the underlying buffer.
    type Payload<'storage>
        = &'storage [u8]
    where
        Self: 'storage;

    fn capacity(&self) -> Result<u32, Self::Error> {
        self.as_slice().capacity()
    }

    fn read_exact(&self, offset: u32, buf: &mut [u8]) -> Result<(), Self::Error> {
        self.as_slice().read_exact(offset, buf)
    }

    fn payload(&self, offset: u32, length: u32) -> Result<Self::Payload<'_>, Self::Error> {
        self.as_slice().payload(offset, length)
    }
}

impl StorageMut for Vec<u8> {
    fn write_exact(&mut self, offset: u32, buf: &[u8]) -> Result<(), Self::Error> {
        self.as_mut_slice().write_exact(offset, buf)
    }

    /// Grows the vector (zero-filled) to at least `capacity` bytes.
    fn ensure_capacity(&mut self, capacity: u32) -> Result<(), Self::Error> {
        let capacity = capacity as usize;
        if self.len() < capacity {
            self.resize(capacity, 0);
        }
        Ok(())
    }
}

impl StorageBytes for Vec<u8> {
    type Bytes<'storage>
        = &'storage [u8]
    where
        Self: 'storage;

    fn bytes(&self, offset: u32, length: u32) -> Result<Self::Bytes<'_>, Self::Error> {
        Ok(&self[offset as usize..][..length as usize])
    }
}

impl StorageBytesMut for Vec<u8> {
    type BytesMut<'storage>
        = &'storage mut [u8]
    where
        Self: 'storage;

    fn bytes_mut(&mut self, offset: u32, length: u32) -> Result<Self::BytesMut<'_>, Self::Error> {
        Ok(&mut self[offset as usize..][..length as usize])
    }
}
