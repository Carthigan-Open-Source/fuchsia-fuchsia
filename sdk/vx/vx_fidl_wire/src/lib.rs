// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Reusable `#![no_std]` FIDL v2 wire-format primitives for verified Fuchsia
//! AArch64 binaries.
//!
//! Matches `docs/reference/fidl/language/wire-format/README.md`,
//! RFC-0059 (32-bit vector counts), RFC-0113 (inline envelopes),
//! `zircon/system/public/zircon/fidl.h`, and the trusted Lean specifications
//! `//fuchsia/fidl/wire/trusted/{Wire,Schema}.lean`.
//!
//! Provides:
//! - Canonical FIDL v2 wire constants (including flexible header word 0 and
//!   padded handle presence markers).
//! - Safe, idiomatic Rust slice/option validators (`#[curry::verified]`)
//!   for SDK crates (`vx_fidl`, `vx_fidl_cursor`, `vx_vfs`) and
//!   `//tools/fidl/fidlgen_curry`-generated codecs.
#![no_std]

// ============================================================================
// Wire-Format Constants & Result Classifications
// ============================================================================

/// FIDL transactional message header magic byte (`kFidlWireFormatMagicNumberInitial`).
pub const FIDL_MAGIC_NUMBER_INITIAL: u8 = 0x01;

/// FIDL v2 wire-format flag in `at_rest_flags[0]` (`FIDL_MESSAGE_HEADER_AT_REST_FLAGS_0_USE_VERSION_V2`).
pub const FIDL_AT_REST_FLAGS_0_USE_V2: u8 = 0x02;

/// Strict method dynamic flags (`0x00`).
pub const FIDL_DYNAMIC_FLAGS_STRICT: u8 = 0x00;

/// Flexible method dynamic flags (`0x80`).
pub const FIDL_DYNAMIC_FLAGS_FLEXIBLE: u8 = 0x80;

/// Upper 32 bits of word 0 of a canonical FIDL v2 strict transactional header:
/// `at_rest_flags = [0x02, 0x00]`, `dynamic_flags = 0x00`, `magic = 0x01`.
pub const FIDL_HEADER_WORD0_CANONICAL_UPPER: u64 = ((FIDL_MAGIC_NUMBER_INITIAL as u64) << 56)
    | ((FIDL_DYNAMIC_FLAGS_STRICT as u64) << 48)
    | ((FIDL_AT_REST_FLAGS_0_USE_V2 as u64) << 32);

/// Upper 32 bits of word 0 of a canonical FIDL v2 flexible transactional header:
/// `at_rest_flags = [0x02, 0x00]`, `dynamic_flags = 0x80`, `magic = 0x01`.
pub const FIDL_HEADER_WORD0_FLEXIBLE_UPPER: u64 = ((FIDL_MAGIC_NUMBER_INITIAL as u64) << 56)
    | ((FIDL_DYNAMIC_FLAGS_FLEXIBLE as u64) << 48)
    | ((FIDL_AT_REST_FLAGS_0_USE_V2 as u64) << 32);

/// Full word 0 of a canonical FIDL v2 one-way flexible request (`txid = 0`).
pub const FIDL_HEADER_ONEWAY_FLEXIBLE: u64 = FIDL_HEADER_WORD0_FLEXIBLE_UPPER;

const _: () = assert!(FIDL_HEADER_ONEWAY_FLEXIBLE == 0x0180_0002_0000_0000);

/// Size in bytes of `fidl_message_header_t`.
pub const FIDL_HEADER_SIZE: usize = 16;

/// Size in bytes of `fidl_vector_t` / `fidl_string_t` / table inline header (`count: u64, presence: u64`).
pub const FIDL_VECTOR_HEADER_SIZE: usize = 16;

/// Size in bytes of a FIDL v2 envelope (`fidl_envelope_t`).
pub const FIDL_ENVELOPE_SIZE: usize = 8;

/// Size in bytes of a FIDL v2 union inline object (`ordinal: u64` + envelope).
pub const FIDL_UNION_SIZE: usize = 16;

