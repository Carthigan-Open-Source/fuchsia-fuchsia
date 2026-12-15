// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Stack-inline trait object storage without heap allocation.
//!
//! [`DynLike`] stores any value implementing [`Unsize<Trait>`] inline inside a fixed-size storage
//! slot and exposes it through [`Deref<Target = Trait>`](Deref) and [`DerefMut`]. It relies on the
//! compiler's own trait-object vtable for method dispatch and [`Drop`], rather than maintaining a
//! manual vtable.

use core::cell::UnsafeCell;
use core::marker::PhantomData;
use core::mem::MaybeUninit;
use core::ops::{Deref, DerefMut};
use core::ptr;

// TODO: Replace with `core::marker::Unsize` once it is stabilized.
/// Coerces a raw pointer to `Self` into a raw trait-object pointer `*mut Trait`.
///
/// This is a temporary replacement for the unstable `core::marker::Unsize` trait.
///
/// # Safety
///
/// Implementations must perform a valid unsizing coercion of `ptr` to `*mut Trait` (typically
/// `ptr as *mut Trait`) without dereferencing `ptr` or changing its data address or provenance.
/// `Self` must satisfy all trait, auto-trait, and lifetime bounds carried by `Trait`.
pub unsafe trait Unsize<Trait: ?Sized> {
    /// Converts a raw pointer to `Self` into a raw pointer to `Trait`.
    fn unsize_ptr(ptr: *mut Self) -> *mut Trait;
}

/// Fixed-size inline storage holding a type-erased value behind `Trait`.
///
/// `Store` sets the inline capacity and alignment (for example `[usize; 2]`), and `Trait` is the
/// unsized trait object type (for example `dyn core::fmt::Display + 'a`). Dropping `DynLike`
/// drops the stored value through `Trait`'s compiler-generated vtable.
///
/// # Examples
///
/// ```
/// use sapphire_buffer::type_erase::{DynLike, Unsize};
///
/// trait Counter {
///     fn get(&self) -> u32;
///     fn inc(&mut self);
/// }
///
/// struct Simple(u32);
/// impl Counter for Simple {
///     fn get(&self) -> u32 {
///         self.0
///     }
///     fn inc(&mut self) {
///         self.0 += 1;
///     }
/// }
///
/// // SAFETY: Standard unsizing coercion preserving pointer address and provenance.
/// unsafe impl Unsize<dyn Counter> for Simple {
///     fn unsize_ptr(ptr: *mut Self) -> *mut dyn Counter {
///         ptr as *mut dyn Counter
///     }
/// }
///
/// let mut counter: DynLike<[usize; 1], dyn Counter> = DynLike::new(Simple(10));
/// counter.inc();
/// assert_eq!(counter.get(), 11);
/// ```
pub struct DynLike<Store, Trait: ?Sized> {
    // Invariant: `store` always holds an initialized value of the concrete type for which
    // `cast` was created until `Drop::drop` runs. `UnsafeCell` makes `DynLike` `!Freeze` so
    // erased types with inline interior mutability such as `Cell` or atomics are sound under
    // shared `&self` derefs. Returning `*const Trait` keeps `DynLike` covariant in `Trait` while
    // preserving the raw pointer's mutable provenance for `DerefMut` and `Drop`.
    store: UnsafeCell<MaybeUninit<Store>>,
    cast: fn(*mut ()) -> *const Trait,
    _marker: PhantomData<Trait>,
}

// SAFETY: `DynLike` owns a value whose concrete type satisfied `Unsize<Trait>`, so `Trait: Send`
// guarantees the erased value is safe to move across threads. `Store` only provides raw byte
// storage and is never read as a `Store` value.
unsafe impl<Store, Trait: Send + ?Sized> Send for DynLike<Store, Trait> {}

// SAFETY: `DynLike` only exposes shared access to the erased value via `Deref<Target = Trait>`,
// so `Trait: Sync` guarantees shared references are safe across threads.
unsafe impl<Store, Trait: Sync + ?Sized> Sync for DynLike<Store, Trait> {}

