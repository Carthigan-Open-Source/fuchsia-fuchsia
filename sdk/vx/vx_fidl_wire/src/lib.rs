// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Reusable `#![no_std]` FIDL v2 wire-format primitives for verified Fuchsia
//! AArch64 binaries.
//!
//! Matches `docs/reference/fidl/language/wire-format/README.md`,
//! RFC-0059 (32-bit vector counts), RFC-0113 (inline envelopes),
//! `zircon/system/public/zircon/fidl.h`, and the FIDL wire specifications in
//! `//sdk/vx/specs/fidl/wire/`.
//!
//! Provides:
//! - Canonical FIDL v2 wire constants (including flexible header word 0 and
//!   padded handle presence markers).
//! - Safe, idiomatic Rust slice/option validators (`#[curry::verified]`)
//!   for SDK crates (`vx_fidl`, `vx_fidl_walk`, `vx_vfs`) and
//!   `//tools/fidl/fidlgen_curry`-generated codecs.
#![no_std]
#![forbid(unsafe_code)]

use vx_core::slice::{read_u32_le, read_u64_le, write_u64_le};

pub use vx_core::slice::all_zero;
pub use vx_core::str::is_valid_utf8;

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

/// Bitmask of defined RFC-0138 dynamic flag bits (`FIDL_DYNAMIC_FLAGS_FLEXIBLE`, bit 7).
///
/// Unrecognized/reserved lower bits (`0x01..=0x7f`) are ignored on decode per RFC-0138
/// and upstream `fidl::encoding::DynamicFlags::from_bits_truncate`.
pub const FIDL_DYNAMIC_FLAGS_KNOWN_MASK: u8 = FIDL_DYNAMIC_FLAGS_FLEXIBLE;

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

/// Canonical FIDL v2 epitaph ordinal (`kFidlOrdinalEpitaph`).
pub const FIDL_ORDINAL_EPITAPH: u64 = 0xFFFF_FFFF_FFFF_FFFF;

/// Body size in bytes of `fidl_epitaph_t` (4-byte `zx_status_t` + 4-byte zero padding).
const FIDL_EPITAPH_BODY_SIZE: usize = 8;

/// Wire size in bytes of a canonical FIDL v2 epitaph (`fidl_epitaph_t`).
pub const FIDL_EPITAPH_SIZE: usize = FIDL_HEADER_SIZE + FIDL_EPITAPH_BODY_SIZE;

/// Size in bytes of `fidl_vector_t` / `fidl_string_t` / table inline header (`count: u64, presence: u64`).
pub const FIDL_VECTOR_HEADER_SIZE: usize = 16;

/// Size in bytes of a FIDL v2 envelope (`fidl_envelope_t`).
pub const FIDL_ENVELOPE_SIZE: usize = 8;

/// Size in bytes of a FIDL v2 union inline object (`ordinal: u64` + envelope).
pub const FIDL_UNION_SIZE: usize = 16;

/// RFC-0138 flexible two-way result union ordinal for `framework_err`.
pub const FIDL_FRAMEWORK_ERR_UNION_ORDINAL: u64 = 3;

/// RFC-0138 `fidl.FrameworkErr::UNKNOWN_METHOD` (`-2i32`).
pub const FIDL_FRAMEWORK_ERR_UNKNOWN_METHOD: i32 = -2;

/// Wire size in bytes of an RFC-0138 `FrameworkErr` reply (`fidl_message_header_t` + union).
pub const FIDL_FRAMEWORK_ERR_REPLY_SIZE: usize = FIDL_HEADER_SIZE + FIDL_UNION_SIZE;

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

/// `zx_rights_t` wildcard (`ZX_RIGHT_SAME_RIGHTS`): unconstrained handle rights,
/// matching `Schema.lean` (`zxRightSameRights`).
pub const ZX_RIGHT_SAME_RIGHTS: u32 = 0x8000_0000;