/// Size in bytes of an inline handle presence indicator (`zx_handle_t`).
pub const FIDL_HANDLE_SIZE: usize = 4;

/// RFC-0059 maximum vector/string element count (`u32::MAX`).
pub const FIDL_MAX_VECTOR_COUNT: usize = u32::MAX as usize;

/// Absence indicator (`FIDL_ALLOC_ABSENT`).
pub const FIDL_ALLOC_ABSENT: u64 = 0x0000_0000_0000_0000;

/// Presence indicator (`FIDL_ALLOC_PRESENT`).
pub const FIDL_ALLOC_PRESENT: u64 = 0xffff_ffff_ffff_ffff;

/// Handle absence indicator (`FIDL_HANDLE_ABSENT`).
pub const FIDL_HANDLE_ABSENT: u32 = 0x0000_0000;

/// Handle presence indicator (`FIDL_HANDLE_PRESENT`).
pub const FIDL_HANDLE_PRESENT: u32 = 0xffff_ffff;

/// Handle presence indicator zero-extended to 64 bits (4-byte handle + 4-byte zero padding).
pub const FIDL_HANDLE_PRESENT_PADDED: u64 = FIDL_HANDLE_PRESENT as u64;

const _: () = assert!(FIDL_HANDLE_PRESENT_PADDED == 0x0000_0000_ffff_ffff);

/// Envelope `flags` bit 0: value is stored inline (`FIDL_ENVELOPE_FLAGS_INLINING_MASK`).
pub const FIDL_ENVELOPE_FLAGS_INLINING: u32 = 0x0001;

/// `zx_obj_type_t` wildcard (`ZX_OBJ_TYPE_NONE`): any object type is accepted.
pub const ZX_OBJ_TYPE_NONE: u32 = 0;

/// Optional-string header classification: invalid encoding.
pub const OPT_STRING_INVALID: u32 = 0;
/// Optional-string header classification: valid absent (`None`) string.
pub const OPT_STRING_ABSENT: u32 = 1;
/// Optional-string header classification: valid present (`Some`) string header.
pub const OPT_STRING_PRESENT: u32 = 2;

/// Envelope classification: invalid encoding.
pub const ENVELOPE_INVALID: u32 = 0;
/// Envelope classification: zero (absent) envelope (all 8 bytes zero).
pub const ENVELOPE_ZERO: u32 = 1;
/// Envelope classification: present envelope with an inline (`<= 4` byte) value.
pub const ENVELOPE_INLINE: u32 = 2;
/// Envelope classification: present envelope with an out-of-line value.
pub const ENVELOPE_OUT_OF_LINE: u32 = 3;

/// Vector header classification: invalid encoding.
pub const VECTOR_INVALID: u32 = 0;
/// Vector header classification: absent (`null`) optional vector.
pub const VECTOR_ABSENT: u32 = 1;
/// Vector header classification: present vector.
pub const VECTOR_PRESENT: u32 = 2;

/// Table header classification: invalid encoding.
pub const TABLE_INVALID: u32 = 0;
/// Table header classification: empty table (`max_ordinal == 0`).
pub const TABLE_EMPTY: u32 = 1;
/// Table header classification: non-empty table (`max_ordinal > 0`).
pub const TABLE_NON_EMPTY: u32 = 2;

/// Union header classification: invalid encoding.
pub const UNION_INVALID: u32 = 0;
/// Union header classification: absent (`null`) optional union.
pub const UNION_ABSENT: u32 = 1;
/// Union header classification: present union with a known variant ordinal.
pub const UNION_KNOWN: u32 = 2;
/// Union header classification: present flexible union with an unknown ordinal.
pub const UNION_UNKNOWN: u32 = 3;

/// Handle presence classification: invalid encoding.
pub const HANDLE_INVALID: u32 = 0;
/// Handle presence classification: absent optional handle.
pub const HANDLE_ABSENT: u32 = 1;
/// Handle presence classification: present handle.
pub const HANDLE_PRESENT: u32 = 2;

