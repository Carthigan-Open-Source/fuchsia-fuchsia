// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Verified exact `#![no_std]` IEEE-754 binary64 decimal parser backing
//! `vx_core::num::f64`.
//!
//! Uses pure-integer (`u64`/`u128`) Eisel-Lemire 128-bit interval scaling over
//! a compact 400-byte coarse power-of-5 table (`POW5_COARSE`, step 27) with an
//! exact fixed-stack midpoint comparator fallback ([`super::flt_exact`]).
//!
//! Every `#[curry::verified]` core routine executes zero FP arithmetic
//! instructions (only ABI `fmov d0` return / SIMD zero-init), zero `unsafe`,
//! zero external `memset` calls, bounded stack (`<= 256 B`), and matches
//! `<f64 as core::str::FromStr>::from_str` bit-for-bit across all normal,
//! subnormal, halfway-tie, overflow, underflow, signed-zero, infinity, and NaN
//! inputs.
//!
//! `[INTENTIONAL_DIVERGENCE: exact-long-exponent-cancellation]` For adversarial
//! inputs longer than ~655,360 characters whose raw exponent exceeds `core`'s
//! internal `~0x10000 * 10` exponent clamp (e.g. `"1" + "0"*700000 + "e-700000"`
//! or `"0." + "0"*700000 + "1e700001"`), `core::num::dec2flt` prematurely
//! clamps the exponent and returns `inf`/`0.0`, whereas `vx_core` uses
//! saturating `i64` exponent accounting and returns the mathematically exact
//! IEEE-754 value (`1.0`).

use crate::ascii::{eq_ignore_ascii_case, is_ascii_digit};

use super::ParseFloatError;
use super::flt_exact::{resolve_midpoint_frac, resolve_midpoint_int};

/// IEEE-754 binary64 positive infinity bit pattern (`0x7ff0_0000_0000_0000`).
const F64_INF_BITS: u64 = 0x7ff0_0000_0000_0000;

/// IEEE-754 binary64 canonical quiet NaN bit pattern (`0x7ff8_0000_0000_0000`),
/// matching `f64::NAN.to_bits()` and `<f64 as FromStr>` (`-nan` sets bit 63).
const F64_NAN_BITS: u64 = 0x7ff8_0000_0000_0000;

/// Sign bit mask for IEEE-754 binary64 (`1 << 63`).
const F64_SIGN_BIT: u64 = 1u64 << 63;

/// Fixed-point multiplier `floor(log2(5) * 2^32)` such that
/// `((e as i64 * LOG2_5_Q32) >> 32) == floor(e * log2(5))` for all `|e| <= 400`.
const LOG2_5_Q32: i64 = 9_972_605_231;

