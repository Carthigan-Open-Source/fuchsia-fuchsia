// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.
use crate::register::{
    IndexedRegister, IndexedRegisterProxy, IndexedRegisterProxyMut, ReadableIndexedRegister,
    ReadableRegister, Register, RegisterProxy, RegisterProxyMut, WritableIndexedRegister,
    WritableRegister,
};
use core::fmt::{Debug, Display};
use core::ops::{BitAnd, BitOr, Not};
use zerocopy::byteorder::{ByteOrder, U16, U32, U64};

/// An error which may be encountered when performing operations on an MMIO region.
#[derive(Copy, Clone, PartialEq, Eq, Debug, thiserror::Error)]
pub enum MmioError {
    /// An operation was attempted outside the bounds of an MMIO region.
    #[error("An MMIO operation was out of range")]
    OutOfRange,
    /// An operation would be unaligned for the operand type at the given offset into the MMIO
    /// region.
    #[error("An MMIO operation was unaligned")]
    Unaligned,
}

/// An `Mmio` implementation provides access to an MMIO region.
///
/// # Device memory
/// For implementations that provide access to device memory, all memory must be accessed with
/// volatile semantics. I/O instructions should not be coalesced or cached and should occur in
/// program order.
///
/// Implementations are not required to provide any ordering guarantees between device memory
/// access and other instructions. Furthermore there is no guarantee that any side-effects are
/// visible to subsequent operations.
///
/// Callers who need guarantees around instruction ordering and side-effect visibility should
/// insert the appropriate compiler fences and/or memory barriers.
///
/// # Safety
/// Implementations of `Mmio` are required to be safe in a Rust sense, however loads may have
/// side-effects and device memory may change outside of the control of the host.
///
/// # Offsets, Alignment and Capacity
/// Mmio implementations provide access to device memory via offsets, not addresses. There are no
/// requirements on the alignment of offset `0`.
///
/// When using the load and store operations, callers are required to provide offsets representing
/// locations that are suitably aligned and fully within bounds of the location. Failure to do so
/// does not cause any safety issues, but may result in errors for the checked loads and stores, or
/// panics for the non-checked variants.
///
/// If these guarantees can't be provided statically for a given use case, the following functions
/// can be used to ensure these requirements:
///
/// - [MmioExt::check_aligned_for<T>]: returns an [MmioError::Unaligned] error if the given offset is
///   not suitably aligned.
/// - [MmioExt::check_capacity_for<T>]: returns an [MmioError::OutOfRange] error if there is not
///   sufficient capacity at the given offset.
/// - [MmioExt::check_suitable_for<T>]: returns an [MmioError] if there is not sufficient capacity at
///   the given offset or it is not suitably aligned.
///
/// # Dyn Compatibility
/// This trait is dyn compatible. See the [MmioExt] trait for useful utilities that extend this
/// trait.
pub trait Mmio {
    /// Returns the size in bytes of this MMIO region.
    fn len(&self) -> usize;

    /// Returns true if the MMIO region has a length of 0.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Computes the first offset within this region that is aligned to `align`.
    ///
    /// See the trait-level documentation for more information on offsets and alignment.
    ///
    /// # Panics
    /// If `align` is not a power of 2.
    fn align_offset(&self, align: usize) -> usize;

    /// Loads one byte from this MMIO region at the given offset.
    ///
    /// See the trait-level documentation for information about offset requirements.
    ///
    /// # Errors
    /// - [MmioError::OutOfRange]: if the load would exceed the bounds of this MMIO region.
    fn try_load8(&self, offset: usize) -> Result<u8, MmioError>;

    /// Loads one byte from this MMIO region at the given offset.
    ///
    /// See the trait-level documentation for information about offset requirements.
    ///
    /// # Panics
    /// - If the load would exceed the bounds of this MMIO region.
    ///
    /// See [Mmio::try_load8] for a non-panicking version.
    fn load8(&self, offset: usize) -> u8 {
        self.try_load8(offset).unwrap()
    }

    /// Loads two bytes from this MMIO region at the given offset.
    ///
    /// See the trait-level documentation for information about offset requirements.
    ///
    /// # Errors
    /// - [MmioError::OutOfRange]: if the load would exceed the bounds of this MMIO region.
    /// - [MmioError::Unaligned]: if the offset is not suitably aligned.
    fn try_load16(&self, offset: usize) -> Result<u16, MmioError>;

