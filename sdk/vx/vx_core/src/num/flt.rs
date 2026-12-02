// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Verified compact `#![no_std]` IEEE-754 decimal floating-point parser
//! backing `vx_core::num::f64`.

use crate::ascii::{eq_ignore_ascii_case, is_ascii_digit};

use super::ParseFloatError;

/// Multiply or divide `val` by `10^|exp|` without pulling in `core::num::dec2flt`.
#[curry::verified]
pub(crate) fn scale_pow10(mut val: f64, exp: i32) -> f64 {
    if val == 0.0 || exp == 0 {
        return val;
    }
    let neg = exp < 0;
    let mut rem = if neg { exp.wrapping_neg() as u32 } else { exp as u32 };
    let mut two_step = false;
    let mut extra_ten = false;
    if rem > 308 {
        if !neg {
            return f64::INFINITY;
        }
        if rem > 616 {
            return 0.0;
        }
        two_step = true;
        extra_ten = (rem & 1) != 0;
        rem >>= 1;
    }
    let mut base = 10.0_f64;
    let mut factor = 1.0_f64;
    while rem > 0 {
        if (rem & 1) != 0 {
            factor *= base;
        }
        rem >>= 1;
        if rem > 0 {
            base *= base;
        }
    }
    if neg {
        val /= factor;
        if two_step {
            if extra_ten {
                factor *= 10.0_f64;
            }
            val /= factor;
        }
    } else {
        val *= factor;
    }
    val
}

/// Parse an exponent suffix (`[+-]?[0-9]+`) starting at `bytes[idx]`.
#[curry::verified]
pub(crate) fn parse_exponent(bytes: &[u8], mut idx: usize) -> Option<i32> {
    let mut neg = false;
    if let Some(&sign) = bytes.get(idx) {
        if sign == b'-' {
            neg = true;
            idx += 1;
        } else if sign == b'+' {
            idx += 1;
        }
    }
    if idx >= bytes.len() {
        return None;
    }
    let mut exp: i32 = 0;
    while idx < bytes.len() {
        let b = *bytes.get(idx)?;
        if !is_ascii_digit(b) {
            return None;
        }
        exp = exp.saturating_mul(10).saturating_add((b - b'0') as i32);
        idx += 1;
    }
    Some(if neg { -exp } else { exp })
}

/// Accumulate integer and fractional decimal mantissa digits into
/// `(out_mantissa, out_frac_exp, out_next_idx)`.
#[curry::verified]
pub(crate) fn scan_float_mantissa(
    bytes: &[u8],
    mut idx: usize,
    out_mantissa: &mut u64,
    out_frac_exp: &mut i32,
    out_next_idx: &mut usize,
) -> bool {
    let mut mantissa: u64 = 0;
    let mut seen_digit = false;
    let mut seen_dot = false;
    let mut frac_exp: i32 = 0;
    let mut sig_digits: u32 = 0;

    while idx < bytes.len() {
        let Some(&b) = bytes.get(idx) else {
            return false;
        };
        if is_ascii_digit(b) {
            seen_digit = true;
            if sig_digits < 19 {
                mantissa = mantissa * 10 + (b - b'0') as u64;
                if mantissa != 0 {
                    sig_digits += 1;
                }
                if seen_dot {
                    frac_exp -= 1;
                }
            } else if !seen_dot {
                frac_exp += 1;
            }
            idx += 1;
        } else if b == b'.' && !seen_dot {
            seen_dot = true;
            idx += 1;
        } else {
            break;
        }
    }
    if !seen_digit {
        return false;
    }
    *out_mantissa = mantissa;
    *out_frac_exp = frac_exp;
    *out_next_idx = idx;
    true
}

/// Compact `#![no_std]` IEEE-754 decimal float parser matching the grammar of
/// `<f64 as core::str::FromStr>::from_str`:
/// `[+-]?(\d+(\.\d*)?|\.\d+)([eE][+-]?\d+)?` plus case-insensitive
/// `[+-]?(inf|infinity|nan)`.
///
/// Overflows return `Ok(f64::INFINITY)` / `Ok(f64::NEG_INFINITY)` and
/// underflows return `Ok(±0.0)` with sign preserved.
///
/// # Divergence from `core`
///
/// To avoid linking a ~10 KiB Eisel-Lemire power-of-10 `.rodata` table and
/// multi-precision fallback, this parser truncates the decimal mantissa after
/// 19 significant digits, converts `mantissa as f64`, and scales via binary
/// exponentiation (`scale_pow10`). As a result, it does **not** guarantee
/// exact 0.5-ULP IEEE-754 round-to-nearest-even:
/// - Midpoint values or inputs with >15-19 significant digits or `|exp| > 22`
///   may differ by up to a few ULPs from `<f64 as core::str::FromStr>::from_str`.
/// - Values right at the `f64::MAX` boundary (e.g., `"1.7976931348623157e308"`)
///   may round up to `Ok(f64::INFINITY)` due to accumulated scaling rounding.
#[curry::verified]
pub fn f64_from_str(s: &str) -> Result<f64, ParseFloatError> {
    let bytes = s.as_bytes();
    let Some(&first) = bytes.first() else {
        return Err(ParseFloatError);
    };
    let (neg, start) = if first == b'-' {
        (true, 1usize)
    } else if first == b'+' {
        (false, 1usize)
    } else {
        (false, 0usize)
    };
    let Some(rest) = bytes.get(start..) else {
        return Err(ParseFloatError);
    };
    if rest.is_empty() {
        return Err(ParseFloatError);
    }
    if eq_ignore_ascii_case(rest, b"inf") || eq_ignore_ascii_case(rest, b"infinity") {
        return Ok(if neg { f64::NEG_INFINITY } else { f64::INFINITY });
    }
    if eq_ignore_ascii_case(rest, b"nan") {
        return Ok(if neg { -f64::NAN } else { f64::NAN });
    }
    let mut mantissa: u64 = 0;
    let mut frac_exp: i32 = 0;
    let mut idx: usize = 0;
    if !scan_float_mantissa(bytes, start, &mut mantissa, &mut frac_exp, &mut idx) {
        return Err(ParseFloatError);
    }
    let mut total_exp = frac_exp;
    if idx < bytes.len() {
        let Some(&e) = bytes.get(idx) else {
            return Err(ParseFloatError);
        };
        if e != b'e' && e != b'E' {
            return Err(ParseFloatError);
        }
        let Some(exp_part) = parse_exponent(bytes, idx + 1) else {
            return Err(ParseFloatError);
        };
        total_exp = total_exp.saturating_add(exp_part);
    }
    let scaled = scale_pow10(mantissa as f64, total_exp);
    Ok(if neg { -scaled } else { scaled })
}
