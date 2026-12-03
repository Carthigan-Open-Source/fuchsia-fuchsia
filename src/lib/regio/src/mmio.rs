// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use core::marker::PhantomData;
use core::ptr;

use super::{
    AccessRestrictsTo, Accessible, IoHandle, LayoutOver, NoWrite, ReadHandle, Readable, Register,
    Writable, WriteHandle,
};

/// Represents an in-memory register with a given layout and access permissions
/// located at an offset from a base address.
#[derive(Debug)]
pub struct Offset<Layout, Access> {
    /// The offset in bytes.
    pub value: usize,
    _marker: PhantomData<(Layout, Access)>,
}

impl<Layout, Access> Offset<Layout, Access> {
    pub const fn new(value: usize) -> Self {
        Self { value, _marker: PhantomData }
    }
}

//
// We manually implement Clone and Copy, without having to make further
// assumptions about `Access`.
//

impl<Layout, Access> Clone for Offset<Layout, Access> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<Layout, Access> Copy for Offset<Layout, Access> {}

/// A specialization of [`Register`] representing an MMIO address.
pub type Mmio<Layout, Base, Access> = Register<Layout, Access, MmioPtr<Base, Access>>;

impl<Layout, Base, Access> Mmio<Layout, Base, Access>
where
    Layout: LayoutOver<Base>,
    Base: Copy,
    Access: Accessible,
{
    /// Constructs a new memory-backed register from a pointer wrapper.
    pub const fn new<InputAccess>(ptr: MmioPtr<Base, InputAccess>) -> Self
    where
        InputAccess: AccessRestrictsTo<Access>,
    {
        // Safety: MmioPtr's construction attested to both the handle-specific
        // access preconditions and that the access permissions are correctly
        // modeled; restriction only narrows the latter claim.
        unsafe { Register::from_io(ptr.restrict()) }
    }
}

/// Represents a pointer to an MMIO address - with specific access
/// permissions - at which a register might be located.
#[derive(Debug)]
pub struct MmioPtr<T, Access: Accessible>(*const T, PhantomData<Access>);

//
// Read-only pointers will deal in *const T, while writable ones will deal in
// *mut T.
//

impl<T, R> MmioPtr<T, (R, NoWrite)>
where
    (R, NoWrite): Accessible,
{
    /// Constructs a new, read-only MMIO pointer wrapper.
    ///
    /// # Safety
    ///
    /// The caller must guarantee the safety preconditions of
    /// [`core::ptr::read_volatile()`] for the lifetime of [`MmioPtr`]. In
    /// particular...
    ///
    /// * that `ptr` is aligned and points to a mapped MMIO address;
    ///
    /// * the mapping remains valid for the lifetime of the returned `MmioPtr`
    ///   (and any copies of it);
    ///
    /// * accesses must never trap.
    ///
    /// Note that it is not assumed that the backing memory is immutable.
    pub const unsafe fn new(ptr: *const T) -> Self {
        Self(ptr, PhantomData)
    }

    /// Returns the underlying pointer.
    pub const fn as_ptr(self) -> *const T {
        self.0
    }
}

impl<T, Access: Writable> MmioPtr<T, Access> {
    /// Constructs a new, writable MMIO pointer wrapper.
    ///
    /// # Safety
    ///
    /// The caller must guarantee the safety preconditions of
    /// [`core::ptr::read_volatile()`] (if readable) and
    /// [`core::ptr::write_volatile()`] for the lifetime of [`MmioPtr`]. In
    /// particular...
    ///
    /// * that `ptr` is aligned and points to a mapped MMIO address;
    ///
    /// * the mapping remains valid for the lifetime of the returned `MmioPtr`
    ///   (and any copies of it);
    ///
    /// * accesses must never trap.
    ///
    /// Also,
    ///
    /// * If `Access` expresses safe-writability (see
    ///   [`SafeWrite`](crate::SafeWrite)), that writing any value whatsoever to
    ///   this address cannot result in undefined behaviour.
    ///
    /// Note that it is not assumed that the backing memory is immutable, or
    /// that a writable [`MmioPtr`] has exclusive access to it.
    pub const unsafe fn new(ptr: *mut T) -> Self {
        Self(ptr.cast(), PhantomData)
    }