// ============================================================================
// Idiomatic Rust Classification Types
// ============================================================================

/// Kind of a valid FIDL v2 envelope.
#[repr(u8)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum EnvelopeKind {
    /// Zero (absent) envelope (`0x0000_0000_0000_0000`).
    Zero = 1,
    /// Inline (`<= 4` byte) value envelope (`flags == 0x0001`).
    Inline = 2,
    /// Out-of-line value envelope (`flags == 0x0000`, `num_bytes >= 8 && num_bytes % 8 == 0`).
    OutOfLine = 3,
}

/// Decoded valid FIDL v2 envelope header.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Envelope {
    Zero,
    Inline { value: u32, num_handles: u16 },
    OutOfLine { num_bytes: u32, num_handles: u16 },
}

impl Envelope {
    /// Return the [`EnvelopeKind`] of this envelope.
    #[inline(always)]
    pub const fn kind(&self) -> EnvelopeKind {
        match self {
            Self::Zero => EnvelopeKind::Zero,
            Self::Inline { .. } => EnvelopeKind::Inline,
            Self::OutOfLine { .. } => EnvelopeKind::OutOfLine,
        }
    }
}

/// Decoded valid FIDL v2 union header.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum UnionHeader {
    Absent,
    Known { ordinal: u64, env_kind: EnvelopeKind },
    Unknown { ordinal: u64, env_kind: EnvelopeKind },
}

// ============================================================================
// Private Strict-Align Helpers
// ============================================================================

/// Read a little-endian `u64` from 8-byte-aligned `ptr` (single `ldr x`).
///
/// # Safety
///
/// `ptr` must be 8-byte aligned and valid for reading 8 initialized bytes.
#[inline(always)]
unsafe fn read_u64_le(ptr: *const u8) -> u64 {
    // SAFETY: Caller guarantees `ptr` is 8-byte aligned and valid for an 8-byte read.
    u64::from_le(unsafe { (ptr as *const u64).read() })
}

/// Read a little-endian `u32` from 4-byte-aligned `ptr` (single `ldr w`).
///
/// # Safety
///
/// `ptr` must be 4-byte aligned and valid for reading 4 initialized bytes.
#[inline(always)]
unsafe fn read_u32_le(ptr: *const u8) -> u32 {
    // SAFETY: Caller guarantees `ptr` is 4-byte aligned and valid for a 4-byte read.
    u32::from_le(unsafe { (ptr as *const u32).read() })
}

/// Classify a raw 8-byte envelope word `word` (little-endian `fidl_envelope_t`).
#[inline(always)]
fn classify_envelope(word: u64) -> u32 {
    let lo = word as u32;
    let nh = ((word >> 32) & 0xffff) as u32;
    let flags = (word >> 48) as u32;
    if flags == FIDL_ENVELOPE_FLAGS_INLINING {
        if nh <= 1 { ENVELOPE_INLINE } else { ENVELOPE_INVALID }
    } else if flags != 0 {
        ENVELOPE_INVALID
    } else if word == 0 {
        ENVELOPE_ZERO
    } else if lo >= 8 && (lo & 7) == 0 && (nh << 2) <= lo {
        ENVELOPE_OUT_OF_LINE
    } else {
        ENVELOPE_INVALID
    }
}

// ============================================================================
// Private Inline Implementation Kernels (0-byte stack frame, zero duplication)
// ============================================================================

