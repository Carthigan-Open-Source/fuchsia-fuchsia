// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Exact arbitrary-precision midpoint comparison fallback for `vx_core::num::f64`.
//!
//! When Eisel-Lemire's 128-bit interval `[z_lo, z_hi)` straddles a binary64
//! halfway midpoint `M = (2*m + 1) * 2^(e2 - 1)`, [`super::flt::f64_from_str`]
//! invokes [`resolve_midpoint_int`] (`e2 >= 1`) or [`resolve_midpoint_frac`]
//! (`e2 <= 0`) with a single `&MidpointCtx` pointer, keeping every function's
//! worst-case stack strictly within the 256-byte `vx_core` budget, every
//! function strictly `<= 80` instructions, zero FP arithmetic instructions,
//! and zero external `memset` symbols:
//!
//! - **Integer midpoints (`e2 >= 1`):** expands `(2*m + 1) * 2^(e2 - 1)` in
//!   base `10^18` across `lo: [u64; 16]` (128 B, inline zero-init) plus
//!   `hi: [u64; 2]` (16 B) = 18 limbs (324 decimal digits > max 309 digits of
//!   `f64::MAX`) via division-free doubling, then streams 18-digit decimal
//!   chunks from `ctx.mant` most-significant first.
//! - **Fractional midpoints (`e2 <= 0`, `p = 1 - e2 <= 1075`):** compares
//!   the integer part `(2*m + 1) >> p` (`< 2^53`), then generates exact
//!   fractional decimal digits of `((2*m + 1) mod 2^p) / 2^p` via repeated
//!   base-`2^64` multiplication by 10 modulo `2^p` across `lo: [u64; 16]`
//!   (128 B) plus `hi: u64` (limb 16, covering `17 * 64 = 1,088` bits >
//!   `1,075 + 4 = 1,079` bits), streaming digits from `ctx.mant` in lockstep.

use ::core::cmp::Ordering;

use crate::ascii::is_ascii_digit;

use super::flt::{MidpointCtx, pack_f64_bits};

/// Lower limb bank (`16 * 8 = 128 B`, power-of-2 inline zero-init with zero
/// `memset` emission on AArch64).
const LO_LIMBS: usize = 16;

/// Upper limb bank for integer midpoints (`2 * 8 = 16 B`; `16 + 2 = 18` limbs
/// = 324 decimal digits > 309 max digits of `f64::MAX`).
const HI_LIMBS: usize = 2;

/// Total base-`10^18` limbs for integer midpoints (`18`).
pub(crate) const BIGNUM_LIMBS: usize = LO_LIMBS + HI_LIMBS;

/// Base for integer midpoint limbs (`10^18`, so `2 * BASE < 2^61 < u64::MAX`).
const BASE_1E18: u64 = 1_000_000_000_000_000_000;

/// 16-byte aligned 16-limb lower bank (`128 B`, enabling aligned `stp q0, q0`
/// inline zero-init under `+strict-align` with `0 B` frame and zero `memset`).
#[repr(C, align(16))]
pub(crate) struct AlignedLimbs16(pub [u64; LO_LIMBS]);

/// Initialize the 16-byte aligned 16-limb lower bank (`128 B <= 128 B` inline
/// AArch64 `stp` threshold, zero `memset` calls, `frame = 0 B`) with
/// `lo.0[0] = init0` and `lo.0[1..16] = 0`.
#[curry::verified]
pub(crate) fn bignum_init_16(lo: &mut AlignedLimbs16, init0: u64) {
    lo.0 = [0u64; LO_LIMBS];
    if let Some(first) = lo.0.first_mut() {
        *first = init0;
    }
}

