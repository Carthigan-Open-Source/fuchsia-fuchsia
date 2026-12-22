// Copyright 2026 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

use crate::allocator::{AllocError, Allocator, DefaultAllocator, PinSafeAllocator};
use core::convert::Infallible;
use core::mem::{DropGuard, MaybeUninit};
use core::ops::{Deref, DerefMut};
use core::pin::Pin;
use core::ptr::NonNull;
use pin_init::PinInit;
use zerocopy::FromZeros;

/// Helper to construct a dangling slice of a given length.
fn dangling_slice<T>(len: usize) -> NonNull<[MaybeUninit<T>]> {
    let dangling = NonNull::<T>::dangling();
    NonNull::slice_from_raw_parts(dangling.cast::<MaybeUninit<T>>(), len)
}

/// Helper to allocate an uninitialized slice.
fn allocate_slice<T, A: Allocator>(
    allocator: &A,
    len: usize,
) -> Result<NonNull<[MaybeUninit<T>]>, AllocError> {
    let layout = core::alloc::Layout::array::<T>(len).map_err(|_| AllocError)?;
    if layout.size() == 0 {
        return Ok(dangling_slice::<T>(len));
    }
    let ptr = allocator.allocate(layout)?;
    let casted_thin = ptr.cast::<MaybeUninit<T>>();
    Ok(NonNull::slice_from_raw_parts(casted_thin, len))
}

/// Helper to allocate a zeroed slice.
fn allocate_zeroed_slice<T, A: Allocator>(
    allocator: &A,
    len: usize,
) -> Result<NonNull<[MaybeUninit<T>]>, AllocError> {
    let layout = core::alloc::Layout::array::<T>(len).map_err(|_| AllocError)?;
    if layout.size() == 0 {
        return Ok(dangling_slice::<T>(len));
    }
    let ptr = allocator.allocate_zeroed(layout)?;
    let casted_thin = ptr.cast::<MaybeUninit<T>>();
    Ok(NonNull::slice_from_raw_parts(casted_thin, len))
}

/// Helper to deallocate a slice.
///
/// # Safety
///
/// `Layout::array::<T>(ptr.len())` must be valid, and when
/// `ptr.len() > 0 && core::mem::size_of::<T>() > 0`, `ptr` must have been allocated by `allocator`
/// with that layout.
unsafe fn deallocate_slice<T, A: Allocator>(allocator: &A, ptr: NonNull<[MaybeUninit<T>]>) {
    let len = ptr.len();
    // SAFETY: The caller must guarantee that `ptr` was allocated by this allocator.
    unsafe {
        let layout = core::alloc::Layout::array::<T>(len).unwrap_unchecked();
        if layout.size() == 0 {
            return;
        }
        allocator.deallocate(ptr.cast::<u8>(), layout);
    }
}

/// Helper to grow a slice.
///
/// # Safety
///
/// When `ptr.len() > 0 && core::mem::size_of::<T>() > 0`, `ptr` must have been allocated by
/// `allocator` with a layout matching `ptr.len()` elements of `T`.
unsafe fn grow_slice<T, A: Allocator>(
    allocator: &A,
    ptr: NonNull<[MaybeUninit<T>]>,
    new_len: usize,
) -> Result<NonNull<[MaybeUninit<T>]>, AllocError> {
    let old_len = ptr.len();
    assert!(new_len > old_len);

    let old_layout = core::alloc::Layout::array::<T>(old_len).map_err(|_| AllocError)?;
    let new_layout = core::alloc::Layout::array::<T>(new_len).map_err(|_| AllocError)?;

    if old_layout.size() == 0 {
        return allocate_slice(allocator, new_len);
    }

    // SAFETY: The caller must guarantee that `ptr` was allocated by this allocator.
    let new_ptr = unsafe { allocator.grow(ptr.cast::<u8>(), old_layout, new_layout)? };
    Ok(NonNull::slice_from_raw_parts(new_ptr.cast::<MaybeUninit<T>>(), new_len))
}

/// Helper to shrink a slice.
///
/// # Safety
///
/// When `ptr.len() > 0 && core::mem::size_of::<T>() > 0`, `ptr` must have been allocated by
/// `allocator` with a layout matching `ptr.len()` elements of `T`.
unsafe fn shrink_slice<T, A: Allocator>(
    allocator: &A,
    ptr: NonNull<[MaybeUninit<T>]>,
    new_len: usize,
) -> Result<NonNull<[MaybeUninit<T>]>, AllocError> {
    let old_len = ptr.len();
    assert!(new_len < old_len);

    let old_layout = core::alloc::Layout::array::<T>(old_len).map_err(|_| AllocError)?;
    let new_layout = core::alloc::Layout::array::<T>(new_len).map_err(|_| AllocError)?;

    if new_layout.size() == 0 {
        // SAFETY: The caller must guarantee that `ptr` was allocated by this allocator.
        unsafe {
            deallocate_slice::<T, A>(allocator, ptr);
        }
        return Ok(dangling_slice::<T>(new_len));
    }

    // SAFETY: The caller must guarantee that `ptr` was allocated by this allocator.
    let new_ptr = unsafe { allocator.shrink(ptr.cast::<u8>(), old_layout, new_layout)? };
    Ok(NonNull::slice_from_raw_parts(new_ptr.cast::<MaybeUninit<T>>(), new_len))
}

/// A custom Box type appropriate for fallible allocation.
///
/// Assume a `Box` is non-aliasing (unique), as alloc's `Box` is, even though this type is a plain
/// `NonNull` that carries no such permission. For `T: Unpin`, moving or passing a `Box` asserts
/// unique access to its contents (`T: !Unpin` suppresses unique retags on move, as required for
/// pinned self-referential types), and nothing may write through the pointer from [`Box::as_ptr`]
/// except inside an `UnsafeCell`. Writers use [`Box::as_mut_ptr`].
pub struct Box<T: ?Sized, A: Allocator = DefaultAllocator> {
    /// The pointer to the value.
    ///
    /// # Invariants
    ///
    /// This pointer may originate from:
    /// 1. An allocation from `allocator`.
    /// 2. A dangling slice pointer for slices of zero byte size: empty slices, and slices of
    ///    any length of ZST elements
    ///    (`NonNull::slice_from_raw_parts(NonNull::dangling(), len)`).
    /// 3. A dangling pointer for Zero-Sized Types (ZSTs) (obtained via `NonNull::dangling()`).
    ///
    /// The implementation must ensure that pointers not originating from `allocator`
    /// (cases 2 and 3) are never passed to the allocator's `deallocate`, `grow`, or `shrink` methods.
    ptr: NonNull<T>,
    allocator: A,
}

impl<T: ?Sized, A: Allocator> Box<T, A> {
    /// Creates a Box from a raw pointer.
    ///
    /// This does NOT allocate any memory. It simply takes ownership of the memory
    /// pointed to by `ptr`.
    ///
    /// # Safety
    ///
    /// - `ptr` must be non-null and satisfy all requirements of [`Box::from_non_null_in`].
    pub unsafe fn from_raw_in(ptr: *mut T, allocator: A) -> Self {
        // SAFETY: The caller guarantees `ptr` is non-null and satisfies `from_non_null_in`.
        unsafe { Self::from_non_null_in(NonNull::new_unchecked(ptr), allocator) }
    }

    /// Constructs a box from a NonNull pointer.
    ///
    /// # Safety
    ///
    /// - `ptr` must be properly aligned for `T` and point to an initialized, valid value of `T`
    ///   (so `Deref`, `DerefMut`, and `Drop` are sound).
    /// - Exclusive ownership of the pointee is transferred to the returned `Box`; no other
    ///   pointers or references may access or deallocate it after this call. The exception is
    ///   `T: !Unpin`, which `Box` does not retag as unique: other valid pointers that do not
    ///   conflict with the `Box`'s accesses may stay in use until it is dropped.
    /// - The metadata of `ptr` must be valid, and the total size of the value must not exceed
    ///   `isize::MAX`, so that `core::alloc::Layout::for_value_raw(ptr.as_ptr())` is defined.
    /// - If `core::mem::size_of_val_raw(ptr.as_ptr()) > 0`, the block at `ptr` must be currently
    ///   allocated by `allocator` (or a clone of it that can free the same block), with that
    ///   layout, and `ptr` must have read and write provenance over all of it.
    /// - If `core::mem::size_of_val_raw(ptr.as_ptr()) == 0` (any ZST value, and any slice of
    ///   zero byte size, whatever its length), no backing allocation is required;
    ///   `NonNull::dangling()` (or a dangling slice pointer) may be used.
    pub unsafe fn from_non_null_in(ptr: NonNull<T>, allocator: A) -> Self {
        Self { ptr, allocator }
    }

    /// Returns the raw pointer without materializing a reference to the pointee.
    ///
    /// This matches alloc's `Box::as_ptr`, whose contract is that the memory is never written
    /// to through this pointer or any pointer derived from it, except inside an `UnsafeCell`.
    /// Assume that contract holds here too. To mutate the contents, use [`Box::as_mut_ptr`].
    pub fn as_ptr(this: &Self) -> *const T {
        this.ptr.as_ptr()
    }

    /// Returns the raw pointer without materializing a reference to the pointee.
    ///
    /// Use this pointer to write the contents, not [`Box::as_ptr`]. Like alloc's, it is derived
    /// from `&mut` access, so the `Box` must be assumed unique while it is in use.
    pub fn as_mut_ptr(this: &mut Self) -> *mut T {
        this.ptr.as_ptr()
    }

    /// Consumes the `Box`, returning a raw pointer and the allocator.
    ///
    /// The memory will be leaked, and never deallocated unless reconstructed.
    pub fn into_raw_with_allocator(this: Self) -> (*mut T, A) {
        let (ptr, allocator) = Self::into_non_null_with_allocator(this);
        (ptr.as_ptr(), allocator)
    }