/// Coarse 128-bit power-of-5 table for `e = 27 * c`, `c in -13..=11`
/// (`e in -351..=297`, 25 entries = 400 bytes in `.rodata`).
///
/// Each entry `(hi, lo)` stores `P = floor(5^e * 2^(-b_c))` normalized to
/// `[2^127, 2^128)`, where `b_c = floor(e * log2(5)) - 127`.
static POW5_COARSE: [(u64, u64); 25] = [
    (0x8049_a4ac_0c58_11ae, 0x205b_896d_777d_6278), // c = -13, e = -351
    (0xcf42_894a_5dce_35ea, 0x5206_4cac_8286_75b9), // c = -12, e = -324
    (0xa76c_5823_38ed_2621, 0xaf2a_f2b8_0af6_f24e), // c = -11, e = -297
    (0x873e_4f75_e222_4e68, 0x5a77_44a6_e804_a291), // c = -10, e = -270
    (0xda7f_5bf5_9096_6848, 0xaf39_a475_506a_899e), // c =  -9, e = -243
    (0xb080_392c_c434_9dec, 0xbd8d_794d_96aa_cfb3), // c =  -8, e = -216
    (0x8e93_8662_882a_f53e, 0x547e_b47b_7282_ee9c), // c =  -7, e = -189
    (0xe658_29b3_046b_0afa, 0x0cb4_a5a3_112a_5112), // c =  -6, e = -162
    (0xba12_1a46_50e4_ddeb, 0x92f3_4d62_616c_e413), // c =  -5, e = -135
    (0x964e_858c_91ba_2655, 0x3a6a_07f8_d510_f86f), // c =  -4, e = -108
    (0xf2d5_6790_ab41_c2a2, 0xfae2_7299_423f_b9c3), // c =  -3, e =  -81
    (0xc428_d05a_a475_1e4c, 0xaa97_e14c_3c26_b886), // c =  -2, e =  -54
    (0x9e74_d1b7_91e0_7e48, 0x775e_a264_cf55_347d), // c =  -1, e =  -27
    (0x8000_0000_0000_0000, 0x0000_0000_0000_0000), // c =   0, e =    0
    (0xcecb_8f27_f420_0f3a, 0x0000_0000_0000_0000), // c =   1, e =   27
    (0xa70c_3c40_a64e_6c51, 0x9990_90b6_5f67_d924), // c =   2, e =   54
    (0x86f0_ac99_b4e8_dafd, 0x69a0_28bb_3ded_71a3), // c =   3, e =   81
    (0xda01_ee64_1a70_8de9, 0xe80e_6f48_20cc_9495), // c =   4, e =  108
    (0xb01a_e745_b101_e9e4, 0x5ec0_5dcf_f72e_7f8f), // c =   5, e =  135
    (0x8e41_ade9_fbeb_c27d, 0x1458_8f13_be84_7307), // c =   6, e =  162
    (0xe5d3_ef28_2a24_2e81, 0x8f16_68c8_a86d_a5fa), // c =   7, e =  189
    (0xb9a7_4a06_37ce_2ee1, 0x6d95_3e2b_d717_3692), // c =   8, e =  216
    (0x95f8_3d0a_1fb6_9cd9, 0x4abd_af10_1564_f98e), // c =   9, e =  243
    (0xf24a_01a7_3cf2_dccf, 0xbc63_3b39_673c_8cec), // c =  10, e =  270
    (0xc3b8_3581_09e8_4f07, 0x0a86_2f80_ec47_00c8), // c =  11, e =  297
];

/// Outcome of the 128-bit Eisel-Lemire interval rounding check.
#[repr(u8)]
#[derive(Copy, Clone, PartialEq, Eq)]
pub(crate) enum FastRound {
    /// Rounded significand `*out_m` and binary exponent `*out_e2` are exact.
    Exact = 0,
    /// Interval straddles exact midpoint `(2 * (*out_m) + 1) * 2^(*out_e2 - 1)`.
    Midpoint = 1,
    /// Strictly below `2^-1075` (rounds to signed zero).
    Zero = 2,
    /// Strictly above the `f64::MAX` overflow threshold (rounds to signed infinity).
    Inf = 3,
}

/// Outcome of the phase-1 fast path ([`fast_parse_f64_bits`]).
#[repr(u8)]
#[derive(Copy, Clone, PartialEq, Eq)]
pub(crate) enum FastOutcome {
    /// Input failed decimal/special float syntax validation.
    Invalid = 0,
    /// Exact IEEE-754 `f64` bit pattern written to `ctx.m`.
    Done = 1,
    /// Halfway-straddling input; `ctx` populated for exact fallback.
    Midpoint = 2,
}

/// Lexed decimal mantissa summary produced by [`scan_float_mantissa`].
#[repr(C)]
pub(crate) struct MantissaScan {
    /// First up to 19 significant digits (`0` iff all digits were zero).
    pub sig: u64,
    /// Exponent adjustment from fractional/dropped digits (saturating `i64`).
    pub frac_exp: i64,
    /// Index of `'.'` within `bytes` (or `next_idx` if no decimal point).
    pub dot_idx: usize,
    /// Byte index immediately after the mantissa (`e`/`E` or end of slice).
    pub next_idx: usize,
    /// Number of significant digits stored in `sig` (`0..=19`).
    pub sig_digits: u32,
    /// `true` iff any non-zero digit appeared after the 19th significant digit.
    pub trunc: bool,
}