    /// Loads two bytes from this MMIO region at the given offset.
    ///
    /// See the trait-level documentation for information about offset requirements.
    ///
    /// # Panics
    /// - If the load would exceed the bounds of this MMIO region.
    /// - If the offset is not suitably aligned.
    ///
    /// See [Mmio::try_load16] for a non-panicking version.
    fn load16(&self, offset: usize) -> u16 {
        self.try_load16(offset).unwrap()
    }

    /// Loads four bytes from this MMIO region at the given offset.
    ///
    /// See the trait-level documentation for information about offset requirements.
    ///
    /// # Errors
    /// - [MmioError::OutOfRange]: if the load would exceed the bounds of this MMIO region.
    /// - [MmioError::Unaligned]: if the offset is not suitably aligned.
    fn try_load32(&self, offset: usize) -> Result<u32, MmioError>;

    /// Loads four bytes from this MMIO region at the given offset.
    ///
    /// See the trait-level documentation for information about offset requirements.
    ///
    /// # Panics
    /// - If the load would exceed the bounds of this MMIO region.
    /// - If the offset is not suitably aligned.
    ///
    /// See [Mmio::try_load32] for a non-panicking version.
    fn load32(&self, offset: usize) -> u32 {
        self.try_load32(offset).unwrap()
    }

    /// Loads eight bytes from this MMIO region at the given offset.
    ///
    /// See the trait-level documentation for information about offset requirements.
    ///
    /// # Errors
    /// - [MmioError::OutOfRange]: if the load would exceed the bounds of this MMIO region.
    /// - [MmioError::Unaligned]: if the offset is not suitably aligned.
    fn try_load64(&self, offset: usize) -> Result<u64, MmioError>;

    /// Loads eight bytes from this MMIO region at the given offset.
    ///
    /// See the trait-level documentation for information about offset requirements.
    ///
    /// # Panics
    /// - If the load would exceed the bounds of this MMIO region.
    /// - If the offset is not suitably aligned.
    ///
    /// See [Mmio::try_load64] for a non-panicking version.
    fn load64(&self, offset: usize) -> u64 {
        self.try_load64(offset).unwrap()
    }

    /// Stores one byte to this MMIO region at the given offset.
    ///
    /// See the trait-level documentation for information about offset requirements.
    ///
    /// # Errors
    /// - [MmioError::OutOfRange]: if the store would exceed the bounds of this MMIO region.
    fn try_store8(&mut self, offset: usize, value: u8) -> Result<(), MmioError>;

    /// Stores one byte to this MMIO region at the given offset.
    ///
    /// See the trait-level documentation for information about offset requirements.
    ///
    /// # Panics
    /// - If the store would exceed the bounds of this MMIO region.
    ///
    /// See [Mmio::try_store8] for a non-panicking version.
    fn store8(&mut self, offset: usize, value: u8) {
        self.try_store8(offset, value).unwrap();
    }

    /// Stores two bytes to this MMIO region at the given offset.
    ///
    /// See the trait-level documentation for information about offset requirements.
    ///
    /// # Errors
    /// - [MmioError::OutOfRange]: if the store would exceed the bounds of this MMIO region.
    /// - [MmioError::Unaligned]: if the offset is not suitably aligned.
    fn try_store16(&mut self, offset: usize, value: u16) -> Result<(), MmioError>;

    /// Stores two bytes to this MMIO region at the given offset.
    ///
    /// See the trait-level documentation for information about offset requirements.
    ///
    /// # Panics
    /// - If the store would exceed the bounds of this MMIO region.
    /// - If the offset is not suitably aligned.
    ///
    /// See [Mmio::try_store16] for a non-panicking version.
    fn store16(&mut self, offset: usize, value: u16) {
        self.try_store16(offset, value).unwrap();
    }

    /// Stores four bytes to this MMIO region at the given offset.
    ///
    /// See the trait-level documentation for information about offset requirements.
    ///
    /// # Errors
    /// - [MmioError::OutOfRange]: if the store would exceed the bounds of this MMIO region.
    /// - [MmioError::Unaligned]: if the offset is not suitably aligned.
    fn try_store32(&mut self, offset: usize, value: u32) -> Result<(), MmioError>;