    /// Consumes the `Box`, returning its pointer and the allocator.
    ///
    /// The memory will be leaked, and never deallocated unless reconstructed.
    #[inline]
    #[must_use = "losing the pointer will leak memory"]
    pub fn into_non_null_with_allocator(this: Self) -> (NonNull<T>, A) {
        let me = core::mem::ManuallyDrop::new(this);
        let ptr = me.ptr;
        // SAFETY: We are moving the allocator out of `me`, and `me` is ManuallyDrop
        // so its Drop implementation (which would deallocate) will not run.
        let allocator = unsafe { core::ptr::read(&me.allocator) };
        (ptr, allocator)
    }

    /// Pins the `Box`. A value that is not `Unpin` can't move again: `Box` gives no `&mut T` out
    /// of a `Pin`.
    ///
    /// `A: PinSafeAllocator` so that leaking the `Pin` can't free the block under a pinned value.
    pub fn into_pin(this: Self) -> Pin<Self>
    where
        A: PinSafeAllocator,
    {
        // SAFETY: `Box` is not `#[fundamental]` or `Clone`, and its `Deref` and `DerefMut` keep the
        // pointee at the same address across moves of the `Box` (by `Allocator` Clause 3), which
        // `Pin::new_unchecked` requires of the pointer. `Box` never moves the value, and gives no
        // `&mut T` out of a `Pin`, so it is never moved out of the pinned `Box`. `Box` drops the
        // value in place before `A` frees the block, and `A: PinSafeAllocator` keeps the block
        // valid and not reused until then, even if the `Pin` is leaked, so the value is never
        // invalidated without being dropped. (The value is not necessarily on the heap: a
        // zero-sized value or an empty slice uses a dangling pointer, which is never freed.)
        unsafe { Pin::new_unchecked(this) }
    }
}

impl<T: ?Sized> Box<T, DefaultAllocator> {
    /// Creates a Box from a raw pointer using the default allocator.
    ///
    /// # Safety
    ///
    /// - `ptr` must satisfy the requirements of [`Box::from_raw_in`] with [`DefaultAllocator`].
    pub unsafe fn from_raw(ptr: *mut T) -> Self {
        // SAFETY: The caller guarantees the requirements of `from_raw_in`.
        unsafe { Self::from_raw_in(ptr, DefaultAllocator) }
    }

    /// Constructs a box from a NonNull pointer using the default allocator.
    ///
    /// # Safety
    ///
    /// - `ptr` must satisfy the requirements of [`Box::from_non_null_in`] with
    ///   [`DefaultAllocator`].
    pub unsafe fn from_non_null(ptr: NonNull<T>) -> Self {
        // SAFETY: The caller guarantees the requirements of `from_non_null_in`.
        unsafe { Self::from_non_null_in(ptr, DefaultAllocator) }
    }

    /// Consumes the `Box`, returning a raw pointer.
    ///
    /// The memory will be leaked, and never deallocated unless reconstructed.
    ///
    /// `alloc::Box::into_raw` forms an intermediate `&mut` reference to the pointee, which
    /// invalidates other pointers to it. Only `alloc`'s `_with_allocator` form uses a raw deref,
    /// so pinned callers keeping other pointers must use [`Box::into_raw_with_allocator`] instead.
    pub fn into_raw(this: Self) -> *mut T {
        let (ptr, _) = Box::into_raw_with_allocator(this);
        ptr
    }

    /// Consumes the `Box`, returning its pointer.
    ///
    /// The memory will be leaked, and never deallocated unless reconstructed.
    ///
    /// `alloc::Box::into_non_null` forms an intermediate `&mut` reference to the pointee, which
    /// invalidates other pointers to it. Only `alloc`'s `_with_allocator` form uses a raw deref,
    /// so pinned callers keeping other pointers must use [`Box::into_non_null_with_allocator`]
    /// instead.
    #[inline]
    #[must_use = "losing the pointer will leak memory"]
    pub fn into_non_null(this: Self) -> NonNull<T> {
        Self::into_non_null_with_allocator(this).0
    }
}

impl<T, A: Allocator> Box<[T], A> {
    /// Creates an empty slice Box.
    ///
    /// Infallible because it doesn't allocate memory.
    fn empty_slice_in(allocator: A) -> Self {
        let ptr = NonNull::slice_from_raw_parts(NonNull::<T>::dangling(), 0);
        // SAFETY: `ptr` is non-null, aligned for `T`, and has zero byte size (`len == 0`).
        unsafe { Self::from_non_null_in(ptr, allocator) }
    }

    /// Tries to allocate a new slice of the given length.
    fn try_new_uninit_slice_in(
        len: usize,
        allocator: A,
    ) -> Result<Box<[MaybeUninit<T>], A>, AllocError> {
        let fat_ptr = allocate_slice::<T, A>(&allocator, len)?;
        // SAFETY: `fat_ptr` points to a valid allocation.
        Ok(unsafe { Box::from_non_null_in(fat_ptr, allocator) })
    }

    /// Tries to allocate a new zeroed slice of the given length.
    fn try_new_zeroed_slice_in(
        len: usize,
        allocator: A,
    ) -> Result<Box<[MaybeUninit<T>], A>, AllocError> {
        let fat_ptr = allocate_zeroed_slice::<T, A>(&allocator, len)?;
        // SAFETY: `fat_ptr` points to a valid allocation.
        Ok(unsafe { Box::from_non_null_in(fat_ptr, allocator) })
    }

    /// Tries to allocate a new slice of length `len` and initialize each element with `f(index)`.
    ///
    /// If allocation fails, `f` is never called and `Err(E::from(AllocError))` is returned. If
    /// `f(i)` returns `Err` or unwinds, all previously initialized elements `0..i` are dropped in
    /// order and the backing allocation is freed.
    fn try_from_fn_in<E, F>(len: usize, allocator: A, mut f: F) -> Result<Self, E>
    where
        E: From<AllocError>,
        F: FnMut(usize) -> Result<T, E>,
    {
        let slice = Self::try_new_uninit_slice_in(len, allocator)?;
        let mut guard = DropGuard::new((slice, 0usize), |(mut slice, init)| {
            core::hint::cold_path();
            if core::mem::needs_drop::<T>() {
                // SAFETY: Elements `0..init` were initialized in the loop below and have not yet
                // been dropped; `assume_init_drop` drops them in ascending `0..init` order using
                // slice drop glue (dropping remaining elements `j + 1..init` even if element `j`'s
                // `Drop` unwinds on the `Err` path) before `slice` deallocates its storage.
                unsafe { slice[..init].assume_init_drop() };
            }
        });
        let (slice, init) = &mut *guard;
        let slice = &mut **slice;
        // Avoid `iter_mut()` so LLVM keeps `calloc` fusion and exact trip counts.
        #[allow(clippy::needless_range_loop)]
        for i in 0..slice.len() {
            slice[i].write(f(i)?);
            *init += 1;
        }
        let (slice, _) = DropGuard::dismiss(guard);
        // SAFETY: Every element of `slice` was initialized in the loop above.
        Ok(unsafe { slice.assume_init() })
    }

    /// Tries to allocate a new slice of the given length with every element `T::default()`.
    fn try_new_default_slice_in(len: usize, allocator: A) -> Result<Self, AllocError>
    where
        T: Default,
    {
        Self::try_from_fn_in(len, allocator, |_| Ok(T::default()))
    }

    /// Tries to allocate a new pinned slice of length `len` and initialize each element in place
    /// with the initializer `init()` returns.
    ///
    /// If an initializer panics, the elements initialized so far are dropped in place before the
    /// storage is freed, so pinned elements are never deallocated without being dropped first.
    fn try_pin_init_slice_in<I, F>(
        len: usize,
        mut init: F,
        allocator: A,
    ) -> Result<Pin<Self>, AllocError>
    where
        A: PinSafeAllocator,
        F: FnMut() -> I,
        I: PinInit<T, Infallible>,
    {
        let slice = Self::try_new_uninit_slice_in(len, allocator)?;
        // The elements are initialized through `base`, never through a reference to the slice,
        // so that neither initialized elements nor the pointers they hold are invalidated.
        let (raw, allocator) = Box::into_non_null_with_allocator(slice);
        let base = raw.cast::<T>();
        let mut guard =
            DropGuard::new((raw, allocator, 0usize), |(raw, allocator, initialized)| {
                core::hint::cold_path();
                let _free = DropGuard::new((raw, allocator), |(raw, allocator)| {
                    // SAFETY: `raw` and `allocator` came from
                    // `Box::into_non_null_with_allocator`, and the elements are `MaybeUninit`, so
                    // freeing drops nothing.
                    drop(unsafe { Box::from_non_null_in(raw, allocator) });
                });
                if core::mem::needs_drop::<T>() {
                    // SAFETY: The first `initialized` elements were initialized in place below and
                    // have not yet been dropped; slice drop glue drops the rest even if one `Drop`
                    // unwinds, before `_free` deallocates the storage.
                    unsafe { NonNull::slice_from_raw_parts(base, initialized).drop_in_place() };
                }
            });
        for i in 0..len {
            // SAFETY: `i < len`, so `base.add(i)` is in bounds of the allocation.
            let slot = unsafe { base.add(i) };
            // SAFETY: `slot` is a valid, aligned, writable pointer to uninitialized memory inside
            // the newly allocated buffer. The buffer is never moved or resized, and it is returned
            // as a `Pin` below (or its initialized elements are dropped in place by `guard`), so
            // the element is never moved before it is dropped, satisfying `PinInit`.
            match unsafe { init().__pinned_init(slot.as_ptr()) } {
                Ok(()) => guard.2 += 1,
                Err(never) => match never {},
            }
        }
        let (_, allocator, _) = DropGuard::dismiss(guard);

        // SAFETY: `raw` and `allocator` came from `Box::into_non_null_with_allocator`, and all
        // `len` elements were initialized by the loop above.
        let b =
            unsafe { Box::from_non_null_in(NonNull::slice_from_raw_parts(base, len), allocator) };
        Ok(Box::into_pin(b))
    }
}

impl<T: Clone, A: Allocator> Box<[T], A> {
    /// Tries to allocate a new slice and clone all elements from `src` into it.
    fn try_clone_from_slice_in(src: &[T], allocator: A) -> Result<Self, AllocError> {
        Self::try_from_fn_in(src.len(), allocator, |i| Ok(src[i].clone()))
    }
}

