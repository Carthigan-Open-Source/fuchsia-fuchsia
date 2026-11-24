// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use super::{Storage, StorageMut};

impl Storage for zx::Vmo {
    type Error = zx::Status;

    /// The offset of the payload within the VMO.
    type Payload<'storage>
        = u64
    where
        Self: 'storage;

    fn capacity(&self) -> Result<u32, Self::Error> {
        let size = match self.get_stream_size()? {
            0 => self.get_size()?,
            content_size => content_size,
        };
        Ok(u32::try_from(size).unwrap_or(u32::MAX))
    }

    fn read_exact(&self, offset: u32, buf: &mut [u8]) -> Result<(), Self::Error> {
        self.read(buf, offset.into())
    }

    fn payload(&self, offset: u32, _length: u32) -> Result<Self::Payload<'_>, Self::Error> {
        Ok(offset.into())
    }
}

impl StorageMut for zx::Vmo {
    fn write_exact(&mut self, offset: u32, buf: &[u8]) -> Result<(), Self::Error> {
        self.write(buf, offset.into())
    }

    fn ensure_capacity(&mut self, capacity: u32) -> Result<(), Self::Error> {
        if self.capacity()? < capacity {
            self.set_size(capacity.into())?;
        }
        Ok(())
    }
}

impl<'a> Storage for zx::Unowned<'a, zx::Vmo> {
    type Error = zx::Status;

    /// The offset of the payload within the VMO.
    type Payload<'storage>
        = u64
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

impl<'a> StorageMut for zx::Unowned<'a, zx::Vmo> {
    fn write_exact(&mut self, offset: u32, buf: &[u8]) -> Result<(), Self::Error> {
        self.write(buf, offset.into())
    }

    fn ensure_capacity(&mut self, capacity: u32) -> Result<(), Self::Error> {
        if self.capacity()? < capacity {
            self.set_size(capacity.into())?;
        }
        Ok(())
    }
}