    /// Stores four bytes to this MMIO region at the given offset.
    ///
    /// See the trait-level documentation for information about offset requirements.
    ///
    /// # Panics
    /// - If the store would exceed the bounds of this MMIO region.
    /// - If the offset is not suitably aligned.
    ///
    /// See [Mmio::try_store32] for a non-panicking version.
    fn store32(&mut self, offset: usize, value: u32) {
        self.try_store32(offset, value).unwrap();
    }

    /// Stores eight bytes to this MMIO region at the given offset.
    ///
    /// See the trait-level documentation for information about offset requirements.
    ///
    /// # Errors
    /// - [MmioError::OutOfRange]: if the store would exceed the bounds of this MMIO region.
    /// - [MmioError::Unaligned]: if the offset is not suitably aligned.
    fn try_store64(&mut self, offset: usize, value: u64) -> Result<(), MmioError>;

    /// Stores eight bytes to this MMIO region at the given offset.
    ///
    /// See the trait-level documentation for information about offset requirements.
    ///
    /// # Panics
    /// - If the store would exceed the bounds of this MMIO region.
    /// - If the offset is not suitably aligned.
    ///
    /// See [Mmio::try_store64] for a non-panicking version.
    fn store64(&mut self, offset: usize, value: u64) {
        self.try_store64(offset, value).unwrap();
    }

    /// Issues a memory write barrier.  It is guaranteed that all stores preceding this barrier will
    /// appear to have happened before all stores following this barrier.
    ///
    /// Accesses to a single peripheral mapped as Device-nGnRE (`zx::CachePolicy::UnCachedDevice`)
    /// on AArch64 already stay in program order without a barrier; use `write_barrier` to order
    /// prior normal-memory stores (such as coherent or uncached DMA descriptors) before an MMIO
    /// store.
    ///
    /// On AArch64, device memory mapped as Device-nGnRE (`zx::CachePolicy::UnCachedDevice`)
    /// permits early write acknowledgement. This means that this barrier may complete before the
    /// store physically reaches the target peripheral (register block). If a later access to a
    /// different peripheral depends on the store, rather than relying on this barrier alone,
    /// callers must load from the peripheral that was stored to and call [`Mmio::read_barrier`]
    /// ([`MmioExt::read_back`] does both) before the later access. The load will return only after
    /// the peripheral has received the stores issued prior to it, and the read barrier makes the
    /// later access wait for it.
    ///
    /// The load must target the peripheral that received the stores and a register whose read has
    /// no side effects (not a clear-on-read status register or a FIFO). The two peripherals can
    /// belong to the same driver. For example, a driver writes a firmware image to a PHY SRAM
    /// region and then clears a mode bit in another register block. Without a read-back from the
    /// SRAM region, the mode-bit store can arrive first and the tail of the image is lost.
    fn write_barrier(&self);

    /// Issues a memory read barrier. It is guaranteed that all loads preceding this barrier will
    /// complete before any loads or stores following this barrier execute.
    ///
    /// Use this in two situations:
    /// - After loading a device register that publishes the state of memory written by the device
    ///   (such as a doorbell or completion status register) and before loading or storing to that
    ///   memory.
    /// - After reading back from a peripheral that was stored to, because the load returns only
    ///   after that peripheral has received the prior stores, and before a dependent load or store
    ///   to a different peripheral (see [`MmioExt::read_back`] and [`Mmio::write_barrier`]).
    ///
    /// The default implementation issues the architecture's read barrier; implementations that
    /// wrap another `Mmio` should forward to it.
    fn read_barrier(&self) {
        crate::arch::read_barrier();
    }
}

/// An MMIO region from which ownership of disjoint sub-regions can be split off.
pub trait MmioSplit: Mmio + Sized {
    /// Splits this Mmio region into two at the given mid-point and returns the left-hand-side.
    /// This MMIO region's bounds are updated to contain only the right-hand-side.
    ///
    /// # Errors
    /// - [MmioError::OutOfRange]: if `mid > self.len()`.
    fn try_split_off(&mut self, mid: usize) -> Result<Self, MmioError>;

