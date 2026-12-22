// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use core::num::{IntErrorKind, ParseIntError};

/// A hexadecimal number, -2^128, that is below the range of every primitive integer type.
///
/// `ParseIntError` cannot be constructed outside of `core`, so the only way to return one of a
/// given kind is to have `from_str_radix()` fail in that way. Parsing this is how a negative
/// overflow is reported where there is either no error in hand or one of the wrong kind.
const NEGATIVE_OVERFLOW: &str = "-100000000000000000000000000000000";

/// An integer type that can be parsed from a string in any of the usual radices.
///
/// This is implemented for all of the primitive integer types and is sealed against any other
/// implementation.
pub trait ParseInt: sealed::Sealed + Sized {
    /// Parses an integer from a string, in the syntax of a Rust integer literal that may be
    /// signed: an optional `+` or `-`, followed by digits that are hexadecimal after `0x`, octal
    /// after `0o`, binary after `0b`, and decimal otherwise. A leading `0` does not make for
    /// octal, and neither underscores nor type suffixes are admitted.
    ///
    /// As with `str::parse()`, a `-` is an invalid digit for an unsigned type, even before a
    /// zero.
    fn parse_int(src: &str) -> Result<Self, ParseIntError>;
}

mod sealed {
    /// Seals [`ParseInt`](super::ParseInt).
    pub trait Sealed {}
}

/// An unsigned integer type that can be parsed from a string of digits in a given radix.
///
/// This is private, so that nothing of it is reachable through [`ParseInt`]. It exists for the
/// parsing of a signed type to reach the unsigned counterpart that holds its magnitude by
/// inference alone.
trait FromDigits: Sized {
    fn from_digits(digits: &str, radix: u32) -> Result<Self, ParseIntError>;
}

/// Splits a string into whether it has a negative sign, its radix, and its digits.
fn split(src: &str) -> (bool, u32, &str) {
    let (negative, rest) = match src.as_bytes() {
        [b'-', ..] => (true, &src[1..]),
        [b'+', ..] => (false, &src[1..]),
        _ => (false, src),
    };
    let (radix, digits) = match rest.as_bytes() {
        [b'0', b'x', ..] => (16, &rest[2..]),
        [b'0', b'o', ..] => (8, &rest[2..]),
        [b'0', b'b', ..] => (2, &rest[2..]),
        _ => (10, rest),
    };
    // The digits are for from_str_radix(), which would admit a further sign before them. A lone
    // sign is an invalid digit to it, though, so that is what is made of digits that begin with
    // one.
    let digits = match digits.as_bytes() {
        [b'+' | b'-', ..] => &digits[..1],
        _ => digits,
    };
    (negative, radix, digits)
}

macro_rules! impl_parse_signed {
    ($ty:ty) => {
        impl sealed::Sealed for $ty {}

        impl ParseInt for $ty {
            fn parse_int(src: &str) -> Result<Self, ParseIntError> {
                let (negative, radix, digits) = split(src);
                if !negative {
                    return <$ty>::from_str_radix(digits, radix);
                }
                // Negating a parsed value of this type would not reach its minimum, whose
                // magnitude is out of range. The magnitude is instead parsed as the unsigned
                // counterpart of the type, which is inferred from checked_sub_unsigned() and
                // which can represent the magnitude of every negative value.
                match FromDigits::from_digits(digits, radix) {
                    Ok(magnitude) => match <$ty>::checked_sub_unsigned(0, magnitude) {
                        Some(value) => Ok(value),
                        // The magnitude is in the range of the unsigned counterpart, so there is
                        // no error in hand: see NEGATIVE_OVERFLOW.
                        None => <$ty>::from_str_radix(NEGATIVE_OVERFLOW, 16),
                    },
                    // The error in hand is of the wrong kind, the value being negative: see
                    // NEGATIVE_OVERFLOW.
                    Err(error) if *error.kind() == IntErrorKind::PosOverflow => {
                        <$ty>::from_str_radix(NEGATIVE_OVERFLOW, 16)
                    }
                    Err(error) => Err(error),
                }
            }
        }
    };
}

macro_rules! impl_parse_unsigned {
    ($ty:ty) => {
        impl sealed::Sealed for $ty {}

        impl FromDigits for $ty {
            fn from_digits(digits: &str, radix: u32) -> Result<Self, ParseIntError> {
                <$ty>::from_str_radix(digits, radix)
            }
        }

        impl ParseInt for $ty {
            fn parse_int(src: &str) -> Result<Self, ParseIntError> {
                let (negative, radix, digits) = split(src);
                if negative {
                    // A `-` is an invalid digit to the from_str_radix() of an unsigned type, and
                    // parsing one is the only way to return a `ParseIntError` of that kind, which
                    // cannot be constructed outside of `core`.
                    <$ty>::from_str_radix("-", radix)
                } else {
                    <$ty>::from_str_radix(digits, radix)
                }
            }
        }
    };
}