    /// Returns the underlying pointer.
    pub const fn as_ptr(self) -> *mut T {
        // `MmioPtr`s with writable access were necessarily constructed from a
        // mutable pointer (see above and `MmioBank::at()`).
        self.0.cast_mut()
    }
}

impl<T, Access: Accessible> MmioPtr<T, Access> {
    /// Restricts the access permissions of this pointer.
    pub const fn restrict<NewAccess>(self) -> MmioPtr<T, NewAccess>
    where
        NewAccess: Accessible,
        Access: AccessRestrictsTo<NewAccess>,
    {
        MmioPtr(self.0, PhantomData)
    }
}

//
// We manually implement Clone and Copy (as expected of a pointer), without
// having to make further assumptions about `Access`.
//

impl<T, Access: Accessible> Clone for MmioPtr<T, Access> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T, Access: Accessible> Copy for MmioPtr<T, Access> {}

impl<T, Access> IoHandle for MmioPtr<T, Access>
where
    T: Copy,
    Access: Accessible,
{
    type Base = T;
}

macro_rules! impl_mmio_ptr_handle {
    ($ty:ty, $read_fn:ident, $write_fn:ident) => {
        impl<Access> ReadHandle for MmioPtr<$ty, Access>
        where
            Access: Readable,
        {
            #[inline(always)]
            unsafe fn read_raw(&self) -> $ty {
                unsafe { mmio_ptr::$read_fn(self.0) }
            }
        }

        impl<Access> WriteHandle for MmioPtr<$ty, Access>
        where
            Access: Writable,
        {
            #[inline(always)]
            unsafe fn write_raw(&self, value: $ty) {
                // Regarding the `cast_mut()`, `MmioPtr`s with writable access were
                // necessarily constructed from a mutable pointer (see above and
                // `MmioBank::at()`).
                unsafe { mmio_ptr::$write_fn(value, self.0.cast_mut()) }
            }
        }
    };
}

impl_mmio_ptr_handle!(u8, read8, write8);
impl_mmio_ptr_handle!(u16, read16, write16);
impl_mmio_ptr_handle!(u32, read32, write32);

#[cfg(target_pointer_width = "64")]
impl_mmio_ptr_handle!(u64, read64, write64);

// Safety: An MMIO address has no thread affinity.
unsafe impl<T, Access: Accessible> Send for MmioPtr<T, Access> {}

// Safety: All accesses through `MmioPtr` are volatile operations.
unsafe impl<T, Access: Accessible> Sync for MmioPtr<T, Access> {}

/// Represents a contiguous region of memory containing registers, which are
/// accessed via [`MmioBank::at`].
pub struct MmioBank<Base> {
    base: usize,
    size_bytes: usize,
    _marker: PhantomData<Base>,
}

//
// We manually implement Clone, Copy, and Debug, without having to make further
// assumptions about `Base`.
//

impl<Base> Clone for MmioBank<Base> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<Base> Copy for MmioBank<Base> {}

impl<Base> core::fmt::Debug for MmioBank<Base> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("MmioBank")
            .field("base", &self.base)
            .field("size_bytes", &self.size_bytes)
            .finish()
    }
}

impl<Base: Copy> MmioBank<Base> {
    /// Constructs a new bank from its base address and length in bytes.
    ///
    /// `Base` must not be zero-sized, which is checked at compile time.
    ///
    /// # Panics
    ///
    /// Panics if...
    ///
    /// * the base address is null or misaligned for `Base`;
    ///
    /// * the length is too small to hold a single `Base`;
    ///
    /// * the length is not a multiple of the size of `Base`;
    ///
    /// * the span would wrap around the address space.
    ///
    /// # Safety
    ///
    /// The caller must guarantee that `[base, base + size_bytes)` is indeed
    /// mapped MMIO, and remains so for the lifetime of the returned
    /// [`MmioBank`], that of any register obtained from it via
    /// [`MmioBank::at`], and those of any copies of either.
    ///
    /// The mapping need not permit both reads and writes: whether it permits
    /// a given kind of access is attested to per register in [`MmioBank::at`].
    ///
    /// Register pointers are minted from the exposed provenance of the span
    /// (see [`core::ptr::with_exposed_provenance_mut()`]). So if the span is
    /// instead backed by a Rust allocation (e.g., in a test), `base` must have
    /// come from exposing the provenance of a pointer into that allocation
    /// (e.g., with `expose_provenance()`) that is valid for the accesses later
    /// made through [`MmioBank::at`]; those accesses must abide by the aliasing
    /// rules, and any memory read must be initialized.
    #[inline]
    pub const unsafe fn new(base: usize, size_bytes: usize) -> Self {
        const { assert!(size_of::<Base>() > 0) };
        assert!(base != 0);
        assert!(base.is_multiple_of(align_of::<Base>()));
        assert!(size_of::<Base>() <= size_bytes);
        assert!(size_bytes.is_multiple_of(size_of::<Base>()));
        assert!(base.checked_add(size_bytes - 1).is_some());
        Self { base, size_bytes, _marker: PhantomData }
    }

