// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use super::errors::Errno;
use super::math::round_up_to_increment;
use super::uapi;
use crate::error;
use std::marker::PhantomData;
use std::{fmt, mem, ops};
use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout};
use zx_types::zx_vaddr_t;

#[derive(
    Clone, Copy, Eq, PartialEq, Hash, Ord, PartialOrd, IntoBytes, KnownLayout, FromBytes, Immutable,
)]
#[repr(transparent)]
pub struct UserAddress(u64);

#[derive(
    Clone, Copy, Eq, PartialEq, Hash, Ord, PartialOrd, IntoBytes, KnownLayout, FromBytes, Immutable,
)]
#[repr(transparent)]
pub struct UserAddress32(u32);

impl UserAddress32 {
    const NULL_PTR: u32 = 0;

    pub const NULL: Self = Self(Self::NULL_PTR);
}

impl UserAddress {
    const NULL_PTR: u64 = 0;

    pub const NULL: Self = Self(Self::NULL_PTR);

    // TODO(lindkvist): Remove this in favor of marking the From<u64> trait const once feature is
    // stabilized.
    pub const fn const_from(value: u64) -> Self {
        UserAddress(value)
    }

    pub fn from_ptr(ptr: zx_vaddr_t) -> Self {
        UserAddress(ptr as u64)
    }

    pub fn ptr(&self) -> zx_vaddr_t {
        self.0 as zx_vaddr_t
    }

    pub fn round_up(&self, increment: u64) -> Result<UserAddress, Errno> {
        Ok(UserAddress(round_up_to_increment(self.0 as usize, increment as usize)? as u64))
    }

    pub fn is_aligned(&self, alignment: u64) -> bool {
        self.0 % alignment == 0
    }

    pub fn is_null(&self) -> bool {
        self.0 == UserAddress::NULL_PTR
    }

    pub fn checked_add(&self, rhs: usize) -> Option<UserAddress> {
        self.0.checked_add(rhs as u64).map(UserAddress)
    }

    pub fn checked_add_signed(&self, rhs: isize) -> Option<UserAddress> {
        self.0.checked_add_signed(rhs as i64).map(UserAddress)
    }

    pub fn checked_sub(&self, rhs: usize) -> Option<UserAddress> {
        self.0.checked_sub(rhs as u64).map(UserAddress)
    }

    pub fn saturating_add(&self, rhs: usize) -> Self {
        UserAddress(self.0.saturating_add(rhs as u64))
    }

    pub fn saturating_sub(&self, rhs: usize) -> Self {
        UserAddress(self.0.saturating_sub(rhs as u64))
    }

    pub fn is_lower_32bit(&self) -> bool {
        self.0 < (1 << 32)
    }
}

impl Default for UserAddress {
    fn default() -> Self {
        Self::NULL
    }
}

impl From<u64> for UserAddress {
    fn from(value: u64) -> Self {
        UserAddress(value)
    }
}

impl From<UserAddress> for u64 {
    fn from(value: UserAddress) -> Self {
        value.0
    }
}

impl From<uapi::uaddr> for UserAddress {
    fn from(value: uapi::uaddr) -> Self {
        UserAddress(value.addr)
    }
}

impl From<UserAddress> for uapi::uaddr {
    fn from(value: UserAddress) -> Self {
        Self { addr: value.0 }
    }
}

impl From<uapi::uaddr32> for UserAddress {
    fn from(value: uapi::uaddr32) -> Self {
        UserAddress(value.addr.into())
    }
}

impl TryFrom<UserAddress> for uapi::uaddr32 {
    type Error = ();
    fn try_from(value: UserAddress) -> Result<Self, ()> {
        Ok(Self { addr: value.0.try_into().map_err(|_| ())? })
    }
}

impl range_map::Gap for UserAddress {
    fn measure_gap(&self, other: &Self) -> u64 {
        if self.0 > other.0 { self.0 - other.0 } else { other.0 - self.0 }
    }
}

impl ops::Add<u32> for UserAddress {
    type Output = Result<UserAddress, Errno>;

    fn add(self, rhs: u32) -> Result<UserAddress, Errno> {
        self.checked_add(rhs as usize).map_or_else(|| error!(EFAULT), |res| Ok(res))
    }
}

impl ops::Add<u64> for UserAddress {
    type Output = Result<UserAddress, Errno>;

    fn add(self, rhs: u64) -> Result<UserAddress, Errno> {
        self.checked_add(rhs as usize).map_or_else(|| error!(EFAULT), |res| Ok(res))
    }
}

impl ops::Add<usize> for UserAddress {
    type Output = Result<UserAddress, Errno>;

    fn add(self, rhs: usize) -> Result<UserAddress, Errno> {
        self.checked_add(rhs).map_or_else(|| error!(EFAULT), |res| Ok(res))
    }
}

impl ops::Sub<u32> for UserAddress {
    type Output = Result<UserAddress, Errno>;

    fn sub(self, rhs: u32) -> Result<UserAddress, Errno> {
        self.checked_sub(rhs as usize).map_or_else(|| error!(EFAULT), |res| Ok(res))
    }
}