/// Return the decimal digit (`0..=9`) at base-10 place `10^place` in the
/// validated mantissa described by `ctx` (`frame = 0 B`).
#[curry::verified]
pub(crate) fn decimal_digit_at(ctx: &MidpointCtx<'_>, place: i64) -> u8 {
    let Some(rel) = place.checked_sub(ctx.exp_part) else {
        return 0;
    };
    let idx = if rel >= 0 {
        let urel = rel as u64;
        if urel >= ctx.dot_idx as u64 {
            return 0;
        }
        ctx.dot_idx - 1 - (urel as usize)
    } else {
        let frac_span = ctx.mant.len().saturating_sub(ctx.dot_idx);
        let neg_rel = rel.unsigned_abs();
        if neg_rel >= frac_span as u64 {
            return 0;
        }
        ctx.dot_idx + (neg_rel as usize)
    };
    match ctx.mant.get(idx) {
        Some(&b) if is_ascii_digit(b) => b - b'0',
        _ => 0,
    }
}

/// Return `true` iff `bytes` contains NO ASCII digit `'1'..='9'` (`frame = 0 B`).
#[curry::verified]
pub(crate) fn slice_no_nonzero_digit(bytes: &[u8]) -> bool {
    let mut i: usize = 0;
    while i < bytes.len() {
        let Some(&b) = bytes.get(i) else {
            return false;
        };
        if b >= b'1' && b <= b'9' {
            return false;
        }
        i += 1;
    }
    true
}

/// Return `true` iff `ctx.mant` contains NO non-zero ASCII digit `'1'..='9'`
/// at any base-10 place strictly less than `min_place` (`frame = 0 B`).
#[curry::verified]
pub(crate) fn all_zero_below(ctx: &MidpointCtx<'_>, min_place: i64) -> bool {
    let rel = min_place.saturating_sub(1).saturating_sub(ctx.exp_part);
    let start = if rel >= ctx.dot_idx as i64 {
        0usize
    } else if rel >= 0 {
        ctx.dot_idx - 1 - (rel as usize)
    } else {
        let frac_span = ctx.mant.len().saturating_sub(ctx.dot_idx);
        let neg_rel = rel.unsigned_abs();
        if neg_rel >= frac_span as u64 {
            return true;
        }
        ctx.dot_idx + (neg_rel as usize)
    };
    let Some(tail) = ctx.mant.get(start..) else {
        return true;
    };
    slice_no_nonzero_digit(tail)
}

/// Leaf helper reading an 18-digit decimal block covering places
/// `10^(base_place + 17) ..= 10^base_place` into a `u64` in `0..10^18`
/// (`frame = 0 B`).
#[curry::verified]
pub(crate) fn decimal_chunk_18(ctx: &MidpointCtx<'_>, base_place: i64) -> u64 {
    let mut acc: u64 = 0;
    let mut off: i64 = 17;
    let frac_span = ctx.mant.len().saturating_sub(ctx.dot_idx) as u64;
    while off >= 0 {
        let mut digit: u64 = 0;
        if let Some(rel) = (base_place + off).checked_sub(ctx.exp_part) {
            let opt_idx = if rel >= 0 {
                let urel = rel as u64;
                if urel < ctx.dot_idx as u64 {
                    Some(ctx.dot_idx - 1 - (urel as usize))
                } else {
                    None
                }
            } else {
                let neg_rel = rel.unsigned_abs();
                if neg_rel < frac_span { Some(ctx.dot_idx + (neg_rel as usize)) } else { None }
            };
            if let Some(idx) = opt_idx {
                if let Some(&b) = ctx.mant.get(idx) {
                    if is_ascii_digit(b) {
                        digit = (b - b'0') as u64;
                    }
                }
            }
        }
        acc = acc * 10 + digit;
        off -= 1;
    }
    acc
}

/// Result of one fractional midpoint step comparing the next decimal digit
/// `d_digit` of the input against `floor(10 * R / 2^p)`.
#[repr(u8)]
#[derive(Copy, Clone, PartialEq, Eq)]
pub(crate) enum FracStep {
    /// Input digit strictly less than midpoint digit (`D < M`).
    Less = 0,
    /// Input digit strictly greater than midpoint digit (`D > M`).
    Greater = 1,
    /// Digits matched and new remainder `R == 0` (midpoint terminated).
    EqDone = 2,
    /// Digits matched and new remainder `R != 0` (continue to next digit).
    EqMore = 3,
}

