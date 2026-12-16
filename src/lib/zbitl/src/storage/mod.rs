// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

mod slice;

#[cfg(feature = "std")]
mod std;

#[cfg(feature = "vmo")]
mod vmo;

#[cfg(feature = "vmo")]
pub use vmo::*;

use core::ops::{Deref, DerefMut};

/// Trait representing abstract ZBI storage.
pub trait Storage {
    /// The error type returned by storage operations. Conventionally, this is
    /// `!` in cases where no such errors are possible.
    type Error;

    /// A view of an item payload, borrowed from the storage.
    ///
    /// This is opaque to iteration. It is whatever gives access to a payload
    /// for this storage: a byte slice for in-memory storage, an offset for
    /// storage that must be read explicitly, or a guard object (e.g., a
    /// transient mapping) for storage that can materialize bytes on demand.
    type Payload<'storage>
    where
        Self: 'storage;

    /// Returns the capacity of the storage in bytes.
    ///
    /// The container must fit within this bound; nothing beyond the container's
    /// self-described size is ever accessed. If the true bound is unknown,
    /// `u32::MAX` is acceptable.
    fn capacity(&self) -> Result<u32, Self::Error>;

    /// Reads exactly `buf.len()` bytes at `offset` into `buf`.
    ///
    /// Callers only request ranges within `capacity()`; errors convey failures
    /// in accessing the storage, not range violations.
    fn read_exact(&self, offset: u32, buf: &mut [u8]) -> Result<(), Self::Error>;

    /// Returns the payload view for the range `[offset, offset + length)`.
    ///
    /// Callers only request ranges within `capacity()`.
    fn payload(&self, offset: u32, length: u32) -> Result<Self::Payload<'_>, Self::Error>;
}

/// Trait representing mutable ZBI storage.
pub trait StorageMut: Storage {
    /// Writes all of `buf` at `offset`.
    ///
    /// Callers only request ranges within `capacity()`; errors convey failures
    /// in accessing the storage, not range violations.
    fn write_exact(&mut self, offset: u32, buf: &[u8]) -> Result<(), Self::Error>;

    /// Attempts to ensure that `capacity()` is at least `capacity` bytes.
    ///
    /// Storage that cannot grow does nothing; callers re-check `capacity()`
    /// afterwards. Errors convey failures in attempting to grow (e.g., a
    /// non-resizable VMO), not an inability to grow in principle.
    fn ensure_capacity(&mut self, _capacity: u32) -> Result<(), Self::Error> {
        Ok(())
    }
}

/// Trait representing ZBI storage whose contents can be made directly
/// addressable in memory.
///
/// This is the capability required to decompress items in one shot (and to
/// copy without an intermediate buffer).
pub trait StorageBytes: Storage {
    /// Readable bytes borrowed from the storage; e.g., a slice for in-memory
    /// storage or a guard object (such as a transient mapping) otherwise.
    type Bytes<'storage>: Deref<Target = [u8]>
    where
        Self: 'storage;

    /// Returns the bytes in the range `[offset, offset + length)`.
    ///
    /// The returned slice must be exactly `length` bytes long. Callers only
    /// request ranges within `capacity()`; errors convey failures in accessing
    /// the storage, not range violations.
    fn bytes(&self, offset: u32, length: u32) -> Result<Self::Bytes<'_>, Self::Error>;
}

/// Trait representing mutable ZBI storage whose contents can be made directly
/// addressable in memory.
pub trait StorageBytesMut: StorageMut + StorageBytes {
    /// Writable bytes borrowed from the storage.
    type BytesMut<'storage>: DerefMut<Target = [u8]>
    where
        Self: 'storage;

    /// Returns the bytes in the range `[offset, offset + length)` for writing.
    ///
    /// The returned slice must be exactly `length` bytes long. Callers only
    /// request ranges within `capacity()`; errors convey failures in accessing
    /// the storage, not range violations.
    fn bytes_mut(&mut self, offset: u32, length: u32) -> Result<Self::BytesMut<'_>, Self::Error>;
}

impl<S: Storage> Storage for &S {
    type Error = S::Error;
    type Payload<'storage>
        = S::Payload<'storage>
    where
        Self: 'storage;

    fn capacity(&self) -> Result<u32, Self::Error> {
        (**self).capacity()
    }

    fn read_exact(&self, offset: u32, buf: &mut [u8]) -> Result<(), Self::Error> {
        (**self).read_exact(offset, buf)
    }

    fn payload(&self, offset: u32, length: u32) -> Result<Self::Payload<'_>, Self::Error> {
        (**self).payload(offset, length)
    }
}

impl<S: Storage> Storage for &mut S {
    type Error = S::Error;
    type Payload<'storage>
        = S::Payload<'storage>
    where
        Self: 'storage;

    fn capacity(&self) -> Result<u32, Self::Error> {
        (**self).capacity()
    }

    fn read_exact(&self, offset: u32, buf: &mut [u8]) -> Result<(), Self::Error> {
        (**self).read_exact(offset, buf)
    }

    fn payload(&self, offset: u32, length: u32) -> Result<Self::Payload<'_>, Self::Error> {
        (**self).payload(offset, length)
    }
}

impl<S: StorageMut> StorageMut for &mut S {
    fn write_exact(&mut self, offset: u32, buf: &[u8]) -> Result<(), Self::Error> {
        (**self).write_exact(offset, buf)
    }

    fn ensure_capacity(&mut self, capacity: u32) -> Result<(), Self::Error> {
        (**self).ensure_capacity(capacity)
    }
}

impl<S: StorageBytes> StorageBytes for &S {
    type Bytes<'storage>
        = S::Bytes<'storage>
    where
        Self: 'storage;

    fn bytes(&self, offset: u32, length: u32) -> Result<Self::Bytes<'_>, Self::Error> {
        (**self).bytes(offset, length)
    }
}

impl<S: StorageBytes> StorageBytes for &mut S {
    type Bytes<'storage>
        = S::Bytes<'storage>
    where
        Self: 'storage;

    fn bytes(&self, offset: u32, length: u32) -> Result<Self::Bytes<'_>, Self::Error> {
        (**self).bytes(offset, length)
    }
}

impl<S: StorageBytesMut> StorageBytesMut for &mut S {
    type BytesMut<'storage>
        = S::BytesMut<'storage>
    where
        Self: 'storage;

    fn bytes_mut(&mut self, offset: u32, length: u32) -> Result<Self::BytesMut<'_>, Self::Error> {
        (**self).bytes_mut(offset, length)
    }
}