impl ops::Sub<u64> for UserAddress {
    type Output = Result<UserAddress, Errno>;

    fn sub(self, rhs: u64) -> Result<UserAddress, Errno> {
        self.checked_sub(rhs as usize).map_or_else(|| error!(EFAULT), |res| Ok(res))
    }
}

impl ops::Sub<usize> for UserAddress {
    type Output = Result<UserAddress, Errno>;

    fn sub(self, rhs: usize) -> Result<UserAddress, Errno> {
        self.checked_sub(rhs).map_or_else(|| error!(EFAULT), |res| Ok(res))
    }
}

impl ops::Sub<UserAddress> for UserAddress {
    type Output = usize;

    fn sub(self, rhs: UserAddress) -> usize {
        self.ptr() - rhs.ptr()
    }
}

impl ops::Rem<u64> for UserAddress {
    type Output = u64;

    fn rem(self, rhs: u64) -> Self::Output {
        self.0 % rhs
    }
}

impl fmt::Display for UserAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:#x}", self.0)
    }
}

impl fmt::Debug for UserAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("UserAddress").field(&format_args!("{:#x}", self.0)).finish()
    }
}

impl fmt::Debug for UserAddress32 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("UserAddress32").field(&format_args!("{:#x}", self.0)).finish()
    }
}

impl Default for UserAddress32 {
    fn default() -> Self {
        Self::NULL
    }
}

impl From<u32> for UserAddress32 {
    fn from(value: u32) -> Self {
        UserAddress32(value)
    }
}

impl TryFrom<UserAddress> for UserAddress32 {
    type Error = Errno;
    fn try_from(value: UserAddress) -> Result<Self, Self::Error> {
        match u32::try_from(value.0) {
            Ok(address_value) => Ok(UserAddress32(address_value)),
            Err(_) => error!(EFAULT),
        }
    }
}

impl From<UserAddress32> for UserAddress {
    fn from(value: UserAddress32) -> Self {
        UserAddress(value.0 as u64)
    }
}

#[derive(Eq, PartialEq, Hash, Ord, PartialOrd, IntoBytes, KnownLayout, FromBytes, Immutable)]
#[repr(transparent)]
pub struct UserRef<T> {
    addr: UserAddress,
    phantom: PhantomData<T>,
}

impl<T> UserRef<T> {
    pub fn new(addr: UserAddress) -> Self {
        Self { addr, phantom: PhantomData }
    }

    pub fn addr(&self) -> UserAddress {
        self.addr
    }

    pub fn next(&self) -> Result<UserRef<T>, Errno> {
        self.addr()
            .checked_add(mem::size_of::<T>())
            .map_or_else(|| error!(EFAULT), |res| Ok(Self::new(res)))
    }

    pub fn at(&self, index: usize) -> Result<Self, Errno> {
        let mem_offset = index * mem::size_of::<T>();
        self.addr().checked_add(mem_offset).map_or_else(|| error!(EFAULT), |res| Ok(Self::new(res)))
    }

    pub fn cast<S>(&self) -> UserRef<S> {
        UserRef::<S>::new(self.addr)
    }
}

impl<T> Clone for UserRef<T> {
    fn clone(&self) -> Self {
        Self { addr: self.addr, phantom: Default::default() }
    }
}

impl<T> Copy for UserRef<T> {}

impl<T> Default for UserRef<T> {
    fn default() -> Self {
        Self::new(UserAddress::default())
    }
}

impl<T> From<UserAddress> for UserRef<T> {
    fn from(user_address: UserAddress) -> Self {
        Self::new(user_address)
    }
}

impl<T> From<UserRef<T>> for UserAddress {
    fn from(user: UserRef<T>) -> UserAddress {
        user.addr
    }
}

impl<T> From<uapi::uref<T>> for UserRef<T> {
    fn from(value: uapi::uref<T>) -> Self {
        Self::new(value.addr.into())
    }
}

impl<T> From<UserRef<T>> for uapi::uref<T> {
    fn from(value: UserRef<T>) -> Self {
        uapi::uaddr::from(value.addr).into()
    }
}

impl<T> ops::Deref for UserRef<T> {
    type Target = UserAddress;

    fn deref(&self) -> &UserAddress {
        &self.addr
    }
}

impl<T> fmt::Display for UserRef<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.addr().fmt(f)
    }
}

impl<T> fmt::Debug for UserRef<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "UserRef<{}>({:#x})", std::any::type_name::<T>(), self.addr().ptr())
    }
}

pub trait ArchSpecific {
    fn is_arch32(&self) -> bool;
    fn is_arch64(&self) -> bool {
        !self.is_arch32()
    }
}

pub type LongPtr = UserRef<u64>;
pub type UserCString = UserRef<u8>;
pub type UserCStringPtr = UserRef<UserCString>;

#[cfg(test)]
mod tests {
    use super::{UserAddress, UserRef};

    #[test]
    fn test_into() {
        assert_eq!(UserRef::<u32>::default(), UserAddress::default().into());
        let user_address = UserAddress::from(32);
        assert_eq!(UserRef::<i32>::new(user_address), user_address.into());
    }
}