// TODO: Remove this impl once its test callers use
// `BoxSliceExt::try_clone_from_slice`; the orphan rules will reject it once `Box` aliases
// `alloc::boxed::Box`.
impl<T: Clone> TryFrom<&[T]> for Box<[T]> {
    type Error = AllocError;

    fn try_from(slice: &[T]) -> Result<Self, Self::Error> {
        Self::try_clone_from_slice_in(slice, DefaultAllocator)
    }
}

impl<T: FromZeros, A: Allocator> Box<[T], A> {
    /// Tries to allocate a new zeroed slice of the given length.
    fn try_new_zeroed_init_slice_in(len: usize, allocator: A) -> Result<Self, AllocError> {
        let fat_ptr = allocate_zeroed_slice::<T, A>(&allocator, len)?;
        // SAFETY: `fat_ptr` points to a valid zero-initialized allocation.
        // Since T implements FromZeros, all zeroes is a valid bit pattern for T.
        let ptr = fat_ptr.as_ptr() as *mut [T];
        // SAFETY: `ptr` is non-null because it comes from a successful non-null allocation.
        Ok(unsafe { Self::from_non_null_in(NonNull::new_unchecked(ptr), allocator) })
    }
}

impl<T, A: Allocator> Box<[MaybeUninit<T>], A> {
    /// Converts to `Box<[T], A>`.
    ///
    /// # Safety
    ///
    /// The caller must guarantee that the values are initialized.
    pub unsafe fn assume_init(self) -> Box<[T], A> {
        let (ptr, allocator) = Box::into_non_null_with_allocator(self);
        let ptr = NonNull::slice_from_raw_parts(ptr.cast::<T>(), ptr.len());
        // SAFETY: The caller must guarantee that the values are initialized.
        unsafe { Box::from_non_null_in(ptr, allocator) }
    }

    /// Tries to grow the slice to a new length.
    /// Returns Err if allocation fails, and the box is unchanged.
    fn try_grow(this: &mut Self, new_len: usize) -> Result<(), AllocError> {
        // SAFETY: By `Box`'s invariant, `Layout::array::<T>(this.ptr.len())` is valid, and when
        // `this.ptr.len() > 0 && core::mem::size_of::<T>() > 0`, `this.ptr` was allocated by
        // `this.allocator` with that layout.
        this.ptr = unsafe { grow_slice::<T, A>(&this.allocator, this.ptr, new_len)? };
        Ok(())
    }

    /// Tries to shrink the slice to a new length.
    /// If `new_len` is 0, the box becomes empty and memory is freed.
    /// Returns Err if allocation fails, and the box is unchanged.
    ///
    /// # Safety
    ///
    /// The caller must guarantee that all elements at indices `new_len..` are either
    /// uninitialized or have already been dropped. This method discards them
    /// without running their destructors.
    unsafe fn try_shrink(this: &mut Self, new_len: usize) -> Result<(), AllocError> {
        // SAFETY: By `Box`'s invariant, `Layout::array::<T>(this.ptr.len())` is valid, and when
        // `this.ptr.len() > 0 && core::mem::size_of::<T>() > 0`, `this.ptr` was allocated by
        // `this.allocator` with that layout.
        this.ptr = unsafe { shrink_slice::<T, A>(&this.allocator, this.ptr, new_len)? };
        Ok(())
    }
}

/// Maps a [`PinInit<T, E>`] error type `E` and heap allocation failure ([`AllocError`]) into a
/// unified error type returned by [`BoxExt::try_pin_init`] and [`BoxInExt::try_pin_init_in`].
pub trait PinInitError {
    /// Combined error type returned when either heap allocation or in-place initialization fails.
    type Error;

    /// Converts a heap allocation failure into `Self::Error`.
    fn from_alloc_error(err: AllocError) -> Self::Error;

    /// Converts an in-place initialization failure into `Self::Error`.
    fn into_error(self) -> Self::Error;
}

impl PinInitError for core::convert::Infallible {
    type Error = AllocError;

    fn from_alloc_error(err: AllocError) -> Self::Error {
        err
    }

    fn into_error(self) -> Self::Error {
        match self {}
    }
}

impl PinInitError for AllocError {
    type Error = AllocError;

    fn from_alloc_error(err: AllocError) -> Self::Error {
        err
    }

    fn into_error(self) -> Self::Error {
        self
    }
}

impl PinInitError for zx_status::Status {
    type Error = zx_status::Status;

    fn from_alloc_error(err: AllocError) -> Self::Error {
        err.into()
    }

    fn into_error(self) -> Self::Error {
        self
    }
}

impl<T, A: Allocator> Box<T, A> {
    /// Constructs a box for a Zero Sized Type (ZST).
    ///
    /// # Panics
    ///
    /// Panics at compile time if the type is not a ZST.
    const fn new_zst_in(allocator: A) -> Self {
        assert!(core::mem::size_of::<T>() == 0);
        // SAFETY: `NonNull::dangling()` creates a non-null pointer with the proper alignment.
        Self { ptr: NonNull::<T>::dangling(), allocator }
    }

    /// Tries to allocate a new instance of T and move the value into it.
    fn try_new_in(value: T, allocator: A) -> Result<Self, AllocError> {
        let mut b = Self::try_new_uninit_in(allocator)?;
        b.write(value);
        Ok(unsafe { b.assume_init() })
    }

    /// Tries to allocate a new instance of `T` and pin-initialize it in place.
    fn try_pin_init_in<E: PinInitError>(
        init: impl PinInit<T, E>,
        allocator: A,
    ) -> Result<Pin<Self>, E::Error>
    where
        A: PinSafeAllocator,
    {
        let b = Self::try_new_uninit_in(allocator).map_err(E::from_alloc_error)?;
        let (raw, allocator) = Box::into_non_null_with_allocator(b);
        let guard = DropGuard::new((raw, allocator), |(raw, allocator)| {
            core::hint::cold_path();
            // SAFETY: `raw` and `allocator` came from `Box::into_non_null_with_allocator`, and
            // `__pinned_init` did not succeed so the pointee is `MaybeUninit<T>`.
            drop(unsafe { Box::from_non_null_in(raw, allocator) });
        });
        // SAFETY: `raw` points to valid, aligned, uninitialized storage for `T`, `guard` frees it
        // without running `T::drop` if `__pinned_init` fails or panics, and on `Ok(())` the value
        // stays pinned in `Box::into_pin` (with `A: PinSafeAllocator`) until dropped in place.
        let res = unsafe { init.__pinned_init(raw.cast::<T>().as_ptr()) };
        res.map_err(E::into_error)?;
        let (raw, allocator) = DropGuard::dismiss(guard);
        // SAFETY: `raw` and `allocator` came from `Box::into_non_null_with_allocator` (or `raw`
        // is `NonNull::dangling()` for a ZST), `raw` is uniquely owned, and `__pinned_init`
        // returned `Ok(())`, proving it was initialized in place as `T` above.
        let b = unsafe { Box::from_non_null_in(raw.cast::<T>(), allocator) };
        Ok(Box::into_pin(b))
    }

    /// Constructs a new box with uninitialized contents on the heap.
    fn try_new_uninit_in(allocator: A) -> Result<Box<MaybeUninit<T>, A>, AllocError> {
        if core::mem::size_of::<T>() == 0 {
            return Ok(Box::<MaybeUninit<T>, A>::new_zst_in(allocator));
        }
        let layout = core::alloc::Layout::new::<T>();
        let ptr = allocator.allocate(layout)?.cast::<MaybeUninit<T>>();
        // SAFETY: `ptr` points to a valid allocation.
        Ok(unsafe { Box::from_non_null_in(ptr, allocator) })
    }

    /// Constructs a new box with uninitialized contents, filled with 0 bytes.
    fn try_new_zeroed_in(allocator: A) -> Result<Box<MaybeUninit<T>, A>, AllocError> {
        if core::mem::size_of::<T>() == 0 {
            return Ok(Box::<MaybeUninit<T>, A>::new_zst_in(allocator));
        }
        let layout = core::alloc::Layout::new::<T>();
        let ptr = allocator.allocate_zeroed(layout)?.cast::<MaybeUninit<T>>();
        // SAFETY: `ptr` points to a valid allocation.
        Ok(unsafe { Box::from_non_null_in(ptr, allocator) })
    }
}

impl<T, A: Allocator> Box<MaybeUninit<T>, A> {
    /// Converts to `Box<T, A>`.
    ///
    /// # Safety
    ///
    /// The caller must guarantee that the value is initialized.
    pub unsafe fn assume_init(self) -> Box<T, A> {
        let (ptr, allocator) = Box::into_non_null_with_allocator(self);
        // SAFETY: The caller must guarantee that the value is initialized.
        unsafe { Box::from_non_null_in(ptr.cast::<T>(), allocator) }
    }
}

impl<T> Default for Box<[T]> {
    fn default() -> Self {
        Self::empty_slice_in(DefaultAllocator)
    }
}

impl<T: ?Sized, A: Allocator> Deref for Box<T, A> {
    type Target = T;
    fn deref(&self) -> &Self::Target {
        // SAFETY: `self.ptr` is valid as long as the `Box` is alive.
        unsafe { self.ptr.as_ref() }
    }
}

impl<T: ?Sized, A: Allocator> DerefMut for Box<T, A> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        // SAFETY: `self.ptr` is valid as long as the `Box` is alive.
        unsafe { self.ptr.as_mut() }
    }
}

impl<T: ?Sized, A: Allocator> Drop for Box<T, A> {
    fn drop(&mut self) {
        // SAFETY: `self.ptr` is a valid pointer to `T` whose total size fits in `isize`, so its
        // layout is safe to read without creating a reference.
        let layout = unsafe { core::alloc::Layout::for_value_raw(self.ptr.as_ptr()) };
        // SAFETY: `self.ptr` is non-null, aligned, and valid for reads and writes of an
        // initialized `T`, uniquely owned by this `Box`, and dropped only here. No reference to
        // the pointee exists (`drop` has `&mut self` and none was created above), so the
        // destructors of its parts do not alias anything.
        unsafe { core::ptr::drop_in_place(self.ptr.as_ptr()) };
        if layout.size() > 0 {
            // SAFETY: A nonzero size excludes the dangling sentinels of empty slices and
            // zero-sized types, so `self.ptr` is non-null and aligned, and was allocated by
            // `self.allocator` with the layout of this value, which `layout` is. The value was
            // just dropped and nothing aliases the block.
            unsafe { self.allocator.deallocate(self.ptr.cast::<u8>(), layout) };
        }
    }
}