/// Envelope classification: invalid encoding.
pub const ENVELOPE_INVALID: u32 = 0;
/// Envelope classification: zero (absent) envelope (all 8 bytes zero).
pub const ENVELOPE_ZERO: u32 = 1;
/// Envelope classification: present envelope with an inline (`<= 4` byte) value.
pub const ENVELOPE_INLINE: u32 = 2;
/// Envelope classification: present envelope with an out-of-line value.
pub const ENVELOPE_OUT_OF_LINE: u32 = 3;

/// Union header classification: invalid encoding.
pub const UNION_INVALID: u32 = 0;
/// Union header classification: absent (`null`) optional union.
pub const UNION_ABSENT: u32 = 1;
/// Union header classification: present union with a known variant ordinal.
pub const UNION_KNOWN: u32 = 2;
/// Union header classification: present flexible union with an unknown ordinal.
pub const UNION_UNKNOWN: u32 = 3;

// ============================================================================
// Idiomatic Rust Classification Types
// ============================================================================

/// Kind of a valid FIDL v2 envelope.
#[curry::stable]
#[repr(u8)]
#[derive(Copy, Clone, PartialEq, Eq)]
pub enum EnvelopeKind {
    /// Zero (absent) envelope (`0x0000_0000_0000_0000`).
    Zero = 1,
    /// Inline (`<= 4` byte) value envelope (`flags == 0x0001`).
    Inline = 2,
    /// Out-of-line value envelope (`flags == 0x0000`, `num_bytes >= 8 && num_bytes % 8 == 0`).
    OutOfLine = 3,
}

/// Decoded valid FIDL v2 envelope header.
#[curry::stable]
#[repr(u16)]
#[derive(Copy, Clone, PartialEq, Eq)]
pub enum Envelope {
    Zero = 0,
    Inline { num_handles: u16, value: u32 } = 1,
    OutOfLine { num_handles: u16, num_bytes: u32 } = 2,
}

const _: () = assert!(core::mem::size_of::<Envelope>() == 8);
const _: () = assert!(core::mem::align_of::<Envelope>() == 4);
const _: () = assert!(core::mem::size_of::<Option<Envelope>>() == 8);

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
#[curry::stable]
#[repr(u8)]
#[derive(Copy, Clone, PartialEq, Eq)]
pub enum UnionHeader {
    Absent = 0,
    Known { env_kind: EnvelopeKind, ordinal: u64 } = 1,
    Unknown { env_kind: EnvelopeKind, ordinal: u64 } = 2,
}

const _: () = assert!(core::mem::size_of::<UnionHeader>() == 16);
const _: () = assert!(core::mem::align_of::<UnionHeader>() == 8);
const _: () = assert!(core::mem::size_of::<Option<UnionHeader>>() == 16);

/// Decoded 16-byte FIDL v2 transactional message header (`fidl_message_header_t`).
#[curry::stable]
#[repr(C)]
#[derive(Copy, Clone, PartialEq, Eq)]
pub struct Header {
    pub ordinal: core::num::NonZeroU64,
    pub txid: u32,
    pub dynamic_flags: u8,
}

const _: () = assert!(core::mem::size_of::<Header>() == 16);
const _: () = assert!(core::mem::align_of::<Header>() == 8);
const _: () = assert!(core::mem::size_of::<Option<Header>>() == 16);
const _: () = assert!(core::mem::offset_of!(Header, ordinal) == 0);
const _: () = assert!(core::mem::offset_of!(Header, txid) == 8);
const _: () = assert!(core::mem::offset_of!(Header, dynamic_flags) == 12);

// ============================================================================
// Idiomatic Safe Rust Slice Validators & Header Helpers
// ============================================================================

