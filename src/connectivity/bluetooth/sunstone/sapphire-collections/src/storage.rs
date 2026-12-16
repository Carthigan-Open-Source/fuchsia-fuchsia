// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

pub mod storages;
#[cfg(feature = "std")]
pub use storages::Global;
pub use storages::{ArrayStorage, InlineStorage};

use core::alloc::Layout;
use core::ptr::NonNull;

use crate::AllocError;

/// The trait for allocating memory in a storage
///
/// # Safety
///
/// - [`Storage::resolve`] must return a valid pointer to the allocation when passed a valid
///   [`Storage::Handle`]
/// - Storage implementations must handle zero-sized allocations properly, that is a zero-sized
///   allocation shouldn't fail to allocate, and must resolve to properly-aligned memory
pub unsafe trait Storage {
    type Handle: Copy;

    /// Returns a pointer to the allocation represented by `handle`
    ///
    /// # Safety
    ///
    /// - `handle` must be valid
    unsafe fn resolve(&self, handle: Self::Handle) -> NonNull<()>;

    /// Allocates memory with a layout specified by `layout`
    ///
    /// Also returns the total amount of bytes actually allocated, which may be more than requested by `layout`
    fn allocate(&mut self, layout: Layout) -> Result<(Self::Handle, usize), AllocError>;

    /// Deallocates (and invalidates) a [`StorageHandle`] that was allocated with this [`Storage`]
    ///
    /// # Safety
    ///
    /// - `layout` must be the same layout that was used to allocate it, though the size may by
    ///   greater as long as its less than the available capacity returned by any of the allocation
    ///   methods ([`Storage::allocate`]/[`Storage::grow`]/[`Storage::shrink`])
    /// - `handle` must be valid
    unsafe fn deallocate(&mut self, layout: Layout, handle: Self::Handle);

    /// Grows (increases the size of) an allocation
    ///
    /// Similar to [`Storage::allocate`] this method also returns the number of bytes actually
    /// allocated, which may be more than requested with `new_layout`
    ///
    /// - The implementer guarantees that the allocation remains intact, preserving the contents up
    ///   to `old_layout.size()` in the new allocation
    ///
    /// # Safety
    ///
    /// - `new_layout.size() >= old_layout.size()`
    /// - `handle` must be valid
    /// - if this method succeeds, `handle` is now invalid and cannot be used
    unsafe fn grow(
        &mut self,
        old_layout: Layout,
        new_layout: Layout,
        handle: Self::Handle,
    ) -> Result<(Self::Handle, usize), AllocError>;

    /// Shrinks (decreases the size of) an allocation
    ///
    /// Similar to [`Storage::allocate`] this method also returns the number of bytes actually allocated, which may be more than requested with `new_layout`
    ///
    /// # Safety
    ///
    /// - `new_layout.size() <= old_layout.size()`
    /// - `handle` must be valid
    /// - if this method succeeds, `handle` is now invalid and cannot be used
    unsafe fn shrink(
        &mut self,
        old_layout: Layout,
        new_layout: Layout,
        handle: Self::Handle,
    ) -> Result<(Self::Handle, usize), AllocError>;
}

/// Family trait to consolidate storage families around the type `T` that it's used for.
pub trait StorageFamily {
    /// The storage type parameterized over a generic `T`
    type Storage<T>: Storage;
}

impl<S: Storage> StorageFamily for S {
    type Storage<T> = Self;
}

/// [`StorageFamily`] extension for families that construct default storage for any element type.
///
/// Generic containers bounded by `F: DefaultStorageFamily` can construct empty backing storage via
/// [`DefaultStorageFamily::default_storage`] without requiring callers to repeat element-specific
/// [`Default`] bounds.
///
/// # Examples
///
/// ```
/// use sapphire_collections::storage::{ArrayStorage, DefaultStorageFamily};
/// # use sapphire_collections::vec::Vec;
///
/// fn empty_vec<T, F: DefaultStorageFamily>() -> Vec<T, F> {
///     Vec::new_in(F::default_storage())
/// }
///
/// let mut v = empty_vec::<[u8; 64], ArrayStorage<2>>();
/// assert!(v.try_push([1u8; 64]).is_ok());
/// assert_eq!(v.len(), 1);
/// ```
pub trait DefaultStorageFamily: StorageFamily {
    /// Creates a default-initialized storage instance for elements of type `T`.
    ///
    /// # Examples
    ///
    /// ```
    /// use sapphire_collections::storage::{ArrayStorage, DefaultStorageFamily, InlineStorage};
    /// # use sapphire_collections::vec::Vec;
    ///
    /// let storage: InlineStorage<[u32; 4]> = ArrayStorage::<4>::default_storage();
    /// let mut vec = Vec::<u32, ArrayStorage<4>>::new_in(storage);
    /// vec.try_push(7).unwrap();
    /// assert_eq!(vec[0], 7);
    /// ```
    fn default_storage<T>() -> Self::Storage<T>;
}

impl<S: Storage + Default> DefaultStorageFamily for S {
    fn default_storage<T>() -> Self {
        Self::default()
    }
}

impl<const N: usize> DefaultStorageFamily for ArrayStorage<N> {
    fn default_storage<T>() -> InlineStorage<[T; N]> {
        InlineStorage::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vec::Vec;

    fn make_vec<T, F: DefaultStorageFamily>() -> Vec<T, F> {
        Vec::new_in(F::default_storage())
    }

    #[test]
    fn default_storage_family_array_storage() {
        let mut vec = make_vec::<[u8; 64], ArrayStorage<2>>();
        assert_eq!(vec.capacity(), 0);
        assert!(vec.try_push([0xAB; 64]).is_ok());
        assert!(vec.try_push([0xCD; 64]).is_ok());
        assert!(vec.try_push([0xEF; 64]).is_err());
        assert_eq!(vec.len(), 2);
        assert_eq!(vec[0][0], 0xAB);
        assert_eq!(vec[1][0], 0xCD);
    }

    #[test]
    fn default_storage_family_inline_storage() {
        let mut vec = make_vec::<i32, InlineStorage<[i32; 3]>>();
        assert_eq!(vec.capacity(), 0);
        vec.try_push(10).unwrap();
        vec.try_push(20).unwrap();
        vec.try_push(30).unwrap();
        assert!(vec.try_push(40).is_err());
        assert_eq!(&*vec, &[10, 20, 30]);
    }

    #[cfg(feature = "std")]
    #[test]
    fn default_storage_family_global() {
        let mut vec = make_vec::<usize, Global>();
        for i in 0..8 {
            vec.try_push(i).unwrap();
        }
        assert_eq!(vec.len(), 8);
        assert_eq!(vec[7], 7);
    }
}