/// Validate RFC-3629 UTF-8 over `[ptr, ptr + len)`.
///
/// # Safety
///
/// `ptr` must be valid for reading `len` initialized bytes.
#[inline(always)]
unsafe fn is_valid_utf8_impl(ptr: *const u8, len: u32) -> bool {
    let mut i: u32 = 0;
    while i < len {
        // SAFETY: `i < len` and caller guarantees `[ptr, ptr + len)` is readable.
        let b0 = unsafe { *ptr.add(i as usize) };
        if b0 <= 0x7F {
            i += 1;
        } else if (0xC2..=0xDF).contains(&b0) {
            if len - i < 2 {
                return false;
            }
            // SAFETY: `len - i >= 2`, so `i + 1 < len`.
            let b1 = unsafe { *ptr.add((i + 1) as usize) };
            if !(0x80..=0xBF).contains(&b1) {
                return false;
            }
            i += 2;
        } else if b0 == 0xE0 {
            if len - i < 3 {
                return false;
            }
            // SAFETY: `len - i >= 3`, so `i + 1 < len` and `i + 2 < len`.
            let (b1, b2) = unsafe { (*ptr.add((i + 1) as usize), *ptr.add((i + 2) as usize)) };
            if !(0xA0..=0xBF).contains(&b1) || !(0x80..=0xBF).contains(&b2) {
                return false;
            }
            i += 3;
        } else if (0xE1..=0xEC).contains(&b0) || (0xEE..=0xEF).contains(&b0) {
            if len - i < 3 {
                return false;
            }
            // SAFETY: `len - i >= 3`, so `i + 1 < len` and `i + 2 < len`.
            let (b1, b2) = unsafe { (*ptr.add((i + 1) as usize), *ptr.add((i + 2) as usize)) };
            if !(0x80..=0xBF).contains(&b1) || !(0x80..=0xBF).contains(&b2) {
                return false;
            }
            i += 3;
        } else if b0 == 0xED {
            if len - i < 3 {
                return false;
            }
            // SAFETY: `len - i >= 3`, so `i + 1 < len` and `i + 2 < len`.
            let (b1, b2) = unsafe { (*ptr.add((i + 1) as usize), *ptr.add((i + 2) as usize)) };
            if !(0x80..=0x9F).contains(&b1) || !(0x80..=0xBF).contains(&b2) {
                return false;
            }
            i += 3;
        } else if b0 == 0xF0 {
            if len - i < 4 {
                return false;
            }
            // SAFETY: `len - i >= 4`, so `i + 1`, `i + 2`, `i + 3` are all `< len`.
            let (b1, b2, b3) = unsafe {
                (*ptr.add((i + 1) as usize), *ptr.add((i + 2) as usize), *ptr.add((i + 3) as usize))
            };
            if !(0x90..=0xBF).contains(&b1)
                || !(0x80..=0xBF).contains(&b2)
                || !(0x80..=0xBF).contains(&b3)
            {
                return false;
            }
            i += 4;
        } else if (0xF1..=0xF3).contains(&b0) {
            if len - i < 4 {
                return false;
            }
            // SAFETY: `len - i >= 4`, so `i + 1`, `i + 2`, `i + 3` are all `< len`.
            let (b1, b2, b3) = unsafe {
                (*ptr.add((i + 1) as usize), *ptr.add((i + 2) as usize), *ptr.add((i + 3) as usize))
            };
            if !(0x80..=0xBF).contains(&b1)
                || !(0x80..=0xBF).contains(&b2)
                || !(0x80..=0xBF).contains(&b3)
            {
                return false;
            }
            i += 4;
        } else if b0 == 0xF4 {
            if len - i < 4 {
                return false;
            }
            // SAFETY: `len - i >= 4`, so `i + 1`, `i + 2`, `i + 3` are all `< len`.
            let (b1, b2, b3) = unsafe {
                (*ptr.add((i + 1) as usize), *ptr.add((i + 2) as usize), *ptr.add((i + 3) as usize))
            };
            if !(0x80..=0x8F).contains(&b1)
                || !(0x80..=0xBF).contains(&b2)
                || !(0x80..=0xBF).contains(&b3)
            {
                return false;
            }
            i += 4;
        } else {
            return false;
        }
    }
    true
}

