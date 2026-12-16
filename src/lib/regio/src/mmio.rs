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
/// located at a logical offset from a base address.
#[derive(Debug)]
pub struct Offset<Layout, Access> {
    /// The logical offset in bytes.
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

mod private {
    pub trait Sealed<T> {}
}

/// Marker and conversion trait relating a logical register width (`Self`) to a
/// physical MMIO bus width (`T`) that it widens to (including `Self == T`).
///
/// This trait is sealed and implemented reflexively for all `T`
/// (`T: WidensTo<T>`) as well as for strictly widening unsigned integer pairs
/// `(Self, T)` in `{u8, u16, u32, u64}`.
pub trait WidensTo<T>: private::Sealed<T> + Sized {
    /// Zero-extends this logical register value into a physical bus word.
    fn widen_to(self) -> T;

    /// Truncates a physical bus word into this logical register value.
    fn truncate_from(val: T) -> Self;
}

impl<T> private::Sealed<T> for T {}

impl<T> WidensTo<T> for T {
    #[inline(always)]
    fn widen_to(self) -> T {
        self
    }

    #[inline(always)]
    fn truncate_from(val: T) -> Self {
        val
    }
}

macro_rules! impl_widens_to {
    ($base:ty => $($phys:ty),+) => {
        $(
            impl private::Sealed<$phys> for $base {}
            impl WidensTo<$phys> for $base {
                #[inline(always)]
                fn widen_to(self) -> $phys {
                    <$phys>::from(self)
                }

                #[inline(always)]
                fn truncate_from(val: $phys) -> Self {
                    val as $base
                }
            }
        )+
    };
}

impl_widens_to!(u8 => u16, u32, u64);
impl_widens_to!(u16 => u32, u64);
impl_widens_to!(u32 => u64);

/// A specialization of [`Register`] representing an MMIO address.
///
/// `Base` is the logical register integer width, and `PhysicalBase` (defaulting
/// to `Base`) is the physical MMIO bus access width. When `PhysicalBase` is
/// wider than `Base`, reads perform a `PhysicalBase`-wide MMIO read and
/// truncate to `Base`, and writes zero-extend `Base` to `PhysicalBase` before
/// issuing a `PhysicalBase`-wide MMIO write.
pub type Mmio<Layout, Base, Access, PhysicalBase = Base> =
    Register<Layout, Access, MmioPtr<Base, Access, PhysicalBase>>;

impl<Layout, Base, Access, PhysicalBase> Mmio<Layout, Base, Access, PhysicalBase>
where
    Layout: LayoutOver<Base>,
    Base: Copy + WidensTo<PhysicalBase>,
    Access: Accessible,
{
    /// Constructs a new memory-backed register from a pointer wrapper.
    pub const fn new<InputAccess>(ptr: MmioPtr<Base, InputAccess, PhysicalBase>) -> Self
    where
        InputAccess: AccessRestrictsTo<Access>,
    {
        // SAFETY: `MmioPtr`'s construction attested to both the handle-specific
        // access preconditions and that the access permissions are correctly
        // modeled; `restrict()` only narrows the latter claim.
        unsafe { Register::from_io(ptr.restrict()) }
    }
}

/// Represents a pointer to an MMIO address - with specific access
/// permissions - at which a `Base`-wide logical register is accessed using
/// `PhysicalBase`-wide physical bus operations (`PhysicalBase` defaults to
/// `Base`).
#[derive(Debug)]
pub struct MmioPtr<Base, Access: Accessible, PhysicalBase = Base>(
    *const PhysicalBase,
    PhantomData<(Base, Access)>,
)
where
    Base: WidensTo<PhysicalBase>;

//
// Read-only pointers will deal in *const PhysicalBase, while writable ones will
// deal in *mut PhysicalBase.
//

impl<Base, R, PhysicalBase> MmioPtr<Base, (R, NoWrite), PhysicalBase>
where
    (R, NoWrite): Accessible,
    Base: WidensTo<PhysicalBase>,
{
    /// Constructs a new, read-only MMIO pointer wrapper.
    ///
    /// # Safety
    ///
    /// The caller must guarantee the safety preconditions of
    /// [`core::ptr::read_volatile()`] at type `PhysicalBase` for the lifetime
    /// of [`MmioPtr`]. In particular...
    ///
    /// * that `ptr` is aligned for `PhysicalBase` and points to a mapped MMIO
    ///   address;
    ///
    /// * the mapping remains valid for the lifetime of the returned `MmioPtr`
    ///   (and any copies of it);
    ///
    /// * accesses must never trap.
    ///
    /// Note that it is not assumed that the backing memory is immutable.
    pub const unsafe fn new(ptr: *const PhysicalBase) -> Self {
        Self(ptr, PhantomData)
    }

    /// Returns the underlying physical-width pointer.
    pub const fn as_ptr(self) -> *const PhysicalBase {
        self.0
    }
}

impl<Base, Access, PhysicalBase> MmioPtr<Base, Access, PhysicalBase>
where
    Access: Writable,
    Base: WidensTo<PhysicalBase>,
{
    /// Constructs a new, writable MMIO pointer wrapper.
    ///
    /// # Safety
    ///
    /// The caller must guarantee the safety preconditions of
    /// [`core::ptr::read_volatile()`] (if readable) and
    /// [`core::ptr::write_volatile()`] at type `PhysicalBase` for the lifetime
    /// of [`MmioPtr`]. In particular...
    ///
    /// * that `ptr` is aligned for `PhysicalBase` and points to a mapped MMIO
    ///   address;
    ///
    /// * the mapping remains valid for the lifetime of the returned `MmioPtr`
    ///   (and any copies of it);
    ///
    /// * accesses must never trap.
    ///
    /// Also,
    ///
    /// * If `Access` expresses safe-writability (see
    ///   [`SafeWrite`](crate::SafeWrite)), that writing any `Base` value
    ///   (zero-extended to `PhysicalBase`) to this address cannot result in
    ///   undefined behaviour.
    ///
    /// Note that it is not assumed that the backing memory is immutable, or
    /// that a writable [`MmioPtr`] has exclusive access to it.
    pub const unsafe fn new(ptr: *mut PhysicalBase) -> Self {
        Self(ptr.cast_const(), PhantomData)
    }

    /// Returns the underlying physical-width pointer.
    pub const fn as_ptr(self) -> *mut PhysicalBase {
        // `MmioPtr`s with writable access were necessarily constructed from a
        // mutable pointer (see above and `MmioBank::at()`).
        self.0.cast_mut()
    }
}

impl<Base, Access, PhysicalBase> MmioPtr<Base, Access, PhysicalBase>
where
    Access: Accessible,
    Base: WidensTo<PhysicalBase>,
{
    /// Restricts the access permissions of this pointer.
    pub const fn restrict<NewAccess>(self) -> MmioPtr<Base, NewAccess, PhysicalBase>
    where
        NewAccess: Accessible,
        Access: AccessRestrictsTo<NewAccess>,
    {
        MmioPtr(self.0, PhantomData)
    }
}

//
// We manually implement Clone and Copy (as expected of a pointer), without
// having to make further assumptions about `Base`, `Access`, or `PhysicalBase`.
//

impl<Base, Access, PhysicalBase> Clone for MmioPtr<Base, Access, PhysicalBase>
where
    Access: Accessible,
    Base: WidensTo<PhysicalBase>,
{
    fn clone(&self) -> Self {
        *self
    }
}

impl<Base, Access, PhysicalBase> Copy for MmioPtr<Base, Access, PhysicalBase>
where
    Access: Accessible,
    Base: WidensTo<PhysicalBase>,
{
}

impl<Base, Access, PhysicalBase> IoHandle for MmioPtr<Base, Access, PhysicalBase>
where
    Base: Copy + WidensTo<PhysicalBase>,
    Access: Accessible,
{
    type Base = Base;
}

macro_rules! impl_mmio_ptr_handle {
    ($phys:ty, $read_fn:ident, $write_fn:ident) => {
        impl<Base, Access> ReadHandle for MmioPtr<Base, Access, $phys>
        where
            Base: Copy + WidensTo<$phys>,
            Access: Readable,
        {
            #[inline(always)]
            unsafe fn read_raw(&self) -> Base {
                // Safety: `MmioPtr`'s construction (or `MmioBank::at()`)
                // attested to the preconditions for a `$phys`-wide volatile
                // read at `self.0`.
                Base::truncate_from(unsafe { mmio_ptr::$read_fn(self.0) })
            }
        }

        impl<Base, Access> WriteHandle for MmioPtr<Base, Access, $phys>
        where
            Base: Copy + WidensTo<$phys>,
            Access: Writable,
        {
            #[inline(always)]
            unsafe fn write_raw(&self, value: Base) {
                // Safety: `MmioPtr`'s construction (or `MmioBank::at()`)
                // attested to the preconditions for a `$phys`-wide volatile
                // write at `self.0`, and `MmioPtr`s with writable access were
                // necessarily constructed from a mutable pointer.
                unsafe { mmio_ptr::$write_fn(value.widen_to(), self.0.cast_mut()) }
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
unsafe impl<Base, Access, PhysicalBase> Send for MmioPtr<Base, Access, PhysicalBase>
where
    Access: Accessible,
    Base: WidensTo<PhysicalBase>,
{
}

// Safety: All accesses through `MmioPtr` are volatile operations.
unsafe impl<Base, Access, PhysicalBase> Sync for MmioPtr<Base, Access, PhysicalBase>
where
    Access: Accessible,
    Base: WidensTo<PhysicalBase>,
{
}

/// Represents a contiguous region of memory containing `Base`-wide logical
/// registers accessed with `PhysicalBase`-wide physical bus operations
/// (`PhysicalBase` defaults to `Base`), which are accessed via
/// [`MmioBank::at`].
///
/// Logical byte offsets passed to [`MmioBank::at`] are scaled by
/// `size_of::<PhysicalBase>() / size_of::<Base>()` to obtain physical byte
/// offsets from `base`.
pub struct MmioBank<Base, PhysicalBase = Base>
where
    Base: WidensTo<PhysicalBase>,
{
    base: usize,
    size_bytes: usize,
    _marker: PhantomData<(Base, PhysicalBase)>,
}

//
// We manually implement Clone, Copy, and Debug, without having to make further
// assumptions about `Base` or `PhysicalBase`.
//

impl<Base, PhysicalBase> Clone for MmioBank<Base, PhysicalBase>
where
    Base: WidensTo<PhysicalBase>,
{
    fn clone(&self) -> Self {
        *self
    }
}

impl<Base, PhysicalBase> Copy for MmioBank<Base, PhysicalBase> where Base: WidensTo<PhysicalBase> {}

impl<Base, PhysicalBase> core::fmt::Debug for MmioBank<Base, PhysicalBase>
where
    Base: WidensTo<PhysicalBase>,
{
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("MmioBank")
            .field("base", &self.base)
            .field("size_bytes", &self.size_bytes)
            .finish()
    }
}

impl<Base, PhysicalBase> MmioBank<Base, PhysicalBase>
where
    Base: Copy + WidensTo<PhysicalBase>,
{
    const SCALE: usize = size_of::<PhysicalBase>() / size_of::<Base>();

    /// Constructs a new bank from its base address and physical length in
    /// bytes.
    ///
    /// `Base` must not be zero-sized, which is checked at compile time.
    ///
    /// # Panics
    ///
    /// Panics if...
    ///
    /// * the base address is null or misaligned for `PhysicalBase`;
    ///
    /// * the length is too small to hold a single `PhysicalBase`;
    ///
    /// * the length is not a multiple of the size of `PhysicalBase`;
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
        assert!(base.is_multiple_of(align_of::<PhysicalBase>()));
        assert!(size_of::<PhysicalBase>() <= size_bytes);
        assert!(size_bytes.is_multiple_of(size_of::<PhysicalBase>()));
        assert!(base.checked_add(size_bytes - 1).is_some());
        Self { base, size_bytes, _marker: PhantomData }
    }

    /// Returns the base address of the bank.
    #[inline]
    pub const fn base(&self) -> usize {
        self.base
    }

    /// Returns the memory-backed register at the specified logical byte offset
    /// into the bank (at physical byte offset
    /// `offset.value * (size_of::<PhysicalBase>() / size_of::<Base>())`).
    ///
    /// # Panics
    ///
    /// Panics if `offset.value` is not a multiple of `size_of::<Base>()`, if
    /// the scaled physical byte offset overflows `usize`, is misaligned for
    /// `PhysicalBase`, or exceeds the bounds of the bank.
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
    ///   [`SafeWrite`](crate::SafeWrite)), that writing any `Base` value
    ///   (zero-extended to `PhysicalBase`) to this address cannot result in
    ///   undefined behaviour.
    #[inline]
    pub unsafe fn at<Layout, Access>(
        &self,
        offset: Offset<Layout, Access>,
    ) -> Mmio<Layout, Base, Access, PhysicalBase>
    where
        Layout: LayoutOver<Base>,
        Access: Accessible,
    {
        assert!(offset.value.is_multiple_of(size_of::<Base>()), "MMIO offset misaligned");
        let Some(physical_offset) = offset.value.checked_mul(Self::SCALE) else {
            panic!("MMIO byte offset overflow");
        };
        assert!(
            physical_offset.is_multiple_of(align_of::<PhysicalBase>()),
            "MMIO offset misaligned"
        );
        assert!(
            physical_offset <= self.size_bytes - size_of::<PhysicalBase>(),
            "MMIO offset out of bounds"
        );

        // Minted as a mutable pointer, as is expected of `MmioPtr`s with
        // writable access.
        let ptr = ptr::with_exposed_provenance_mut::<PhysicalBase>(self.base + physical_offset)
            .cast_const();

        // Safety: The mapping was attested to in `new()`, with the asserts
        // above ensuring that the scaled offset pointer is aligned and within
        // it; the caller attested to the remaining access preconditions and
        // that `Access` correctly models them.
        unsafe { Register::from_io(MmioPtr(ptr, PhantomData)) }
    }
}

#[cfg(test)]
mod tests {
    use core::cell::UnsafeCell;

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

    #[test]
    fn scaled_mmio_u8_over_u32() {
        let data = UnsafeCell::new([0xdead_be01u32, 0xcafe_ba02u32, 0x1234_5603u32]);
        let size = size_of_val(&data);
        let raw = data.get().cast::<u32>();

        // SAFETY: `raw` is 4-byte aligned, points to the live 12-byte
        // `UnsafeCell` array, volatile `u32` accesses never trap, and writing
        // any zero-extended `u8` to local `UnsafeCell` storage cannot cause UB.
        let base = unsafe { MmioPtr::<u8, RwSafe, u32>::new(raw) };
        assert_eq!(base.as_ptr(), raw);
        let ro_base = base.restrict::<Ro>();
        assert_eq!(ro_base.as_ptr(), raw.cast_const());

        // SAFETY: `raw` has exposed mutable provenance over the live,
        // 4-byte-aligned 12-byte `UnsafeCell` array for the lifetime of `bank`
        // and registers derived from it.
        let bank = unsafe { MmioBank::<u8, u32>::new(raw.expose_provenance(), size) };
        assert_eq!(bank.base(), raw.addr());

        const REG0: Offset<u8, Ro> = Offset::new(0);
        const REG1: Offset<u8, WoSafe> = Offset::new(1);
        const REG2: Offset<u8, RwSafe> = Offset::new(2);

        // Reads issue 32-bit loads at `offset * (4 / 1)` and truncate to `u8`.
        // SAFETY: Ordinary memory; reads never trap.
        assert_eq!(unsafe { bank.at(REG0) }.read(), 0x01);

        // Writes zero-extend `u8` to `u32` before issuing a 32-bit store.
        // SAFETY: Ordinary memory; writing any zero-extended `u8` to
        // `UnsafeCell` storage cannot cause UB.
        unsafe { bank.at(REG1) }.write(0xab);
        // SAFETY: Index `1` is in bounds of the 3-element `UnsafeCell` array.
        let elem1 = unsafe { raw.add(1) };
        // SAFETY: `elem1` is valid, aligned, and initialized; no `&mut` aliases exist.
        assert_eq!(unsafe { elem1.read() }, 0x0000_00ab);

        // Modify reads the low 8 bits and writes back a zero-extended 32-bit word.
        // SAFETY: Ordinary memory; writing any zero-extended `u8` to
        // `UnsafeCell` storage cannot cause UB.
        let reg2 = unsafe { bank.at(REG2) };
        let old = reg2.modify(|v| {
            let prev = *v;
            *v = prev | 0x80;
            prev
        });
        assert_eq!(old, 0x03);
        // SAFETY: Index `2` is in bounds of the 3-element `UnsafeCell` array.
        let elem2 = unsafe { raw.add(2) };
        // SAFETY: `elem2` is valid, aligned, and initialized; no `&mut` aliases exist.
        assert_eq!(unsafe { elem2.read() }, 0x0000_0083);
        assert_eq!(reg2.read(), 0x83);

        assert_eq!(data.into_inner(), [0xdead_be01, 0x0000_00ab, 0x0000_0083]);
    }

    #[test]
    fn scaled_mmio_u8_over_u16() {
        let data = UnsafeCell::new([0xaa11u16, 0xbb22u16]);
        let size = size_of_val(&data);
        let raw = data.get().cast::<u16>();

        // SAFETY: `raw` has exposed mutable provenance over the live,
        // 2-byte-aligned 4-byte `UnsafeCell` array.
        let bank = unsafe { MmioBank::<u8, u16>::new(raw.expose_provenance(), size) };

        // Logical byte offsets 0 and 1 scale by `2 / 1 = 2` to physical bytes 0 and 2.
        // SAFETY: Ordinary memory; reads never trap.
        assert_eq!(unsafe { bank.at(Offset::<u8, Ro>::new(0)) }.read(), 0x11);
        // SAFETY: Ordinary memory; writing any zero-extended `u8` to
        // `UnsafeCell` storage cannot cause UB.
        let reg1 = unsafe { bank.at(Offset::<u8, RwSafe>::new(1)) };
        assert_eq!(reg1.read(), 0x22);
        reg1.write(0x33);
        assert_eq!(data.into_inner(), [0xaa11, 0x0033]);
    }

    #[test]
    fn scaled_mmio_u16_over_u32_and_unsafe_write() {
        let data = UnsafeCell::new([0xabcd_1234u32, 0xfeed_5678u32]);
        let size = size_of_val(&data);
        let raw = data.get().cast::<u32>();

        // SAFETY: `raw` has exposed mutable provenance over the live,
        // 4-byte-aligned 8-byte `UnsafeCell` array.
        let bank = unsafe { MmioBank::<u16, u32>::new(raw.expose_provenance(), size) };

        // Logical `u16` byte offsets 0 and 2 scale by `4 / 2 = 2` to physical
        // byte offsets 0 and 4.
        const REG0: Offset<u16, RwUnsafe> = Offset::new(0);
        const REG2: Offset<u16, RwUnsafe> = Offset::new(2);

        // SAFETY: Ordinary memory; accesses never trap.
        let reg0 = unsafe { bank.at(REG0) };
        assert_eq!(reg0.read(), 0x1234);
        // SAFETY: Writing to local `UnsafeCell` storage cannot cause UB.
        unsafe { reg0.write(0x9abc) };

        // SAFETY: Ordinary memory; accesses never trap.
        let reg2 = unsafe { bank.at(REG2) };
        assert_eq!(reg2.read(), 0x5678);
        // SAFETY: Writing to local `UnsafeCell` storage cannot cause UB.
        unsafe { reg2.write(0xdef0) };

        assert_eq!(data.into_inner(), [0x0000_9abc, 0x0000_def0]);
    }

    #[test]
    fn scaled_mmio_direct_register_and_custom_layout() {
        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        struct ByteReg(u8);

        impl From<u8> for ByteReg {
            fn from(value: u8) -> Self {
                Self(value)
            }
        }

        impl From<ByteReg> for u8 {
            fn from(reg: ByteReg) -> Self {
                reg.0
            }
        }

        let data = UnsafeCell::new(0xfeed_fa42u32);
        let raw = data.get();
        // SAFETY: `raw` is 4-byte aligned, points to live `UnsafeCell` storage,
        // and writing any zero-extended `u8` cannot cause UB.
        let ptr = unsafe { MmioPtr::<u8, RwSafe, u32>::new(raw) };
        let reg: Mmio<ByteReg, u8, RwSafe, u32> = Mmio::new(ptr);

        assert_eq!(reg.read(), ByteReg(0x42));
        reg.write(ByteReg(0x99));
        assert_eq!(data.into_inner(), 0x0000_0099);
    }

    #[cfg(target_pointer_width = "64")]
    #[test]
    fn scaled_mmio_over_u64() {
        // u8 over u64 (scale = 8 / 1 = 8).
        {
            let data = UnsafeCell::new([0x1122_3344_5566_7788u64, 0x99aa_bbcc_ddee_ff00u64]);
            let size = size_of_val(&data);
            // SAFETY: Exposed mutable provenance over the live, 8-byte-aligned
            // `UnsafeCell` array.
            let bank = unsafe {
                MmioBank::<u8, u64>::new(data.get().cast::<u64>().expose_provenance(), size)
            };

            // SAFETY: Ordinary memory; reads never trap.
            assert_eq!(unsafe { bank.at(Offset::<u8, Ro>::new(0)) }.read(), 0x88);
            // SAFETY: Ordinary memory; writing any zero-extended `u8` to
            // `UnsafeCell` storage cannot cause UB.
            let reg1 = unsafe { bank.at(Offset::<u8, RwSafe>::new(1)) };
            assert_eq!(reg1.read(), 0x00);
            reg1.write(0x5a);
            assert_eq!(data.into_inner(), [0x1122_3344_5566_7788, 0x0000_0000_0000_005a]);
        }

        // u16 over u64 (scale = 8 / 2 = 4).
        {
            let data = UnsafeCell::new([0x1122_3344_5566_7788u64, 0x99aa_bbcc_ddee_ff00u64]);
            let size = size_of_val(&data);
            // SAFETY: Exposed mutable provenance over the live, 8-byte-aligned
            // `UnsafeCell` array.
            let bank = unsafe {
                MmioBank::<u16, u64>::new(data.get().cast::<u64>().expose_provenance(), size)
            };

            // SAFETY: Ordinary memory; writing any zero-extended `u16` to
            // `UnsafeCell` storage cannot cause UB.
            let reg2 = unsafe { bank.at(Offset::<u16, RwSafe>::new(2)) };
            assert_eq!(reg2.read(), 0xff00);
            reg2.write(0x1234);
            assert_eq!(data.into_inner()[1], 0x0000_0000_0000_1234);
        }

        // u32 over u64 (scale = 8 / 4 = 2).
        {
            let data = UnsafeCell::new([0x1122_3344_5566_7788u64, 0x99aa_bbcc_ddee_ff00u64]);
            let size = size_of_val(&data);
            // SAFETY: Exposed mutable provenance over the live, 8-byte-aligned
            // `UnsafeCell` array.
            let bank = unsafe {
                MmioBank::<u32, u64>::new(data.get().cast::<u64>().expose_provenance(), size)
            };

            // SAFETY: Ordinary memory; writing any zero-extended `u32` to
            // `UnsafeCell` storage cannot cause UB.
            let reg4 = unsafe { bank.at(Offset::<u32, RwSafe>::new(4)) };
            assert_eq!(reg4.read(), 0xddee_ff00);
            reg4.write(0x89ab_cdef);
            assert_eq!(data.into_inner()[1], 0x0000_0000_89ab_cdef);
        }
    }

    #[test]
    #[should_panic]
    fn scaled_mmio_bank_new_misaligned_base() {
        // Aligned for `u8`, but misaligned for physical `u32`.
        let _ = unsafe { MmioBank::<u8, u32>::new(0x1002, 8) };
    }

    #[test]
    #[should_panic]
    fn scaled_mmio_bank_new_too_small() {
        // Fits `u8`, but too small to hold a single physical `u32`.
        let _ = unsafe { MmioBank::<u8, u32>::new(0x1000, 2) };
    }

    #[test]
    #[should_panic]
    fn scaled_mmio_bank_new_size_not_multiple_of_physical_base() {
        // Multiple of `u8`, but not a multiple of physical `u32`.
        let _ = unsafe { MmioBank::<u8, u32>::new(0x1000, 6) };
    }

    #[test]
    #[should_panic(expected = "MMIO offset misaligned")]
    fn scaled_mmio_bank_u16_over_u32_misaligned() {
        let data = [0u32; 2];
        // SAFETY: `data` is a live, 4-byte-aligned local array.
        let bank = unsafe {
            MmioBank::<u16, u32>::new(data.as_ptr().expose_provenance(), size_of_val(&data))
        };

        // SAFETY: Offset `1` is not a multiple of `size_of::<u16>()` (`2`), so
        // `MmioBank::at` is guaranteed to panic before pointer construction.
        let _ = unsafe { bank.at(Offset::<u16, Ro>::new(1)) };
    }

    #[test]
    #[should_panic(expected = "MMIO offset out of bounds")]
    fn scaled_mmio_bank_out_of_bounds() {
        let data = [0u32; 2];
        // SAFETY: `data` is a live, 4-byte-aligned local array.
        let bank = unsafe {
            MmioBank::<u8, u32>::new(data.as_ptr().expose_provenance(), size_of_val(&data))
        };

        // SAFETY: Logical offset `2` scales to byte offset `8`, which exceeds
        // `size_bytes - 4` (`4`), so `MmioBank::at` panics before pointer construction.
        let _ = unsafe { bank.at(Offset::<u8, Ro>::new(2)) };
    }

    #[test]
    #[should_panic(expected = "MMIO byte offset overflow")]
    fn scaled_mmio_bank_offset_overflow() {
        let data = [0u32; 2];
        // SAFETY: `data` is a live, 4-byte-aligned local array.
        let bank = unsafe {
            MmioBank::<u8, u32>::new(data.as_ptr().expose_provenance(), size_of_val(&data))
        };

        // SAFETY: `usize::MAX.checked_mul(4)` returns `None`, so `MmioBank::at`
        // panics before pointer construction.
        let _ = unsafe { bank.at(Offset::<u8, Ro>::new(usize::MAX)) };
    }

    #[test]
    fn scaled_mmio_ptr_access_restrictions() {
        let data = UnsafeCell::new([0u32; 1]);
        let raw = data.get().cast::<u32>();

        // Ro allows Ro
        {
            // SAFETY: `raw` points to live, 4-byte-aligned `UnsafeCell` storage.
            let ptr = unsafe { MmioPtr::<u8, Ro, u32>::new(raw) };
            let _: MmioPtr<u8, Ro, u32> = ptr.restrict();
            let _: Mmio<u8, u8, Ro, u32> = Mmio::new(ptr);
        }

        // WoSafe allows WoSafe, WoUnsafe
        {
            // SAFETY: `raw` points to live, 4-byte-aligned single-thread `UnsafeCell` storage;
            // writing any zero-extended `u8` cannot cause UB.
            let ptr = unsafe { MmioPtr::<u8, WoSafe, u32>::new(raw) };
            let _: MmioPtr<u8, WoSafe, u32> = ptr.restrict();
            let _: MmioPtr<u8, WoUnsafe, u32> = ptr.restrict();
            let _: Mmio<u8, u8, WoUnsafe, u32> = Mmio::new(ptr);
        }

        // WoUnsafe allows WoUnsafe
        {
            // SAFETY: `raw` points to live, 4-byte-aligned single-thread `UnsafeCell` storage.
            let ptr = unsafe { MmioPtr::<u8, WoUnsafe, u32>::new(raw) };
            let _: MmioPtr<u8, WoUnsafe, u32> = ptr.restrict();
            let _: Mmio<u8, u8, WoUnsafe, u32> = Mmio::new(ptr);
        }

        // RwSafe allows RwSafe, RwUnsafe, WoSafe, WoUnsafe, Ro
        {
            // SAFETY: `raw` points to live, 4-byte-aligned single-thread `UnsafeCell` storage;
            // writing any zero-extended `u8` cannot cause UB.
            let ptr = unsafe { MmioPtr::<u8, RwSafe, u32>::new(raw) };
            let _: MmioPtr<u8, RwSafe, u32> = ptr.restrict();
            let _: MmioPtr<u8, RwUnsafe, u32> = ptr.restrict();
            let _: MmioPtr<u8, WoSafe, u32> = ptr.restrict();
            let _: MmioPtr<u8, WoUnsafe, u32> = ptr.restrict();
            let _: MmioPtr<u8, Ro, u32> = ptr.restrict();
            let _: Mmio<u8, u8, Ro, u32> = Mmio::new(ptr);
        }

        // RwUnsafe allows RwUnsafe, WoUnsafe, Ro
        {
            // SAFETY: `raw` points to live, 4-byte-aligned `UnsafeCell` storage.
            let ptr = unsafe { MmioPtr::<u8, RwUnsafe, u32>::new(raw) };
            let _: MmioPtr<u8, RwUnsafe, u32> = ptr.restrict();
            let _: MmioPtr<u8, WoUnsafe, u32> = ptr.restrict();
            let _: MmioPtr<u8, Ro, u32> = ptr.restrict();
            let _: Mmio<u8, u8, Ro, u32> = Mmio::new(ptr);
        }
    }

    #[test]
    fn scaled_mmio_ptr_is_send_sync_copy() {
        fn assert_send_sync_copy_debug<T: Send + Sync + Copy + core::fmt::Debug>() {}
        assert_send_sync_copy_debug::<MmioPtr<u8, RwSafe, u32>>();
        assert_send_sync_copy_debug::<MmioBank<u8, u32>>();
    }

    #[test]
    fn widens_to_conversions() {
        assert_eq!(<u8 as WidensTo<u8>>::widen_to(0xab), 0xab);
        assert_eq!(<u8 as WidensTo<u8>>::truncate_from(0xab), 0xab);

        assert_eq!(<u8 as WidensTo<u16>>::widen_to(0xab), 0x00ab);
        assert_eq!(<u8 as WidensTo<u16>>::truncate_from(0xcdab), 0xab);

        assert_eq!(<u8 as WidensTo<u32>>::widen_to(0xab), 0x0000_00ab);
        assert_eq!(<u8 as WidensTo<u32>>::truncate_from(0xdead_beab), 0xab);

        assert_eq!(<u8 as WidensTo<u64>>::widen_to(0xab), 0x0000_0000_0000_00ab);
        assert_eq!(<u8 as WidensTo<u64>>::truncate_from(0x1122_3344_5566_77ab), 0xab);

        assert_eq!(<u16 as WidensTo<u16>>::widen_to(0x1234), 0x1234);
        assert_eq!(<u16 as WidensTo<u16>>::truncate_from(0x1234), 0x1234);

        assert_eq!(<u16 as WidensTo<u32>>::widen_to(0x1234), 0x0000_1234);
        assert_eq!(<u16 as WidensTo<u32>>::truncate_from(0xabcd_1234), 0x1234);

        assert_eq!(<u16 as WidensTo<u64>>::widen_to(0x1234), 0x0000_0000_0000_1234);
        assert_eq!(<u16 as WidensTo<u64>>::truncate_from(0x1122_3344_5566_1234), 0x1234);

        assert_eq!(<u32 as WidensTo<u32>>::widen_to(0x1234_5678), 0x1234_5678);
        assert_eq!(<u32 as WidensTo<u32>>::truncate_from(0x1234_5678), 0x1234_5678);

        assert_eq!(<u32 as WidensTo<u64>>::widen_to(0x1234_5678), 0x0000_0000_1234_5678);
        assert_eq!(<u32 as WidensTo<u64>>::truncate_from(0xabcd_ef01_1234_5678), 0x1234_5678);

        assert_eq!(<u64 as WidensTo<u64>>::widen_to(0x1122_3344_5566_7788), 0x1122_3344_5566_7788);
        assert_eq!(
            <u64 as WidensTo<u64>>::truncate_from(0x1122_3344_5566_7788),
            0x1122_3344_5566_7788
        );

        // Blanket reflexive `T: WidensTo<T>` works for arbitrary types and
        // lets generic unscaled callers omit `WidensTo` bounds.
        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        struct CustomWord(u32);
        assert_eq!(<CustomWord as WidensTo<CustomWord>>::widen_to(CustomWord(7)), CustomWord(7));
        assert_eq!(
            <CustomWord as WidensTo<CustomWord>>::truncate_from(CustomWord(7)),
            CustomWord(7)
        );
        struct GenericBank<Base>(MmioBank<Base>);
        impl<Base: Copy> GenericBank<Base> {
            unsafe fn new(base: usize, size: usize) -> Self {
                // SAFETY: Forwarded to caller.
                Self(unsafe { MmioBank::new(base, size) })
            }
        }
        let data = [CustomWord(1)];
        // SAFETY: `data` is a live local array.
        let bank = unsafe {
            GenericBank::<CustomWord>::new(data.as_ptr().expose_provenance(), size_of_val(&data))
        };
        assert_eq!(bank.0.base(), data.as_ptr().addr());
    }
}
