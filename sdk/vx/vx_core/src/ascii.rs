// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Verified pure ASCII byte & slice helpers (`vx_core::ascii`).
#![forbid(unsafe_code)]

/// Return `true` iff `b` is a 7-bit ASCII byte (`0x00..=0x7F`).
#[inline(always)]
pub const fn is_ascii(b: u8) -> bool {
    b <= 0x7F
}

/// Return `true` iff `b` is an ASCII decimal digit (`b'0'..=b'9'`).
#[inline(always)]
pub const fn is_ascii_digit(b: u8) -> bool {
    b >= b'0' && b <= b'9'
}

/// Return `true` iff `b` is an ASCII hexadecimal digit (`0-9`, `a-f`, `A-F`).
#[inline(always)]
pub const fn is_ascii_hexdigit(b: u8) -> bool {
    is_ascii_digit(b) || (b >= b'a' && b <= b'f') || (b >= b'A' && b <= b'F')
}

/// Return `true` iff `b` is an ASCII uppercase letter (`b'A'..=b'Z'`).
#[inline(always)]
pub const fn is_ascii_uppercase(b: u8) -> bool {
    b >= b'A' && b <= b'Z'
}

/// Return `true` iff `b` is an ASCII lowercase letter (`b'a'..=b'z'`).
#[inline(always)]
pub const fn is_ascii_lowercase(b: u8) -> bool {
    b >= b'a' && b <= b'z'
}

/// Return `true` iff `b` is an ASCII alphabetic letter (`A-Z` or `a-z`).
#[inline(always)]
pub const fn is_ascii_alphabetic(b: u8) -> bool {
    is_ascii_uppercase(b) || is_ascii_lowercase(b)
}

/// Return `true` iff `b` is an ASCII alphanumeric character (`0-9`, `A-Z`, `a-z`).
#[inline(always)]
pub const fn is_ascii_alphanumeric(b: u8) -> bool {
    is_ascii_alphabetic(b) || is_ascii_digit(b)
}

/// Return `true` iff `b` is ASCII whitespace (`' '`, `'\t'`, `'\n'`, `'\x0C'`, `'\r'`).
#[inline(always)]
pub const fn is_ascii_whitespace(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\x0C' | b'\r')
}

/// Convert ASCII uppercase `b'A'..=b'Z'` to lowercase; leave all other bytes unchanged.
#[inline(always)]
pub const fn to_ascii_lowercase(b: u8) -> u8 {
    if is_ascii_uppercase(b) { b | 0x20 } else { b }
}

/// Convert ASCII lowercase `b'a'..=b'z'` to uppercase; leave all other bytes unchanged.
#[inline(always)]
pub const fn to_ascii_uppercase(b: u8) -> u8 {
    if is_ascii_lowercase(b) { b & !0x20 } else { b }
}

/// Return `true` iff every byte in `bytes` is 7-bit ASCII (`<= 0x7F`).
#[curry::verified]
pub fn is_ascii_slice(bytes: &[u8]) -> bool {
    let mut i: usize = 0;
    while i < bytes.len() {
        let Some(&b) = bytes.get(i) else {
            return false;
        };
        if !is_ascii(b) {
            return false;
        }
        i += 1;
    }
    true
}

/// Return `true` iff `a` and `b` have equal length and match under ASCII
/// case-folding (`A-Z` folded to `a-z`).
#[curry::verified]
pub fn eq_ignore_ascii_case(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut i: usize = 0;
    while i < a.len() {
        let (Some(&ba), Some(&bb)) = (a.get(i), b.get(i)) else {
            return false;
        };
        if to_ascii_lowercase(ba) != to_ascii_lowercase(bb) {
            return false;
        }
        i += 1;
    }
    true
}