/// Validate a 16-byte optional string header at `body`.
///
/// # Safety
///
/// When `nbytes >= 16`, `body` must be 8-byte aligned and valid for reading two `u64` words.
#[inline(always)]
unsafe fn validate_opt_string_header_impl(
    body: *const u64,
    nbytes: u32,
    max_len: u32,
) -> (u32, usize) {
    if nbytes < 16 {
        return (OPT_STRING_INVALID, 0);
    }
    // SAFETY: `nbytes >= 16`, and caller guarantees `body` is 8-byte aligned and readable for 16 bytes.
    let (count, presence) = unsafe { (u64::from_le(*body), u64::from_le(*body.add(1))) };
    let ool_len = (nbytes - 16) as u64;
    if presence == FIDL_ALLOC_ABSENT {
        if count == 0 && ool_len == 0 { (OPT_STRING_ABSENT, 0) } else { (OPT_STRING_INVALID, 0) }
    } else if presence == FIDL_ALLOC_PRESENT {
        if count > (max_len as u64) {
            return (OPT_STRING_INVALID, 0);
        }
        let aligned = (count + 7) & !7u64;
        if ool_len == aligned {
            (OPT_STRING_PRESENT, count as usize)
        } else {
            (OPT_STRING_INVALID, 0)
        }
    } else {
        (OPT_STRING_INVALID, 0)
    }
}

/// Validate a 16-byte FIDL vector header at `ptr`.
///
/// # Safety
///
/// When `len >= FIDL_VECTOR_HEADER_SIZE`, `ptr` must be 8-byte aligned and valid for reading
/// `FIDL_VECTOR_HEADER_SIZE` initialized bytes.
#[inline(always)]
unsafe fn validate_vector_header_impl(
    ptr: *const u8,
    len: usize,
    max_count: u64,
    elem_size: u64,
    nullable: bool,
) -> (u32, u64) {
    if len >= FIDL_VECTOR_HEADER_SIZE {
        // SAFETY: `len >= 16`, and caller guarantees `ptr` is 8-byte aligned and readable for 16 bytes.
        let (count, presence) = unsafe { (read_u64_le(ptr), read_u64_le(ptr.add(8))) };
        if presence == FIDL_ALLOC_ABSENT {
            if count == 0 && nullable {
                return (VECTOR_ABSENT, 0);
            }
        } else if presence == FIDL_ALLOC_PRESENT
            && count <= max_count
            && (count >> 32) == 0
            && (elem_size >> 32) == 0
        {
            return (VECTOR_PRESENT, count);
        }
    }
    (VECTOR_INVALID, 0)
}

/// Validate a 16-byte FIDL table header at `ptr`.
///
/// # Safety
///
/// When `len >= FIDL_VECTOR_HEADER_SIZE`, `ptr` must be 8-byte aligned and valid for reading
/// `FIDL_VECTOR_HEADER_SIZE` initialized bytes.
#[inline(always)]
unsafe fn validate_table_header_impl(
    ptr: *const u8,
    len: usize,
    max_ordinal_cap: u64,
) -> (u32, u64) {
    if len >= FIDL_VECTOR_HEADER_SIZE {
        // SAFETY: `len >= 16`, and caller guarantees `ptr` is 8-byte aligned and readable for 16 bytes.
        let (max_ordinal, presence) = unsafe { (read_u64_le(ptr), read_u64_le(ptr.add(8))) };
        if presence == FIDL_ALLOC_PRESENT {
            if max_ordinal == 0 {
                return (TABLE_EMPTY, 0);
            } else if max_ordinal <= max_ordinal_cap && (max_ordinal >> 32) == 0 {
                return (TABLE_NON_EMPTY, max_ordinal);
            }
        }
    }
    (TABLE_INVALID, 0)
}

