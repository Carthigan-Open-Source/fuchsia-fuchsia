// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Safe, bounds-checked, zero-copy FIDL v2 wire-reading primitives and
//! [`DecodeCursor`] (`#![forbid(unsafe_code)]`).
//!
//! Every verified core function is heap-free, panic-free, alignment-safe,
//! returns without `SRET(x8)`, and keeps AArch64 instruction counts `<= 60`
//! words. Zero-copy typed vector views live in [`crate::vec_views`].

#![forbid(unsafe_code)]

use core::mem::{align_of, offset_of, size_of};

use vx_core::slice::{all_zero, read_u16_le, read_u32_le, read_u64_le, subslice};
use vx_core::str::from_utf8;
use vx_fidl_wire::{
    Envelope, EnvelopeKind, FIDL_ENVELOPE_SIZE, FIDL_HANDLE_ABSENT, FIDL_HANDLE_PRESENT,
    FIDL_UNION_SIZE, FIDL_VECTOR_HEADER_SIZE, validate_envelope, validate_union_header,
    validate_vector_header,
};
use vx_zx::{HandleInfo, NullableHandle, ObjectType, Rights};

use crate::align::pad8;

// ============================================================================
// `WireScalar` Trait
// ============================================================================

/// Scalar, float, enum, or bits element safely readable from and writable to
/// FIDL v2 wire bytes (`#![forbid(unsafe_code)]`).
///
/// Primitive implementations live in [`crate::vec_views`].
pub trait WireScalar: Copy {
    /// Inline wire size in bytes (`1`, `2`, `4`, or `8`).
    const WIRE_SIZE: usize;

    /// Read one element at `(buf, off)`, returning `None` if out of bounds.
    fn read_wire(buf: &[u8], off: usize) -> Option<Self>;

    /// Write one element at `(buf, off)`, returning `false` if out of bounds.
    fn write_wire(self, buf: &mut [u8], off: usize) -> bool;
}

// ============================================================================
// Typed Wire Envelope & Union Header Views (`#[repr(C)]`)
// ============================================================================

/// Validated 8-byte FIDL v2 envelope view (`#[repr(C)]`, 8 bytes;
/// `Option<TableEnvelope>` is 8 bytes via `EnvelopeKind` niche).
#[curry::stable]
#[repr(C)]
#[derive(Copy, Clone, PartialEq, Eq)]
pub struct TableEnvelope {
    /// Inline 4-byte payload (`EnvelopeKind::Inline`), out-of-line byte count
    /// (`EnvelopeKind::OutOfLine`), or `0` (`EnvelopeKind::Zero`).
    pub bytes_or_inline: u32,
    /// Number of handles carried by this envelope (`0..=1` when inline).
    pub num_handles: u16,
    /// Canonical FIDL v2 envelope classification.
    pub kind: EnvelopeKind,
    /// Explicit zero padding for deterministic `#[repr(C)]` ABI layout.
    _pad: u8,
}

const _: () = assert!(size_of::<TableEnvelope>() == 8);
const _: () = assert!(align_of::<TableEnvelope>() == 4);
const _: () = assert!(size_of::<Option<TableEnvelope>>() == 8);
const _: () = assert!(offset_of!(TableEnvelope, bytes_or_inline) == 0);
const _: () = assert!(offset_of!(TableEnvelope, num_handles) == 4);
const _: () = assert!(offset_of!(TableEnvelope, kind) == 6);
const _: () = assert!(offset_of!(TableEnvelope, _pad) == 7);

impl TableEnvelope {
    /// Construct a [`TableEnvelope`] from a validated [`vx_fidl_wire::Envelope`].
    #[inline(always)]
    pub const fn from_envelope(env: Envelope) -> Self {
        match env {
            Envelope::Zero => {
                Self { bytes_or_inline: 0, num_handles: 0, kind: EnvelopeKind::Zero, _pad: 0 }
            }
            Envelope::Inline { value, num_handles } => {
                Self { bytes_or_inline: value, num_handles, kind: EnvelopeKind::Inline, _pad: 0 }
            }
            Envelope::OutOfLine { num_bytes, num_handles } => Self {
                bytes_or_inline: num_bytes,
                num_handles,
                kind: EnvelopeKind::OutOfLine,
                _pad: 0,
            },
        }
    }

    /// Convert into [`vx_fidl_wire::Envelope`].
    #[inline(always)]
    pub const fn into_envelope(self) -> Envelope {
        match self.kind {
            EnvelopeKind::Zero => Envelope::Zero,
            EnvelopeKind::Inline => {
                Envelope::Inline { value: self.bytes_or_inline, num_handles: self.num_handles }
            }
            EnvelopeKind::OutOfLine => Envelope::OutOfLine {
                num_bytes: self.bytes_or_inline,
                num_handles: self.num_handles,
            },
        }
    }

    /// Return `true` iff this is a zero (absent) envelope.
    #[inline(always)]
    pub const fn is_zero(self) -> bool {
        matches!(self.kind, EnvelopeKind::Zero)
    }