impl_parse_signed!(i8);
impl_parse_signed!(i16);
impl_parse_signed!(i32);
impl_parse_signed!(i64);
impl_parse_signed!(i128);
impl_parse_signed!(isize);

impl_parse_unsigned!(u8);
impl_parse_unsigned!(u16);
impl_parse_unsigned!(u32);
impl_parse_unsigned!(u64);
impl_parse_unsigned!(u128);
impl_parse_unsigned!(usize);

#[cfg(test)]
mod tests {
    use std::format;

    use super::*;

    fn parse<T: ParseInt>(src: &str) -> Result<T, IntErrorKind> {
        T::parse_int(src).map_err(|e| e.kind().clone())
    }

    #[test]
    fn every_type() {
        assert_eq!(parse::<u8>("0xff"), Ok(u8::MAX));
        assert_eq!(parse::<u16>("0xffff"), Ok(u16::MAX));
        assert_eq!(parse::<u32>("0xffffffff"), Ok(u32::MAX));
        assert_eq!(parse::<u64>("0xffffffffffffffff"), Ok(u64::MAX));
        assert_eq!(parse::<u128>("0xffffffffffffffffffffffffffffffff"), Ok(u128::MAX));
        assert_eq!(parse::<usize>(&format!("{:#x}", usize::MAX)), Ok(usize::MAX));

        assert_eq!(parse::<i8>("-0x80"), Ok(i8::MIN));
        assert_eq!(parse::<i16>("-0x8000"), Ok(i16::MIN));
        assert_eq!(parse::<i32>("-0x80000000"), Ok(i32::MIN));
        assert_eq!(parse::<i64>("-0x8000000000000000"), Ok(i64::MIN));
        assert_eq!(parse::<i128>("-0x80000000000000000000000000000000"), Ok(i128::MIN));
        assert_eq!(parse::<isize>(&format!("-{:#x}", isize::MIN.unsigned_abs())), Ok(isize::MIN));

        assert_eq!(parse::<u16>("0x10000"), Err(IntErrorKind::PosOverflow));
        assert_eq!(parse::<u16>("-1"), Err(IntErrorKind::InvalidDigit));
        assert_eq!(parse::<i16>("0x8000"), Err(IntErrorKind::PosOverflow));
        assert_eq!(parse::<i16>("-0x8001"), Err(IntErrorKind::NegOverflow));
    }

    #[test]
    fn long_inputs() {
        // Arbitrarily many leading zeros, in any radix.
        let zeros = "0".repeat(100);
        assert_eq!(parse::<u32>(&format!("{zeros}52")), Ok(52));
        assert_eq!(parse::<u32>(&format!("0x{zeros}52")), Ok(0x52));
        assert_eq!(parse::<u32>(&format!("0o{zeros}52")), Ok(0o52));
        assert_eq!(parse::<u32>(&format!("0b{zeros}101")), Ok(0b101));
        assert_eq!(parse::<i8>(&format!("-0x{zeros}80")), Ok(i8::MIN));

        // Extreme overflow, in either direction.
        let ones = "1".repeat(100);
        assert_eq!(parse::<u64>(&ones), Err(IntErrorKind::PosOverflow));
        assert_eq!(parse::<u128>(&format!("0x{ones}")), Err(IntErrorKind::PosOverflow));
        assert_eq!(parse::<i64>(&format!("-{ones}")), Err(IntErrorKind::NegOverflow));
        assert_eq!(parse::<i128>(&format!("-0x{ones}")), Err(IntErrorKind::NegOverflow));
    }

    #[test]
    fn radices() {
        assert_eq!(parse::<u32>("0"), Ok(0));
        assert_eq!(parse::<u32>("42"), Ok(42));
        assert_eq!(parse::<u32>("0x2a"), Ok(0x2a));
        assert_eq!(parse::<u32>("0x2A"), Ok(0x2A));
        assert_eq!(parse::<u32>("0o52"), Ok(0o52));
        assert_eq!(parse::<u32>("0b101010"), Ok(0b101010));
        assert_eq!(parse::<u64>("0xffffffffffffffff"), Ok(u64::MAX));
        assert_eq!(parse::<i8>("0x7f"), Ok(i8::MAX));

        // A leading zero does not make for octal.
        assert_eq!(parse::<u32>("052"), Ok(52));
        assert_eq!(parse::<u32>("09"), Ok(9));

        assert_eq!(parse::<u32>(""), Err(IntErrorKind::Empty));
        assert_eq!(parse::<u32>("0x"), Err(IntErrorKind::Empty));
        assert_eq!(parse::<u32>("0o"), Err(IntErrorKind::Empty));
        assert_eq!(parse::<u32>("0b"), Err(IntErrorKind::Empty));
        assert_eq!(parse::<u32>("0X2a"), Err(IntErrorKind::InvalidDigit));
        assert_eq!(parse::<u32>("0xg"), Err(IntErrorKind::InvalidDigit));
        assert_eq!(parse::<u32>("0o8"), Err(IntErrorKind::InvalidDigit));
        assert_eq!(parse::<u32>("0b2"), Err(IntErrorKind::InvalidDigit));
        assert_eq!(parse::<u32>("1_000"), Err(IntErrorKind::InvalidDigit));
        assert_eq!(parse::<u32>("1u32"), Err(IntErrorKind::InvalidDigit));
        assert_eq!(parse::<u32>(" 1"), Err(IntErrorKind::InvalidDigit));
        assert_eq!(parse::<u8>("256"), Err(IntErrorKind::PosOverflow));
        assert_eq!(parse::<u8>("0x100"), Err(IntErrorKind::PosOverflow));
        assert_eq!(parse::<u8>("0b100000000"), Err(IntErrorKind::PosOverflow));
    }

