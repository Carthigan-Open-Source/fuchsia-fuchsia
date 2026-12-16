// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Shared `impl_bitflags!` macro for Zircon `#[repr(transparent)]` bitmask
//! newtypes (`Rights`, `Signals`, `VmarFlags`, `VmoChildOptions`).

macro_rules! impl_bitflags {
    ($name:ident, $raw:ty, $empty:ident, $all_bits:expr) => {
        const _: () = assert!(core::mem::size_of::<$name>() == core::mem::size_of::<$raw>());
        const _: () = assert!(core::mem::align_of::<$name>() == core::mem::align_of::<$raw>());

        impl $name {
            /// Return an empty bitmask ([`Self::$empty`]).
            #[inline(always)]
            pub const fn empty() -> Self {
                Self::$empty
            }

            /// Construct a bitmask from raw bits, truncating any unknown bits.
            #[inline(always)]
            pub const fn from_bits_truncate(bits: $raw) -> Self {
                Self(bits & ($all_bits))
            }

            /// Construct a bitmask retaining all raw bits verbatim.
            #[inline(always)]
            pub const fn from_bits_retain(bits: $raw) -> Self {
                Self(bits)
            }

            /// Return the underlying raw bitmask.
            #[inline(always)]
            pub const fn bits(self) -> $raw {
                self.0
            }

            /// Return `true` iff no bits are set.
            #[inline(always)]
            pub const fn is_empty(self) -> bool {
                self.0 == 0
            }

            /// Return `true` iff every bit set in `other` is also set in `self`.
            #[inline(always)]
            pub const fn contains(self, other: Self) -> bool {
                (self.0 & other.0) == other.0
            }

            /// Return `true` iff `self` and `other` share at least one bit.
            #[inline(always)]
            pub const fn intersects(self, other: Self) -> bool {
                (self.0 & other.0) != 0
            }

            /// Return the bitwise union of `self` and `other`.
            #[inline(always)]
            pub const fn union(self, other: Self) -> Self {
                Self(self.0 | other.0)
            }

            /// Return the bitwise intersection of `self` and `other`.
            #[inline(always)]
            pub const fn intersection(self, other: Self) -> Self {
                Self(self.0 & other.0)
            }

            /// Return the bits in `self` that are not set in `other`.
            #[inline(always)]
            pub const fn difference(self, other: Self) -> Self {
                Self(self.0 & !other.0)
            }
        }

        impl Default for $name {
            #[inline(always)]
            fn default() -> Self {
                Self::$empty
            }
        }

        impl core::ops::BitOr for $name {
            type Output = Self;

            #[inline(always)]
            fn bitor(self, rhs: Self) -> Self {
                self.union(rhs)
            }
        }

        impl core::ops::BitOrAssign for $name {
            #[inline(always)]
            fn bitor_assign(&mut self, rhs: Self) {
                self.0 |= rhs.0;
            }
        }

        impl core::ops::BitAnd for $name {
            type Output = Self;

            #[inline(always)]
            fn bitand(self, rhs: Self) -> Self {
                self.intersection(rhs)
            }
        }

        impl core::ops::BitAndAssign for $name {
            #[inline(always)]
            fn bitand_assign(&mut self, rhs: Self) {
                self.0 &= rhs.0;
            }
        }

        impl core::ops::BitXor for $name {
            type Output = Self;

            #[inline(always)]
            fn bitxor(self, rhs: Self) -> Self {
                Self(self.0 ^ rhs.0)
            }
        }

        impl core::ops::BitXorAssign for $name {
            #[inline(always)]
            fn bitxor_assign(&mut self, rhs: Self) {
                self.0 ^= rhs.0;
            }
        }

        impl core::ops::Sub for $name {
            type Output = Self;

            #[inline(always)]
            fn sub(self, rhs: Self) -> Self {
                self.difference(rhs)
            }
        }

        impl core::ops::SubAssign for $name {
            #[inline(always)]
            fn sub_assign(&mut self, rhs: Self) {
                self.0 &= !rhs.0;
            }
        }
    };
}

pub(crate) use impl_bitflags;