    /// Splits this MMIO region into two at the given mid-point and returns the left-hand-side.
    /// This MMIO region's bounds are updated to contain only the right-hand-side.
    ///
    /// # Panics
    /// - If `mid > self.len()`.
    fn split_off(&mut self, mid: usize) -> Self {
        self.try_split_off(mid).unwrap()
    }
}

/// Implemented for the fundamental types supported by all [Mmio] implementations.
///
/// This is a sealed trait, implemented for the primitive types `u8`, `u16`, `u32`, `u64`, and the
/// byte-order-aware [`zerocopy::byteorder`] types [`U16`], [`U32`], and [`U64`].
pub trait MmioOperand:
    BitAnd<Output = Self>
    + BitOr<Output = Self>
    + Not<Output = Self>
    + sealed::MmioOperand
    + PartialEq
    + Copy
    + Debug
    + Display
    + Sized
{
    /// Loads a value of the this type from the MMIO region at the given offset.
    ///
    /// # Errors
    /// - [MmioError::OutOfRange]: if the load would exceed the bounds of this MMIO region.
    /// - [MmioError::Unaligned]: if the offset is not suitably aligned.
    fn try_load<M: Mmio + ?Sized>(mmio: &M, offset: usize) -> Result<Self, MmioError>;

    /// Stores a value of this type to the MMIO region at the given offset.
    ///
    /// # Errors
    /// - [MmioError::OutOfRange]: if the store would exceed the bounds of this MMIO region.
    /// - [MmioError::Unaligned: if the offset is not suitably aligned.
    fn try_store<M: Mmio + ?Sized>(
        mmio: &mut M,
        offset: usize,
        value: Self,
    ) -> Result<(), MmioError>;
}

mod sealed {
    use zerocopy::byteorder::{ByteOrder, U16, U32, U64};

    /// Internal sealed MmioOperand trait as the types implementing this must match the types in
    /// the loadn/storen trait methods.
    pub trait MmioOperand {}

    impl MmioOperand for u8 {}
    impl MmioOperand for u16 {}
    impl MmioOperand for u32 {}
    impl MmioOperand for u64 {}
    impl<O: ByteOrder> MmioOperand for U16<O> {}
    impl<O: ByteOrder> MmioOperand for U32<O> {}
    impl<O: ByteOrder> MmioOperand for U64<O> {}
}

impl MmioOperand for u8 {
    fn try_load<M: Mmio + ?Sized>(mmio: &M, offset: usize) -> Result<Self, MmioError> {
        mmio.try_load8(offset)
    }

    fn try_store<M: Mmio + ?Sized>(
        mmio: &mut M,
        offset: usize,
        value: Self,
    ) -> Result<(), MmioError> {
        mmio.try_store8(offset, value)
    }
}

impl MmioOperand for u16 {
    fn try_load<M: Mmio + ?Sized>(mmio: &M, offset: usize) -> Result<Self, MmioError> {
        mmio.try_load16(offset)
    }

    fn try_store<M: Mmio + ?Sized>(
        mmio: &mut M,
        offset: usize,
        value: Self,
    ) -> Result<(), MmioError> {
        mmio.try_store16(offset, value)
    }
}

impl MmioOperand for u32 {
    fn try_load<M: Mmio + ?Sized>(mmio: &M, offset: usize) -> Result<Self, MmioError> {
        mmio.try_load32(offset)
    }

    fn try_store<M: Mmio + ?Sized>(
        mmio: &mut M,
        offset: usize,
        value: Self,
    ) -> Result<(), MmioError> {
        mmio.try_store32(offset, value)
    }
}

impl MmioOperand for u64 {
    fn try_load<M: Mmio + ?Sized>(mmio: &M, offset: usize) -> Result<Self, MmioError> {
        mmio.try_load64(offset)
    }

    fn try_store<M: Mmio + ?Sized>(
        mmio: &mut M,
        offset: usize,
        value: Self,
    ) -> Result<(), MmioError> {
        mmio.try_store64(offset, value)
    }
}

impl<O: ByteOrder> MmioOperand for U16<O> {
    fn try_load<M: Mmio + ?Sized>(mmio: &M, offset: usize) -> Result<Self, MmioError> {
        mmio.try_load16(offset).map(|v| Self::from_bytes(v.to_ne_bytes()))
    }

