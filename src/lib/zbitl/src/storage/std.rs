// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use std::alloc::Allocator;
use std::boxed::Box;

use super::Storage;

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
        let offset = offset as usize;
        let length = length as usize;
        Ok(&self[offset..offset + length])
    }
}