/// Compact 48-byte context passed between phase 1 (fast path) and phase 2
/// (exact midpoint fallback) so the two phases never nest on the call stack.
#[repr(C)]
pub(crate) struct MidpointCtx<'a> {
    /// Validated mantissa slice (digits + optional `'.'`, excluding sign/exp).
    pub mant: &'a [u8],
    /// Relative index of `'.'` in `mant` (or `mant.len()` if absent).
    pub dot_idx: usize,
    /// Parsed exponent suffix (`0` if absent).
    pub exp_part: i64,
    /// On `FastOutcome::Done`, the final `f64` bits; on `Midpoint`, candidate `m`.
    pub m: u64,
    /// Candidate binary exponent `e2` (`-1074..=971`).
    pub e2: i32,
    /// Sign bit (`true` iff negative).
    pub neg: bool,
}

/// Parse an exponent suffix (`[+-]?[0-9]+`) starting at `bytes[idx]` using
/// saturating `i64` arithmetic so arbitrarily long exponents never overflow.
#[curry::verified]
pub(crate) fn parse_exponent(bytes: &[u8], mut idx: usize) -> Option<i64> {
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
    let mut exp: i64 = 0;
    while idx < bytes.len() {
        let b = *bytes.get(idx)?;
        if !is_ascii_digit(b) {
            return None;
        }
        exp = exp.saturating_mul(10).saturating_add((b - b'0') as i64);
        idx += 1;
    }
    Some(if neg { exp.saturating_neg() } else { exp })
}

/// Scan integer and fractional decimal mantissa digits from `bytes[idx..]`
/// into `out`, returning `true` iff at least one ASCII digit was consumed.
#[curry::verified]
pub(crate) fn scan_float_mantissa(bytes: &[u8], mut idx: usize, out: &mut MantissaScan) -> bool {
    let mut sig: u64 = 0;
    let mut frac_exp: i64 = 0;
    let mut sig_digits: u32 = 0;
    let mut seen_digit = false;
    let mut seen_dot = false;
    let mut trunc = false;
    let mut dot_idx = bytes.len();

    while idx < bytes.len() {
        let Some(&b) = bytes.get(idx) else {
            return false;
        };
        if is_ascii_digit(b) {
            seen_digit = true;
            let d = (b - b'0') as u64;
            if sig_digits < 19 {
                if sig != 0 || d != 0 {
                    sig = sig * 10 + d;
                    sig_digits += 1;
                }
                if seen_dot {
                    frac_exp = frac_exp.saturating_sub(1);
                }
            } else {
                if !seen_dot {
                    frac_exp = frac_exp.saturating_add(1);
                }
                if d != 0 {
                    trunc = true;
                }
            }
            idx += 1;
        } else if b == b'.' && !seen_dot {
            seen_dot = true;
            dot_idx = idx;
            idx += 1;
        } else {
            break;
        }
    }
    if !seen_digit {
        return false;
    }
    out.sig = sig;
    out.frac_exp = frac_exp;
    out.dot_idx = if seen_dot { dot_idx } else { idx };
    out.next_idx = idx;
    out.sig_digits = sig_digits;
    out.trunc = trunc;
    true
}

/// Parse case-insensitive `inf`, `infinity`, or `nan` into IEEE-754 `f64` bits
/// with `neg` applied to the sign bit.
#[curry::verified]
pub(crate) fn parse_special_f64_bits(rest: &[u8], neg: bool) -> Option<u64> {
    let sign = if neg { F64_SIGN_BIT } else { 0u64 };
    if eq_ignore_ascii_case(rest, b"inf") || eq_ignore_ascii_case(rest, b"infinity") {
        return Some(F64_INF_BITS | sign);
    }
    if eq_ignore_ascii_case(rest, b"nan") {
        return Some(F64_NAN_BITS | sign);
    }
    None
}