    /// Return `true` iff this envelope carries an inline (`<= 4`-byte) payload.
    #[inline(always)]
    pub const fn is_inline(self) -> bool {
        matches!(self.kind, EnvelopeKind::Inline)
    }

    /// Return `true` iff this envelope carries an out-of-line payload.
    #[inline(always)]
    pub const fn is_out_of_line(self) -> bool {
        matches!(self.kind, EnvelopeKind::OutOfLine)
    }
}

/// Validated 16-byte FIDL v2 union header view (`#[repr(C)]`, 16 bytes;
/// `Option<UnionTag>` is 16 bytes via `EnvelopeKind` niche).
#[curry::stable]
#[repr(C)]
#[derive(Copy, Clone, PartialEq, Eq)]
pub struct UnionTag {
    /// Variant ordinal (`0` iff the union is absent).
    pub ordinal: u64,
    /// Validated envelope accompanying `ordinal`.
    pub envelope: TableEnvelope,
}

const _: () = assert!(size_of::<UnionTag>() == 16);
const _: () = assert!(align_of::<UnionTag>() == 8);
const _: () = assert!(size_of::<Option<UnionTag>>() == 16);
const _: () = assert!(offset_of!(UnionTag, ordinal) == 0);
const _: () = assert!(offset_of!(UnionTag, envelope) == 8);

impl UnionTag {
    /// Return `true` iff this union header encodes an absent optional union.
    #[inline(always)]
    pub const fn is_absent(self) -> bool {
        self.ordinal == 0
    }
}

// ============================================================================
// Primitive & Slice Wire Readers
// ============================================================================

/// Read a single byte at `off` from `buf`, returning `None` if out of bounds.
#[curry::verified]
pub fn u8_at(buf: &[u8], off: usize) -> Option<u8> {
    buf.get(off).copied()
}

/// Read a little-endian `u16` at `off` from `buf`, returning `None` if out of bounds.
#[inline(always)]
pub fn u16_at(buf: &[u8], off: usize) -> Option<u16> {
    read_u16_le(buf, off)
}

/// Read a little-endian `u32` at `off` from `buf`, returning `None` if out of bounds.
#[inline(always)]
pub fn u32_at(buf: &[u8], off: usize) -> Option<u32> {
    read_u32_le(buf, off)
}

/// Read a little-endian `u64` at `off` from `buf`, returning `None` if out of bounds.
#[inline(always)]
pub fn u64_at(buf: &[u8], off: usize) -> Option<u64> {
    read_u64_le(buf, off)
}

/// Read a canonical FIDL v2 `bool` (`0x00` or `0x01`) at `off`, returning `None`
/// if out of bounds or non-canonical (`> 1`).
#[curry::verified]
pub fn bool_at(buf: &[u8], off: usize) -> Option<bool> {
    match u8_at(buf, off)? {
        0 => Some(false),
        1 => Some(true),
        _ => None,
    }
}

/// Read a signed `i8` at `off`.
#[inline(always)]
pub fn i8_at(buf: &[u8], off: usize) -> Option<i8> {
    u8_at(buf, off).map(|v| v as i8)
}

/// Read a little-endian `i16` at `off`.
#[inline(always)]
pub fn i16_at(buf: &[u8], off: usize) -> Option<i16> {
    u16_at(buf, off).map(|v| v as i16)
}

/// Read a little-endian `i32` at `off`.
#[inline(always)]
pub fn i32_at(buf: &[u8], off: usize) -> Option<i32> {
    u32_at(buf, off).map(|v| v as i32)
}

/// Read a little-endian `i64` at `off`.
#[inline(always)]
pub fn i64_at(buf: &[u8], off: usize) -> Option<i64> {
    u64_at(buf, off).map(|v| v as i64)
}

/// Read a little-endian IEEE-754 `f32` at `off`.
#[inline(always)]
pub fn f32_at(buf: &[u8], off: usize) -> Option<f32> {
    u32_at(buf, off).map(f32::from_bits)
}

/// Read a little-endian IEEE-754 `f64` at `off`.
#[inline(always)]
pub fn f64_at(buf: &[u8], off: usize) -> Option<f64> {
    u64_at(buf, off).map(f64::from_bits)
}

/// Return the subslice `buf[off..off + len]` without panicking, or `None` on
/// overflow or out-of-bounds.
#[curry::verified]
pub fn bytes_at<'a>(buf: &'a [u8], off: usize, len: usize) -> Option<&'a [u8]> {
    subslice(buf, off, len)
}

/// Read and RFC-3629 UTF-8 validate the byte slice `buf[off..off + len]`.
#[curry::verified]
pub fn str_at<'a>(buf: &'a [u8], off: usize, len: usize) -> Option<&'a str> {
    let raw = subslice(buf, off, len)?;
    from_utf8(raw).ok()
}

