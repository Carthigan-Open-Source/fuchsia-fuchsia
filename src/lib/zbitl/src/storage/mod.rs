// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

mod slice;

#[cfg(any(test, feature = "std"))]
mod std;

#[cfg(feature = "vmo")]
mod vmo;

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