/// Compute a 128-bit normalized approximation `(hi, lo)` of `5^q` for
/// `-342 <= q <= 308` with binary exponent `*out_exp`, guaranteeing
/// `2^127 <= P < 2^128` and `P * 2^(*out_exp) <= 5^q < (P + 3) * 2^(*out_exp)`.
#[curry::verified]
pub(crate) fn pow5_approx_128(q: i32, out_exp: &mut i32) -> (u64, u64) {
    let q_shifted = (q + 351) as u32;
    let c_idx = (q_shifted / 27) as usize;
    let r = q_shifted % 27;
    let e_coarse = (c_idx as i32) * 27 - 351;

    let (c_hi, c_lo) = POW5_COARSE.get(c_idx).copied().unwrap_or((F64_SIGN_BIT, 0));
    let b_c = (((e_coarse as i64) * LOG2_5_Q32) >> 32) as i32 - 127;

    let mut f: u64 = 1;
    let mut rem = r as usize;
    while rem > 0 {
        f *= 5;
        rem -= 1;
    }
    let lz_f = f.leading_zeros();
    let f_norm = f << lz_f;

    let lo_prod = (c_lo as u128) * (f_norm as u128);
    let hi_prod = (c_hi as u128) * (f_norm as u128);
    let mut p = hi_prod + (lo_prod >> 64);
    let mut b = b_c - (lz_f as i32) + 64;
    if (p >> 127) == 0 {
        p = (p << 1) | ((lo_prod >> 63) & 1);
        b -= 1;
    }
    *out_exp = b;
    ((p >> 64) as u64, p as u64)
}

/// Scale normalized `sig * 10^q` (`sig != 0`, `-342 <= q <= 308`) into a
/// normalized 128-bit lower bound `(z_lo_hi, z_lo_lo)` with upper error bound
/// `*out_delta` and binary exponent `*out_b` such that
/// `2^127 <= z_lo < 2^128` and `z_lo * 2^b <= D < (z_lo + delta) * 2^b`.
#[curry::verified]
pub(crate) fn eisel_lemire_scale(
    sig: u64,
    q: i32,
    trunc: bool,
    out_delta: &mut u128,
    out_b: &mut i32,
) -> (u64, u64) {
    let mut b_p: i32 = 0;
    let (p_hi, p_lo) = pow5_approx_128(q, &mut b_p);
    let lz = sig.leading_zeros();
    let m_norm = sig << lz;

    let lo_prod = (m_norm as u128) * (p_lo as u128);
    let hi_prod = (m_norm as u128) * (p_hi as u128);
    let mut z_lo = hi_prod + (lo_prod >> 64);
    let mut b = b_p + q - (lz as i32) + 64;
    let mut delta: u128 = if trunc { (1u128 << (64 + lz)) + 5 } else { 4 };
    if (z_lo >> 127) == 0 {
        z_lo = (z_lo << 1) | ((lo_prod >> 63) & 1);
        delta <<= 1;
        b -= 1;
    }
    *out_delta = delta;
    *out_b = b;
    ((z_lo >> 64) as u64, z_lo as u64)
}

/// Handle the rare power-of-2 boundary case where `z_lo + delta` overflows
/// `u128` (`D` within `< 2^-57` of `2^(b + 128)`).
#[curry::verified]
pub(crate) fn decide_pow2_boundary(e_pow2: i32, out_m: &mut u64, out_e2: &mut i32) -> FastRound {
    if e_pow2 < -1075 {
        return FastRound::Zero;
    }
    if e_pow2 == -1075 {
        *out_m = 0;
        *out_e2 = -1074;
        return FastRound::Midpoint;
    }
    if e_pow2 > 1023 {
        return FastRound::Inf;
    }
    if e_pow2 < -1022 {
        *out_m = 1u64 << ((e_pow2 + 1074) as u32);
        *out_e2 = -1074;
    } else {
        *out_m = 1u64 << 52;
        *out_e2 = e_pow2 - 52;
    }
    FastRound::Exact
}