/// Validate a 4-byte inline handle presence indicator at `ptr`.
///
/// # Safety
///
/// When `len >= FIDL_HANDLE_SIZE`, `ptr` must be 4-byte aligned and valid for reading
/// `FIDL_HANDLE_SIZE` initialized bytes.
#[inline(always)]
unsafe fn validate_handle_presence_impl(ptr: *const u8, len: usize, nullable: bool) -> u32 {
    if len < FIDL_HANDLE_SIZE {
        return HANDLE_INVALID;
    }
    // SAFETY: `len >= 4`, and caller guarantees `ptr` is 4-byte aligned and readable for 4 bytes.
    let v = unsafe { read_u32_le(ptr) };
    if v == FIDL_HANDLE_PRESENT {
        HANDLE_PRESENT
    } else if v == FIDL_HANDLE_ABSENT && nullable {
        HANDLE_ABSENT
    } else {
        HANDLE_INVALID
    }
}

// ============================================================================
// Idiomatic Safe Rust Slice Validators & Header Helpers
// ============================================================================

/// Return `true` iff every byte in `bytes` is `0x00`.
#[curry::verified]
pub fn all_zero(bytes: &[u8]) -> bool {
    let ptr = bytes.as_ptr();
    let len = bytes.len();
    let mut i: usize = 0;
    while i < len {
        // SAFETY: `i < bytes.len()`, so `ptr.add(i)` is in-bounds of `bytes`.
        if unsafe { *ptr.add(i) } != 0 {
            return false;
        }
        i += 1;
    }
    true
}

/// Strict RFC-3629 UTF-8 validator over `bytes`, matching
/// `Fuchsia.Fidl.Wire.isValidUtf8`.
#[curry::verified]
pub fn is_valid_utf8(bytes: &[u8]) -> bool {
    let Ok(len) = u32::try_from(bytes.len()) else {
        return false;
    };
    // SAFETY: `bytes.as_ptr()` is valid for reading `len == bytes.len()` initialized bytes.
    unsafe { is_valid_utf8_impl(bytes.as_ptr(), len) }
}

/// Validate a 16-byte FIDL v2 strict transactional header at 8-byte-aligned
/// `buf` against `expected_ordinal` and `require_nonzero_txid`.
///
/// Returns `Some(txid)` on success or `None` if invalid or unaligned.
#[curry::verified]
pub fn check_header(buf: &[u8], expected_ordinal: u64, require_nonzero_txid: bool) -> Option<u32> {
    check_header_with_flags(
        buf,
        expected_ordinal,
        require_nonzero_txid,
        FIDL_DYNAMIC_FLAGS_STRICT,
        0,
    )
}

/// Validate a 16-byte FIDL v2 transactional header at 8-byte-aligned `buf`
/// against `expected_ordinal`, `require_nonzero_txid`, `dyn_flags`, and
/// minimum body byte count `min_body`.
///
/// Returns `Some(txid)` on success or `None` if invalid or unaligned.
#[curry::verified]
pub fn check_header_with_flags(
    buf: &[u8],
    expected_ordinal: u64,
    require_nonzero_txid: bool,
    dyn_flags: u8,
    min_body: usize,
) -> Option<u32> {
    if buf.len() < FIDL_HEADER_SIZE || ((buf.as_ptr() as usize) & 7) != 0 {
        return None;
    }
    if buf.len() - FIDL_HEADER_SIZE < min_body {
        return None;
    }
    let p = buf.as_ptr() as *const u64;
    // SAFETY: Checked above that `buf` is 8-byte aligned and at least `FIDL_HEADER_SIZE` (16) bytes.
    let (word0, ordinal) = unsafe { (u64::from_le(*p), u64::from_le(*p.add(1))) };
    let txid = word0 as u32;
    let flags0 = ((word0 >> 32) & 0xff) as u8;
    let msg_dyn_flags = ((word0 >> 48) & 0xff) as u8;
    let magic = ((word0 >> 56) & 0xff) as u8;

    if magic != FIDL_MAGIC_NUMBER_INITIAL
        || (flags0 & FIDL_AT_REST_FLAGS_0_USE_V2) != FIDL_AT_REST_FLAGS_0_USE_V2
        || msg_dyn_flags != dyn_flags
        || ordinal == 0
        || ordinal != expected_ordinal
        || (require_nonzero_txid && txid == 0)
    {
        return None;
    }
    Some(txid)
}