/// Double one base-`10^18` limb in place, returning the carry (`0` or `1`).
#[inline(always)]
fn double_limb_base1e18(slot: &mut u64, carry: u64) -> u64 {
    let v = (*slot << 1) + carry;
    if v >= BASE_1E18 {
        *slot = v - BASE_1E18;
        1
    } else {
        *slot = v;
        0
    }
}

/// Multiply the active base-`10^18` limbs across `(lo[..16], hi[..2])` (for
/// binary shift `k = e2 - 1`) by 2 in place once (`frame = 0 B`, division-free).
#[curry::verified]
pub(crate) fn bignum_mul2_base1e18(lo: &mut [u64], hi: &mut [u64; HI_LIMBS], k: u32) {
    let active_len = ((k / 59) as usize + 2).min(BIGNUM_LIMBS);
    let lo_bound = active_len.min(lo.len());
    let mut carry: u64 = 0;
    let mut i: usize = 0;
    while i < lo_bound {
        if let Some(slot) = lo.get_mut(i) {
            carry = double_limb_base1e18(slot, carry);
        }
        i += 1;
    }
    if active_len > LO_LIMBS {
        if let Some(s0) = hi.get_mut(0) {
            carry = double_limb_base1e18(s0, carry);
        }
        if active_len > LO_LIMBS + 1 {
            if let Some(s1) = hi.get_mut(1) {
                let _ = double_limb_base1e18(s1, carry);
            }
        }
    }
}

/// Multiply a little-endian base-`2^64` remainder `R < 2^p` (`1 <= p <= 1075`)
/// stored across `(lo[..16], hi)` (`17 * 64 = 1,088` bits) by 10, reduce
/// modulo `2^p` in place, and compare input digit `d_digit` against the
/// extracted midpoint digit (`frame = 0 B`).
#[curry::verified]
pub(crate) fn bignum_mul10_cmp_2p(lo: &mut [u64], hi: &mut u64, p: u32, d_digit: u8) -> FracStep {
    let top_limb = (p as usize) >> 6;
    let top_bit = p & 63;
    let lo_end = if top_limb < LO_LIMBS { top_limb + 1 } else { LO_LIMBS };
    let mut carry: u64 = 0;
    let mut any_nz = false;
    let mut i: usize = 0;
    while i < lo_end {
        if let Some(slot) = lo.get_mut(i) {
            let prod = (*slot as u128) * 10u128 + (carry as u128);
            let w = prod as u64;
            *slot = w;
            carry = (prod >> 64) as u64;
            if i < top_limb && w != 0 {
                any_nz = true;
            }
        }
        i += 1;
    }
    let top_slot = if top_limb < LO_LIMBS {
        lo.get_mut(top_limb)
    } else {
        let prod = (*hi as u128) * 10u128 + (carry as u128);
        *hi = prod as u64;
        carry = (prod >> 64) as u64;
        Some(hi)
    };
    let m_digit = if let Some(top) = top_slot {
        if top_bit == 0 {
            let d = *top as u8;
            *top = 0;
            d
        } else {
            let d = ((*top >> top_bit) | (carry << (64 - top_bit))) as u8;
            let rem = *top & ((1u64 << top_bit) - 1);
            *top = rem;
            if rem != 0 {
                any_nz = true;
            }
            d
        }
    } else {
        0
    };
    if d_digit < m_digit {
        FracStep::Less
    } else if d_digit > m_digit {
        FracStep::Greater
    } else if any_nz {
        FracStep::EqMore
    } else {
        FracStep::EqDone
    }
}