// SAFETY: `Box<T, A>` uniquely owns the `T` at `self.ptr` and `self.allocator: A`. `T: Send`
// permits transferring ownership of the pointee value across threads, `A: Allocator` guarantees
// (by `Allocator` Clause 1) that live blocks remain valid for exclusive reads/writes on any
// thread, and `A: Send` guarantees (by `Allocator` Clause 4) that `self.allocator` may be moved to
// the destination thread and used to grow, shrink, or deallocate the block concurrently with
// operations on other clones of `A`.
unsafe impl<T: ?Sized + Send, A: Allocator + Send> Send for Box<T, A> {}

// SAFETY: Shared `&Box<T, A>` references expose `&T` via `Deref` and raw `*const T` via
// `Box::as_ptr` (which safe code cannot dereference). `T: Sync` permits concurrent shared `&T`
// access across threads (both shared reads and atomic or synchronized interior-mutable writes via
// `UnsafeCell`), `A: Allocator` guarantees (by `Allocator` Clause 1) that all such cross-thread
// shared accesses to live blocks are free of data races, and `A: Sync` guarantees (by `Allocator`
// Clause 4) that concurrent `&A` operations across threads are free of data races.
unsafe impl<T: ?Sized + Sync, A: Allocator + Sync> Sync for Box<T, A> {}

/// The extension traits, imported anonymously: `use kalloc::prelude::*;`.
pub mod prelude {
    pub use super::{
        BoxExt as _, BoxInExt as _, BoxSliceExt as _, BoxSliceInExt as _, BoxUninitSliceExt as _,
    };
}

/// Fallible constructors of `Box<T>` in the default allocator.
pub trait BoxExt<T>: Sized {
    /// Tries to allocate a new instance of T and move the value into it.
    fn try_new(value: T) -> Result<Self, AllocError>;

    /// Tries to allocate a new instance of `T` and pin-initialize it in place.
    fn try_pin_init<E: PinInitError>(init: impl PinInit<T, E>) -> Result<Pin<Self>, E::Error>;

    /// Constructs a new box with uninitialized contents on the heap.
    fn try_new_uninit() -> Result<Box<MaybeUninit<T>>, AllocError>;

    /// Constructs a new box with uninitialized contents, filled with 0 bytes.
    fn try_new_zeroed() -> Result<Box<MaybeUninit<T>>, AllocError>;
}

/// Fallible constructors of `Box<T, A>`.
pub trait BoxInExt<T, A: Allocator>: Sized {
    /// Tries to allocate a new instance of T and move the value into it.
    fn try_new_in(value: T, allocator: A) -> Result<Self, AllocError>;

    /// Tries to allocate a new instance of `T` and pin-initialize it in place.
    fn try_pin_init_in<E: PinInitError>(
        init: impl PinInit<T, E>,
        allocator: A,
    ) -> Result<Pin<Self>, E::Error>
    where
        A: PinSafeAllocator;

    /// Constructs a new box with uninitialized contents on the heap.
    fn try_new_uninit_in(allocator: A) -> Result<Box<MaybeUninit<T>, A>, AllocError>;

    /// Constructs a new box with uninitialized contents, filled with 0 bytes.
    fn try_new_zeroed_in(allocator: A) -> Result<Box<MaybeUninit<T>, A>, AllocError>;
}

/// Constructors of `Box<[T]>` in the default allocator.
pub trait BoxSliceExt<T>: Sized {
    /// Creates an empty slice Box.
    ///
    /// Infallible because it doesn't allocate memory.
    fn empty_slice() -> Self;

    /// Tries to allocate a new slice of the given length.
    fn try_new_uninit_slice(len: usize) -> Result<Box<[MaybeUninit<T>]>, AllocError>;

    /// Tries to allocate a new zeroed slice of the given length.
    fn try_new_zeroed_slice(len: usize) -> Result<Box<[MaybeUninit<T>]>, AllocError>;

    /// Tries to allocate a new slice of length `len` in the default allocator and initialize each
    /// element with `f(index)`.
    ///
    /// If allocation fails, `f` is never called and `Err(E::from(AllocError))` is returned. If
    /// `f(i)` returns `Err` or unwinds, all previously initialized elements `0..i` are dropped in
    /// order and the backing allocation is freed. See [`BoxSliceInExt::try_from_fn_in`].
    fn try_from_fn<E, F>(len: usize, f: F) -> Result<Self, E>
    where
        E: From<AllocError>,
        F: FnMut(usize) -> Result<T, E>;

    /// Tries to allocate a new slice and clone all elements from `src` into it.
    fn try_clone_from_slice(src: &[T]) -> Result<Self, AllocError>
    where
        T: Clone;

    /// Tries to allocate a new zeroed slice of the given length.
    fn try_new_zeroed_init_slice(len: usize) -> Result<Self, AllocError>
    where
        T: FromZeros;

    /// Tries to allocate a new slice of the given length with every element `T::default()`.
    fn try_new_default_slice(len: usize) -> Result<Self, AllocError>
    where
        T: Default;

    /// Tries to allocate a new pinned slice of length `len` and initialize each element in place
    /// with the initializer `init()` returns.
    ///
    /// If an initializer panics, the elements initialized so far are dropped in place before the
    /// storage is freed. See [`BoxSliceInExt::try_pin_init_slice_in`].
    fn try_pin_init_slice<I, F>(len: usize, init: F) -> Result<Pin<Self>, AllocError>
    where
        F: FnMut() -> I,
        I: PinInit<T, Infallible>;
}

/// Constructors of `Box<[T], A>`.
pub trait BoxSliceInExt<T, A: Allocator>: Sized {
    /// Creates an empty slice Box.
    ///
    /// Infallible because it doesn't allocate memory.
    fn empty_slice_in(allocator: A) -> Self;

    /// Tries to allocate a new slice of the given length.
    fn try_new_uninit_slice_in(
        len: usize,
        allocator: A,
    ) -> Result<Box<[MaybeUninit<T>], A>, AllocError>;

    /// Tries to allocate a new zeroed slice of the given length.
    fn try_new_zeroed_slice_in(
        len: usize,
        allocator: A,
    ) -> Result<Box<[MaybeUninit<T>], A>, AllocError>;

    /// Tries to allocate a new slice of length `len` and initialize each element with `f(index)`.
    ///
    /// If allocation fails, `f` is never called and `Err(E::from(AllocError))` is returned. If
    /// `f(i)` returns `Err` or unwinds, all previously initialized elements `0..i` are dropped in
    /// order and the backing allocation is freed.
    fn try_from_fn_in<E, F>(len: usize, allocator: A, f: F) -> Result<Self, E>
    where
        E: From<AllocError>,
        F: FnMut(usize) -> Result<T, E>;

    /// Tries to allocate a new slice and clone all elements from `src` into it.
    fn try_clone_from_slice_in(src: &[T], allocator: A) -> Result<Self, AllocError>
    where
        T: Clone;

    /// Tries to allocate a new zeroed slice of the given length.
    fn try_new_zeroed_init_slice_in(len: usize, allocator: A) -> Result<Self, AllocError>
    where
        T: FromZeros;

    /// Tries to allocate a new slice of the given length with every element `T::default()`.
    fn try_new_default_slice_in(len: usize, allocator: A) -> Result<Self, AllocError>
    where
        T: Default;

    /// Tries to allocate a new pinned slice of length `len` and initialize each element in place
    /// with the initializer `init()` returns.
    ///
    /// If an initializer panics, the elements initialized so far are dropped in place before the
    /// storage is freed, so pinned elements are never deallocated without being dropped first.
    fn try_pin_init_slice_in<I, F>(
        len: usize,
        init: F,
        allocator: A,
    ) -> Result<Pin<Self>, AllocError>
    where
        A: PinSafeAllocator,
        F: FnMut() -> I,
        I: PinInit<T, Infallible>;
}

/// Resizing of `Box<[MaybeUninit<T>], A>`.
pub trait BoxUninitSliceExt {
    /// Tries to grow the slice to a new length.
    /// Returns Err if allocation fails, and the box is unchanged.
    fn try_grow(this: &mut Self, new_len: usize) -> Result<(), AllocError>;

    /// Tries to shrink the slice to a new length.
    /// If `new_len` is 0, the box becomes empty and memory is freed.
    /// Returns Err if allocation fails, and the box is unchanged.
    ///
    /// # Safety
    ///
    /// The caller must guarantee that all elements at indices `new_len..` are either
    /// uninitialized or have already been dropped. This method discards them
    /// without running their destructors.
    unsafe fn try_shrink(this: &mut Self, new_len: usize) -> Result<(), AllocError>;
}

impl<T> BoxExt<T> for Box<T> {
    #[inline]
    fn try_new(value: T) -> Result<Self, AllocError> {
        Box::try_new_in(value, DefaultAllocator)
    }
    #[inline]
    fn try_pin_init<E: PinInitError>(init: impl PinInit<T, E>) -> Result<Pin<Self>, E::Error> {
        Box::try_pin_init_in(init, DefaultAllocator)
    }
    #[inline]
    fn try_new_uninit() -> Result<Box<MaybeUninit<T>>, AllocError> {
        Box::try_new_uninit_in(DefaultAllocator)
    }
    #[inline]
    fn try_new_zeroed() -> Result<Box<MaybeUninit<T>>, AllocError> {
        Box::try_new_zeroed_in(DefaultAllocator)
    }
}