    fn try_store<M: Mmio + ?Sized>(
        mmio: &mut M,
        offset: usize,
        value: Self,
    ) -> Result<(), MmioError> {
        mmio.try_store16(offset, u16::from_ne_bytes(value.to_bytes()))
    }
}

impl<O: ByteOrder> MmioOperand for U32<O> {
    fn try_load<M: Mmio + ?Sized>(mmio: &M, offset: usize) -> Result<Self, MmioError> {
        mmio.try_load32(offset).map(|v| Self::from_bytes(v.to_ne_bytes()))
    }

    fn try_store<M: Mmio + ?Sized>(
        mmio: &mut M,
        offset: usize,
        value: Self,
    ) -> Result<(), MmioError> {
        mmio.try_store32(offset, u32::from_ne_bytes(value.to_bytes()))
    }
}

impl<O: ByteOrder> MmioOperand for U64<O> {
    fn try_load<M: Mmio + ?Sized>(mmio: &M, offset: usize) -> Result<Self, MmioError> {
        mmio.try_load64(offset).map(|v| Self::from_bytes(v.to_ne_bytes()))
    }

    fn try_store<M: Mmio + ?Sized>(
        mmio: &mut M,
        offset: usize,
        value: Self,
    ) -> Result<(), MmioError> {
        mmio.try_store64(offset, u64::from_ne_bytes(value.to_bytes()))
    }
}

/// This trait extends [Mmio] with some useful utilities. There is a blanket implementation for all
/// types implementing [Mmio].
///
/// Functions may go into this trait instead of [Mmio] if any of the following is true:
/// - their behavior shouldn't differ across Mmio implementations
/// - they would make Mmio not dyn compatible
/// - they would introduce an unnecessary burden on [Mmio] implementers
pub trait MmioExt: Mmio {
    /// Check that the given offset into this MMIO region would be suitable aligned for type `T`.
    /// There is no guarantee that this offset is within the bounds of the MMIO region or that
    /// there would be sufficient capacity to hold a `T` at that offset. See
    /// [MmioExt::check_suitable_for].
    ///
    /// Returns [MmioError::Unaligned] if the offset os not suitably aligned.
    fn check_aligned_for<T>(&self, offset: usize) -> Result<(), MmioError> {
        let align = align_of::<T>();
        let align_offset = self.align_offset(align);
        // An offset is aligned if (offset = align_offset + i * align) for some i.
        if offset.wrapping_sub(align_offset).is_multiple_of(align) {
            Ok(())
        } else {
            Err(MmioError::Unaligned)
        }
    }

    /// Checks that the given offset into this MMIO region has sufficient capacity to hold a value
    /// of type `T`. There is no guarantee that the offset is suitably aligned. See
    /// [MmioExt::check_capacity_for].
    fn check_capacity_for<T>(&self, offset: usize) -> Result<(), MmioError> {
        let capacity_at_offset = self.len().checked_sub(offset).ok_or(MmioError::OutOfRange)?;
        if capacity_at_offset >= size_of::<T>() { Ok(()) } else { Err(MmioError::OutOfRange) }
    }

    /// Checks that the given offset into this MMIO rgion is suitably aligned and has sufficient
    /// capacity for a value of type `T`.
    fn check_suitable_for<T>(&self, offset: usize) -> Result<(), MmioError> {
        self.check_aligned_for::<T>(offset)?;
        self.check_capacity_for::<T>(offset)?;
        Ok(())
    }

    /// Loads an [MmioOperand] from the MMIO region at the given offset.
    ///
    /// # Errors
    /// - [MmioError::OutOfRange]: if the load would exceed the bounds of this MMIO region.
    /// - [MmioError::Unaligned]: if the offset is not suitably aligned.
    fn try_load<T: MmioOperand>(&self, offset: usize) -> Result<T, MmioError> {
        T::try_load(self, offset)
    }

    /// Loads an [MmioOperand] from the MMIO region at the given offset.
    ///
    /// # Panics
    /// If `self.check_suitable_for::<T>(offset)` would fail.
    ///
    /// See [MmioExt::try_load] for a non-panicking version.
    fn load<T: MmioOperand>(&self, offset: usize) -> T {
        self.try_load(offset).unwrap()
    }

