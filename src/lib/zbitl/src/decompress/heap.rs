// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Heap-backed decompression scratch, for environments with a heap.

use core::alloc::Layout;
use core::mem::MaybeUninit;
use core::ops::{Deref, DerefMut};
use core::ptr::NonNull;
use core::slice;
use std::alloc::{alloc, dealloc};

/// Heap-backed decompression scratch.
//
// This is not a `Box<[MaybeUninit<u8>]>` because the requested `Layout` may
// carry an alignment greater than 1 (e.g., zstd's decompression context
// alignment), which `Box` of a byte slice cannot honor: its allocation is
// byte-aligned, and the allocator contract requires deallocating with the same
// `Layout` used to allocate.
#[derive(Debug)]
pub struct HeapScratch {
    ptr: NonNull<MaybeUninit<u8>>,
    layout: Layout,
}

impl HeapScratch {
    /// Allocates scratch memory of the given layout, returning `None` on
    /// allocation failure.
    ///
    /// Pass this as the `allocate_scratch` argument of
    /// [`crate::View::copy_item`] where a heap is available.
    pub fn new(layout: Layout) -> Option<Self> {
        let ptr = if layout.size() == 0 {
            // As with `Box`, a zero-size allocation touches no allocator: a
            // dangling pointer that satisfies `layout.align()`.
            layout.dangling_ptr().cast()
        } else {
            // SAFETY: `layout` has nonzero size.
            let ptr = unsafe { alloc(layout) };
            NonNull::new(ptr.cast())?
        };
        Some(Self { ptr, layout })
    }
}

// SAFETY: `HeapScratch` uniquely owns its buffer, as any owning smart pointer
// does; `NonNull` merely suppresses the auto traits.
unsafe impl Send for HeapScratch {}
unsafe impl Sync for HeapScratch {}

impl Deref for HeapScratch {
    type Target = [MaybeUninit<u8>];

    fn deref(&self) -> &Self::Target {
        // SAFETY: `ptr` is valid for `layout.size()` bytes for the lifetime
        // of `self`.
        unsafe { slice::from_raw_parts(self.ptr.as_ptr(), self.layout.size()) }
    }
}

impl DerefMut for HeapScratch {
    fn deref_mut(&mut self) -> &mut Self::Target {
        // SAFETY: As above, and `&mut self` guarantees exclusive access.
        unsafe { slice::from_raw_parts_mut(self.ptr.as_ptr(), self.layout.size()) }
    }
}

impl Drop for HeapScratch {
    fn drop(&mut self) {
        if self.layout.size() > 0 {
            // SAFETY: `ptr` was allocated by `alloc` with `layout`.
            unsafe { dealloc(self.ptr.as_ptr().cast(), self.layout) }
        }
    }
}