/// Write a canonical 16-byte FIDL v2 transactional header (`txid`, `ordinal`,
/// strict or flexible dynamic flags) into 8-byte-aligned `buf`.
///
/// Returns `true` iff `buf` is 8-byte aligned and at least 16 bytes long.
#[curry::verified]
pub fn write_header(buf: &mut [u8], txid: u32, ordinal: u64, flexible: bool) -> bool {
    if buf.len() < FIDL_HEADER_SIZE || ((buf.as_mut_ptr() as usize) & 7) != 0 {
        return false;
    }
    let upper =
        if flexible { FIDL_HEADER_WORD0_FLEXIBLE_UPPER } else { FIDL_HEADER_WORD0_CANONICAL_UPPER };
    let word0 = upper | (txid as u64);
    let p = buf.as_mut_ptr() as *mut u64;
    // SAFETY: Checked above that `buf` is 8-byte aligned and at least `FIDL_HEADER_SIZE` (16) bytes
    // of uniquely borrowed mutable memory.
    unsafe {
        *p = word0.to_le();
        *p.add(1) = ordinal.to_le();
    }
    true
}

/// Validate the 16-byte inline header and total byte length of an optional
/// bounded FIDL v2 string (`string:<max_len, optional>`) in 8-byte-aligned `body`.
///
/// Returns:
/// - `None` if invalid or unaligned,
/// - `Some(None)` if valid absent (`None`),
/// - `Some(Some(byte_len))` if valid present (`Some`) string header.
#[curry::verified]
pub fn validate_opt_string_header(body: &[u8], max_len: u32) -> Option<Option<usize>> {
    if body.len() < FIDL_VECTOR_HEADER_SIZE || ((body.as_ptr() as usize) & 7) != 0 {
        return None;
    }
    let Ok(nbytes) = u32::try_from(body.len()) else {
        return None;
    };
    // SAFETY: Checked above that `body` is 8-byte aligned and at least 16 bytes long.
    let (kind, count) =
        unsafe { validate_opt_string_header_impl(body.as_ptr() as *const u64, nbytes, max_len) };
    match kind {
        OPT_STRING_ABSENT => Some(None),
        OPT_STRING_PRESENT => Some(Some(count)),
        _ => None,
    }
}

/// Validate an 8-byte FIDL v2 envelope at 8-byte-aligned `buf`.
#[curry::verified]
pub fn validate_envelope(buf: &[u8]) -> Option<Envelope> {
    if buf.len() < FIDL_ENVELOPE_SIZE || ((buf.as_ptr() as usize) & 7) != 0 {
        return None;
    }
    // SAFETY: Checked above that `buf` is 8-byte aligned and at least `FIDL_ENVELOPE_SIZE` (8) bytes.
    let word = unsafe { read_u64_le(buf.as_ptr()) };
    let lo = word as u32;
    let nh = ((word >> 32) & 0xffff) as u16;
    let flags = (word >> 48) as u32;
    if flags == FIDL_ENVELOPE_FLAGS_INLINING {
        if nh <= 1 { Some(Envelope::Inline { value: lo, num_handles: nh }) } else { None }
    } else if flags != 0 {
        None
    } else if word == 0 {
        Some(Envelope::Zero)
    } else if lo >= 8 && (lo & 7) == 0 && ((nh as u32) << 2) <= lo {
        Some(Envelope::OutOfLine { num_bytes: lo, num_handles: nh })
    } else {
        None
    }
}