impl<Store, Trait: ?Sized> DynLike<Store, Trait> {
    /// Stores `value` inline and erases its concrete type behind `Trait`.
    ///
    /// Fails to compile if `size_of::<T>() > size_of::<Store>()` or
    /// `align_of::<T>() > align_of::<Store>()`.
    ///
    /// # Examples
    ///
    /// ```
    /// use sapphire_buffer::type_erase::{DynLike, Unsize};
    /// # trait Value { fn get(&self) -> usize; }
    /// # struct Num(usize);
    /// # impl Value for Num { fn get(&self) -> usize { self.0 } }
    /// # // SAFETY: Standard unsizing coercion preserving pointer address and provenance.
    /// # unsafe impl Unsize<dyn Value> for Num {
    /// #     fn unsize_ptr(ptr: *mut Self) -> *mut dyn Value {
    /// #         ptr as *mut dyn Value
    /// #     }
    /// # }
    ///
    /// let erased: DynLike<[usize; 1], dyn Value> = DynLike::new(Num(42));
    /// assert_eq!(erased.get(), 42);
    /// ```
    pub fn new<T: Unsize<Trait>>(value: T) -> Self {
        const {
            assert!(
                size_of::<T>() <= size_of::<Store>() && align_of::<T>() <= align_of::<Store>(),
                "value exceeds DynLike inline storage size or alignment",
            );
        }

        let mut store = MaybeUninit::<Store>::uninit();
        // SAFETY: The compile-time assertion guarantees `store` has sufficient size and alignment
        // for `T`, and `store` is uniquely owned here.
        unsafe { ptr::write(store.as_mut_ptr().cast::<T>(), value) };

        Self {
            store: UnsafeCell::new(store),
            cast: |ptr| T::unsize_ptr(ptr.cast::<T>()).cast_const(),
            _marker: PhantomData,
        }
    }
}

impl<Store, Trait: ?Sized> Deref for DynLike<Store, Trait> {
    type Target = Trait;

    fn deref(&self) -> &Trait {
        let ptr = (self.cast)(self.store.get().cast::<()>());
        // SAFETY: By struct invariant, `self.store` holds an initialized value matching
        // `self.cast`. Projecting through `UnsafeCell::get` preserves provenance for inline
        // interior mutability, and the returned reference borrows from `&self`.
        unsafe { &*ptr }
    }
}

impl<Store, Trait: ?Sized> DerefMut for DynLike<Store, Trait> {
    fn deref_mut(&mut self) -> &mut Trait {
        let ptr = (self.cast)(self.store.get_mut().as_mut_ptr().cast::<()>()).cast_mut();
        // SAFETY: By struct invariant, `self.store` holds an initialized value matching
        // `self.cast`. The raw pointer was derived from `&mut self` and kept its mutable
        // provenance through the `*mut -> *const -> *mut` casts, and `&mut self` guarantees
        // exclusive access for the returned reference.
        unsafe { &mut *ptr }
    }
}

impl<Store, Trait: AsRef<U> + ?Sized, U: ?Sized> AsRef<U> for DynLike<Store, Trait> {
    fn as_ref(&self) -> &U {
        (**self).as_ref()
    }
}

impl<Store, Trait: AsMut<U> + ?Sized, U: ?Sized> AsMut<U> for DynLike<Store, Trait> {
    fn as_mut(&mut self) -> &mut U {
        (**self).as_mut()
    }
}