#[inline(always)]
fn parse_header_inline(buf: &[u8]) -> Option<Header> {
    if buf.len() < FIDL_HEADER_SIZE || ((buf.as_ptr() as usize) & 7) != 0 {
        return None;
    }
    let word0 = read_u64_le(buf, 0)?;
    let ordinal = read_u64_le(buf, 8)?;
    let txid = word0 as u32;
    let flags0 = ((word0 >> 32) & 0xff) as u8;
    let dynamic_flags = ((word0 >> 48) & 0xff) as u8;
    let magic = ((word0 >> 56) & 0xff) as u8;
    if magic != FIDL_MAGIC_NUMBER_INITIAL
        || (flags0 & FIDL_AT_REST_FLAGS_0_USE_V2) != FIDL_AT_REST_FLAGS_0_USE_V2
    {
        return None;
    }
    let ordinal = core::num::NonZeroU64::new(ordinal)?;
    Some(Header { ordinal, txid, dynamic_flags })
}

#[inline(always)]
fn check_header_inline(
    buf: &[u8],
    expected_ordinal: u64,
    require_nonzero_txid: bool,
    min_body: usize,
) -> Option<u32> {
    let hdr = parse_header_inline(buf)?;
    if buf.len() - FIDL_HEADER_SIZE < min_body
        || hdr.ordinal.get() != expected_ordinal
        || (require_nonzero_txid && hdr.txid == 0)
    {
        return None;
    }
    Some(hdr.txid)
}

/// Parse and structurally validate a 16-byte FIDL v2 transactional header at
/// 8-byte-aligned `buf` (magic `0x01`, `USE_VERSION_V2` flag, non-zero ordinal).
///
/// Accepts all `dynamic_flags` values (RFC-0138) and all non-zero ordinals
/// including [`FIDL_ORDINAL_EPITAPH`]; callers expecting a regular request,
/// reply, or event must filter `ordinal` and `txid` as appropriate.
#[curry::verified]
pub fn parse_header(buf: &[u8]) -> Option<Header> {
    parse_header_inline(buf)
}

/// Decode a canonical 24-byte FIDL v2 epitaph (`fidl_epitaph_t`) from
/// 8-byte-aligned `msg`, returning its raw `zx_status_t` (`i32`) if valid.
///
/// Validates `msg.len() == FIDL_EPITAPH_SIZE`, `txid == 0`,
/// `ordinal == FIDL_ORDINAL_EPITAPH`, zero trailing 4-byte padding, and all
/// 256 `dynamic_flags` values per RFC-0138.
#[curry::verified]
pub fn decode_epitaph_raw(msg: &[u8]) -> Option<i32> {
    if msg.len() != FIDL_EPITAPH_SIZE {
        return None;
    }
    let txid = check_header_inline(msg, FIDL_ORDINAL_EPITAPH, false, FIDL_EPITAPH_BODY_SIZE)?;
    if txid != 0 {
        return None;
    }
    let raw_body = read_u64_le(msg, FIDL_HEADER_SIZE)?;
    if (raw_body >> 32) != 0 {
        return None;
    }
    Some(raw_body as i32)
}

/// Validate a 16-byte FIDL v2 transactional header at 8-byte-aligned `buf`
/// against `expected_ordinal` and `require_nonzero_txid`.
///
/// Per RFC-0138 (`0138_handling_unknown_interactions.md`), all 256 `dynamic_flags`
/// values (`0x00..=0xff`) are accepted on known ordinals.
///
/// Returns `Some(txid)` on success or `None` if invalid or unaligned.
#[curry::verified]
pub fn check_header(buf: &[u8], expected_ordinal: u64, require_nonzero_txid: bool) -> Option<u32> {
    check_header_inline(buf, expected_ordinal, require_nonzero_txid, 0)
}

/// Validate a 16-byte FIDL v2 transactional header at 8-byte-aligned `buf`
/// against `expected_ordinal`, `require_nonzero_txid`, and minimum body byte
/// count `min_body`.
///
/// Per RFC-0138 (`0138_handling_unknown_interactions.md`, "Dynamic concerns") and
/// upstream Fuchsia dynsuite (`CLOSED_SERVER_TEST 14`, `OPEN_SERVER_TEST 35/37/39/41/43`),
/// when receiving a **known** interaction (`ordinal == expected_ordinal`), bindings must
/// NOT verify the strictness bit (`0x80`) or reject unrecognized dynamic flags; all 256
/// `dynamic_flags` values (`0x00..=0xff`) are accepted. `dyn_flags` is retained in the
/// signature for API/ABI stability and ignored on known ordinals.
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
    let _ = dyn_flags;
    check_header_inline(buf, expected_ordinal, require_nonzero_txid, min_body)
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
    write_u64_le(buf, 0, word0) && write_u64_le(buf, 8, ordinal)
}

