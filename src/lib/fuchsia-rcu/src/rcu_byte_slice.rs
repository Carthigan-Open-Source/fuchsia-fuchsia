// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::rcu_droppable::RcuDroppable;
use crate::rcu_ptr::RcuPtr;
use crate::rcu_read_scope::RcuReadScope;
use crate::state_machine::rcu_drop;
use std::ptr::NonNull;

/// Owns a displaced `RcuByteSlice` allocation across the RCU grace period so a unique `Box<[u8]>`
/// is not reconstructed while concurrent readers may still hold `&[u8]` references via `as_slice`.
struct DeferredBox(NonNull<u8>);

impl DeferredBox {
    /// # Safety
    ///
    /// `ptr` must come from `RcuByteSlice::into_raw` (`Box::into_raw` on a non-empty `[len |
    /// bytes]` `Box<[u8]>`) and have no other owning aliases.
    unsafe fn new(ptr: NonNull<u8>) -> Self {
        Self(ptr)
    }
}

// SAFETY: `DeferredBox` transfers ownership of the displaced `Box<[u8]>` across the RCU grace
// period, and its `Drop` only reads immutable prefix bytes and frees the allocation.
unsafe impl Send for DeferredBox {}

// SAFETY: `DeferredBox` exposes no `&self` access to the pointee, and `Drop` runs uniquely after
// the RCU grace period.
unsafe impl Sync for DeferredBox {}

// SAFETY: Dropping `DeferredBox` only deallocates a `Box<[u8]>`, which does not lock or block.
unsafe impl RcuDroppable for DeferredBox {}

impl Drop for DeferredBox {
    fn drop(&mut self) {
        // SAFETY: `self.0` was created by `RcuByteSlice::into_raw`, and the RCU grace period has
        // elapsed so no concurrent reader borrows remain.
        unsafe {
            let ptr = self.0.as_ptr();
            let len = RcuByteSlice::read_len(ptr);
            drop(Box::from_raw(std::ptr::slice_from_raw_parts_mut(ptr, size_of::<usize>() + len)));
        }
    }
}

/// An RCU (Read-Copy-Update) wrapper around a byte slice.
///
/// Empty slices are represented by a null pointer with zero heap allocations. Non-empty slices are
/// stored in a single thin length-prefixed `Box<[u8]>` allocation (`[len bytes | payload bytes]`),
/// using `size_of::<usize>()` native-endian bytes for the length prefix.
#[derive(Debug)]
pub struct RcuByteSlice {
    ptr: RcuPtr<u8>,
}

const _: () = assert!(std::mem::size_of::<RcuByteSlice>() == std::mem::size_of::<*const ()>());

impl Default for RcuByteSlice {
    fn default() -> Self {
        Self { ptr: RcuPtr::null() }
    }
}

impl RcuByteSlice {
    fn alloc_buf(bytes: &[u8]) -> Option<Box<[u8]>> {
        if bytes.is_empty() {
            return None;
        }
        let mut buf = Vec::with_capacity(size_of::<usize>() + bytes.len());
        buf.extend_from_slice(&bytes.len().to_ne_bytes());
        buf.extend_from_slice(bytes);
        Some(buf.into_boxed_slice())
    }

    fn into_raw(buf: Option<Box<[u8]>>) -> *mut u8 {
        buf.map_or(std::ptr::null_mut(), |b| Box::into_raw(b).cast::<u8>())
    }

    /// Reads the byte length stored in the first `size_of::<usize>()` bytes at `ptr`.
    ///
    /// # Safety
    ///
    /// `ptr` must be non-null and valid for unaligned reads of `size_of::<usize>()` initialized
    /// bytes encoding the payload byte length in native-endian order.
    unsafe fn read_len(ptr: *const u8) -> usize {
        // SAFETY: Caller guarantees `ptr` points to `size_of::<usize>()` initialized bytes.
        unsafe { ptr.cast::<usize>().read_unaligned() }
    }

    fn replace(&self, new_buf: Option<Box<[u8]>>) {
        if let Some(old_ptr) = NonNull::new(self.ptr.replace(Self::into_raw(new_buf))) {
            // SAFETY: Non-null `old_ptr` was produced by `Self::into_raw`; deferring
            // `Box::from_raw` inside `DeferredBox::drop` ensures unique ownership is taken only
            // after the RCU grace period ends.
            rcu_drop(unsafe { DeferredBox::new(old_ptr) });
        }
    }