impl<T, A: Allocator> BoxInExt<T, A> for Box<T, A> {
    #[inline]
    fn try_new_in(value: T, allocator: A) -> Result<Self, AllocError> {
        Box::try_new_in(value, allocator)
    }
    #[inline]
    fn try_pin_init_in<E: PinInitError>(
        init: impl PinInit<T, E>,
        allocator: A,
    ) -> Result<Pin<Self>, E::Error>
    where
        A: PinSafeAllocator,
    {
        Box::try_pin_init_in(init, allocator)
    }
    #[inline]
    fn try_new_uninit_in(allocator: A) -> Result<Box<MaybeUninit<T>, A>, AllocError> {
        Box::try_new_uninit_in(allocator)
    }
    #[inline]
    fn try_new_zeroed_in(allocator: A) -> Result<Box<MaybeUninit<T>, A>, AllocError> {
        Box::try_new_zeroed_in(allocator)
    }
}

impl<T> BoxSliceExt<T> for Box<[T]> {
    #[inline]
    fn empty_slice() -> Self {
        Box::empty_slice_in(DefaultAllocator)
    }
    #[inline]
    fn try_new_uninit_slice(len: usize) -> Result<Box<[MaybeUninit<T>]>, AllocError> {
        Box::try_new_uninit_slice_in(len, DefaultAllocator)
    }
    #[inline]
    fn try_new_zeroed_slice(len: usize) -> Result<Box<[MaybeUninit<T>]>, AllocError> {
        Box::try_new_zeroed_slice_in(len, DefaultAllocator)
    }
    #[inline]
    fn try_from_fn<E, F>(len: usize, f: F) -> Result<Self, E>
    where
        E: From<AllocError>,
        F: FnMut(usize) -> Result<T, E>,
    {
        Box::try_from_fn_in(len, DefaultAllocator, f)
    }
    #[inline]
    fn try_clone_from_slice(src: &[T]) -> Result<Self, AllocError>
    where
        T: Clone,
    {
        Box::try_clone_from_slice_in(src, DefaultAllocator)
    }
    #[inline]
    fn try_new_zeroed_init_slice(len: usize) -> Result<Self, AllocError>
    where
        T: FromZeros,
    {
        Box::try_new_zeroed_init_slice_in(len, DefaultAllocator)
    }
    #[inline]
    fn try_new_default_slice(len: usize) -> Result<Self, AllocError>
    where
        T: Default,
    {
        Box::try_new_default_slice_in(len, DefaultAllocator)
    }
    #[inline]
    fn try_pin_init_slice<I, F>(len: usize, init: F) -> Result<Pin<Self>, AllocError>
    where
        F: FnMut() -> I,
        I: PinInit<T, Infallible>,
    {
        Box::try_pin_init_slice_in(len, init, DefaultAllocator)
    }
}

impl<T, A: Allocator> BoxSliceInExt<T, A> for Box<[T], A> {
    #[inline]
    fn empty_slice_in(allocator: A) -> Self {
        Box::empty_slice_in(allocator)
    }
    #[inline]
    fn try_new_uninit_slice_in(
        len: usize,
        allocator: A,
    ) -> Result<Box<[MaybeUninit<T>], A>, AllocError> {
        Box::try_new_uninit_slice_in(len, allocator)
    }
    #[inline]
    fn try_new_zeroed_slice_in(
        len: usize,
        allocator: A,
    ) -> Result<Box<[MaybeUninit<T>], A>, AllocError> {
        Box::try_new_zeroed_slice_in(len, allocator)
    }
    #[inline]
    fn try_from_fn_in<E, F>(len: usize, allocator: A, f: F) -> Result<Self, E>
    where
        E: From<AllocError>,
        F: FnMut(usize) -> Result<T, E>,
    {
        Box::try_from_fn_in(len, allocator, f)
    }
    #[inline]
    fn try_clone_from_slice_in(src: &[T], allocator: A) -> Result<Self, AllocError>
    where
        T: Clone,
    {
        Box::try_clone_from_slice_in(src, allocator)
    }
    #[inline]
    fn try_new_zeroed_init_slice_in(len: usize, allocator: A) -> Result<Self, AllocError>
    where
        T: FromZeros,
    {
        Box::try_new_zeroed_init_slice_in(len, allocator)
    }
    #[inline]
    fn try_new_default_slice_in(len: usize, allocator: A) -> Result<Self, AllocError>
    where
        T: Default,
    {
        Box::try_new_default_slice_in(len, allocator)
    }
    #[inline]
    fn try_pin_init_slice_in<I, F>(
        len: usize,
        init: F,
        allocator: A,
    ) -> Result<Pin<Self>, AllocError>
    where
        A: PinSafeAllocator,
        F: FnMut() -> I,
        I: PinInit<T, Infallible>,
    {
        Box::try_pin_init_slice_in(len, init, allocator)
    }
}

impl<T, A: Allocator> BoxUninitSliceExt for Box<[MaybeUninit<T>], A> {
    #[inline]
    fn try_grow(this: &mut Self, new_len: usize) -> Result<(), AllocError> {
        Box::try_grow(this, new_len)
    }
    #[inline]
    unsafe fn try_shrink(this: &mut Self, new_len: usize) -> Result<(), AllocError> {
        // SAFETY: The caller upholds the contract of `Box::try_shrink`, which this trait method
        // restates.
        unsafe { Box::try_shrink(this, new_len) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::alloc::Layout;

    #[test]
    fn test_box_default_slice() {
        let b = Box::<[u32]>::default();
        assert_eq!(b.len(), 0);
    }

    #[test]
    fn test_box_empty_slice() {
        let b = Box::<[u32]>::empty_slice();
        assert_eq!(b.len(), 0);
        assert!(Box::as_ptr(&b) as *mut u8 == NonNull::<u32>::dangling().as_ptr() as *mut u8);
    }

    #[test]
    fn test_box_try_new() {
        let b = Box::<u32>::try_new(42).unwrap();
        assert_eq!(*b, 42);
    }

    #[test]
    fn test_box() {
        let b = Box::<[u32]>::try_new_uninit_slice(10).unwrap();
        assert_eq!(b.len(), 10);
    }

    #[test]
    fn test_box_deref() {
        let mut b = Box::<[u32]>::try_new_uninit_slice(1).unwrap();
        b[0].write(0);
        // SAFETY: The sole element is initialized, and consuming `b` transfers its unique ownership.
        let mut b = unsafe { b.assume_init() };
        assert_eq!(b[0], 0);
        b[0] = 42;
        assert_eq!(b[0], 42);
    }

    #[test]
    fn test_box_as_ptr() {
        let b = Box::<[u32]>::try_new_uninit_slice(10).unwrap();
        let ptr = Box::as_ptr(&b);
        assert!(!ptr.is_null());
    }

    #[test]
    fn test_box_from_raw() {
        let mut b = Box::<[u32]>::try_new_uninit_slice(10).unwrap();
        b.fill(MaybeUninit::new(0));
        let raw_ptr = Box::into_raw(b);
        let fat_ptr = raw_ptr as *mut [u32];

        // SAFETY: Every element is initialized. `MaybeUninit<u32>` has the size and alignment of
        // `u32`, and the cast preserves the slice length. `into_raw` consumed the sole owning box
        // without freeing its DefaultAllocator allocation; no references remain, and this is its
        // only reconstruction.
        let b2: Box<[u32]> = unsafe { Box::from_raw(fat_ptr) };
        assert_eq!(b2.len(), 10);
        assert_eq!(*b2, [0; 10]);
        // b2 will free the memory on drop.
    }

    struct DropObserver<'a> {
        dropped: &'a core::cell::Cell<bool>,
    }

    impl<'a> Drop for DropObserver<'a> {
        fn drop(&mut self) {
            self.dropped.set(true);
        }
    }

    #[test]
    fn test_box_drops_content() {
        use core::cell::Cell;
        let dropped = Cell::new(false);
        {
            let observer = DropObserver { dropped: &dropped };
            let _b: Box<DropObserver<'_>> = Box::try_new(observer).unwrap();
            assert_eq!(dropped.get(), false);
        } // b drops here
        assert_eq!(dropped.get(), true);
    }

    #[test]
    fn test_box_try_new_default_slice() {
        let b = Box::<[u32]>::try_new_default_slice(5).unwrap();
        assert_eq!(*b, [0; 5]);

        #[derive(Debug, PartialEq, Eq)]
        struct MyInt(i32);
        impl Default for MyInt {
            fn default() -> Self {
                Self(42)
            }
        }
        let b = Box::<[MyInt]>::try_new_default_slice(3).unwrap();
        assert_eq!(*b, [MyInt(42), MyInt(42), MyInt(42)]);

        // An empty slice and a slice of ZSTs never touch the allocator.
        let empty = Box::<[u32], AlwaysFailingAllocator>::try_new_default_slice_in(
            0,
            AlwaysFailingAllocator,
        )
        .unwrap();
        assert!(empty.is_empty());
        let zsts = Box::<[()], AlwaysFailingAllocator>::try_new_default_slice_in(
            4,
            AlwaysFailingAllocator,
        )
        .unwrap();
        assert_eq!(zsts.len(), 4);
    }

    #[test]
    fn test_box_try_new_default_slice_drop() {
        static DROPS: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
        #[derive(Default)]
        struct Counted(u8);
        impl Drop for Counted {
            fn drop(&mut self) {
                DROPS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            }
        }

        DROPS.store(0, core::sync::atomic::Ordering::Relaxed);
        let alloc = TrackingAllocator::new();
        {
            let b = Box::<[Counted], TrackingAllocator>::try_new_default_slice_in(3, alloc.clone())
                .unwrap();
            assert!(b.iter().all(|c| c.0 == 0));
            assert_eq!(b.len(), 3);
            assert_eq!(alloc.allocated.borrow().len(), 1);
            assert_eq!(DROPS.load(core::sync::atomic::Ordering::Relaxed), 0);
        }
        assert_eq!(DROPS.load(core::sync::atomic::Ordering::Relaxed), 3);
        assert!(alloc.allocated.borrow().is_empty());
    }

    #[test]
    fn test_box_try_new_default_slice_failing() {
        let b = Box::<[u32], AlwaysFailingAllocator>::try_new_default_slice_in(
            5,
            AlwaysFailingAllocator,
        );
        assert!(b.is_err());
    }

    #[test]
    fn test_box_try_pin_init_slice() {
        let dropped = core::cell::Cell::new(false);
        let mut init_count = 0;
        {
            let b = Box::<[PinnedTest<'_>]>::try_pin_init_slice(3, || {
                init_count += 1;
                PinnedTest::new(&dropped)
            })
            .unwrap();
            assert_eq!(b.len(), 3);
            assert!(b.iter().all(|e| core::ptr::eq(e.self_ptr, e)));
            let b = core::convert::identity(b);
            assert!(b.iter().all(|e| core::ptr::eq(e.self_ptr, e)));
            assert!(!dropped.get());
        }
        assert_eq!(init_count, 3);
        assert!(dropped.get());

        let empty = Box::<[u32], AlwaysFailingAllocator>::try_pin_init_slice_in(
            0,
            || -> u32 { panic!("initializer must not run for an empty slice") },
            AlwaysFailingAllocator,
        )
        .unwrap();
        assert!(empty.is_empty());
        let zsts = Box::<[()], AlwaysFailingAllocator>::try_pin_init_slice_in(
            4,
            || (),
            AlwaysFailingAllocator,
        )
        .unwrap();
        assert_eq!(zsts.len(), 4);
    }