/// Decide IEEE-754 binary64 rounding from the 128-bit interval
/// `[z_lo, z_lo + delta) * 2^b` (`2^127 <= z_lo < 2^128`, `delta < 2^71`).
#[curry::verified]
pub(crate) fn eisel_lemire_decide(
    z_lo: u128,
    delta: u128,
    b: i32,
    out_m: &mut u64,
    out_e2: &mut i32,
) -> FastRound {
    let Some(z_hi) = z_lo.checked_add(delta) else {
        return decide_pow2_boundary(b + 128, out_m, out_e2);
    };
    let e_bin = b + 127;
    if e_bin < -1075 {
        return FastRound::Zero;
    }
    if e_bin > 1023 {
        return FastRound::Inf;
    }
    let (half_shift, e2) =
        if e_bin < -1022 { ((74 + (-1022 - e_bin)) as u32, -1074) } else { (74u32, e_bin - 52) };
    let q_lo = (z_lo >> half_shift) as u64;
    let q_hi = (z_hi >> half_shift) as u64;
    *out_e2 = e2;
    let low_nz = (z_lo & ((1u128 << half_shift) - 1)) != 0;
    if q_lo == q_hi {
        if (q_lo & 1) == 0 {
            *out_m = q_lo >> 1;
            return FastRound::Exact;
        }
        if low_nz {
            *out_m = (q_lo >> 1) + 1;
            return FastRound::Exact;
        }
    } else if (q_lo & 1) != 0 && q_hi == q_lo + 1 && low_nz {
        *out_m = (q_lo >> 1) + 1;
        return FastRound::Exact;
    }
    *out_m = q_lo >> 1;
    FastRound::Midpoint
}

/// Pack `(neg, m, e2)` into an IEEE-754 binary64 bit pattern, handling
/// subnormals, normal carry (`m == 2^53`), and overflow to `±INFINITY`.
#[curry::verified]
pub(crate) fn pack_f64_bits(neg: bool, mut m: u64, e2: i32) -> u64 {
    let sign = if neg { F64_SIGN_BIT } else { 0u64 };
    if m == 0 {
        return sign;
    }
    if e2 == -1074 && m < (1u64 << 52) {
        return sign | m;
    }
    let mut biased = (e2 + 1075) as u64;
    if m >= (1u64 << 53) {
        m >>= 1;
        biased += 1;
    }
    if biased >= 2047 {
        return sign | F64_INF_BITS;
    }
    sign | (biased << 52) | (m & ((1u64 << 52) - 1))
}

/// Run the 128-bit Eisel-Lemire fast path on a lexed non-zero mantissa,
/// writing either final bits (`Done`, in `ctx.m`) or midpoint candidate
/// `(ctx.m, ctx.e2)` (`Midpoint`).
#[curry::verified]
pub(crate) fn fast_round_nonzero(
    sig: u64,
    sig_digits: u32,
    total_exp: i64,
    trunc: bool,
    ctx: &mut MidpointCtx<'_>,
) -> FastOutcome {
    let sign = if ctx.neg { F64_SIGN_BIT } else { 0u64 };
    let sci_exp = total_exp.saturating_add((sig_digits as i64) - 1);
    if sci_exp > 308 {
        ctx.m = sign | F64_INF_BITS;
        return FastOutcome::Done;
    }
    if sci_exp < -324 {
        ctx.m = sign;
        return FastOutcome::Done;
    }
    let mut delta: u128 = 0;
    let mut b: i32 = 0;
    let (z_hi, z_lo) = eisel_lemire_scale(sig, total_exp as i32, trunc, &mut delta, &mut b);
    let z = ((z_hi as u128) << 64) | (z_lo as u128);
    let mut m: u64 = 0;
    let mut e2: i32 = 0;
    match eisel_lemire_decide(z, delta, b, &mut m, &mut e2) {
        FastRound::Zero => {
            ctx.m = sign;
            FastOutcome::Done
        }
        FastRound::Inf => {
            ctx.m = sign | F64_INF_BITS;
            FastOutcome::Done
        }
        FastRound::Exact => {
            ctx.m = pack_f64_bits(ctx.neg, m, e2);
            FastOutcome::Done
        }
        FastRound::Midpoint => {
            ctx.m = m;
            ctx.e2 = e2;
            FastOutcome::Midpoint
        }
    }
}