impl<Store, Trait: ?Sized> Drop for DynLike<Store, Trait> {
    fn drop(&mut self) {
        let ptr = (self.cast)(self.store.get_mut().as_mut_ptr().cast::<()>()).cast_mut();
        // SAFETY: By struct invariant, `self.store` holds an initialized value matching
        // `self.cast`. The raw pointer was derived from `&mut self` and kept its mutable
        // provenance through the `*mut -> *const -> *mut` casts, and `Drop::drop` runs once with
        // exclusive access.
        unsafe { ptr::drop_in_place(ptr) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::cell::Cell;
    use core::fmt::{self, Display, Write};

    /// Fixed-capacity stack writer for formatting `Display` output in `no_std` tests.
    struct StackBuf<const N: usize> {
        bytes: [u8; N],
        len: usize,
    }

    impl<const N: usize> StackBuf<N> {
        fn new() -> Self {
            Self { bytes: [0; N], len: 0 }
        }

        fn as_str(&self) -> &str {
            core::str::from_utf8(&self.bytes[..self.len]).unwrap()
        }
    }

    impl<const N: usize> Write for StackBuf<N> {
        fn write_str(&mut self, s: &str) -> fmt::Result {
            let src = s.as_bytes();
            let end = self.len + src.len();
            if end > N {
                return Err(fmt::Error);
            }
            self.bytes[self.len..end].copy_from_slice(src);
            self.len = end;
            Ok(())
        }
    }

    // SAFETY: Standard unsizing coercion preserving pointer address and provenance.
    unsafe impl<'a, T: Display + 'a> Unsize<dyn Display + 'a> for T {
        fn unsize_ptr(ptr: *mut Self) -> *mut (dyn Display + 'a) {
            ptr as *mut (dyn Display + 'a)
        }
    }

    trait Accumulator {
        fn total(&self) -> i32;
        fn add(&mut self, delta: i32);
    }

    // SAFETY: Standard unsizing coercion preserving pointer address and provenance.
    unsafe impl<'a, T: Accumulator + 'a> Unsize<dyn Accumulator + 'a> for T {
        fn unsize_ptr(ptr: *mut Self) -> *mut (dyn Accumulator + 'a) {
            ptr as *mut (dyn Accumulator + 'a)
        }
    }

    /// Verifies `DynLike` works with generic non-buffer traits including `dyn Display` and custom
    /// mutable traits.
    #[test]
    fn dyn_like_display_and_mutable_trait() {
        let erased_num: DynLike<[usize; 2], dyn Display> = DynLike::new(12345u32);
        let label = "sapphire";
        let erased_str: DynLike<[usize; 2], dyn Display + '_> = DynLike::new(label);

        let mut out = StackBuf::<32>::new();
        write!(&mut out, "{}:{}", &*erased_num, &*erased_str).unwrap();
        assert_eq!(out.as_str(), "12345:sapphire");

        struct Scaled {
            value: i32,
            scale: i32,
        }
        impl Accumulator for Scaled {
            fn total(&self) -> i32 {
                self.value
            }
            fn add(&mut self, delta: i32) {
                self.value += delta * self.scale;
            }
        }

        let mut acc: DynLike<[usize; 2], dyn Accumulator> =
            DynLike::new(Scaled { value: 5, scale: 3 });
        assert_eq!(acc.total(), 5);
        acc.add(4);
        assert_eq!(acc.total(), 17);
    }

    /// Verifies `AsRef` and `AsMut` forward directly through `DynLike`.
    #[test]
    fn dyn_like_as_ref_and_as_mut() {
        trait Bytes: AsRef<[u8]> + AsMut<[u8]> {}
        impl<T: AsRef<[u8]> + AsMut<[u8]>> Bytes for T {}

        // SAFETY: Standard unsizing coercion preserving pointer address and provenance.
        unsafe impl<'a, T: Bytes + 'a> Unsize<dyn Bytes + 'a> for T {
            fn unsize_ptr(ptr: *mut Self) -> *mut (dyn Bytes + 'a) {
                ptr as *mut (dyn Bytes + 'a)
            }
        }

        let mut erased: DynLike<[usize; 2], dyn Bytes> = DynLike::new([1u8, 2, 3]);
        assert_eq!(erased.as_ref(), &[1, 2, 3]);
        erased.as_mut()[1] = 9;
        assert_eq!(erased.as_ref(), &[1, 9, 3]);
    }

    /// Verifies inline `Cell` interior mutability is sound and observable under `&self` deref.
    #[test]
    fn dyn_like_inline_interior_mutability() {
        trait Ticker {
            fn tick(&self) -> u32;
        }

        // SAFETY: Standard unsizing coercion preserving pointer address and provenance.
        unsafe impl<T: Ticker + 'static> Unsize<dyn Ticker> for T {
            fn unsize_ptr(ptr: *mut Self) -> *mut dyn Ticker {
                ptr as *mut dyn Ticker
            }
        }

        struct CellTicker(Cell<u32>);
        impl Ticker for CellTicker {
            fn tick(&self) -> u32 {
                let next = self.0.get() + 1;
                self.0.set(next);
                next
            }
        }

        let ticker: DynLike<[usize; 2], dyn Ticker> = DynLike::new(CellTicker(Cell::new(0)));
        assert_eq!(ticker.tick(), 1);
        assert_eq!(ticker.tick(), 2);
        assert_eq!(ticker.tick(), 3);
    }

    /// Verifies `Drop` runs exactly once through the compiler vtable for both non-ZST and ZST
    /// erased values.
    #[test]
    fn dyn_like_drop_runs_once() {
        trait Marker {}

        // SAFETY: Standard unsizing coercion preserving pointer address and provenance.
        unsafe impl<'a, T: Marker + 'a> Unsize<dyn Marker + 'a> for T {
            fn unsize_ptr(ptr: *mut Self) -> *mut (dyn Marker + 'a) {
                ptr as *mut (dyn Marker + 'a)
            }
        }

        struct DropCounter<'a>(&'a Cell<usize>);
        impl Marker for DropCounter<'_> {}
        impl Drop for DropCounter<'_> {
            fn drop(&mut self) {
                self.0.set(self.0.get() + 1);
            }
        }

