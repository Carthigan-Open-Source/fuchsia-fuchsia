// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use fuchsia_rcu::{RcuDroppable, RcuOptionBox, RcuReadScope};

/// An array-like data structure that can be read without locking.
///
/// `RcuArray` provides a way to share a growable array between multiple threads.
/// Writers create a new copy of the array when it needs to be grown, and readers
/// are guaranteed to see a consistent snapshot of the array without blocking
/// writers.
#[derive(Default, Debug, RcuDroppable)]
pub struct RcuArray<T: RcuDroppable + Sync> {
    inner: RcuOptionBox<Box<[T]>>,
}

const _: () = assert!(std::mem::size_of::<RcuArray<u8>>() == std::mem::size_of::<*const ()>());

impl<T: RcuDroppable + Sync> RcuArray<T> {
    /// Returns a reference to the element at the given `index`, or `None` if the
    /// index is out of bounds.
    pub fn get<'a>(&self, scope: &'a RcuReadScope, index: usize) -> Option<&'a T> {
        self.as_slice(scope).get(index)
    }

    /// Returns a slice containing the entire array.
    pub fn as_slice<'a>(&self, scope: &'a RcuReadScope) -> &'a [T] {
        self.inner.as_ref(scope).map_or(&[], |array| array.as_ref())
    }

    /// Ensures that the array has at least `requested_size` elements, filling with
    /// `value` if the array needs to be grown.
    ///
    /// If the array is already large enough, this function does nothing. Otherwise,
    /// the array is grown to at least `requested_size`. To avoid frequent reallocations,
    /// the array will at least double in size.
    ///
    /// # Safety
    ///
    /// Requires external synchronization to exclude concurrent writers.
    pub unsafe fn ensure_at_least(&self, requested_size: usize)
    where
        T: Clone + Default,
    {
        let array = self.inner.read();
        let slice: &[T] = array.as_deref().map_or(&[], |b| b.as_ref());
        if slice.len() >= requested_size {
            return;
        }
        let new_size = std::cmp::max(requested_size, slice.len() * 2);
        self.copy_update(slice, new_size);
    }

    /// Updates the array to contain the given vector.
    pub fn update(&self, new_array: Vec<T>) {
        let boxed = (!new_array.is_empty()).then(|| new_array.into_boxed_slice());
        self.inner.update(boxed);
    }

    fn copy_update(&self, array: &[T], new_size: usize)
    where
        T: Clone + Default,
    {
        let mut new_array = Vec::new();
        new_array.reserve_exact(new_size);
        for item in array.iter() {
            new_array.push(item.clone());
        }
        for _ in array.len()..new_size {
            new_array.push(T::default());
        }
        self.update(new_array);
    }
}

impl<T: Clone + RcuDroppable + Sync> Clone for RcuArray<T> {
    fn clone(&self) -> Self {
        Self { inner: self.inner.clone() }
    }
}

/// Creates an `RcuArray` from a `Vec<T>`.
impl<T: RcuDroppable + Sync> From<Vec<T>> for RcuArray<T> {
    fn from(value: Vec<T>) -> Self {
        let boxed = (!value.is_empty()).then(|| value.into_boxed_slice());
        Self { inner: RcuOptionBox::new(boxed) }
    }
}
