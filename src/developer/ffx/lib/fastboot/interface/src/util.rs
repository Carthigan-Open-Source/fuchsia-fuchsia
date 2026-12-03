// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

/// Several methods operate on u64 but need size_of::<u32>()
pub const U32_SIZE: u64 = std::mem::size_of::<u32>() as u64;

/// Try to convert from T to U and log any error.
pub fn convert_log_err<T, U>(val: T) -> Result<U, <U as TryFrom<T>>::Error>
where
    U: TryFrom<T>,
    <U as TryFrom<T>>::Error: std::error::Error,
{
    val.try_into().inspect_err(|e| log::error!("Conversion error: {e}"))
}

/// Chain an arbitrary number of iterators.
#[macro_export]
macro_rules! multi_chain (
    ($datum:expr $(,)?) => {
        $datum
    };
    ($datum_1:expr, $( $data:expr ),+ $(,)? ) => {
        core::iter::chain($datum_1, multi_chain!($($data,)*))
    };
);

pub use multi_chain;

mod private {
    pub trait Sealed {}
}

// TODO(https://fxbug.dev/592331056): Audit the ffx codebase for other gcd/lcm
// users and move these helpers into a shared `ffx/lib/math` library if shared.
/// Unsigned primitive integers supporting [`gcd`] and [`checked_lcm`].
pub(crate) trait UnsignedInt: Copy + Eq + private::Sealed {
    const ZERO: Self;
    fn rem(self, rhs: Self) -> Self;
    fn div(self, rhs: Self) -> Self;
    fn checked_mul(self, rhs: Self) -> Option<Self>;
}

macro_rules! impl_unsigned_int {
    ($($ty:ty),+ $(,)?) => {
        $(
            impl private::Sealed for $ty {}

            impl UnsignedInt for $ty {
                const ZERO: Self = 0;

                fn rem(self, rhs: Self) -> Self {
                    self % rhs
                }

                fn div(self, rhs: Self) -> Self {
                    self / rhs
                }

                fn checked_mul(self, rhs: Self) -> Option<Self> {
                    <$ty>::checked_mul(self, rhs)
                }
            }
        )+
    };
}

impl_unsigned_int!(u8, u16, u32, u64, u128, usize);

/// Computes the greatest common divisor of two unsigned integers using Euclid's algorithm.
pub(crate) fn gcd<T: UnsignedInt>(mut a: T, mut b: T) -> T {
    while b != T::ZERO {
        (a, b) = (b, a.rem(b));
    }
    a
}

/// Computes the least common multiple of two unsigned integers, returning `None` on overflow.
pub(crate) fn checked_lcm<T: UnsignedInt>(a: T, b: T) -> Option<T> {
    if a == T::ZERO || b == T::ZERO { Some(T::ZERO) } else { a.div(gcd(a, b)).checked_mul(b) }
}

#[cfg(test)]
mod test {
    use super::*;

    #[fuchsia::test]
    fn test_gcd() {
        assert_eq!(gcd(0u8, 0), 0);
        assert_eq!(gcd(0u8, 12), 12);
        assert_eq!(gcd(12u8, 0), 12);
        assert_eq!(gcd(17u32, 31), 1);
        assert_eq!(gcd(6144u64, 4096), 2048);
        assert_eq!(gcd(48usize, 18), 6);
    }

    #[fuchsia::test]
    fn test_checked_lcm() {
        assert_eq!(checked_lcm(0u8, 0), Some(0));
        assert_eq!(checked_lcm(0u32, 4096), Some(0));
        assert_eq!(checked_lcm(4096u64, 0), Some(0));
        assert_eq!(checked_lcm(7u8, 11), Some(77));
        assert_eq!(checked_lcm(6144u64, 4096), Some(12_288));
        assert_eq!(checked_lcm(12usize, 18), Some(36));
        assert_eq!(checked_lcm(u8::MAX, u8::MAX - 1), None);
        assert_eq!(checked_lcm(u64::MAX, u64::MAX - 1), None);
    }
}