        let drops = Cell::new(0);
        {
            let _erased: DynLike<[usize; 2], dyn Marker + '_> = DynLike::new(DropCounter(&drops));
            assert_eq!(drops.get(), 0);
        }
        assert_eq!(drops.get(), 1);

        struct Zst;
        impl Marker for Zst {}
        let _zst_erased: DynLike<(), dyn Marker> = DynLike::new(Zst);
    }

    /// Verifies `Send` and `Sync` on `DynLike` mirror the auto-trait bounds on `Trait`.
    #[test]
    fn dyn_like_send_sync_auto_traits() {
        trait NotSend {
            const IS_SEND: bool = false;
        }
        impl<T> NotSend for T {}
        struct SendProbe<T>(PhantomData<T>);
        impl<T: Send> SendProbe<T> {
            const IS_SEND: bool = true;
        }

        trait NotSync {
            const IS_SYNC: bool = false;
        }
        impl<T> NotSync for T {}
        struct SyncProbe<T>(PhantomData<T>);
        impl<T: Sync> SyncProbe<T> {
            const IS_SYNC: bool = true;
        }

        assert!(!<SendProbe<DynLike<[usize; 2], dyn Display>>>::IS_SEND);
        assert!(!<SyncProbe<DynLike<[usize; 2], dyn Display>>>::IS_SYNC);

        assert!(<SendProbe<DynLike<[usize; 2], dyn Display + Send>>>::IS_SEND);
        assert!(!<SyncProbe<DynLike<[usize; 2], dyn Display + Send>>>::IS_SYNC);

        assert!(!<SendProbe<DynLike<[usize; 2], dyn Display + Sync>>>::IS_SEND);
        assert!(<SyncProbe<DynLike<[usize; 2], dyn Display + Sync>>>::IS_SYNC);

        assert!(<SendProbe<DynLike<[usize; 2], dyn Display + Send + Sync>>>::IS_SEND);
        assert!(<SyncProbe<DynLike<[usize; 2], dyn Display + Send + Sync>>>::IS_SYNC);
    }

    /// Verifies `DynLike<[usize; 2], dyn ...>` occupies exactly three `usize` words.
    #[test]
    fn dyn_like_layout_size() {
        assert_eq!(size_of::<DynLike<[usize; 2], dyn Display>>(), 3 * size_of::<usize>());
        assert_eq!(size_of::<DynLike<[usize; 2], dyn Accumulator>>(), 3 * size_of::<usize>());
    }

    /// Verifies `DynLike` is covariant in the trait-object lifetime.
    #[test]
    fn dyn_like_lifetime_covariance() {
        fn shorten<'a>(
            val: DynLike<[usize; 2], dyn Display + 'static>,
        ) -> DynLike<[usize; 2], dyn Display + 'a> {
            val
        }

        let erased: DynLike<[usize; 2], dyn Display + 'static> = DynLike::new(7u32);
        let local = 0u8;
        let _borrow = &local;
        let shortened = shorten(erased);
        let mut out = StackBuf::<8>::new();
        write!(&mut out, "{}", &*shortened).unwrap();
        assert_eq!(out.as_str(), "7");
    }
}