    #[test]
    fn test_box_try_pin_init_slice_failing() {
        let b = Box::<[u32], AlwaysFailingAllocator>::try_pin_init_slice_in(
            5,
            || -> u32 { panic!("initializer must not run on allocation failure") },
            AlwaysFailingAllocator,
        );
        assert!(b.is_err());
    }

    #[test]
    fn test_box_try_pin_init_slice_drop() {
        let drop_log = core::cell::RefCell::new(alloc::vec::Vec::new());
        let alloc = TrackingAllocator::new();
        {
            let mut next = 0;
            let b = Box::<[OrderedDrop<'_>], TrackingAllocator>::try_pin_init_slice_in(
                3,
                || {
                    next += 1;
                    OrderedDrop { index: next, log: &drop_log }
                },
                alloc.clone(),
            )
            .unwrap();
            assert_eq!(b.iter().map(|e| e.index).sum::<usize>(), 1 + 2 + 3);
            assert_eq!(alloc.allocated.borrow().len(), 1);
            assert!(drop_log.borrow().is_empty());
        }
        assert_eq!(*drop_log.borrow(), [1, 2, 3]);
        assert!(alloc.allocated.borrow().is_empty());
    }

    #[cfg(panic = "unwind")]
    #[test]
    #[should_panic(expected = "init panic at 3")]
    fn test_box_try_pin_init_slice_unwind_cleanup() {
        let drop_log = core::cell::RefCell::new(alloc::vec::Vec::new());
        let alloc = TrackingAllocator::new();
        let _verify = DropGuard::new((), |()| {
            assert_eq!(*drop_log.borrow(), [0, 1, 2]);
            assert!(alloc.allocated.borrow().is_empty());
        });
        let mut next = 0;
        let _ = Box::<[OrderedDrop<'_>], TrackingAllocator>::try_pin_init_slice_in(
            5,
            || {
                if next == 3 {
                    panic!("init panic at 3");
                }
                next += 1;
                OrderedDrop { index: next - 1, log: &drop_log }
            },
            alloc.clone(),
        );
    }

    #[test]
    fn test_box_into_pin() {
        let mut b = Box::<[u32]>::try_new_default_slice(2).unwrap();
        b[0] = 1;
        b[1] = 2;
        let elements: *const [u32] = &*b;

        let mut pinned = Box::into_pin(b);
        assert!(core::ptr::eq(&*pinned, elements));
        assert_eq!(*pinned, [1, 2]);

        // `Unpin` elements may still be mutated through the pin.
        pinned.as_mut().get_mut()[0] = 3;
        assert_eq!(*pinned, [3, 2]);
    }

    #[test]
    #[should_panic]
    fn test_box_slice_out_of_bounds() {
        let b = Box::<[u32]>::try_new_uninit_slice(5).unwrap();
        let _ = b[5]; // Should panic
    }

    #[derive(Clone, Default)]
    struct AlwaysFailingAllocator;

    // SAFETY: Every allocation and reallocation method unconditionally returns `Err(AllocError)`
    // (and zero-sized `deallocate` is a no-op), so no allocated block ever exists to deallocate,
    // reallocate, clone, or share across threads.
    unsafe impl Allocator for AlwaysFailingAllocator {
        fn allocate(&self, _layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
            Err(AllocError)
        }

        unsafe fn deallocate(&self, _ptr: NonNull<u8>, layout: Layout) {
            if layout.size() == 0 {
                return;
            }
            panic!("Deallocate called on AlwaysFailingAllocator");
        }

        unsafe fn grow(
            &self,
            _ptr: NonNull<u8>,
            _old_layout: Layout,
            _new_layout: Layout,
        ) -> Result<NonNull<[u8]>, AllocError> {
            Err(AllocError)
        }

        unsafe fn shrink(
            &self,
            _ptr: NonNull<u8>,
            _old_layout: Layout,
            _new_layout: Layout,
        ) -> Result<NonNull<[u8]>, AllocError> {
            Err(AllocError)
        }

        fn allocate_zeroed(&self, _layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
            Err(AllocError)
        }
    }

    // SAFETY: `AlwaysFailingAllocator` never yields an allocation.
    unsafe impl PinSafeAllocator for AlwaysFailingAllocator {}

    #[test]
    fn test_box_try_new_failing() {
        let b =
            Box::<u32, AlwaysFailingAllocator>::try_new_in(42, AlwaysFailingAllocator::default());
        assert!(b.is_err());
    }

    #[test]
    fn test_box_try_new_slice_failing() {
        let b = Box::<[u32], AlwaysFailingAllocator>::try_new_uninit_slice_in(
            10,
            AlwaysFailingAllocator::default(),
        );
        assert!(b.is_err());
    }

    #[test]
    fn test_box_try_new_zeroed() {
        let b = Box::<u32>::try_new_zeroed().unwrap();
        let b = unsafe { b.assume_init() };
        assert_eq!(*b, 0);
    }

    #[test]
    fn test_box_try_new_zeroed_init_slice() {
        let b = Box::<[u32]>::try_new_zeroed_init_slice(3).unwrap();
        assert_eq!(*b, [0, 0, 0]);
    }

    #[test]
    fn test_box_try_grow() {
        let mut b = Box::<[u32]>::try_new_uninit_slice(2).unwrap();
        b[0].write(10);
        b[1].write(20);

        Box::try_grow(&mut b, 5).unwrap();
        assert_eq!(b.len(), 5);
        assert_eq!(unsafe { b[0].assume_init() }, 10);
        assert_eq!(unsafe { b[1].assume_init() }, 20);
    }

    #[test]
    fn test_box_try_shrink() {
        let mut b = Box::<[u32]>::try_new_uninit_slice(5).unwrap();
        b[0].write(10);
        b[1].write(20);

        unsafe {
            Box::try_shrink(&mut b, 2).unwrap();
        }
        assert_eq!(b.len(), 2);
        assert_eq!(unsafe { b[0].assume_init() }, 10);
        assert_eq!(unsafe { b[1].assume_init() }, 20);
    }

    #[test]
    fn test_box_from_non_null() {
        use core::alloc::Layout;
        let layout = Layout::new::<u32>();
        let ptr = DefaultAllocator::default().allocate(layout).unwrap();
        let casted = ptr.cast::<u32>();
        unsafe {
            casted.as_ptr().write(42);
        }
        let b: Box<u32, DefaultAllocator> = unsafe { Box::from_non_null(casted) };
        assert_eq!(*b, 42);
    }

    #[test]
    fn test_box_into_raw() {
        let b = Box::try_new(42u32).unwrap();
        let ptr = Box::into_raw(b);
        assert_eq!(unsafe { *ptr }, 42);
        unsafe {
            *ptr = 100;
        }
        assert_eq!(unsafe { *ptr }, 100);

        // Reconstruct the box to avoid leaking memory in tests.
        let b = unsafe { Box::from_raw(ptr) };
        assert_eq!(*b, 100);
    }

    #[test]
    fn test_box_into_raw_with_allocator() {
        let b = Box::try_new(42u32).unwrap();
        let (ptr, allocator) = Box::into_raw_with_allocator(b);
        assert_eq!(unsafe { *ptr }, 42);

        // Reconstruct the box to avoid leaking memory in tests.
        let b = unsafe { Box::from_raw_in(ptr, allocator) };
        assert_eq!(*b, 42);
    }

    #[test]
    fn test_box_assume_init_range() {
        let mut b = Box::<[u32]>::try_new_uninit_slice(5).unwrap();
        unsafe {
            b[1].as_mut_ptr().write(10);
            b[2].as_mut_ptr().write(20);
        }

        let slice = unsafe { b[1..3].assume_init_ref() };
        assert_eq!(slice, [10, 20]);

        let slice_mut = unsafe { b[1..3].assume_init_mut() };
        slice_mut[0] = 30;
        assert_eq!(unsafe { b[1].assume_init() }, 30);
    }

    #[derive(Clone)]
    struct TrackingAllocator {
        allocated: alloc::sync::Arc<core::cell::RefCell<alloc::collections::BTreeSet<usize>>>,
    }

    impl TrackingAllocator {
        fn new() -> Self {
            Self {
                allocated: alloc::sync::Arc::new(core::cell::RefCell::new(
                    alloc::collections::BTreeSet::new(),
                )),
            }
        }
    }

    // SAFETY: `TrackingAllocator` delegates all allocation, reallocation, and deallocation to
    // `DefaultAllocator` (recording only non-zero live block addresses after `Ok` returns and
    // treating zero-sized `deallocate` as a no-op), clones share the same `Arc<RefCell<...>>`
    // tracking set, and `RefCell` makes `TrackingAllocator: !Send + !Sync`, discharging the
    // `Send`/`Sync` clauses vacuously.
    unsafe impl Allocator for TrackingAllocator {
        fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
            let ptr = DefaultAllocator::default().allocate(layout)?;
            if layout.size() > 0 {
                let addr = ptr.cast::<u8>().addr().get();
                assert!(
                    self.allocated.borrow_mut().insert(addr),
                    "duplicate live allocation address: {addr:#x}"
                );
            }
            Ok(ptr)
        }