    /// Loads an [MmioOperand] from the MMIO region at the given offset and then issues
    /// [`Mmio::read_barrier`], returning the loaded value.
    ///
    /// Use this after stores to one peripheral (register block) when the next access goes to a
    /// different peripheral and depends on those stores having arrived. On AArch64, Device-nGnRE
    /// keeps accesses to one peripheral in order, but early write acknowledgement lets an access
    /// to a second peripheral overtake stores still in flight to the first. The read-back returns
    /// only after this peripheral has received the stores, and [`Mmio::read_barrier`] makes later
    /// accesses wait for it.
    ///
    /// See [`Mmio::write_barrier`] for what register to read back and an example.
    ///
    /// # Errors
    /// - [MmioError::OutOfRange]: if the load would exceed the bounds of this MMIO region.
    /// - [MmioError::Unaligned]: if the offset is not suitably aligned.
    fn try_read_back<T: MmioOperand>(&self, offset: usize) -> Result<T, MmioError> {
        let value = self.try_load::<T>(offset)?;
        self.read_barrier();
        Ok(value)
    }

    /// Loads an [MmioOperand] from the MMIO region at the given offset and then issues
    /// [`Mmio::read_barrier`], returning the loaded value.
    ///
    /// # Panics
    /// If `self.check_suitable_for::<T>(offset)` would fail.
    ///
    /// See [MmioExt::try_read_back] for when to use this and a non-panicking version.
    fn read_back<T: MmioOperand>(&self, offset: usize) -> T {
        self.try_read_back(offset).unwrap()
    }

    /// Stores an [MmioOperand] to the MMIO region at the given offset.
    ///
    /// # Errors
    /// - [MmioError::OutOfRange]: if the store would exceed the bounds of this MMIO region.
    /// - [MmioError::Unaligned]: if the offset is not suitably aligned.
    fn try_store<T: MmioOperand>(&mut self, offset: usize, value: T) -> Result<(), MmioError> {
        T::try_store(self, offset, value)
    }

    /// Stores an [MmioOperand] to the MMIO region at the given offset.
    ///
    /// # Panics
    /// If `self.check_suitable_for::<T>(offset)` would fail.
    ///
    /// See [MmioExt::try_store] for a non-panicking version.
    fn store<T: MmioOperand>(&mut self, offset: usize, value: T) {
        self.try_store(offset, value).unwrap()
    }

    /// Loads an [MmioOperand] value from an MMIO region at the given offset, returning only the bits
    /// set in the given mask.
    ///
    /// # Errors
    /// - [MmioError::OutOfRange]: if the load would exceed the bounds of this MMIO region.
    /// - [MmioError::Unaligned]: if the offset is not suitably aligned.
    fn try_masked_load<T: MmioOperand>(&self, offset: usize, mask: T) -> Result<T, MmioError> {
        self.try_load::<T>(offset).map(|v| v & mask)
    }

    /// Loads an [MmioOperand] value from an MMIO region at the given offset, returning only the bits
    /// set in the given mask.
    ///
    /// # Panics
    /// If `self.check_suitable_for::<T>(offset)` would fail.
    ///
    /// See [MmioExt::try_masked_load] for a non-panicking version.
    fn masked_load<T: MmioOperand>(&self, offset: usize, mask: T) -> T {
        self.try_masked_load::<T>(offset, mask).unwrap()
    }

    /// Updates the value in the MMIO region at the given offset, only modifying the bits set in
    /// the given mask.
    ///
    /// This operation performs a read-modify-write in order to only modify the bits matching the
    /// mask. As this is performed as a load from device memory followed by a store to device
    /// memory, the device may change state in between these operations.
    ///
    /// Callers must ensure that the this sequence of operations is valid for the device they're
    /// accessing and their use case.
    ///
    /// # Errors
    /// - [MmioError::OutOfRange]: if the load would exceed the bounds of this MMIO region.
    /// - [MmioError::Unaligned]: if the offset is not suitably aligned.
    fn try_masked_modify<T: MmioOperand>(
        &mut self,
        offset: usize,
        mask: T,
        value: T,
    ) -> Result<(), MmioError> {
        let current = self.try_load::<T>(offset)?;
        let unchanged_bits = current & !mask;
        let changed_bits = value & mask;
        self.try_store(offset, unchanged_bits | changed_bits)
    }