    /// Create a new `RcuByteSlice`.
    pub fn new(bytes: &[u8]) -> Self {
        Self { ptr: RcuPtr::new(Self::into_raw(Self::alloc_buf(bytes))) }
    }

    /// Read the byte slice.
    ///
    /// The returned slice is valid for the duration of the `RcuReadScope`.
    pub fn as_slice<'a>(&self, scope: &'a RcuReadScope) -> &'a [u8] {
        let header = self.ptr.read(scope);
        if header.is_null() {
            return &[];
        }
        // SAFETY: Non-null `header` comes from an `RcuPtr` pointing to a `Box<[u8]>` whose first
        // `size_of::<usize>()` bytes encode `len`, followed by `len` initialized payload bytes,
        // valid until `scope` is dropped.
        unsafe {
            let ptr = header.as_ptr();
            let len = Self::read_len(ptr);
            std::slice::from_raw_parts(ptr.add(size_of::<usize>()), len)
        }
    }

    /// Replace the byte slice with a new value.
    ///
    /// Readers holding an `RcuReadScope` will continue to see the old slice until they drop the
    /// scope.
    pub fn update(&self, bytes: &[u8]) {
        self.replace(Self::alloc_buf(bytes));
    }
}

impl Clone for RcuByteSlice {
    fn clone(&self) -> Self {
        let scope = RcuReadScope::new();
        Self::new(self.as_slice(&scope))
    }
}

impl Drop for RcuByteSlice {
    fn drop(&mut self) {
        self.replace(None);
    }
}

impl From<&[u8]> for RcuByteSlice {
    fn from(value: &[u8]) -> Self {
        Self::new(value)
    }
}

impl From<Vec<u8>> for RcuByteSlice {
    fn from(value: Vec<u8>) -> Self {
        Self::new(&value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state_machine::rcu_run_callbacks;

    fn assert_traits<T: Send + Sync + Clone + Default + std::fmt::Debug + RcuDroppable>() {}

    #[test]
    fn test_rcu_byte_slice_read_and_update() {
        assert_traits::<RcuByteSlice>();
        let _ = rcu_run_callbacks();

        let empty = RcuByteSlice::default();
        assert!(empty.ptr.is_null());
        assert_eq!(empty.as_slice(&RcuReadScope::new()), b"");
        empty.update(b"");
        assert!(empty.ptr.is_null());
        drop(empty);
        assert!(!rcu_run_callbacks());

        let slice = RcuByteSlice::new(b"initial");
        assert!(!slice.ptr.is_null());

        let old_scope = RcuReadScope::new();
        let old_val = slice.as_slice(&old_scope);
        assert_eq!(old_val, b"initial");

        slice.update(b"updated");
        assert_eq!(old_val, b"initial");
        drop(old_scope);
        assert!(rcu_run_callbacks());

        let cloned = slice.clone();
        let from_vec = RcuByteSlice::from(b"from_vec".to_vec());
        {
            let scope = RcuReadScope::new();
            assert_eq!(slice.as_slice(&scope), b"updated");
            assert_eq!(cloned.as_slice(&scope), b"updated");
            assert_eq!(from_vec.as_slice(&scope), b"from_vec");
        }

        slice.update(b"");
        assert!(slice.ptr.is_null());
        assert!(rcu_run_callbacks());
        assert_eq!(slice.as_slice(&RcuReadScope::new()), b"");
        assert_eq!(cloned.as_slice(&RcuReadScope::new()), b"updated");

        drop(slice);
        assert!(!rcu_run_callbacks());
        drop(cloned);
        drop(from_vec);
        assert!(rcu_run_callbacks());
    }

    #[test]
    fn test_rcu_byte_slice_lengths_and_binary() {
        let slice = RcuByteSlice::from(&b""[..]);
        for len in 0..=32 {
            let payload: Vec<u8> =
                (0..len).map(|i| if i % 5 == 0 { 0 } else { b'a' + (i as u8 % 26) }).collect();
            slice.update(&payload);
            let scope = RcuReadScope::new();
            assert_eq!(slice.as_slice(&scope), payload.as_slice());
        }
        drop(slice);
        let _ = rcu_run_callbacks();
    }
}