        fn allocate_zeroed(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
            let ptr = DefaultAllocator::default().allocate_zeroed(layout)?;
            if layout.size() > 0 {
                let addr = ptr.cast::<u8>().addr().get();
                assert!(
                    self.allocated.borrow_mut().insert(addr),
                    "duplicate live allocation address: {addr:#x}"
                );
            }
            Ok(ptr)
        }

        unsafe fn deallocate(&self, ptr: NonNull<u8>, layout: Layout) {
            if layout.size() == 0 {
                return;
            }
            let addr = ptr.addr().get();
            if !self.allocated.borrow_mut().remove(&addr) {
                panic!("Deallocate called on address not produced by allocator: {:p}", ptr);
            }
            // SAFETY: By `Allocator::deallocate`'s `# Safety` contract, `ptr` is currently
            // allocated via `DefaultAllocator` with `layout`.
            unsafe {
                DefaultAllocator::default().deallocate(ptr, layout);
            }
        }

        unsafe fn grow(
            &self,
            ptr: NonNull<u8>,
            old_layout: Layout,
            new_layout: Layout,
        ) -> Result<NonNull<[u8]>, AllocError> {
            let addr = ptr.addr().get();
            if old_layout.size() > 0 && !self.allocated.borrow().contains(&addr) {
                panic!("Grow called on address not produced by allocator: {:p}", ptr);
            }
            // SAFETY: By `Allocator::grow`'s `# Safety` contract, `ptr`, `old_layout`, and
            // `new_layout` satisfy `DefaultAllocator::grow`.
            let new_ptr = unsafe { DefaultAllocator::default().grow(ptr, old_layout, new_layout)? };
            let mut allocated = self.allocated.borrow_mut();
            if old_layout.size() > 0 {
                let removed = allocated.remove(&addr);
                debug_assert!(removed);
            }
            if new_layout.size() > 0 {
                allocated.insert(new_ptr.cast::<u8>().addr().get());
            }
            Ok(new_ptr)
        }