/// Apply IEEE-754 round-to-nearest-even to `ctx`'s candidate `(m, e2)` given
/// `ord = cmp(D, midpoint)` and pack the final `f64` bit pattern (`frame = 0 B`).
#[curry::verified]
pub(crate) fn finish_tie_bits(ctx: &MidpointCtx<'_>, ord: Ordering) -> u64 {
    let m = ctx.m;
    let rounded_m = match ord {
        Ordering::Less => m,
        Ordering::Greater => m + 1,
        Ordering::Equal => {
            if (m & 1) != 0 {
                m + 1
            } else {
                m
            }
        }
    };
    pack_f64_bits(ctx.neg, rounded_m, ctx.e2)
}

/// Compare the decimal value in `ctx` (with `sci_exp <= 308`, `ctx.e2 >= 1`)
/// against integer midpoint `M = (2 * m + 1) * 2^(e2 - 1)`, round ties to
/// even, and return the exact `f64` bit pattern.
#[curry::verified]
pub(crate) fn resolve_midpoint_int(ctx: &MidpointCtx<'_>) -> u64 {
    let mut lo = AlignedLimbs16([0u64; LO_LIMBS]);
    let mut hi = [0u64; HI_LIMBS];
    bignum_init_16(&mut lo, (ctx.m << 1) + 1);
    let mut step = (ctx.e2 - 1) as u32;
    while step > 0 {
        bignum_mul2_base1e18(&mut lo.0, &mut hi, (ctx.e2 - 1) as u32);
        step -= 1;
    }
    let mut ord = Ordering::Equal;
    let mut idx = (((ctx.e2 - 1) as u32 / 59) as usize + 2).min(BIGNUM_LIMBS);
    while idx > 0 {
        idx -= 1;
        let d_chunk = decimal_chunk_18(ctx, (idx as i64) * 18);
        let m_chunk = if idx < LO_LIMBS {
            lo.0.get(idx).copied().unwrap_or(0)
        } else {
            hi.get(idx - LO_LIMBS).copied().unwrap_or(0)
        };
        if d_chunk != m_chunk {
            ord = if d_chunk < m_chunk { Ordering::Less } else { Ordering::Greater };
            break;
        }
    }
    if ord == Ordering::Equal && !all_zero_below(ctx, 0) {
        ord = Ordering::Greater;
    }
    finish_tie_bits(ctx, ord)
}

/// Compare the decimal value in `ctx` (`ctx.e2 <= 0`) against dyadic midpoint
/// `M = (2 * m + 1) / 2^(1 - e2)`, round ties to even, and return the exact
/// `f64` bit pattern.
#[curry::verified]
pub(crate) fn resolve_midpoint_frac(ctx: &MidpointCtx<'_>) -> u64 {
    let int_d = decimal_chunk_18(ctx, 0);
    let p0 = (1 - ctx.e2) as u32;
    let odd = (ctx.m << 1) + 1;
    let int_m = if p0 < 64 { odd >> p0 } else { 0u64 };
    if int_d != int_m {
        let ord = if int_d < int_m { Ordering::Less } else { Ordering::Greater };
        return finish_tie_bits(ctx, ord);
    }
    let rem0 = if p0 < 64 { odd & ((1u64 << p0) - 1) } else { odd };
    let mut lo = AlignedLimbs16([0u64; LO_LIMBS]);
    let mut hi: u64 = 0;
    bignum_init_16(&mut lo, rem0);
    let mut step: u32 = 0;
    let mut ord = Ordering::Equal;
    while step < (1 - ctx.e2) as u32 {
        let d_digit = decimal_digit_at(ctx, -(step as i64) - 1);
        match bignum_mul10_cmp_2p(&mut lo.0, &mut hi, (1 - ctx.e2) as u32, d_digit) {
            FracStep::Less => return finish_tie_bits(ctx, Ordering::Less),
            FracStep::Greater => return finish_tie_bits(ctx, Ordering::Greater),
            FracStep::EqDone => break,
            FracStep::EqMore => step += 1,
        }
    }
    if !all_zero_below(ctx, -(step as i64) - 1) {
        ord = Ordering::Greater;
    }
    finish_tie_bits(ctx, ord)
}