/// Write a canonical 16-byte FIDL vector/string header `(count, presence)` at
/// `off`, rejecting `(!present && count != 0)` or `count > u32::MAX`.
#[curry::verified]
pub fn write_vec_header(buf: &mut [u8], off: usize, count: usize, present: bool) -> bool {
    if (!present && count != 0) || count > FIDL_MAX_VECTOR_COUNT {
        return false;
    }
    let Some(off8) = off.checked_add(8) else {
        return false;
    };
    let presence = if present { FIDL_ALLOC_PRESENT } else { FIDL_ALLOC_ABSENT };
    write_u64_le(buf, off, count as u64) && write_u64_le(buf, off8, presence)
}

#[inline(always)]
fn write_envelope_zero_inline(buf: &mut [u8], off: usize) -> bool {
    write_u64_le(buf, off, 0)
}

#[inline(always)]
fn write_envelope_inline_inner(buf: &mut [u8], off: usize, value: u32, num_handles: u16) -> bool {
    if num_handles > 1 {
        return false;
    }
    let word = (value as u64)
        | ((num_handles as u64) << 32)
        | ((FIDL_ENVELOPE_FLAGS_INLINING as u64) << 48);
    write_u64_le(buf, off, word)
}

#[inline(always)]
fn write_envelope_ool_inner(buf: &mut [u8], off: usize, num_bytes: u32, num_handles: u16) -> bool {
    if num_bytes < 8 || (num_bytes & 7) != 0 || ((num_handles as u32) << 2) > num_bytes {
        return false;
    }
    let word = (num_bytes as u64) | ((num_handles as u64) << 32);
    write_u64_le(buf, off, word)
}

/// Write a zero (absent) 8-byte FIDL v2 envelope at `off`.
#[curry::verified]
pub fn write_envelope_zero(buf: &mut [u8], off: usize) -> bool {
    write_envelope_zero_inline(buf, off)
}

/// Write a canonical 8-byte inline FIDL v2 envelope at `off` (`num_handles <= 1`).
#[curry::verified]
pub fn write_envelope_inline(buf: &mut [u8], off: usize, value: u32, num_handles: u16) -> bool {
    write_envelope_inline_inner(buf, off, value, num_handles)
}

/// Write a canonical 8-byte out-of-line FIDL v2 envelope at `off`
/// (`num_bytes >= 8`, 8-byte aligned, `(num_handles * 4) <= num_bytes`).
#[curry::verified]
pub fn write_envelope_ool(buf: &mut [u8], off: usize, num_bytes: u32, num_handles: u16) -> bool {
    write_envelope_ool_inner(buf, off, num_bytes, num_handles)
}

/// Write an absent 16-byte optional union header (`ordinal = 0`, zero envelope) at `off`.
#[curry::verified]
pub fn write_union_absent(buf: &mut [u8], off: usize) -> bool {
    let Some(env_off) = off.checked_add(FIDL_ENVELOPE_SIZE) else {
        return false;
    };
    write_envelope_zero_inline(buf, env_off) && write_u64_le(buf, off, 0)
}

/// Write a present 16-byte inline FIDL v2 union header (`ordinal != 0`) at `off`.
#[curry::verified]
pub fn write_union_inline(
    buf: &mut [u8],
    off: usize,
    ordinal: u64,
    value: u32,
    num_handles: u16,
) -> bool {
    if ordinal == 0 {
        return false;
    }
    let Some(env_off) = off.checked_add(FIDL_ENVELOPE_SIZE) else {
        return false;
    };
    write_envelope_inline_inner(buf, env_off, value, num_handles) && write_u64_le(buf, off, ordinal)
}