        unsafe fn shrink(
            &self,
            ptr: NonNull<u8>,
            old_layout: Layout,
            new_layout: Layout,
        ) -> Result<NonNull<[u8]>, AllocError> {
            let addr = ptr.addr().get();
            if old_layout.size() > 0 && !self.allocated.borrow().contains(&addr) {
                panic!("Shrink called on address not produced by allocator: {:p}", ptr);
            }
            // SAFETY: By `Allocator::shrink`'s `# Safety` contract, `ptr`, `old_layout`, and
            // `new_layout` satisfy `DefaultAllocator::shrink`.
            let new_ptr =
                unsafe { DefaultAllocator::default().shrink(ptr, old_layout, new_layout)? };
            let mut allocated = self.allocated.borrow_mut();
            if old_layout.size() > 0 {
                let removed = allocated.remove(&addr);
                debug_assert!(removed);
            }
            if new_layout.size() > 0 {
                allocated.insert(new_ptr.cast::<u8>().addr().get());
            }
            Ok(new_ptr)
        }
    }

    // SAFETY: `TrackingAllocator` allocates from `DefaultAllocator` and frees only in `deallocate`.
    unsafe impl PinSafeAllocator for TrackingAllocator {}

    #[test]
    fn test_empty_slice_and_zst_allocator_interactions() {
        let alloc = TrackingAllocator::new();

        // Direct zero-sized allocations/deallocations and zero-sized shrink must be untracked
        // no-ops even when multiple dangling pointers share the same alignment.
        {
            let zst_layout = Layout::from_size_align(0, 16).unwrap();
            let p1 = alloc.allocate(zst_layout).unwrap();
            let p2 = alloc.allocate_zeroed(zst_layout).unwrap();
            assert!(alloc.allocated.borrow().is_empty());
            unsafe {
                alloc.deallocate(p1.cast::<u8>(), zst_layout);
                alloc.deallocate(p2.cast::<u8>(), zst_layout);
            }
            let live_layout = Layout::from_size_align(16, 16).unwrap();
            let live = alloc.allocate(live_layout).unwrap();
            assert_eq!(alloc.allocated.borrow().len(), 1);
            let shrunk =
                unsafe { alloc.shrink(live.cast::<u8>(), live_layout, zst_layout).unwrap() };
            assert!(alloc.allocated.borrow().is_empty());
            unsafe {
                alloc.deallocate(shrunk.cast::<u8>(), zst_layout);
            }
        }

        // Test empty slice
        {
            let b = Box::<[u32], TrackingAllocator>::empty_slice_in(alloc.clone());
            assert_eq!(b.len(), 0);
            // Drop should NOT call deallocate because length is 0.
        }

        // Test ZST
        struct Zst;
        {
            let _b = Box::<Zst, TrackingAllocator>::try_new_in(Zst, alloc.clone()).unwrap();
            // Drop should NOT call deallocate because size is 0.
        }

        // Test growing an empty slice
        {
            let mut b = Box::<[core::mem::MaybeUninit<u32>], TrackingAllocator>::empty_slice_in(
                alloc.clone(),
            );
            Box::try_grow(&mut b, 5).unwrap();
            // Now it should be in the tracking allocator.
            let addr = Box::as_ptr(&b).cast::<u8>().addr();
            assert!(alloc.allocated.borrow().contains(&addr));
        } // Drops here, should call deallocate and succeed.

        // Test shrinking to empty
        {
            let mut b =
                Box::<[u32], TrackingAllocator>::try_new_uninit_slice_in(5, alloc.clone()).unwrap();
            let addr = Box::as_ptr(&b).cast::<u8>().addr();
            assert!(alloc.allocated.borrow().contains(&addr));

            unsafe {
                Box::try_shrink(&mut b, 0).unwrap();
            }
            assert_eq!(b.len(), 0);
            // The old memory should have been deallocated by try_shrink calling deallocate_slice.
            assert!(!alloc.allocated.borrow().contains(&addr));
        }
    }

    #[test]
    fn test_try_new_zeroed_slice() {
        // Zeroed slice of u32 (which implements FromZeros)
        let b = Box::<[u32]>::try_new_zeroed_slice(4).unwrap();
        assert_eq!(b.len(), 4);
        for x in b.as_ref() {
            assert_eq!(unsafe { x.assume_init() }, 0);
        }

        // Zeroed slice of a struct that does not implement FromZeros
        struct NotZeroable {
            _a: u32,
            _b: u32,
        }
        let b = Box::<[NotZeroable]>::try_new_zeroed_slice(4).unwrap();
        assert_eq!(b.len(), 4);
    }

    #[pin_init::pin_data(PinnedDrop)]
    struct PinnedTest<'a> {
        self_ptr: *const PinnedTest<'a>,
        dropped: &'a core::cell::Cell<bool>,
        #[pin]
        _pin: core::marker::PhantomPinned,
    }

    #[pin_init::pinned_drop]
    impl PinnedDrop for PinnedTest<'_> {
        fn drop(self: Pin<&mut Self>) {
            assert!(core::ptr::eq(self.self_ptr, &*self));
            self.dropped.set(true);
        }
    }

    impl<'a> PinnedTest<'a> {
        fn new(dropped: &'a core::cell::Cell<bool>) -> impl PinInit<Self> {
            pin_init::pin_init!(&this in Self {
                self_ptr: this.as_ptr(),
                dropped,
                _pin: core::marker::PhantomPinned,
            })
        }

        fn new_fallible(
            dropped: &'a core::cell::Cell<bool>,
            status: Result<(), zx_status::Status>,
        ) -> impl PinInit<Self, zx_status::Status> {
            pin_init::pin_init!(&this in Self {
                self_ptr: {
                    status?;
                    this.as_ptr()
                },
                dropped,
                _pin: core::marker::PhantomPinned,
            } ? zx_status::Status)
        }
    }

    #[test]
    fn test_box_try_pin_init() {
        let dropped = core::cell::Cell::new(false);
        {
            let b = Box::try_pin_init(PinnedTest::new(&dropped)).unwrap();
            assert!(core::ptr::eq(b.self_ptr, &*b));
            assert!(!dropped.get());
        }
        assert!(dropped.get());
    }

    #[test]
    fn test_box_try_pin_init_failing() {
        let dropped = core::cell::Cell::new(false);
        let b = Box::<PinnedTest<'_>, AlwaysFailingAllocator>::try_pin_init_in(
            PinnedTest::new(&dropped),
            AlwaysFailingAllocator,
        );
        assert!(b.is_err());
        assert!(!dropped.get());

        let alloc = TrackingAllocator::new();
        let b_init_err = Box::<PinnedTest<'_>, TrackingAllocator>::try_pin_init_in(
            PinnedTest::new_fallible(&dropped, Err(zx_status::Status::INVALID_ARGS)),
            alloc.clone(),
        );
        assert_eq!(b_init_err.err(), Some(zx_status::Status::INVALID_ARGS));
        assert!(!dropped.get());
        assert!(alloc.allocated.borrow().is_empty());

        let b_alloc_err = Box::<PinnedTest<'_>, AlwaysFailingAllocator>::try_pin_init_in(
            PinnedTest::new_fallible(&dropped, Ok(())),
            AlwaysFailingAllocator,
        );
        assert_eq!(b_alloc_err.err(), Some(zx_status::Status::NO_MEMORY));
        assert!(!dropped.get());
    }

    #[test]
    fn test_box_try_from_slice() {
        let b = Box::<[u32]>::try_from([10, 20, 30].as_slice()).unwrap();
        assert_eq!(*b, [10, 20, 30]);

        let empty = Box::<[u32]>::try_from([].as_slice()).unwrap();
        assert_eq!(empty.len(), 0);

        let clone_count = core::cell::Cell::new(0usize);
        let drop_count = core::cell::Cell::new(0usize);
        struct Counted<'a> {
            clones: &'a core::cell::Cell<usize>,
            drops: &'a core::cell::Cell<usize>,
        }
        impl Clone for Counted<'_> {
            fn clone(&self) -> Self {
                self.clones.set(self.clones.get() + 1);
                Self { clones: self.clones, drops: self.drops }
            }
        }
        impl Drop for Counted<'_> {
            fn drop(&mut self) {
                self.drops.set(self.drops.get() + 1);
            }
        }
        {
            let src = [
                Counted { clones: &clone_count, drops: &drop_count },
                Counted { clones: &clone_count, drops: &drop_count },
                Counted { clones: &clone_count, drops: &drop_count },
            ];
            let alloc = TrackingAllocator::new();
            let b = Box::try_clone_from_slice_in(src.as_slice(), alloc.clone()).unwrap();
            assert_eq!(b.len(), 3);
            assert_eq!(clone_count.get(), 3);
            assert_eq!(drop_count.get(), 0);
            drop(b);
            assert_eq!(drop_count.get(), 3);
            assert!(alloc.allocated.borrow().is_empty());
        }
        assert_eq!(drop_count.get(), 6);

        struct PanicOnClone(#[allow(dead_code)] u8);
        impl Clone for PanicOnClone {
            fn clone(&self) -> Self {
                panic!("clone must not run on allocation failure");
            }
        }
        let failing = Box::try_clone_from_slice_in(&[PanicOnClone(0)], AlwaysFailingAllocator);
        assert!(failing.is_err());
    }

    #[test]
    fn test_box_as_mut_ptr_writes() {
        let mut b = Box::try_new(1u32).unwrap();
        // SAFETY: `b` is a live, unique box of one `u32`.
        unsafe { Box::as_mut_ptr(&mut b).write(7) };
        assert_eq!(*b, 7);

        let mut s = Box::<[u32]>::try_new_default_slice(4).unwrap();
        let p = Box::as_mut_ptr(&mut s).cast::<u32>();
        for i in 0..4 {
            // SAFETY: `p` points to four initialized `u32`s owned by `s`.
            unsafe { p.add(i).write(i as u32 + 10) };
        }
        assert_eq!(&*s, &[10, 11, 12, 13]);
    }

    #[test]
    fn test_box_send_sync() {
        fn assert_send<T: Send>() {}
        fn assert_sync<T: Sync>() {}

        #[derive(Clone, Default)]
        struct SendOnlyAllocator(core::marker::PhantomData<core::cell::Cell<()>>);

        // SAFETY: Delegates all operations to `DefaultAllocator`, which is thread-safe; `Cell<()>`
        // automatically makes `SendOnlyAllocator: Send + !Sync`.
        unsafe impl Allocator for SendOnlyAllocator {
            fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
                DefaultAllocator.allocate(layout)
            }

            unsafe fn deallocate(&self, ptr: NonNull<u8>, layout: Layout) {
                // SAFETY: By `Allocator::deallocate`'s `# Safety` contract, `ptr` and `layout`
                // satisfy `DefaultAllocator::deallocate`.
                unsafe { DefaultAllocator.deallocate(ptr, layout) }
            }

            unsafe fn grow(
                &self,
                ptr: NonNull<u8>,
                old_layout: Layout,
                new_layout: Layout,
            ) -> Result<NonNull<[u8]>, AllocError> {
                // SAFETY: By `Allocator::grow`'s `# Safety` contract, `ptr`, `old_layout`, and
                // `new_layout` satisfy `DefaultAllocator::grow`.
                unsafe { DefaultAllocator.grow(ptr, old_layout, new_layout) }
            }

            unsafe fn shrink(
                &self,
                ptr: NonNull<u8>,
                old_layout: Layout,
                new_layout: Layout,
            ) -> Result<NonNull<[u8]>, AllocError> {
                // SAFETY: By `Allocator::shrink`'s `# Safety` contract, `ptr`, `old_layout`, and
                // `new_layout` satisfy `DefaultAllocator::shrink`.
                unsafe { DefaultAllocator.shrink(ptr, old_layout, new_layout) }
            }

            fn allocate_zeroed(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
                DefaultAllocator.allocate_zeroed(layout)
            }
        }

        assert_send::<Box<u32>>();
        assert_sync::<Box<u32>>();
        assert_send::<Box<[u8]>>();
        assert_sync::<Box<[u8]>>();
        assert_send::<Box<core::cell::Cell<u32>>>();
        assert_sync::<Box<core::sync::atomic::AtomicUsize>>();
        assert_send::<Box<u32, SendOnlyAllocator>>();
    }

    struct OrderedDrop<'a> {
        index: usize,
        log: &'a core::cell::RefCell<alloc::vec::Vec<usize>>,
    }

    impl Drop for OrderedDrop<'_> {
        fn drop(&mut self) {
            self.log.borrow_mut().push(self.index);
        }
    }

    #[test]
    fn test_box_try_from_fn() {
        let empty = Box::<[u32]>::try_from_fn::<zx_status::Status, _>(0, |_| {
            panic!("closure must not run for empty slice");
        })
        .unwrap();
        assert_eq!(empty.len(), 0);

        let full = Box::<[usize]>::try_from_fn::<AllocError, _>(4, |i| Ok(i * 10)).unwrap();
        assert_eq!(*full, [0, 10, 20, 30]);

        // Verify partial-initialization drops elements `0..fail_idx` in ascending index order and
        // deallocates the backing storage.
        let drop_log = core::cell::RefCell::new(alloc::vec::Vec::new());
        let alloc = TrackingAllocator::new();
        let fail_idx = 3usize;
        let err_res =
            Box::<[OrderedDrop<'_>], TrackingAllocator>::try_from_fn_in(5, alloc.clone(), |i| {
                if i < fail_idx {
                    Ok(OrderedDrop { index: i, log: &drop_log })
                } else if i == fail_idx {
                    assert!(drop_log.borrow().is_empty());
                    Err(zx_status::Status::INTERNAL)
                } else {
                    panic!("closure must not run after error");
                }
            });
        assert_eq!(err_res.err(), Some(zx_status::Status::INTERNAL));
        assert_eq!(*drop_log.borrow(), [0, 1, 2]);
        assert!(alloc.allocated.borrow().is_empty());

        // Verify non-empty ZST slices (`layout.size() == 0` dangling-slice path) run `f` `len`
        // times, drop initialized ZSTs on error/drop, and never touch the allocator.
        static ZST_DROPS: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
        struct ZstElem;
        impl Drop for ZstElem {
            fn drop(&mut self) {
                ZST_DROPS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            }
        }
        assert_eq!(core::mem::size_of::<ZstElem>(), 0);
        ZST_DROPS.store(0, core::sync::atomic::Ordering::Relaxed);
        {
            let zst_ok = Box::<[ZstElem], AlwaysFailingAllocator>::try_from_fn_in(
                4,
                AlwaysFailingAllocator,
                |_| Ok::<ZstElem, AllocError>(ZstElem),
            )
            .unwrap();
            assert_eq!(zst_ok.len(), 4);
            assert_eq!(ZST_DROPS.load(core::sync::atomic::Ordering::Relaxed), 0);
        }
        assert_eq!(ZST_DROPS.load(core::sync::atomic::Ordering::Relaxed), 4);

        ZST_DROPS.store(0, core::sync::atomic::Ordering::Relaxed);
        let zst_err = Box::<[ZstElem], AlwaysFailingAllocator>::try_from_fn_in(
            5,
            AlwaysFailingAllocator,
            |i| {
                if i < fail_idx {
                    Ok(ZstElem)
                } else if i == fail_idx {
                    Err(zx_status::Status::INTERNAL)
                } else {
                    panic!("closure must not run after error");
                }
            },
        );
        assert_eq!(zst_err.err(), Some(zx_status::Status::INTERNAL));
        assert_eq!(ZST_DROPS.load(core::sync::atomic::Ordering::Relaxed), fail_idx);

        let alloc_fail = Box::<[u32], AlwaysFailingAllocator>::try_from_fn_in(
            4,
            AlwaysFailingAllocator,
            |_| -> Result<u32, zx_status::Status> {
                panic!("closure must not run on allocation failure");
            },
        );
        assert_eq!(alloc_fail.err(), Some(zx_status::Status::NO_MEMORY));
    }

    #[cfg(panic = "unwind")]
    #[test]
    #[should_panic(expected = "init panic at 3")]
    fn test_box_try_from_fn_unwind_cleanup() {
        let drop_log = core::cell::RefCell::new(alloc::vec::Vec::new());
        let alloc = TrackingAllocator::new();
        let _verify = DropGuard::new((), |()| {
            assert_eq!(*drop_log.borrow(), [0, 1, 2]);
            assert!(alloc.allocated.borrow().is_empty());
        });
        let _ = Box::<[OrderedDrop<'_>], TrackingAllocator>::try_from_fn_in(
            5,
            alloc.clone(),
            |i| -> Result<OrderedDrop<'_>, AllocError> {
                if i == 3 {
                    panic!("init panic at 3");
                }
                Ok(OrderedDrop { index: i, log: &drop_log })
            },
        );
    }

    #[cfg(panic = "unwind")]
    #[test]
    #[should_panic(expected = "drop panic at 0")]
    fn test_box_try_from_fn_drop_panic_drops_remaining_and_frees() {
        struct PanicFirstDrop<'a> {
            index: usize,
            log: &'a core::cell::RefCell<alloc::vec::Vec<usize>>,
        }
        impl Drop for PanicFirstDrop<'_> {
            fn drop(&mut self) {
                self.log.borrow_mut().push(self.index);
                if self.index == 0 {
                    panic!("drop panic at 0");
                }
            }
        }

        let drop_log = core::cell::RefCell::new(alloc::vec::Vec::new());
        let alloc = TrackingAllocator::new();
        let _verify = DropGuard::new((), |()| {
            assert_eq!(*drop_log.borrow(), [0, 1, 2]);
            assert!(alloc.allocated.borrow().is_empty());
        });
        let _ =
            Box::<[PanicFirstDrop<'_>], TrackingAllocator>::try_from_fn_in(5, alloc.clone(), |i| {
                if i == 3 {
                    Err(zx_status::Status::INTERNAL)
                } else {
                    Ok(PanicFirstDrop { index: i, log: &drop_log })
                }
            });
    }
}
