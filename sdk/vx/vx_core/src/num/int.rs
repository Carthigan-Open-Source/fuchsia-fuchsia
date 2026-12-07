// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Verified panic-free ASCII integer parsers backing `vx_core::num::{u64, i64}`.

use ::core::num::IntErrorKind;

use super::ParseIntError;

#[inline(always)]
const fn digit_value(b: u8, radix: u32) -> Option<u32> {
    let val = if b >= b'0' && b <= b'9' {
        (b - b'0') as u32
    } else if b >= b'a' && b <= b'z' {
        (b - b'a' + 10) as u32
    } else if b >= b'A' && b <= b'Z' {
        (b - b'A' + 10) as u32
    } else {
        return None;
    };
    if val < radix { Some(val) } else { None }
}

/// Parse an unsigned 64-bit integer from ASCII string `src` in base `radix`
/// (`2..=36`), matching `u64::from_str_radix` semantics.
///
/// Accepts an optional leading `'+'` sign and leading zeros, and returns
/// [`IntErrorKind::Empty`], [`IntErrorKind::InvalidDigit`], or
/// [`IntErrorKind::PosOverflow`] via [`ParseIntError::kind`].
///
/// # Divergence from `core`
///
/// Unlike `u64::from_str_radix`, which panics when `!(2..=36).contains(&radix)`,
/// this function is panic-free and returns `Err(ParseIntError)` with
/// [`IntErrorKind::InvalidDigit`] for out-of-range radices.
#[curry::verified]
pub fn u64_from_str_radix(src: &str, radix: u32) -> Result<u64, ParseIntError> {
    if radix < 2 || radix > 36 {
        return Err(ParseIntError::new(IntErrorKind::InvalidDigit));
    }
    let bytes = src.as_bytes();
    if bytes.is_empty() {
        return Err(ParseIntError::new(IntErrorKind::Empty));
    }
    let mut i: usize = 0;
    if let Some(&b'+') = bytes.first() {
        i = 1;
        if i >= bytes.len() {
            return Err(ParseIntError::new(IntErrorKind::InvalidDigit));
        }
    }
    let r = radix as u64;
    let mut acc: u64 = 0;
    while i < bytes.len() {
        let Some(&b) = bytes.get(i) else {
            return Err(ParseIntError::new(IntErrorKind::InvalidDigit));
        };
        let Some(digit) = digit_value(b, radix) else {
            return Err(ParseIntError::new(IntErrorKind::InvalidDigit));
        };
        let Some(mul) = acc.checked_mul(r) else {
            return Err(ParseIntError::new(IntErrorKind::PosOverflow));
        };
        let Some(next) = mul.checked_add(digit as u64) else {
            return Err(ParseIntError::new(IntErrorKind::PosOverflow));
        };
        acc = next;
        i += 1;
    }
    Ok(acc)
}

/// Parse an unsigned base-10 ASCII integer string, matching
/// `<u64 as core::str::FromStr>::from_str`.
#[inline(always)]
pub fn u64_from_str(s: &str) -> Result<u64, ParseIntError> {
    u64_from_str_radix(s, 10)
}

/// Accumulate negative signed radix digits from `bytes` (`2 <= radix <= 36`)
/// into `*out`, returning `Ok(())` or `Err(ParseIntError)` without `SRET(x8)`.
#[curry::verified]
pub(crate) fn parse_i64_neg_digits(
    bytes: &[u8],
    radix: u32,
    out: &mut i64,
) -> Result<(), ParseIntError> {
    let r = radix as i64;
    let mut acc: i64 = 0;
    let mut i: usize = 0;
    while i < bytes.len() {
        let Some(&b) = bytes.get(i) else {
            return Err(ParseIntError::new(IntErrorKind::InvalidDigit));
        };
        let Some(digit) = digit_value(b, radix) else {
            return Err(ParseIntError::new(IntErrorKind::InvalidDigit));
        };
        let Some(mul) = acc.checked_mul(r) else {
            return Err(ParseIntError::new(IntErrorKind::NegOverflow));
        };
        let Some(next) = mul.checked_sub(digit as i64) else {
            return Err(ParseIntError::new(IntErrorKind::NegOverflow));
        };
        acc = next;
        i += 1;
    }
    *out = acc;
    Ok(())
}

/// Accumulate non-negative signed radix digits from `bytes` (`2 <= radix <= 36`)
/// into `*out`, returning `Ok(())` or `Err(ParseIntError)` without `SRET(x8)`.
#[curry::verified]
pub(crate) fn parse_i64_pos_digits(
    bytes: &[u8],
    radix: u32,
    out: &mut i64,
) -> Result<(), ParseIntError> {
    let r = radix as i64;
    let mut acc: i64 = 0;
    let mut i: usize = 0;
    while i < bytes.len() {
        let Some(&b) = bytes.get(i) else {
            return Err(ParseIntError::new(IntErrorKind::InvalidDigit));
        };
        let Some(digit) = digit_value(b, radix) else {
            return Err(ParseIntError::new(IntErrorKind::InvalidDigit));
        };
        let Some(mul) = acc.checked_mul(r) else {
            return Err(ParseIntError::new(IntErrorKind::PosOverflow));
        };
        let Some(next) = mul.checked_add(digit as i64) else {
            return Err(ParseIntError::new(IntErrorKind::PosOverflow));
        };
        acc = next;
        i += 1;
    }
    *out = acc;
    Ok(())
}

/// Parse a signed 64-bit integer from ASCII string `src` in base `radix`
/// (`2..=36`), matching `i64::from_str_radix` semantics (including exact
/// `i64::MIN` handling).
///
/// Accepts an optional leading `'+'` or `'-'` sign and leading zeros, and
/// returns [`IntErrorKind::Empty`], [`IntErrorKind::InvalidDigit`],
/// [`IntErrorKind::PosOverflow`], or [`IntErrorKind::NegOverflow`] via
/// [`ParseIntError::kind`].
///
/// # Divergence from `core`
///
/// Unlike `i64::from_str_radix`, which panics when `!(2..=36).contains(&radix)`,
/// this function is panic-free and returns `Err(ParseIntError)` with
/// [`IntErrorKind::InvalidDigit`] for out-of-range radices.
#[curry::verified]
pub fn i64_from_str_radix(src: &str, radix: u32) -> Result<i64, ParseIntError> {
    if radix < 2 || radix > 36 {
        return Err(ParseIntError::new(IntErrorKind::InvalidDigit));
    }
    let bytes = src.as_bytes();
    if bytes.is_empty() {
        return Err(ParseIntError::new(IntErrorKind::Empty));
    }
    let (neg, start) = match bytes.first() {
        Some(&b'-') => (true, 1usize),
        Some(&b'+') => (false, 1usize),
        _ => (false, 0usize),
    };
    let Some(digits) = bytes.get(start..) else {
        return Err(ParseIntError::new(IntErrorKind::InvalidDigit));
    };
    if digits.is_empty() {
        return Err(ParseIntError::new(IntErrorKind::InvalidDigit));
    }
    let mut acc: i64 = 0;
    if neg {
        parse_i64_neg_digits(digits, radix, &mut acc)?;
    } else {
        parse_i64_pos_digits(digits, radix, &mut acc)?;
    }
    Ok(acc)
}

/// Parse a signed base-10 ASCII integer string, matching
/// `<i64 as core::str::FromStr>::from_str`.
#[inline(always)]
pub fn i64_from_str(s: &str) -> Result<i64, ParseIntError> {
    i64_from_str_radix(s, 10)
}