/// Validate a 16-byte FIDL vector header (`count: u64`, `presence: u64`) at
/// 8-byte-aligned `buf`.
///
/// Returns `None` if invalid, `Some(None)` if absent, or `Some(Some(count))`
/// if present.
#[curry::verified]
pub fn validate_vector_header(
    buf: &[u8],
    max_count: u64,
    elem_size: u64,
    nullable: bool,
) -> Option<Option<u64>> {
    if buf.len() < FIDL_VECTOR_HEADER_SIZE || ((buf.as_ptr() as usize) & 7) != 0 {
        return None;
    }
    // SAFETY: Checked above that `buf` is 8-byte aligned and at least `FIDL_VECTOR_HEADER_SIZE` bytes.
    let (kind, out) = unsafe {
        validate_vector_header_impl(buf.as_ptr(), buf.len(), max_count, elem_size, nullable)
    };
    match kind {
        VECTOR_ABSENT => Some(None),
        VECTOR_PRESENT => Some(Some(out)),
        _ => None,
    }
}

/// Validate a 16-byte FIDL v2 table header (`max_ordinal: u64`, `presence: u64`)
/// at 8-byte-aligned `buf`, returning `Some(max_ordinal)` when valid.
#[curry::verified]
pub fn validate_table_header(buf: &[u8], max_ordinal_cap: u64) -> Option<u64> {
    if buf.len() < FIDL_VECTOR_HEADER_SIZE || ((buf.as_ptr() as usize) & 7) != 0 {
        return None;
    }
    // SAFETY: Checked above that `buf` is 8-byte aligned and at least `FIDL_VECTOR_HEADER_SIZE` bytes.
    let (kind, out) =
        unsafe { validate_table_header_impl(buf.as_ptr(), buf.len(), max_ordinal_cap) };
    match kind {
        TABLE_EMPTY => Some(0),
        TABLE_NON_EMPTY => Some(out),
        _ => None,
    }
}

/// Validate a 16-byte FIDL v2 union header at 8-byte-aligned `buf`.
#[curry::verified]
pub fn validate_union_header(
    buf: &[u8],
    max_known_ordinal: u64,
    flexible: bool,
    nullable: bool,
) -> Option<UnionHeader> {
    if buf.len() < FIDL_UNION_SIZE || ((buf.as_ptr() as usize) & 7) != 0 {
        return None;
    }
    // SAFETY: Checked above that `buf` is 8-byte aligned and at least `FIDL_UNION_SIZE` bytes.
    let (ordinal, env_word) =
        unsafe { (read_u64_le(buf.as_ptr()), read_u64_le(buf.as_ptr().add(8))) };
    if ordinal == 0 {
        return if env_word == 0 && nullable { Some(UnionHeader::Absent) } else { None };
    }
    let env_kind = match classify_envelope(env_word) {
        ENVELOPE_INLINE => EnvelopeKind::Inline,
        ENVELOPE_OUT_OF_LINE => EnvelopeKind::OutOfLine,
        _ => return None,
    };
    if ordinal <= max_known_ordinal {
        Some(UnionHeader::Known { ordinal, env_kind })
    } else if flexible {
        Some(UnionHeader::Unknown { ordinal, env_kind })
    } else {
        None
    }
}

/// Validate a 4-byte inline handle presence indicator at 4-byte-aligned `buf`.
///
/// Returns `None` if invalid, `Some(false)` if absent, or `Some(true)` if present.
#[curry::verified]
pub fn validate_handle_presence(buf: &[u8], nullable: bool) -> Option<bool> {
    if buf.len() < FIDL_HANDLE_SIZE || ((buf.as_ptr() as usize) & 3) != 0 {
        return None;
    }
    // SAFETY: Checked above that `buf` is 4-byte aligned and at least `FIDL_HANDLE_SIZE` bytes.
    match unsafe { validate_handle_presence_impl(buf.as_ptr(), buf.len(), nullable) } {
        HANDLE_ABSENT => Some(false),
        HANDLE_PRESENT => Some(true),
        _ => None,
    }
}

/// Check a received handle's `(obj_type, rights)` against a FIDL
/// `zx.Handle:<req_type, req_rights>` constraint.
#[curry::verified]
pub fn validate_handle_rights(obj_type: u32, rights: u32, req_type: u32, req_rights: u32) -> bool {
    (req_type == ZX_OBJ_TYPE_NONE || obj_type == req_type) && (rights & req_rights) == req_rights
}