    /// Updates the value in the MMIO region at the given offset, only modifying the bits set in
    /// the given mask.
    ///
    /// This operation performs a read-modify-write in order to only modify the bits matching the
    /// mask. As this is performed as a load from device memory followed by a store to device
    /// memory, the device may change state in between these operations.
    ///
    /// Callers must ensure that the this sequence of operations is valid for the device they're
    /// accessing and their use case.
    ///
    /// # Panics
    ///
    /// If `self.check_suitable_for::<T>(offset)` would fail.
    ///
    /// See [MmioExt::try_masked_modify] for a non-panicking version.
    fn masked_modify<T: MmioOperand>(&mut self, offset: usize, mask: T, value: T) {
        self.try_masked_modify(offset, mask, value).unwrap()
    }

    /// Reads a [`ReadableRegister`] from the MMIO region.
    fn read_reg<R: ReadableRegister>(&self) -> R {
        R::read(self)
    }

    /// Writes a [`WritableRegister`] to the MMIO region.
    fn write_reg<R: WritableRegister>(&mut self, reg: R) {
        reg.write(self)
    }

    /// Reads a [`Register`] from the MMIO region, updates it with the given function, and writes it
    /// back.
    fn update_reg<R: ReadableRegister + WritableRegister, F>(&mut self, f: F)
    where
        F: FnOnce(&mut R),
    {
        let mut reg = self.read_reg::<R>();
        f(&mut reg);
        self.write_reg(reg);
    }

    /// Reads a [`ReadableIndexedRegister`] from the MMIO region at the given index.
    fn read_index_reg<R: ReadableIndexedRegister>(&self, index: usize) -> R {
        R::read_index(self, index)
    }

    /// Writes a [`WritableIndexedRegister`] to the MMIO region at the given index.
    fn write_index_reg<R: WritableIndexedRegister>(&mut self, index: usize, reg: R) {
        reg.write_index(self, index)
    }

    /// Reads an [`IndexedRegister`] from the MMIO region at the given index, updates it with the
    /// given function, and writes it back.
    fn update_index_reg<R: ReadableIndexedRegister + WritableIndexedRegister, F>(
        &mut self,
        index: usize,
        f: F,
    ) where
        F: FnOnce(&mut R),
    {
        let mut reg = self.read_index_reg::<R>(index);
        f(&mut reg);
        self.write_index_reg(index, reg);
    }

    /// Returns a [`RegisterProxy`] to ergonomically read a single `Register`.
    fn reg<R: Register>(&self) -> RegisterProxy<'_, Self, R> {
        RegisterProxy::new(self)
    }

    /// Returns a [`RegisterProxyMut`] to ergonomically mutate a single `Register`.
    fn reg_mut<R: Register>(&mut self) -> RegisterProxyMut<'_, Self, R> {
        RegisterProxyMut::new(self)
    }

    /// Returns an [`IndexedRegisterProxy`] to ergonomically read a single `IndexedRegister`.
    fn indexed_reg<R: IndexedRegister>(&self) -> IndexedRegisterProxy<'_, Self, R> {
        IndexedRegisterProxy::new(self)
    }

    /// Returns an [`IndexedRegisterProxyMut`] to ergonomically mutate a single `IndexedRegister`.
    fn indexed_reg_mut<R: IndexedRegister>(&mut self) -> IndexedRegisterProxyMut<'_, Self, R> {
        IndexedRegisterProxyMut::new(self)
    }
}

impl<M: Mmio + ?Sized> MmioExt for M {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::Memory;
    use core::cell::RefCell;
    use core::mem::MaybeUninit;
    use zerocopy::byteorder::{big_endian as be, little_endian as le};