/// Lex a non-special signed decimal string (`bytes[start..]`) and tail-call
/// [`fast_round_nonzero`] for non-zero mantissas.
#[curry::verified]
pub(crate) fn fast_parse_decimal_bits<'a>(
    bytes: &'a [u8],
    start: usize,
    neg: bool,
    ctx: &mut MidpointCtx<'a>,
) -> FastOutcome {
    let mut scan =
        MantissaScan { sig: 0, frac_exp: 0, dot_idx: 0, next_idx: 0, sig_digits: 0, trunc: false };
    if !scan_float_mantissa(bytes, start, &mut scan) {
        return FastOutcome::Invalid;
    }
    let mut exp_part: i64 = 0;
    if scan.next_idx < bytes.len() {
        let Some(&e) = bytes.get(scan.next_idx) else {
            return FastOutcome::Invalid;
        };
        if e != b'e' && e != b'E' {
            return FastOutcome::Invalid;
        }
        let Some(ep) = parse_exponent(bytes, scan.next_idx + 1) else {
            return FastOutcome::Invalid;
        };
        exp_part = ep;
    }
    if scan.sig == 0 {
        ctx.m = if neg { F64_SIGN_BIT } else { 0u64 };
        return FastOutcome::Done;
    }
    let Some(mant) = bytes.get(start..scan.next_idx) else {
        return FastOutcome::Invalid;
    };
    ctx.mant = mant;
    ctx.dot_idx = scan.dot_idx.saturating_sub(start);
    ctx.exp_part = exp_part;
    ctx.neg = neg;
    let total_exp = scan.frac_exp.saturating_add(exp_part);
    fast_round_nonzero(scan.sig, scan.sig_digits, total_exp, scan.trunc, ctx)
}

/// Phase-1 fast parser: validate sign and special tokens, then tail-call
/// [`fast_parse_decimal_bits`].
#[curry::verified]
pub(crate) fn fast_parse_f64_bits<'a>(bytes: &'a [u8], ctx: &mut MidpointCtx<'a>) -> FastOutcome {
    let Some(&first) = bytes.first() else {
        return FastOutcome::Invalid;
    };
    let (neg, start) = if first == b'-' {
        (true, 1usize)
    } else if first == b'+' {
        (false, 1usize)
    } else {
        (false, 0usize)
    };
    let Some(rest) = bytes.get(start..) else {
        return FastOutcome::Invalid;
    };
    if rest.is_empty() {
        return FastOutcome::Invalid;
    }
    if let Some(bits) = parse_special_f64_bits(rest, neg) {
        ctx.m = bits;
        return FastOutcome::Done;
    }
    fast_parse_decimal_bits(bytes, start, neg, ctx)
}

/// Exact `#![no_std]` IEEE-754 binary64 decimal parser matching
/// `<f64 as core::str::FromStr>::from_str` bit-for-bit:
/// `[+-]?(\d+(\.\d*)?|\.\d+)([eE][+-]?\d+)?` plus case-insensitive
/// `[+-]?(inf|infinity|nan)`.
///
/// Guarantees 0-ULP round-to-nearest-even across all normal, subnormal,
/// midpoint-tie, long-mantissa, overflow (`±INFINITY`), underflow (`±0.0`),
/// and signed `NaN` inputs.
#[curry::verified]
pub fn f64_from_str(s: &str) -> Result<f64, ParseFloatError> {
    let bytes = s.as_bytes();
    let mut ctx = MidpointCtx { mant: bytes, dot_idx: 0, exp_part: 0, m: 0, e2: 0, neg: false };
    let bits = match fast_parse_f64_bits(bytes, &mut ctx) {
        FastOutcome::Invalid => return Err(ParseFloatError),
        FastOutcome::Done => ctx.m,
        FastOutcome::Midpoint => {
            if ctx.e2 >= 1 {
                resolve_midpoint_int(&ctx)
            } else {
                resolve_midpoint_frac(&ctx)
            }
        }
    };
    Ok(f64::from_bits(bits))
}