// ============================================================================
// Envelope, Union & Vector Wire Readers
// ============================================================================

/// Read and validate an 8-byte FIDL v2 envelope at 8-byte-aligned `env_off` in
/// `buf`, enforcing all RFC-0113 envelope invariants via
/// [`vx_fidl_wire::validate_envelope`].
#[curry::verified]
pub fn table_envelope(buf: &[u8], env_off: usize) -> Option<TableEnvelope> {
    let raw = subslice(buf, env_off, FIDL_ENVELOPE_SIZE)?;
    let env = validate_envelope(raw)?;
    Some(TableEnvelope::from_envelope(env))
}

/// Verified non-SRET core for [`union_tag`]: delegates union-header validation
/// (8-byte alignment, ordinal/envelope consistency, RFC-0113 envelope flags) to
/// [`vx_fidl_wire::validate_union_header`] + [`table_envelope`].
#[curry::verified]
pub(crate) fn union_tag_into(buf: &[u8], off: usize, out: &mut UnionTag) -> bool {
    let Some(hdr) = subslice(buf, off, FIDL_UNION_SIZE) else {
        return false;
    };
    if validate_union_header(hdr, u64::MAX, true, true).is_none() {
        return false;
    }
    let Some(env_off) = off.checked_add(8) else {
        return false;
    };
    let Some(ordinal) = u64_at(buf, off) else {
        return false;
    };
    let Some(envelope) = table_envelope(buf, env_off) else {
        return false;
    };
    *out = UnionTag { ordinal, envelope };
    true
}

/// Read and validate a 16-byte FIDL v2 union header `(ordinal, envelope)` at
/// 8-byte-aligned `off` in `buf`.
///
/// Rejects unaligned headers, malformed envelopes, and inconsistent
/// `(ordinal == 0, non-zero envelope)` / `(ordinal != 0, zero envelope)` pairs.
#[inline(always)]
pub fn union_tag(buf: &[u8], off: usize) -> Option<UnionTag> {
    let mut out = UnionTag { ordinal: 0, envelope: TableEnvelope::from_envelope(Envelope::Zero) };
    if union_tag_into(buf, off, &mut out) { Some(out) } else { None }
}

/// Classify a 16-byte FIDL vector/string header at 8-byte-aligned `hdr_off`
/// via [`vx_fidl_wire::validate_vector_header`]:
/// - `Some(false)` for canonical absent (`count == 0 && presence == 0`),
/// - `Some(true)` for canonical present (`count <= u32::MAX && presence == u64::MAX`),
/// - `None` if unaligned, out of bounds, or malformed.
#[curry::verified]
pub fn vec_presence_at(buf: &[u8], hdr_off: usize) -> Option<bool> {
    let hdr = subslice(buf, hdr_off, FIDL_VECTOR_HEADER_SIZE)?;
    match validate_vector_header(hdr, u32::MAX as u64, 1, true)? {
        None => Some(false),
        Some(_) => Some(true),
    }
}

/// Claim `total_bytes` (rounded up to 8 bytes with zero trailing padding checked)
/// from 8-byte-aligned `buf` starting at 8-byte-aligned `*ool`, advancing `*ool`
/// only on success.
#[curry::verified]
fn claim_ool_padded<'a>(buf: &'a [u8], ool: &mut usize, total_bytes: usize) -> Option<&'a [u8]> {
    let start = *ool;
    if ((buf.as_ptr() as usize) & 7) != 0 || (start & 7) != 0 || start > buf.len() {
        return None;
    }
    let padded = pad8(total_bytes)?;
    if padded > buf.len() - start {
        return None;
    }
    let pad = buf.get(start + total_bytes..start + padded)?;
    if !all_zero(pad) {
        return None;
    }
    let data = buf.get(start..start + total_bytes)?;
    *ool = start + padded;
    Some(data)
}

/// Validate a present 16-byte vector header at 8-byte-aligned `hdr_off` via
/// [`vx_fidl_wire::validate_vector_header`], claim its `count * elem_size`
/// out-of-line bytes from `*ool` (checking 8-byte alignment and zero trailing
/// padding), and return the unpadded payload slice.
#[curry::verified]
pub fn vec_bytes_present<'a>(
    buf: &'a [u8],
    hdr_off: usize,
    ool: &mut usize,
    elem_size: usize,
    max_count: usize,
) -> Option<&'a [u8]> {
    if elem_size == 0 {
        return None;
    }
    let hdr = subslice(buf, hdr_off, FIDL_VECTOR_HEADER_SIZE)?;
    let count_u64 = validate_vector_header(hdr, max_count as u64, elem_size as u64, false)??;
    let total = (count_u64 as usize).checked_mul(elem_size)?;
    claim_ool_padded(buf, ool, total)
}