    #[test]
    fn signs() {
        assert_eq!(parse::<u32>("+42"), Ok(42));
        assert_eq!(parse::<u32>("+0x2a"), Ok(0x2a));
        assert_eq!(parse::<i32>("+0x2a"), Ok(0x2a));
        assert_eq!(parse::<i32>("-42"), Ok(-42));
        assert_eq!(parse::<i32>("-0x2a"), Ok(-0x2a));
        assert_eq!(parse::<i32>("-0o52"), Ok(-0o52));
        assert_eq!(parse::<i32>("-0b101010"), Ok(-0b101010));
        assert_eq!(parse::<i32>("-0"), Ok(0));
        assert_eq!(parse::<i32>("-0x0"), Ok(0x0));
        assert_eq!(parse::<isize>("-0x1"), Ok(-0x1));

        // A sign is admitted only once, and only before the digits and any radix prefix.
        assert_eq!(parse::<u32>("0x+2a"), Err(IntErrorKind::InvalidDigit));
        assert_eq!(parse::<i32>("0x-2a"), Err(IntErrorKind::InvalidDigit));
        assert_eq!(parse::<i32>("++42"), Err(IntErrorKind::InvalidDigit));
        assert_eq!(parse::<i32>("--42"), Err(IntErrorKind::InvalidDigit));
        assert_eq!(parse::<i32>("-+42"), Err(IntErrorKind::InvalidDigit));
        assert_eq!(parse::<i32>("+-0x2a"), Err(IntErrorKind::InvalidDigit));
        assert_eq!(parse::<i32>("-0xg"), Err(IntErrorKind::InvalidDigit));
        assert_eq!(parse::<i32>("+"), Err(IntErrorKind::Empty));
        assert_eq!(parse::<i32>("-"), Err(IntErrorKind::Empty));
        assert_eq!(parse::<i32>("-0x"), Err(IntErrorKind::Empty));

        // A negative sign is an invalid digit for an unsigned type, whatever follows.
        assert_eq!(parse::<u32>("-42"), Err(IntErrorKind::InvalidDigit));
        assert_eq!(parse::<u32>("-0x2a"), Err(IntErrorKind::InvalidDigit));
        assert_eq!(parse::<u32>("-0"), Err(IntErrorKind::InvalidDigit));
        assert_eq!(parse::<u32>("-"), Err(IntErrorKind::InvalidDigit));
    }

    #[test]
    fn signed_range() {
        // The whole of the range of a signed type is reachable in any radix.
        assert_eq!(parse::<i8>("-128"), Ok(i8::MIN));
        assert_eq!(parse::<i8>("-0x80"), Ok(i8::MIN));
        assert_eq!(parse::<i8>("-0o200"), Ok(i8::MIN));
        assert_eq!(parse::<i8>("-0b10000000"), Ok(i8::MIN));
        assert_eq!(parse::<i64>("-0x8000000000000000"), Ok(i64::MIN));
        assert_eq!(parse::<i128>("-0x80000000000000000000000000000000"), Ok(i128::MIN));

        assert_eq!(parse::<i8>("128"), Err(IntErrorKind::PosOverflow));
        assert_eq!(parse::<i8>("0x80"), Err(IntErrorKind::PosOverflow));
        assert_eq!(parse::<i8>("+0x80"), Err(IntErrorKind::PosOverflow));
        assert_eq!(parse::<i8>("-129"), Err(IntErrorKind::NegOverflow));
        assert_eq!(parse::<i8>("-0x81"), Err(IntErrorKind::NegOverflow));
        // The magnitude overflows the unsigned counterpart too.
        assert_eq!(parse::<i8>("-0x100"), Err(IntErrorKind::NegOverflow));
        assert_eq!(
            parse::<i128>("-0x80000000000000000000000000000001"),
            Err(IntErrorKind::NegOverflow)
        );
        assert_eq!(
            parse::<i128>("-0x100000000000000000000000000000000"),
            Err(IntErrorKind::NegOverflow)
        );
    }
}
