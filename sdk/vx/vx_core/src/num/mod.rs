// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Layer-0 `#![no_std]` integer and decimal floating-point parsers
//! (`vx_core::num`).
//!
//! Provides panic-free, `unsafe`-free (`#![forbid(unsafe_code)]`),
//! zero-`SRET(x8)` replacements for `core`'s out-of-line numeric parsers
//! (`u64::from_str`, `u64::from_str_radix`, `i64::from_str`,
//! `i64::from_str_radix`, `f64::from_str`) organized under typed submodules
//! ([`u64`], [`i64`], [`f64`]).
//!
//! Inline/zero-cost types from `core::num` (such as `NonZeroU32` and
//! `IntErrorKind`) are not re-exported here; use `core::num` directly.
#![forbid(unsafe_code)]

mod flt;
mod flt_exact;
mod int;

use ::core::num::IntErrorKind;

const KIND_EMPTY: ::core::primitive::u8 = 0;
const KIND_INVALID_DIGIT: ::core::primitive::u8 = 1;
const KIND_POS_OVERFLOW: ::core::primitive::u8 = 2;
const KIND_NEG_OVERFLOW: ::core::primitive::u8 = 3;
const KIND_ZERO: ::core::primitive::u8 = 4;

/// Error returned when parsing an integer via [`u64`] or [`i64`] fails.
///
/// Matches `core::num::ParseIntError::kind`. Compact 1-byte
/// `#[repr(transparent)]` `u8` tag (`0 = Empty`, `1 = InvalidDigit`,
/// `2 = PosOverflow`, `3 = NegOverflow`, `4 = Zero`), so `ParseIntError` is
/// `1 B` and `Result<u64, ParseIntError>` / `Result<i64, ParseIntError>` are
/// `16 B` (returned via `sret` `x8` on AArch64 under `rustc`'s enum ABI).
#[curry::stable]
#[repr(transparent)]
#[derive(Copy, Clone, PartialEq, Eq)]
pub struct ParseIntError {
    kind: ::core::primitive::u8,
}

const _: () = assert!(::core::mem::size_of::<ParseIntError>() == 1);
const _: () =
    assert!(::core::mem::size_of::<Result<::core::primitive::u64, ParseIntError>>() == 16);
const _: () =
    assert!(::core::mem::size_of::<Result<::core::primitive::i64, ParseIntError>>() == 16);

impl ParseIntError {
    #[inline(always)]
    pub(crate) const fn new(kind: IntErrorKind) -> Self {
        let code = match kind {
            IntErrorKind::Empty => KIND_EMPTY,
            IntErrorKind::InvalidDigit => KIND_INVALID_DIGIT,
            IntErrorKind::PosOverflow => KIND_POS_OVERFLOW,
            IntErrorKind::NegOverflow => KIND_NEG_OVERFLOW,
            IntErrorKind::Zero => KIND_ZERO,
            _ => KIND_INVALID_DIGIT,
        };
        Self { kind: code }
    }

    /// Return the detailed cause of the parse failure, matching
    /// `core::num::ParseIntError::kind`.
    #[inline(always)]
    pub const fn kind(&self) -> &IntErrorKind {
        match self.kind {
            KIND_EMPTY => &IntErrorKind::Empty,
            KIND_INVALID_DIGIT => &IntErrorKind::InvalidDigit,
            KIND_POS_OVERFLOW => &IntErrorKind::PosOverflow,
            KIND_NEG_OVERFLOW => &IntErrorKind::NegOverflow,
            KIND_ZERO => &IntErrorKind::Zero,
            _ => &IntErrorKind::InvalidDigit,
        }
    }
}

// Implemented manually with `#[inline(always)]` rather than `#[derive(Debug)]`
// so `vx_core.o` does not emit an out-of-line `Debug::fmt` referencing
// unlinked `core::fmt::Formatter::write_str`.
impl ::core::fmt::Debug for ParseIntError {
    #[inline(always)]
    fn fmt(&self, f: &mut ::core::fmt::Formatter<'_>) -> ::core::fmt::Result {
        match self.kind {
            KIND_EMPTY => f.write_str("ParseIntError { kind: Empty }"),
            KIND_INVALID_DIGIT => f.write_str("ParseIntError { kind: InvalidDigit }"),
            KIND_POS_OVERFLOW => f.write_str("ParseIntError { kind: PosOverflow }"),
            KIND_NEG_OVERFLOW => f.write_str("ParseIntError { kind: NegOverflow }"),
            KIND_ZERO => f.write_str("ParseIntError { kind: Zero }"),
            _ => f.write_str("ParseIntError"),
        }
    }
}

/// Error returned when parsing an `f64` via [`f64::from_str`] fails.
///
/// Zero-sized so `Result<f64, ParseFloatError>` fits in registers `x0, x1`
/// (`16 B`, zero `SRET(x8)`).
#[curry::stable]
#[repr(C)]
#[derive(Copy, Clone, PartialEq, Eq)]
pub struct ParseFloatError;

const _: () = assert!(::core::mem::size_of::<ParseFloatError>() == 0);
const _: () =
    assert!(::core::mem::size_of::<Result<::core::primitive::f64, ParseFloatError>>() == 16);

// Implemented manually with `#[inline(always)]` rather than `#[derive(Debug)]`
// so `vx_core.o` does not emit an out-of-line `Debug::fmt` referencing
// unlinked `core::fmt::Formatter::write_str`.
impl ::core::fmt::Debug for ParseFloatError {
    #[inline(always)]
    fn fmt(&self, f: &mut ::core::fmt::Formatter<'_>) -> ::core::fmt::Result {
        f.write_str("ParseFloatError")
    }
}

/// Verified panic-free `u64` ASCII string parsers (`from_str`, `from_str_radix`).
pub mod u64 {
    pub use super::int::{u64_from_str as from_str, u64_from_str_radix as from_str_radix};
}

/// Verified panic-free `i64` ASCII string parsers (`from_str`, `from_str_radix`).
pub mod i64 {
    pub use super::int::{i64_from_str as from_str, i64_from_str_radix as from_str_radix};
}

/// Verified panic-free `f64` ASCII decimal string parser (`from_str`).
pub mod f64 {
    pub use super::flt::f64_from_str as from_str;
}