/// Write a present 16-byte out-of-line FIDL v2 union header (`ordinal != 0`) at `off`.
#[curry::verified]
pub fn write_union_ool(
    buf: &mut [u8],
    off: usize,
    ordinal: u64,
    num_bytes: u32,
    num_handles: u16,
) -> bool {
    if ordinal == 0 {
        return false;
    }
    let Some(env_off) = off.checked_add(FIDL_ENVELOPE_SIZE) else {
        return false;
    };
    write_envelope_ool_inner(buf, env_off, num_bytes, num_handles)
        && write_u64_le(buf, off, ordinal)
}

#[inline(always)]
fn classify_envelope_word(word: u64) -> Option<Envelope> {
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

/// Validate an 8-byte FIDL v2 envelope at 8-byte-aligned `buf`.
#[curry::verified]
pub fn validate_envelope(buf: &[u8]) -> Option<Envelope> {
    if buf.len() < FIDL_ENVELOPE_SIZE || ((buf.as_ptr() as usize) & 7) != 0 {
        return None;
    }
    classify_envelope_word(read_u64_le(buf, 0)?)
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
    let count = read_u64_le(buf, 0)?;
    let presence = read_u64_le(buf, 8)?;
    if presence == FIDL_ALLOC_ABSENT {
        if count == 0 && nullable { Some(None) } else { None }
    } else if presence == FIDL_ALLOC_PRESENT
        && count <= max_count
        && (count >> 32) == 0
        && (elem_size >> 32) == 0
    {
        Some(Some(count))
    } else {
        None
    }
}

/// Validate a 16-byte FIDL v2 table header (`max_ordinal: u64`, `presence: u64`)
/// at 8-byte-aligned `buf`, returning `Some(max_ordinal)` when valid.
#[curry::verified]
pub fn validate_table_header(buf: &[u8], max_ordinal_cap: u64) -> Option<u64> {
    if buf.len() < FIDL_VECTOR_HEADER_SIZE || ((buf.as_ptr() as usize) & 7) != 0 {
        return None;
    }
    let max_ordinal = read_u64_le(buf, 0)?;
    let presence = read_u64_le(buf, 8)?;
    if presence == FIDL_ALLOC_PRESENT && max_ordinal <= max_ordinal_cap && (max_ordinal >> 32) == 0
    {
        Some(max_ordinal)
    } else {
        None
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
    let ordinal = read_u64_le(buf, 0)?;
    let env_word = read_u64_le(buf, FIDL_ENVELOPE_SIZE)?;
    if ordinal == 0 {
        return if env_word == 0 && nullable { Some(UnionHeader::Absent) } else { None };
    }
    let env_kind = match classify_envelope_word(env_word)? {
        Envelope::Inline { .. } => EnvelopeKind::Inline,
        Envelope::OutOfLine { .. } => EnvelopeKind::OutOfLine,
        Envelope::Zero => return None,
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
    let v = read_u32_le(buf, 0)?;
    if v == FIDL_HANDLE_PRESENT {
        Some(true)
    } else if v == FIDL_HANDLE_ABSENT && nullable {
        Some(false)
    } else {
        None
    }
}

/// Check a received handle's `(obj_type, rights)` against a FIDL
/// `zx.Handle:<req_type, req_rights>` constraint.
///
/// Normalizes `ZX_RIGHT_SAME_RIGHTS` (`0x8000_0000`) to `0` (unconstrained
/// rights), matching `Schema.checkHandleSpec` / `WirePredicates.handleRightsOk`.
#[curry::verified]
pub fn validate_handle_rights(obj_type: u32, rights: u32, req_type: u32, req_rights: u32) -> bool {
    let eff_rights = if req_rights == ZX_RIGHT_SAME_RIGHTS { 0 } else { req_rights };
    (req_type == ZX_OBJ_TYPE_NONE || obj_type == req_type) && (rights & eff_rights) == eff_rights
}