    /// Returns the base address of the bank.
    #[inline]
    pub const fn base(&self) -> usize {
        self.base
    }

    /// Returns the memory-backed register at the specified offset into the
    /// bank.
    ///
    /// # Panics
    ///
    /// Panics if the offset is misaligned for `Base` or exceeds the bounds of
    /// the bank.
    ///
    /// # Safety
    ///
    /// With the validity of the bank's mapping having been attested to in
    /// [`MmioBank::new`], the caller must guarantee the remaining
    /// preconditions of [`MmioPtr::new`] for the underlying offset pointer
    /// with respect to `Access`. In particular...
    ///
    /// * accesses must never trap (which includes the mapping permitting the
    ///   kinds of access that `Access` expresses);
    ///
    /// * if `Access` expresses safe-writability (see
    ///   [`SafeWrite`](crate::SafeWrite)), that writing any value whatsoever to
    ///   this address cannot result in undefined behaviour.
    #[inline]
    pub unsafe fn at<Layout, Access>(
        &self,
        offset: Offset<Layout, Access>,
    ) -> Mmio<Layout, Base, Access>
    where
        Layout: LayoutOver<Base>,
        Access: Accessible,
    {
        assert!(offset.value.is_multiple_of(align_of::<Base>()));
        assert!(offset.value <= self.size_bytes - size_of::<Base>());

        // Minted as a mutable pointer, as is expected of `MmioPtr`s with
        // writable access.
        let ptr = ptr::with_exposed_provenance_mut::<Base>(self.base + offset.value).cast_const();

        // Safety: The mapping was attested to in `new()`, with the asserts
        // above ensuring that the offset pointer is aligned and within it; the
        // caller attested to the remaining access preconditions and that
        // `Access` correctly models them.
        unsafe { Register::from_io(MmioPtr(ptr, PhantomData)) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Ro, RwSafe, RwUnsafe, WoSafe, WoUnsafe};

    // Note on the tests below: backing memory is only inspected directly once
    // all register access is done, so as not to invalidate the pointers (or
    // exposed provenance) that the registers use.

    #[test]
    fn mmio_ptr_ro() {
        let data = [10u32, 20u32];

        // Safety: obviously a valid pointer.
        let ptr = unsafe { MmioPtr::<u32, Ro>::new(data.as_ptr()) };
        assert_eq!(ptr.as_ptr(), data.as_ptr());

        let reg: Mmio<u32, u32, Ro> = Mmio::new(ptr);
        assert_eq!(reg.read(), 10);
    }

    #[test]
    fn mmio_ptr_rw_safe() {
        let mut data = [10u32, 20u32];
        let raw = data.as_mut_ptr();

        // Safety: obviously a valid pointer.
        let ptr = unsafe { MmioPtr::<u32, RwSafe>::new(raw) };
        assert_eq!(ptr.as_ptr(), raw);

        let reg: Mmio<u32, u32, RwSafe> = Mmio::new(ptr);
        assert_eq!(reg.read(), 10);
        reg.write(100u32);
        assert_eq!(reg.read(), 100);

        assert_eq!(data, [100, 20]);
    }

    // A compile-time test of which access permissions restrict to which.
    #[test]
    fn mmio_ptr_access_restrictions() {
        let mut data = [0u32; 1];
        let raw = data.as_mut_ptr();

        // Ro allows Ro
        {
            // Safety: obviously a valid pointer.
            let ptr = unsafe { MmioPtr::<u32, Ro>::new(raw) };
            let _: MmioPtr<u32, Ro> = ptr.restrict();
            let _: Mmio<u32, u32, Ro> = Mmio::new(ptr);
        }

        // WoSafe allows WoSafe, WoUnsafe
        {
            // Safety: obviously a valid pointer.
            let ptr = unsafe { MmioPtr::<u32, WoSafe>::new(raw) };
            let _: MmioPtr<u32, WoSafe> = ptr.restrict();
            let _: MmioPtr<u32, WoUnsafe> = ptr.restrict();
            let _: Mmio<u32, u32, WoUnsafe> = Mmio::new(ptr);
        }

        // WoUnsafe allows WoUnsafe
        {
            // Safety: obviously a valid pointer.
            let ptr = unsafe { MmioPtr::<u32, WoUnsafe>::new(raw) };
            let _: MmioPtr<u32, WoUnsafe> = ptr.restrict();
            let _: Mmio<u32, u32, WoUnsafe> = Mmio::new(ptr);
        }

        // RwSafe allows RwSafe, RwUnsafe, WoSafe, WoUnsafe, Ro
        {
            // Safety: obviously a valid pointer.
            let ptr = unsafe { MmioPtr::<u32, RwSafe>::new(raw) };
            let _: MmioPtr<u32, RwSafe> = ptr.restrict();
            let _: MmioPtr<u32, RwUnsafe> = ptr.restrict();
            let _: MmioPtr<u32, WoSafe> = ptr.restrict();
            let _: MmioPtr<u32, WoUnsafe> = ptr.restrict();
            let _: MmioPtr<u32, Ro> = ptr.restrict();
            let _: Mmio<u32, u32, Ro> = Mmio::new(ptr);
        }

        // RwUnsafe allows RwUnsafe, WoUnsafe, Ro
        {
            // Safety: obviously a valid pointer.
            let ptr = unsafe { MmioPtr::<u32, RwUnsafe>::new(raw) };
            let _: MmioPtr<u32, RwUnsafe> = ptr.restrict();
            let _: MmioPtr<u32, WoUnsafe> = ptr.restrict();
            let _: MmioPtr<u32, Ro> = ptr.restrict();
            let _: Mmio<u32, u32, Ro> = Mmio::new(ptr);
        }
    }

    #[test]
    fn mmio_bank_ro() {
        let data = [10u32, 20u32];

        // Safety: obviously a valid span of memory.
        let bank =
            unsafe { MmioBank::<u32>::new(data.as_ptr().expose_provenance(), size_of_val(&data)) };
        assert_eq!(bank.base(), data.as_ptr().addr());

        const OFFSET0: Offset<u32, Ro> = Offset::new(0);
        let reg0 = unsafe { bank.at(OFFSET0) }; // Safety: ordinary memory
        assert_eq!(reg0.read(), 10);

        const OFFSET4: Offset<u32, Ro> = Offset::new(4);
        let reg4 = unsafe { bank.at(OFFSET4) }; // Safety: ordinary memory
        assert_eq!(reg4.read(), 20);
    }

    #[test]
    fn mmio_bank_wo_safe() {
        let mut data = [10u32, 20u32];

        // Safety: obviously a valid span of memory.
        let bank = unsafe {
            MmioBank::<u32>::new(data.as_mut_ptr().expose_provenance(), size_of_val(&data))
        };

        const OFFSET0: Offset<u32, WoSafe> = Offset::new(0);
        let reg0 = unsafe { bank.at(OFFSET0) }; // Safety: ordinary memory
        reg0.write(100u32);

        const OFFSET4: Offset<u32, WoSafe> = Offset::new(4);
        let reg4 = unsafe { bank.at(OFFSET4) }; // Safety: ordinary memory
        reg4.write(200u32);

        assert_eq!(data, [100, 200]);
    }

    #[test]
    fn mmio_bank_wo_unsafe() {
        let mut data = [10u32, 20u32];

        // Safety: obviously a valid span of memory.
        let bank = unsafe {
            MmioBank::<u32>::new(data.as_mut_ptr().expose_provenance(), size_of_val(&data))
        };

        const OFFSET0: Offset<u32, WoUnsafe> = Offset::new(0);
        let reg0 = unsafe { bank.at(OFFSET0) }; // Safety: ordinary memory
        unsafe { reg0.write(100u32) }; // Unsafe required: WAI!

        const OFFSET4: Offset<u32, WoUnsafe> = Offset::new(4);
        let reg4 = unsafe { bank.at(OFFSET4) }; // Safety: ordinary memory
        unsafe { reg4.write(200u32) }; // Unsafe required: WAI!

        assert_eq!(data, [100, 200]);
    }

    #[test]
    fn mmio_bank_rw_safe() {
        let mut data = [10u32, 20u32];

        // Safety: obviously a valid span of memory.
        let bank = unsafe {
            MmioBank::<u32>::new(data.as_mut_ptr().expose_provenance(), size_of_val(&data))
        };

        const OFFSET0: Offset<u32, RwSafe> = Offset::new(0);
        let reg0 = unsafe { bank.at(OFFSET0) }; // Safety: ordinary memory
        assert_eq!(reg0.read(), 10);
        reg0.write(100u32);
        assert_eq!(reg0.read(), 100);

        const OFFSET4: Offset<u32, RwSafe> = Offset::new(4);
        let reg4 = unsafe { bank.at(OFFSET4) }; // Safety: ordinary memory
        assert_eq!(reg4.read(), 20);
        reg4.write(200u32);
        assert_eq!(reg4.read(), 200);

        reg4.modify(|val| {
            assert_eq!(*val, 200);
            *val = 300;
        });
        assert_eq!(reg4.read(), 300);

        assert_eq!(data, [100, 300]);
    }

    #[test]
    fn mmio_bank_rw_unsafe() {
        let mut data = [10u32, 20u32];

        // Safety: obviously a valid span of memory.
        let bank = unsafe {
            MmioBank::<u32>::new(data.as_mut_ptr().expose_provenance(), size_of_val(&data))
        };

        const OFFSET0: Offset<u32, RwUnsafe> = Offset::new(0);
        let reg0 = unsafe { bank.at(OFFSET0) }; // Safety: ordinary memory
        assert_eq!(reg0.read(), 10);
        unsafe { reg0.write(100u32) }; // Unsafe required: WAI!
        assert_eq!(reg0.read(), 100);

        const OFFSET4: Offset<u32, RwUnsafe> = Offset::new(4);
        let reg4 = unsafe { bank.at(OFFSET4) }; // Safety: ordinary memory
        assert_eq!(reg4.read(), 20);
        unsafe { reg4.write(200u32) }; // Unsafe required: WAI!
        assert_eq!(reg4.read(), 200);

        // Unsafe required: WAI!
        unsafe {
            reg4.modify(|val| {
                assert_eq!(*val, 200);
                *val = 300;
            });
        }
        assert_eq!(reg4.read(), 300);

        assert_eq!(data, [100, 300]);
    }

    //
    // In the panic tests below, the bank's construction or the register
    // lookup panics before any memory could be accessed.
    //

    #[test]
    #[should_panic]
    fn mmio_bank_new_null_base() {
        let _ = unsafe { MmioBank::<u32>::new(0, 8) };
    }

    #[test]
    #[should_panic]
    fn mmio_bank_new_misaligned_base() {
        let _ = unsafe { MmioBank::<u32>::new(0x1002, 8) };
    }

    #[test]
    #[should_panic]
    fn mmio_bank_new_too_small() {
        let _ = unsafe { MmioBank::<u32>::new(0x1000, 2) };
    }

    #[test]
    #[should_panic]
    fn mmio_bank_new_size_not_multiple_of_base() {
        let _ = unsafe { MmioBank::<u32>::new(0x1000, 6) };
    }

    #[test]
    #[should_panic]
    fn mmio_bank_new_wraparound() {
        let _ = unsafe { MmioBank::<u32>::new(usize::MAX - 3, 8) };
    }

    #[test]
    #[should_panic]
    fn mmio_bank_at_misaligned_offset() {
        let data = [10u32, 20u32];

        // Safety: obviously a valid span of memory.
        let bank =
            unsafe { MmioBank::<u32>::new(data.as_ptr().expose_provenance(), size_of_val(&data)) };
        let _ = unsafe { bank.at(Offset::<u32, Ro>::new(2)) };
    }

    #[test]
    #[should_panic]
    fn mmio_bank_at_out_of_bounds() {
        let data = [10u32, 20u32];

        // Safety: obviously a valid span of memory.
        let bank =
            unsafe { MmioBank::<u32>::new(data.as_ptr().expose_provenance(), size_of_val(&data)) };
        let _ = unsafe { bank.at(Offset::<u32, Ro>::new(8)) };
    }
}