/// Validate a present 16-byte string header at 8-byte-aligned `hdr_off`, claim
/// its out-of-line bytes from `*ool`, verify zero trailing padding and RFC-3629
/// UTF-8, and return `&'a str`. Restores `*ool` on UTF-8 failure.
#[curry::verified]
pub fn take_str_present<'a>(
    buf: &'a [u8],
    hdr_off: usize,
    ool: &mut usize,
    max_len: usize,
) -> Option<&'a str> {
    let saved_ool = *ool;
    let raw = vec_bytes_present(buf, hdr_off, ool, 1, max_len)?;
    match from_utf8(raw) {
        Ok(s) => Some(s),
        Err(_) => {
            *ool = saved_ool;
            None
        }
    }
}

/// Zero-copy validated byte-backed view of a FIDL vector's out-of-line elements.
#[curry::opaque]
#[repr(C)]
#[derive(Copy, Clone, PartialEq, Eq)]
pub struct VecView<'a> {
    data: &'a [u8],
    count: usize,
    elem_size: usize,
}

const _: () = assert!(size_of::<VecView<'_>>() == 32);
const _: () = assert!(align_of::<VecView<'_>>() == 8);
const _: () = assert!(offset_of!(VecView<'_>, data) == 0);
const _: () = assert!(offset_of!(VecView<'_>, count) == 16);
const _: () = assert!(offset_of!(VecView<'_>, elem_size) == 24);

impl<'a> VecView<'a> {
    /// Construct a [`VecView`] from `(data, count, elem_size)`, verifying
    /// `elem_size > 0` and `count * elem_size == data.len()`.
    #[inline(always)]
    pub const fn from_parts(data: &'a [u8], count: usize, elem_size: usize) -> Option<Self> {
        if elem_size == 0 {
            return None;
        }
        match count.checked_mul(elem_size) {
            Some(total) if total == data.len() => Some(Self { data, count, elem_size }),
            _ => None,
        }
    }

    /// Number of elements in the vector.
    #[inline(always)]
    pub const fn len(&self) -> usize {
        self.count
    }

    /// Returns `true` iff the vector has zero elements.
    #[inline(always)]
    pub const fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Inline byte stride of each element.
    #[inline(always)]
    pub const fn elem_size(&self) -> usize {
        self.elem_size
    }

    /// Raw unpadded wire byte slice covering all elements.
    #[inline(always)]
    pub const fn as_bytes(&self) -> &'a [u8] {
        self.data
    }

    /// Borrow element `index`'s raw inline wire bytes, or `None` if out of bounds.
    #[inline(always)]
    pub fn elem_bytes(&self, index: usize) -> Option<&'a [u8]> {
        if index >= self.count {
            return None;
        }
        let off = index.checked_mul(self.elem_size)?;
        bytes_at(self.data, off, self.elem_size)
    }
}

/// Validate a present FIDL vector header at `hdr_off`, claim its padded OOL
/// body from `*ool`, and return a zero-copy [`VecView`].
#[inline(always)]
pub fn vec_view<'a>(
    buf: &'a [u8],
    hdr_off: usize,
    ool: &mut usize,
    elem_size: usize,
    max_count: usize,
) -> Option<VecView<'a>> {
    let data = vec_bytes_present(buf, hdr_off, ool, elem_size, max_count)?;
    let count = u64_at(buf, hdr_off)? as usize;
    Some(VecView { data, count, elem_size })
}

/// Validate an optional FIDL vector header at `hdr_off`:
/// - `Some(None)` if absent (`count == 0, presence == 0`),
/// - `Some(Some(view))` if present and valid,
/// - `None` if malformed, unaligned, or out of bounds.
#[inline(always)]
pub fn opt_vec_view<'a>(
    buf: &'a [u8],
    hdr_off: usize,
    ool: &mut usize,
    elem_size: usize,
    max_count: usize,
) -> Option<Option<VecView<'a>>> {
    if !vec_presence_at(buf, hdr_off)? {
        return Some(None);
    }
    Some(Some(vec_view(buf, hdr_off, ool, elem_size, max_count)?))
}

// ============================================================================
// `EncodedView` & Safe Bounds-Checked `DecodeCursor`
// ============================================================================

/// Raw view of a validated field (used for cyclic or opaque wire references).
#[curry::opaque]
#[repr(C)]
#[derive(Copy, Clone)]
pub struct EncodedView<'a> {
    /// Complete validated transactional message (8-byte aligned).
    msg: &'a [u8],
    /// Handle table received with the message.
    handles: &'a [HandleInfo],
    /// Absolute byte offset of the field's inline object within `msg`.
    offset: usize,
}

const _: () = assert!(size_of::<EncodedView<'_>>() == 40);
const _: () = assert!(align_of::<EncodedView<'_>>() == 8);
const _: () = assert!(offset_of!(EncodedView<'_>, msg) == 0);
const _: () = assert!(offset_of!(EncodedView<'_>, handles) == 16);
const _: () = assert!(offset_of!(EncodedView<'_>, offset) == 32);

impl<'a> EncodedView<'a> {
    /// Construct a validated raw view over `(msg, handles)` rooted at `offset`.
    #[inline(always)]
    pub const fn new(msg: &'a [u8], handles: &'a [HandleInfo], offset: usize) -> Self {
        Self { msg, handles, offset }
    }

    /// Borrow the complete validated transactional message bytes.
    #[inline(always)]
    pub const fn msg(&self) -> &'a [u8] {
        self.msg
    }

    /// Borrow the handle table received with the message.
    #[inline(always)]
    pub const fn handles(&self) -> &'a [HandleInfo] {
        self.handles
    }

    /// Return the absolute byte offset of the field's inline object within `msg`.
    #[inline(always)]
    pub const fn offset(&self) -> usize {
        self.offset
    }
}

/// Safe, bounds-checked recursive FIDL v2 decoding cursor (`#[repr(C)]`,
/// 56 bytes, `8`-byte aligned).
///
/// Tracks the message buffer, remaining unconsumed handles, next out-of-line
/// byte offset (`ool`), consumed handle count (`hidx`), and whether unknown
/// flexible envelopes' handles were already consumed and closed during initial
/// decoding (`unknown_handles_closed`).
#[curry::opaque]
#[repr(C)]
pub struct DecodeCursor<'a> {
    buf: &'a [u8],
    handles: &'a mut [HandleInfo],
    ool: usize,
    hidx: usize,
    unknown_handles_closed: bool,
}

const _: () = assert!(size_of::<DecodeCursor<'_>>() == 56);
const _: () = assert!(align_of::<DecodeCursor<'_>>() == 8);
const _: () = assert!(offset_of!(DecodeCursor<'_>, buf) == 0);
const _: () = assert!(offset_of!(DecodeCursor<'_>, handles) == 16);
const _: () = assert!(offset_of!(DecodeCursor<'_>, ool) == 32);
const _: () = assert!(offset_of!(DecodeCursor<'_>, hidx) == 40);
const _: () = assert!(offset_of!(DecodeCursor<'_>, unknown_handles_closed) == 48);

impl<'a> DecodeCursor<'a> {
    /// Construct a decoding cursor over 8-byte-aligned `buf` with initial
    /// out-of-line offset `inline_end` (must be 8-byte aligned and `<= buf.len()`).
    #[curry::verified]
    pub fn new(buf: &'a [u8], handles: &'a mut [HandleInfo], inline_end: usize) -> Option<Self> {
        if ((buf.as_ptr() as usize) & 7) != 0 || (inline_end & 7) != 0 || inline_end > buf.len() {
            return None;
        }
        Some(Self { buf, handles, ool: inline_end, hidx: 0, unknown_handles_closed: false })
    }

    /// Construct a decoding cursor for lazily re-traversing an already-decoded
    /// handle-free wire view over 8-byte-aligned `buf` starting at `inline_end`
    /// (must be 8-byte aligned and `<= buf.len()`).
    ///
    /// Unlike [`Self::new`] with an empty handle slice, [`Self::skip_unknown_env`]
    /// and [`Self::close_env_handles`] treat unknown envelopes' handle counts as
    /// already consumed and closed during initial decoding; known handle reads
    /// still fail on the empty handle slice.
    #[curry::verified]
    pub fn new_decoded_value(buf: &'a [u8], inline_end: usize) -> Option<Self> {
        if ((buf.as_ptr() as usize) & 7) != 0 || (inline_end & 7) != 0 || inline_end > buf.len() {
            return None;
        }
        Some(Self { buf, handles: &mut [], ool: inline_end, hidx: 0, unknown_handles_closed: true })
    }

    /// Borrow the full message byte slice.
    #[curry::verified]
    pub const fn msg(&self) -> &'a [u8] {
        self.buf
    }

    /// Borrow the remaining unconsumed handle slice (equals the full received
    /// handle table when [`Self::handles_consumed`] is `0`).
    #[curry::verified]
    pub fn handles(&self) -> &[HandleInfo] {
        self.handles
    }

    /// Consume the cursor and recover `(msg, remaining_handles)` with lifetime
    /// `'a` (e.g., to construct one or more [`EncodedView`]s over the full
    /// handle table when `handles_consumed() == 0`).
    #[curry::verified]
    pub fn into_parts(self) -> (&'a [u8], &'a mut [HandleInfo]) {
        (self.buf, self.handles)
    }

    /// Consume an untouched cursor (`handles_consumed() == 0`) into an
    /// [`EncodedView`] at `offset`, returning `None` if handles were already
    /// consumed or `offset > msg.len()`.
    #[curry::verified]
    pub fn into_encoded_view(self, offset: usize) -> Option<EncodedView<'a>> {
        if self.hidx != 0 || offset > self.buf.len() {
            return None;
        }
        Some(EncodedView { msg: self.buf, handles: self.handles, offset })
    }

    /// Current out-of-line byte offset.
    #[curry::verified]
    pub const fn ool(&self) -> usize {
        self.ool
    }

    /// Number of handles consumed so far.
    #[curry::verified]
    pub const fn handles_consumed(&self) -> usize {
        self.hidx
    }

    /// Number of unconsumed handles remaining.
    #[curry::verified]
    pub const fn handles_remaining(&self) -> usize {
        self.handles.len()
    }

    /// Return `true` iff every byte and handle in the message has been consumed.
    #[curry::verified]
    pub const fn is_exhausted(&self) -> bool {
        self.ool == self.buf.len() && self.handles.is_empty()
    }

    /// Return `true` iff the unconsumed handle at relative index `rel` exists
    /// and holds a non-invalid handle (`raw_handle() != 0`).
    #[curry::verified]
    pub fn peek_handle_nonzero(&self, rel: usize) -> bool {
        match self.handles.get(rel) {
            Some(hi) => !hi.is_invalid(),
            None => false,
        }
    }

    /// Read a `u8` at `off`.
    #[curry::verified]
    pub fn u8_at(&self, off: usize) -> Option<u8> {
        u8_at(self.buf, off)
    }

    /// Read a little-endian `u16` at `off`.
    #[curry::verified]
    pub fn u16_at(&self, off: usize) -> Option<u16> {
        u16_at(self.buf, off)
    }

    /// Read a little-endian `u32` at `off`.
    #[curry::verified]
    pub fn u32_at(&self, off: usize) -> Option<u32> {
        u32_at(self.buf, off)
    }

    /// Read a little-endian `u64` at `off`.
    #[curry::verified]
    pub fn u64_at(&self, off: usize) -> Option<u64> {
        u64_at(self.buf, off)
    }

    /// Read a canonical `bool` at `off`.
    #[curry::verified]
    pub fn bool_at(&self, off: usize) -> Option<bool> {
        bool_at(self.buf, off)
    }

    /// Read and validate an 8-byte envelope at `env_off`.
    #[curry::verified]
    pub fn table_envelope(&self, env_off: usize) -> Option<TableEnvelope> {
        table_envelope(self.buf, env_off)
    }

    /// Read and validate a 16-byte union header at `off`.
    #[curry::verified]
    pub fn union_tag(&self, off: usize) -> Option<UnionTag> {
        union_tag(self.buf, off)
    }

    /// Claim a present byte vector at `hdr_off`.
    #[curry::verified]
    pub fn take_bytes_present(&mut self, hdr_off: usize, max_len: usize) -> Option<&'a [u8]> {
        vec_bytes_present(self.buf, hdr_off, &mut self.ool, 1, max_len)
    }

    /// Claim an optional byte vector at `hdr_off` (`Some(None)` if absent).
    #[curry::verified]
    pub fn take_bytes(&mut self, hdr_off: usize, max_len: usize) -> Option<Option<&'a [u8]>> {
        if !vec_presence_at(self.buf, hdr_off)? {
            return Some(None);
        }
        Some(Some(vec_bytes_present(self.buf, hdr_off, &mut self.ool, 1, max_len)?))
    }

    /// Claim a present UTF-8 string at `hdr_off`.
    #[curry::verified]
    pub fn take_str_present(&mut self, hdr_off: usize, max_len: usize) -> Option<&'a str> {
        take_str_present(self.buf, hdr_off, &mut self.ool, max_len)
    }

    /// Claim an optional UTF-8 string at `hdr_off` (`Some(None)` if absent).
    #[curry::verified]
    pub fn take_str(&mut self, hdr_off: usize, max_len: usize) -> Option<Option<&'a str>> {
        if !vec_presence_at(self.buf, hdr_off)? {
            return Some(None);
        }
        Some(Some(take_str_present(self.buf, hdr_off, &mut self.ool, max_len)?))
    }

    /// Consume the next handle slot from the cursor, returning `None` if no
    /// handles remain.
    #[curry::verified]
    pub fn take_handle_present(&mut self) -> Option<NullableHandle> {
        let all = core::mem::take(&mut self.handles);
        let Some((first, rest)) = all.split_first_mut() else {
            return None;
        };
        self.handles = rest;
        self.hidx += 1;
        Some(first.take_handle())
    }

    /// Consume the next handle slot from the cursor, enforcing RFC-0028
    /// `(expected_type, expected_rights)` and attenuating excess rights via
    /// `zx_handle_replace` when needed.
    #[curry::verified]
    pub fn take_handle_present_checked(
        &mut self,
        expected_type: ObjectType,
        expected_rights: Rights,
    ) -> Option<NullableHandle> {
        let all = core::mem::take(&mut self.handles);
        let Some((first, rest)) = all.split_first_mut() else {
            return None;
        };
        self.handles = rest;
        self.hidx += 1;
        take_handle_info_checked(first, expected_type, expected_rights)
    }

    /// Read a 4-byte handle presence indicator at `off` and, if present,
    /// consume the next handle slot:
    /// - `Some(None)` for `FIDL_HANDLE_ABSENT`,
    /// - `Some(Some(handle))` for `FIDL_HANDLE_PRESENT`,
    /// - `None` if malformed, out of bounds, or handles exhausted.
    #[curry::verified]
    pub fn take_handle(&mut self, off: usize) -> Option<Option<NullableHandle>> {
        let tag = u32_at(self.buf, off)?;
        if tag == FIDL_HANDLE_ABSENT {
            Some(None)
        } else if tag == FIDL_HANDLE_PRESENT {
            Some(Some(self.take_handle_present()?))
        } else {
            None
        }
    }

    /// Read a 4-byte handle presence indicator at `off` and, if present,
    /// consume the next handle slot while enforcing RFC-0028
    /// `(expected_type, expected_rights)` and attenuating excess rights via
    /// `zx_handle_replace` when needed:
    /// - `Some(None)` for `FIDL_HANDLE_ABSENT`,
    /// - `Some(Some(handle))` for `FIDL_HANDLE_PRESENT` passing type/rights checks,
    /// - `None` if malformed, out of bounds, handles exhausted, wrong type,
    ///   missing required rights, or `zx_handle_replace` failed (handle closed).
    #[curry::verified]
    pub fn take_handle_checked(
        &mut self,
        off: usize,
        expected_type: ObjectType,
        expected_rights: Rights,
    ) -> Option<Option<NullableHandle>> {
        let tag = u32_at(self.buf, off)?;
        if tag == FIDL_HANDLE_ABSENT {
            Some(None)
        } else if tag == FIDL_HANDLE_PRESENT {
            Some(Some(self.take_handle_present_checked(expected_type, expected_rights)?))
        } else {
            None
        }
    }

    /// Split off the next `count` handles (e.g. for an envelope's handle span)
    /// without `unsafe`, returning `None` if fewer than `count` handles remain.
    #[curry::verified]
    pub fn take_handle_slice(&mut self, count: usize) -> Option<&'a mut [HandleInfo]> {
        if count > self.handles.len() {
            return None;
        }
        let all = core::mem::take(&mut self.handles);
        let Some((taken, rest)) = all.split_at_mut_checked(count) else {
            return None;
        };
        self.handles = rest;
        self.hidx += count;
        Some(taken)
    }

    /// Split off the handles declared by a validated envelope at `env_off`.
    #[curry::verified]
    pub fn take_env_handles(&mut self, env_off: usize) -> Option<&'a mut [HandleInfo]> {
        let env = table_envelope(self.buf, env_off)?;
        self.take_handle_slice(env.num_handles as usize)
    }

    /// Consume and close the handles declared by a validated envelope at
    /// `env_off` (used for handle-free compound vector or opaque value
    /// envelopes whose contents may carry unknown flexible handles).
    ///
    /// When `self` was created via [`Self::new_decoded_value`], unknown handles
    /// were already consumed and closed during initial decoding, so this only
    /// validates the envelope header.
    #[curry::verified]
    pub fn close_env_handles(&mut self, env_off: usize) -> bool {
        let Some(env) = table_envelope(self.buf, env_off) else {
            return false;
        };
        if !self.unknown_handles_closed {
            let Some(skipped) = self.take_handle_slice(env.num_handles as usize) else {
                return false;
            };
            close_skipped_handles(skipped);
        }
        true
    }

    /// Advance `self.ool` monotonically to 8-byte-aligned `next_ool`
    /// (`self.ool <= next_ool <= self.buf.len()`), preserving remaining handles,
    /// consumed handle count, and unknown-handle mode.
    #[curry::verified]
    pub fn advance_ool_to(&mut self, next_ool: usize) -> bool {
        if (next_ool & 7) != 0 || next_ool < self.ool || next_ool > self.buf.len() {
            return false;
        }
        self.ool = next_ool;
        true
    }

    /// Advance `self.ool` monotonically to `val_off + num_bytes` for an
    /// out-of-line envelope whose payload starts at 8-byte-aligned `val_off`
    /// (used for lazy envelope-vector views such as `StringVec`).
    ///
    /// Rejects unaligned `val_off`, non-OOL envelopes, backtracking
    /// (`end < self.ool` or `val_off > self.ool`), and out-of-bounds spans so
    /// out-of-line bytes can never be aliased or re-read.
    #[curry::verified]
    pub fn advance_env_ool(&mut self, val_off: usize, env_off: usize) -> bool {
        if (val_off & 7) != 0 || val_off > self.ool {
            return false;
        }
        let Some(env) = table_envelope(self.buf, env_off) else {
            return false;
        };
        if !env.is_out_of_line() {
            return false;
        }
        let Some(end) = val_off.checked_add(env.bytes_or_inline as usize) else {
            return false;
        };
        if end < self.ool || end > self.buf.len() {
            return false;
        }
        self.ool = end;
        true
    }

    /// Verify that an eagerly-decoded out-of-line envelope starting at
    /// 8-byte-aligned `val_off` consumed **exactly** `num_bytes`
    /// (`self.ool == val_off + num_bytes <= self.buf.len()`).
    #[curry::verified]
    pub fn verify_env_ool_exact(&self, val_off: usize, env_off: usize) -> bool {
        if (val_off & 7) != 0 {
            return false;
        }
        let Some(env) = table_envelope(self.buf, env_off) else {
            return false;
        };
        if !env.is_out_of_line() {
            return false;
        }
        let Some(end) = val_off.checked_add(env.bytes_or_inline as usize) else {
            return false;
        };
        end <= self.buf.len() && self.ool == end
    }

    /// Skip an unknown flexible value-type envelope at `env_off`, advancing
    /// `ool` (if out-of-line) and closing any attached handles per FIDL/GIDL
    /// (`GoldenTableUnknownDropped`,
    /// `FlexibleUnionUnknownValueWithHandlesCloseHandles`) and `vx_fidl_walk`.
    #[curry::verified]
    pub fn skip_unknown_env_value(&mut self, env_off: usize) -> bool {
        self.skip_unknown_env(env_off)
    }

    /// Skip an unknown flexible envelope at `env_off`, advancing `ool` (if
    /// out-of-line) and consuming + immediately closing its `num_handles`
    /// handle slots atomically (leaving both unchanged on failure).
    ///
    /// When `self` was created via [`Self::new_decoded_value`], unknown handles
    /// were already consumed and closed during initial decoding, so only the
    /// envelope header and out-of-line byte span are validated and advanced.
    #[curry::verified]
    pub fn skip_unknown_env(&mut self, env_off: usize) -> bool {
        let Some(env) = table_envelope(self.buf, env_off) else {
            return false;
        };
        if env.is_zero() {
            return true;
        }
        let next_ool = if env.is_out_of_line() {
            let Some(end) = self.ool.checked_add(env.bytes_or_inline as usize) else {
                return false;
            };
            if end > self.buf.len() {
                return false;
            }
            end
        } else {
            self.ool
        };
        if !self.unknown_handles_closed {
            let Some(skipped) = self.take_handle_slice(env.num_handles as usize) else {
                return false;
            };
            close_skipped_handles(skipped);
        }
        self.ool = next_ool;
        true
    }
}

/// Close every remaining non-invalid handle in `handles`, clearing each slot's
/// handle field to [`NullableHandle::invalid()`].
#[curry::verified]
fn close_skipped_handles(handles: &mut [HandleInfo]) {
    for slot in handles.iter_mut() {
        drop(slot.take_handle());
    }
}

/// Consume one received [`HandleInfo`] slot, enforcing RFC-0028 expected
/// `(expected_type, expected_rights)` and attenuating excess rights via
/// `zx_handle_replace` whenever `expected_rights != Rights::SAME_RIGHTS &&
/// actual_rights != Rights::SAME_RIGHTS && actual_rights != expected_rights`.
///
/// On failure (wrong object type, missing required rights, or
/// `zx_handle_replace` failure), the consumed handle is dropped (closed via
/// RAII) and `None` is returned.
#[curry::verified]
pub fn take_handle_info_checked(
    slot: &mut HandleInfo,
    expected_type: ObjectType,
    expected_rights: Rights,
) -> Option<NullableHandle> {
    let actual_type = slot.object_type();
    let actual_rights = slot.rights();
    let handle = slot.take_handle();
    if expected_type != ObjectType::NONE && actual_type != expected_type {
        return None;
    }
    if expected_rights != Rights::SAME_RIGHTS
        && actual_rights != Rights::SAME_RIGHTS
        && actual_rights != expected_rights
    {
        if !actual_rights.contains(expected_rights) {
            return None;
        }
        return handle.replace(expected_rights).ok();
    }
    Some(handle)
}

/// Eagerly validate and attenuate (via `zx_handle_replace`) every handle in
/// `handles` against RFC-0028 `(expected_type, expected_rights)`, updating each
/// slot in place.
///
/// On failure (wrong object type, missing required rights, or
/// `zx_handle_replace` failure), closes the offending handle and all remaining
/// handles in `handles` cleanly via RAII and returns `false`.
#[curry::verified]
pub fn validate_handle_slice_checked(
    handles: &mut [HandleInfo],
    expected_type: ObjectType,
    expected_rights: Rights,
) -> bool {
    let mut i: usize = 0;
    while i < handles.len() {
        let Some(slot) = handles.get_mut(i) else {
            return false;
        };
        let actual_type = slot.object_type();
        let actual_rights = slot.rights();
        let Some(checked) = take_handle_info_checked(slot, expected_type, expected_rights) else {
            close_skipped_handles(handles);
            return false;
        };
        let out_type = if expected_type != ObjectType::NONE { expected_type } else { actual_type };
        let out_rights =
            if expected_rights != Rights::SAME_RIGHTS { expected_rights } else { actual_rights };
        *slot = HandleInfo::new(checked, out_type, out_rights);
        i += 1;
    }
    true
}