    #[test]
    fn test_read_back() {
        #[derive(Debug, PartialEq, Eq)]
        enum Op {
            Load32(usize),
            Store32(usize, u32),
            ReadBarrier,
        }
        struct FakeMmio(RefCell<Vec<Op>>);
        impl Mmio for FakeMmio {
            fn len(&self) -> usize {
                8
            }
            fn align_offset(&self, _: usize) -> usize {
                0
            }
            fn try_load32(&self, offset: usize) -> Result<u32, MmioError> {
                self.check_suitable_for::<u32>(offset)?;
                self.0.borrow_mut().push(Op::Load32(offset));
                Ok(0x1234_5678)
            }
            fn read_barrier(&self) {
                self.0.borrow_mut().push(Op::ReadBarrier);
            }
            fn try_load8(&self, _: usize) -> Result<u8, MmioError> {
                unreachable!()
            }
            fn try_load16(&self, _: usize) -> Result<u16, MmioError> {
                unreachable!()
            }
            fn try_load64(&self, _: usize) -> Result<u64, MmioError> {
                unreachable!()
            }
            fn try_store8(&mut self, _: usize, _: u8) -> Result<(), MmioError> {
                unreachable!()
            }
            fn try_store16(&mut self, _: usize, _: u16) -> Result<(), MmioError> {
                unreachable!()
            }
            fn try_store32(&mut self, offset: usize, value: u32) -> Result<(), MmioError> {
                self.check_suitable_for::<u32>(offset)?;
                self.0.borrow_mut().push(Op::Store32(offset, value));
                Ok(())
            }
            fn try_store64(&mut self, _: usize, _: u64) -> Result<(), MmioError> {
                unreachable!()
            }
            fn write_barrier(&self) {
                unreachable!()
            }
        }

        let mut mmio = FakeMmio(RefCell::new(Vec::new()));
        mmio.store32(0, 0xaaaa_bbbb);
        assert_eq!(mmio.read_back::<u32>(0), 0x1234_5678);
        mmio.store32(4, 0xcccc_dddd);
        assert_eq!(
            *mmio.0.borrow(),
            [
                Op::Store32(0, 0xaaaa_bbbb),
                Op::Load32(0),
                Op::ReadBarrier,
                Op::Store32(4, 0xcccc_dddd)
            ]
        );

        mmio.0.borrow_mut().clear();
        assert_eq!(mmio.try_read_back::<u32>(2), Err(MmioError::Unaligned));
        assert_eq!(mmio.try_read_back::<u32>(8), Err(MmioError::OutOfRange));
        assert!(mmio.0.borrow().is_empty());

        let dyn_mmio: &dyn Mmio = &mmio;
        assert_eq!(dyn_mmio.read_back::<u32>(4), 0x1234_5678);
        assert_eq!(*mmio.0.borrow(), [Op::Load32(4), Op::ReadBarrier]);
    }

    #[test]
    fn test_byteorder_operands() {
        let mut mem = MaybeUninit::<[u64; 4]>::zeroed();
        let mut mmio = Memory::borrow_uninit(&mut mem);

        mmio.store(0, be::U16::new(0x1234));
        assert_eq!(mmio.load16(0), u16::from_be(0x1234));
        assert_eq!(mmio.load::<be::U16>(0).get(), 0x1234);

        mmio.store(2, le::U16::new(0x5678));
        assert_eq!(mmio.load16(2), u16::from_le(0x5678));
        assert_eq!(mmio.load::<le::U16>(2).get(), 0x5678);

        mmio.store(4, be::U32::new(0x1234_5678));
        assert_eq!(mmio.load32(4), u32::from_be(0x1234_5678));
        assert_eq!(mmio.load::<be::U32>(4).get(), 0x1234_5678);

        mmio.store(8, le::U32::new(0x9abc_def0));
        assert_eq!(mmio.load32(8), u32::from_le(0x9abc_def0));
        assert_eq!(mmio.load::<le::U32>(8).get(), 0x9abc_def0);

        mmio.store(16, be::U64::new(0x0123_4567_89ab_cdef));
        assert_eq!(mmio.load64(16), u64::from_be(0x0123_4567_89ab_cdef));
        assert_eq!(mmio.load::<be::U64>(16).get(), 0x0123_4567_89ab_cdef);

        mmio.store(24, le::U64::new(0xfedc_ba98_7654_3210));
        assert_eq!(mmio.load64(24), u64::from_le(0xfedc_ba98_7654_3210));
        assert_eq!(mmio.load::<le::U64>(24).get(), 0xfedc_ba98_7654_3210);

        assert_eq!(mmio.masked_load(4, be::U32::new(0x00ff_ff00)).get(), 0x0034_5600);
        mmio.masked_modify(4, be::U32::new(0x00ff_0000), be::U32::new(0x00aa_0000));
        assert_eq!(mmio.load::<be::U32>(4).get(), 0x12aa_5678);
    }
}
