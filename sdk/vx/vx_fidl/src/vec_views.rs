// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Zero-copy typed FIDL v2 vector views (`#![forbid(unsafe_code)]`):
//! [`BoolVec`], [`ScalarVec`], [`StringVec`], [`OptStringVec`], and primitive
//! implementations of [`WireScalar`].
//!
//! Shared across `//tools/fidl/fidlgen_curry`-generated FIDL crates so each
//! library reuses a single pre-verified SDK implementation.

#![forbid(unsafe_code)]

use core::mem::{align_of, offset_of, size_of};

use vx_fidl_wire::FIDL_VECTOR_HEADER_SIZE;
use vx_zx::Status;

use crate::enc::{
    alloc_vec_ool, alloc_vec_ool_into, alloc_zeroed_vec_ool_into, write_bool_vec,
    write_opt_str_vec, write_str, write_str_vec, write_u8, write_u16, write_u32, write_u64,
};
use crate::view::{
    VecView, bool_at, f32_at, f64_at, i8_at, i16_at, i32_at, i64_at, take_str_present, u8_at,
    u16_at, u32_at, u64_at, vec_presence_at,
};

pub use crate::view::WireScalar;

// ============================================================================
// Primitive `WireScalar` Implementations
// ============================================================================

impl WireScalar for u8 {
    const WIRE_SIZE: usize = 1;
    #[inline(always)]
    fn read_wire(buf: &[u8], off: usize) -> Option<Self> {
        u8_at(buf, off)
    }
    #[inline(always)]
    fn write_wire(self, buf: &mut [u8], off: usize) -> bool {
        write_u8(buf, off, self)
    }
}

impl WireScalar for i8 {
    const WIRE_SIZE: usize = 1;
    #[inline(always)]
    fn read_wire(buf: &[u8], off: usize) -> Option<Self> {
        i8_at(buf, off)
    }
    #[inline(always)]
    fn write_wire(self, buf: &mut [u8], off: usize) -> bool {
        write_u8(buf, off, self as u8)
    }
}

impl WireScalar for u16 {
    const WIRE_SIZE: usize = 2;
    #[inline(always)]
    fn read_wire(buf: &[u8], off: usize) -> Option<Self> {
        u16_at(buf, off)
    }
    #[inline(always)]
    fn write_wire(self, buf: &mut [u8], off: usize) -> bool {
        write_u16(buf, off, self)
    }
}

impl WireScalar for i16 {
    const WIRE_SIZE: usize = 2;
    #[inline(always)]
    fn read_wire(buf: &[u8], off: usize) -> Option<Self> {
        i16_at(buf, off)
    }
    #[inline(always)]
    fn write_wire(self, buf: &mut [u8], off: usize) -> bool {
        write_u16(buf, off, self as u16)
    }
}

impl WireScalar for u32 {
    const WIRE_SIZE: usize = 4;
    #[inline(always)]
    fn read_wire(buf: &[u8], off: usize) -> Option<Self> {
        u32_at(buf, off)
    }
    #[inline(always)]
    fn write_wire(self, buf: &mut [u8], off: usize) -> bool {
        write_u32(buf, off, self)
    }
}

impl WireScalar for i32 {
    const WIRE_SIZE: usize = 4;
    #[inline(always)]
    fn read_wire(buf: &[u8], off: usize) -> Option<Self> {
        i32_at(buf, off)
    }
    #[inline(always)]
    fn write_wire(self, buf: &mut [u8], off: usize) -> bool {
        write_u32(buf, off, self as u32)
    }
}

impl WireScalar for u64 {
    const WIRE_SIZE: usize = 8;
    #[inline(always)]
    fn read_wire(buf: &[u8], off: usize) -> Option<Self> {
        u64_at(buf, off)
    }
    #[inline(always)]
    fn write_wire(self, buf: &mut [u8], off: usize) -> bool {
        write_u64(buf, off, self)
    }
}

impl WireScalar for i64 {
    const WIRE_SIZE: usize = 8;
    #[inline(always)]
    fn read_wire(buf: &[u8], off: usize) -> Option<Self> {
        i64_at(buf, off)
    }
    #[inline(always)]
    fn write_wire(self, buf: &mut [u8], off: usize) -> bool {
        write_u64(buf, off, self as u64)
    }
}

impl WireScalar for f32 {
    const WIRE_SIZE: usize = 4;
    #[inline(always)]
    fn read_wire(buf: &[u8], off: usize) -> Option<Self> {
        f32_at(buf, off)
    }
    #[inline(always)]
    fn write_wire(self, buf: &mut [u8], off: usize) -> bool {
        write_u32(buf, off, self.to_bits())
    }
}

impl WireScalar for f64 {
    const WIRE_SIZE: usize = 8;
    #[inline(always)]
    fn read_wire(buf: &[u8], off: usize) -> Option<Self> {
        f64_at(buf, off)
    }
    #[inline(always)]
    fn write_wire(self, buf: &mut [u8], off: usize) -> bool {
        write_u64(buf, off, self.to_bits())
    }
}

// ============================================================================
// `BoolVec<'a>`
// ============================================================================

#[repr(C, u8)]
#[derive(Copy, Clone)]
enum BoolVecInner<'a> {
    Wire(&'a [u8]) = 0,
    Slice(&'a [bool]) = 1,
}

/// Zero-copy view over a FIDL `vector<bool>` (wire bytes or `&[bool]` slice;
/// `#[repr(C)]`, 32 bytes, 8-byte aligned).
#[curry::opaque]
#[repr(C)]
#[derive(Copy, Clone)]
pub struct BoolVec<'a> {
    inner: BoolVecInner<'a>,
    index: usize,
}

const _: () = assert!(size_of::<BoolVecInner<'_>>() == 24);
const _: () = assert!(align_of::<BoolVecInner<'_>>() == 8);
const _: () = assert!(size_of::<BoolVec<'_>>() == 32);
const _: () = assert!(align_of::<BoolVec<'_>>() == 8);
const _: () = assert!(offset_of!(BoolVec<'_>, inner) == 0);
const _: () = assert!(offset_of!(BoolVec<'_>, index) == 24);

impl<'a> BoolVec<'a> {
    /// Wrap a caller-supplied `&[bool]` slice as a [`BoolVec`].
    #[inline(always)]
    pub const fn from_slice(s: &'a [bool]) -> Self {
        Self { inner: BoolVecInner::Slice(s), index: 0 }
    }

    /// Wrap raw FIDL wire bytes as a [`BoolVec`].
    ///
    /// Safe for arbitrary unvalidated inputs: every element read re-checks
    /// bounds and canonical `0`/`1` encoding via [`bool_at`].
    #[inline(always)]
    pub const fn from_wire(data: &'a [u8]) -> Self {
        Self { inner: BoolVecInner::Wire(data), index: 0 }
    }

    /// Number of booleans in the vector.
    #[inline(always)]
    pub const fn len(&self) -> usize {
        match self.inner {
            BoolVecInner::Wire(d) => d.len(),
            BoolVecInner::Slice(s) => s.len(),
        }
    }

    /// Returns `true` iff the vector is empty.
    #[inline(always)]
    pub const fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Read element `i`, returning `None` if `i >= self.len()` or (in wire
    /// mode) the byte is not a canonical `0` or `1`.
    #[inline(always)]
    pub fn get(&self, i: usize) -> Option<bool> {
        match self.inner {
            BoolVecInner::Wire(d) => bool_at(d, i),
            BoolVecInner::Slice(s) => s.get(i).copied(),
        }
    }

    /// Yield the next boolean element and advance the cursor (returns `None`
    /// at end-of-vector or on a non-canonical wire byte).
    #[inline(always)]
    pub fn next(&mut self) -> Option<bool> {
        let v = self.get(self.index)?;
        self.index += 1;
        Some(v)
    }

    /// Encode the full `BoolVec` (independent of cursor position) at
    /// `(buf, hdr_off)` with out-of-line cursor `ool`.
    #[curry::verified]
    pub fn encode_at(
        &self,
        buf: &mut [u8],
        hdr_off: usize,
        ool: &mut usize,
        max_len: usize,
    ) -> Result<(), Status> {
        match self.inner {
            BoolVecInner::Slice(s) => write_bool_vec(buf, hdr_off, ool, s, max_len),
            BoolVecInner::Wire(raw) => encode_wire_bool_vec(buf, hdr_off, ool, raw, max_len),
        }
    }
}

impl Iterator for BoolVec<'_> {
    type Item = bool;

    #[inline(always)]
    fn next(&mut self) -> Option<Self::Item> {
        BoolVec::next(self)
    }
}

#[curry::verified]
fn encode_wire_bool_vec(
    buf: &mut [u8],
    hdr_off: usize,
    ool: &mut usize,
    raw: &[u8],
    max_len: usize,
) -> Result<(), Status> {
    let mut start: usize = 0;
    alloc_vec_ool_into(buf, hdr_off, ool, raw.len(), 1, max_len, &mut start)?;
    let mut i: usize = 0;
    while i < raw.len() {
        let Some(b) = bool_at(raw, i) else {
            return Err(Status::INVALID_ARGS);
        };
        if !write_u8(buf, start + i, if b { 1 } else { 0 }) {
            return Err(Status::BUFFER_TOO_SMALL);
        }
        i += 1;
    }
    Ok(())
}

// ============================================================================
// `ScalarVec<'a, T>`
// ============================================================================

#[derive(Copy, Clone)]
enum ScalarVecInner<'a, T: WireScalar> {
    Wire { data: &'a [u8], count: usize },
    Slice(&'a [T]),
}

/// Zero-copy view over any scalar, float, enum, or bits FIDL vector.
#[curry::opaque(generic)]
#[repr(C)]
#[derive(Copy, Clone)]
pub struct ScalarVec<'a, T: WireScalar> {
    inner: ScalarVecInner<'a, T>,
    index: usize,
}

impl<'a, T: WireScalar> ScalarVec<'a, T> {
    /// Wrap a caller-supplied `&[T]` slice as a [`ScalarVec`].
    #[inline(always)]
    pub const fn from_slice(s: &'a [T]) -> Self {
        Self { inner: ScalarVecInner::Slice(s), index: 0 }
    }

    /// Wrap raw wire bytes and element count as a [`ScalarVec`].
    ///
    /// Safe for arbitrary unvalidated inputs: every element read re-checks
    /// byte bounds and overflow via `T::read_wire`.
    #[inline(always)]
    pub const fn from_wire(data: &'a [u8], count: usize) -> Self {
        Self { inner: ScalarVecInner::Wire { data, count }, index: 0 }
    }

    /// Wrap a [`VecView`] whose element size matches `T::WIRE_SIZE`.
    #[inline(always)]
    pub const fn from_vec_view(view: VecView<'a>) -> Option<Self> {
        if view.elem_size() != T::WIRE_SIZE {
            return None;
        }
        Some(Self::from_wire(view.as_bytes(), view.len()))
    }

    /// Total number of elements in the vector.
    #[inline(always)]
    pub const fn len(&self) -> usize {
        match self.inner {
            ScalarVecInner::Wire { count, .. } => count,
            ScalarVecInner::Slice(s) => s.len(),
        }
    }

    /// Returns `true` iff the vector has no elements.
    #[inline(always)]
    pub const fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Read element `i`, returning `None` if out of bounds.
    #[inline(always)]
    pub fn get(&self, i: usize) -> Option<T> {
        match self.inner {
            ScalarVecInner::Wire { data, count } => {
                if i < count {
                    let off = i.checked_mul(T::WIRE_SIZE)?;
                    T::read_wire(data, off)
                } else {
                    None
                }
            }
            ScalarVecInner::Slice(s) => s.get(i).copied(),
        }
    }

    /// Yield the next element and advance the cursor.
    #[inline(always)]
    pub fn next(&mut self) -> Option<T> {
        let v = self.get(self.index)?;
        self.index += 1;
        Some(v)
    }

    /// Encode the full [`ScalarVec`] (independent of cursor position) at
    /// `(buf, hdr_off)` with out-of-line cursor `ool`.
    #[inline(always)]
    pub fn encode_at(
        &self,
        buf: &mut [u8],
        hdr_off: usize,
        ool: &mut usize,
        max_len: usize,
    ) -> Result<(), Status> {
        let len = self.len();
        let start = alloc_vec_ool(buf, hdr_off, ool, len, T::WIRE_SIZE, max_len)?;
        let mut i: usize = 0;
        while i < len {
            let Some(v) = self.get(i) else {
                return Err(Status::INVALID_ARGS);
            };
            if !v.write_wire(buf, start + i * T::WIRE_SIZE) {
                return Err(Status::BUFFER_TOO_SMALL);
            }
            i += 1;
        }
        Ok(())
    }
}

impl<T: WireScalar> Iterator for ScalarVec<'_, T> {
    type Item = T;

    #[inline(always)]
    fn next(&mut self) -> Option<Self::Item> {
        ScalarVec::next(self)
    }
}

// ============================================================================
// `StringVec<'a>` & `OptStringVec<'a>`
// ============================================================================

#[repr(C)]
#[derive(Copy, Clone)]
struct WireStrSpan<'a> {
    msg: &'a [u8],
    headers_off: usize,
    start_ool: usize,
    cur_ool: usize,
    count: usize,
}

const _: () = assert!(size_of::<WireStrSpan<'_>>() == 48);
const _: () = assert!(align_of::<WireStrSpan<'_>>() == 8);
const _: () = assert!(offset_of!(WireStrSpan<'_>, msg) == 0);
const _: () = assert!(offset_of!(WireStrSpan<'_>, headers_off) == 16);
const _: () = assert!(offset_of!(WireStrSpan<'_>, start_ool) == 24);
const _: () = assert!(offset_of!(WireStrSpan<'_>, cur_ool) == 32);
const _: () = assert!(offset_of!(WireStrSpan<'_>, count) == 40);

#[repr(C, u8)]
#[derive(Copy, Clone)]
enum StringVecInner<'a> {
    Wire(WireStrSpan<'a>) = 0,
    Slice(&'a [&'a str]) = 1,
}

/// Zero-copy validated cursor over a FIDL `vector<string>`
/// (`#[repr(C)]`, 64 bytes, 8-byte aligned).
#[curry::opaque]
#[repr(C)]
#[derive(Copy, Clone)]
pub struct StringVec<'a> {
    inner: StringVecInner<'a>,
    index: usize,
}

const _: () = assert!(size_of::<StringVecInner<'_>>() == 56);
const _: () = assert!(align_of::<StringVecInner<'_>>() == 8);
const _: () = assert!(size_of::<StringVec<'_>>() == 64);
const _: () = assert!(align_of::<StringVec<'_>>() == 8);
const _: () = assert!(offset_of!(StringVec<'_>, inner) == 0);
const _: () = assert!(offset_of!(StringVec<'_>, index) == 56);

impl<'a> StringVec<'a> {
    /// Wrap a caller-supplied `&[&str]` slice as a [`StringVec`].
    #[inline(always)]
    pub const fn from_slice(s: &'a [&'a str]) -> Self {
        Self { inner: StringVecInner::Slice(s), index: 0 }
    }

    /// Wrap a wire `vector<string>` header block and OOL start offset.
    ///
    /// Safe for arbitrary unvalidated inputs: every `next()` / `encode_at()`
    /// re-checks 8-byte alignment, bounds, zero trailing padding, and RFC-3629
    /// UTF-8.
    #[inline(always)]
    pub const fn from_wire(msg: &'a [u8], headers_off: usize, ool: usize, count: usize) -> Self {
        Self {
            inner: StringVecInner::Wire(WireStrSpan {
                msg,
                headers_off,
                start_ool: ool,
                cur_ool: ool,
                count,
            }),
            index: 0,
        }
    }

    /// Total number of elements in the vector.
    #[inline(always)]
    pub const fn len(&self) -> usize {
        match self.inner {
            StringVecInner::Wire(w) => w.count,
            StringVecInner::Slice(s) => s.len(),
        }
    }

    /// Returns `true` iff the vector has no elements.
    #[inline(always)]
    pub const fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Yield the next validated UTF-8 string element and advance the cursor.
    ///
    /// Returns `None` at end-of-vector or if the wire element fails validation.
    #[curry::verified]
    pub fn next(&mut self) -> Option<&'a str> {
        match &mut self.inner {
            StringVecInner::Wire(w) => {
                if self.index >= w.count {
                    return None;
                }
                let elem_off = self.index.checked_mul(FIDL_VECTOR_HEADER_SIZE)?;
                let hdr_off = w.headers_off.checked_add(elem_off)?;
                let s = take_str_present(w.msg, hdr_off, &mut w.cur_ool, usize::MAX)?;
                self.index += 1;
                Some(s)
            }
            StringVecInner::Slice(s) => {
                let v = *s.get(self.index)?;
                self.index += 1;
                Some(v)
            }
        }
    }

    /// Encode the full [`StringVec`] (independent of cursor position) at
    /// `(buf, hdr_off)` with out-of-line cursor `ool`.
    #[curry::verified]
    pub fn encode_at(
        &self,
        buf: &mut [u8],
        hdr_off: usize,
        ool: &mut usize,
        elem_max: usize,
        max_len: usize,
    ) -> Result<(), Status> {
        match &self.inner {
            StringVecInner::Slice(s) => write_str_vec(buf, hdr_off, ool, s, elem_max, max_len),
            StringVecInner::Wire(w) => {
                encode_wire_str_vec(buf, hdr_off, ool, w, elem_max, max_len, false)
            }
        }
    }
}

impl<'a> Iterator for StringVec<'a> {
    type Item = &'a str;

    #[inline(always)]
    fn next(&mut self) -> Option<Self::Item> {
        StringVec::next(self)
    }
}

#[repr(C)]
struct WireStrCopyState {
    src_hdr_off: usize,
    r_ool: usize,
    elem_max: usize,
    optional: bool,
    _pad: [u8; 7],
}

#[curry::verified]
fn encode_wire_str_elem(
    buf: &mut [u8],
    dst_hdr_off: usize,
    ool: &mut usize,
    msg: &[u8],
    st: &mut WireStrCopyState,
) -> Result<(), Status> {
    let src_hdr_off = st.src_hdr_off;
    let Some(next_hdr) = src_hdr_off.checked_add(FIDL_VECTOR_HEADER_SIZE) else {
        return Err(Status::INVALID_ARGS);
    };
    st.src_hdr_off = next_hdr;
    if st.optional {
        let Some(present) = vec_presence_at(msg, src_hdr_off) else {
            return Err(Status::INVALID_ARGS);
        };
        if !present {
            return Ok(());
        }
    }
    let Some(s) = take_str_present(msg, src_hdr_off, &mut st.r_ool, st.elem_max) else {
        return Err(Status::INVALID_ARGS);
    };
    write_str(buf, dst_hdr_off, ool, s, st.elem_max)
}

#[curry::verified]
fn encode_wire_str_vec(
    buf: &mut [u8],
    hdr_off: usize,
    ool: &mut usize,
    src: &WireStrSpan<'_>,
    elem_max: usize,
    max_len: usize,
    optional: bool,
) -> Result<(), Status> {
    let mut hdrs_start: usize = 0;
    alloc_zeroed_vec_ool_into(
        buf,
        hdr_off,
        ool,
        src.count,
        FIDL_VECTOR_HEADER_SIZE,
        max_len,
        &mut hdrs_start,
    )?;
    let mut st = WireStrCopyState {
        src_hdr_off: src.headers_off,
        r_ool: src.start_ool,
        elem_max,
        optional,
        _pad: [0; 7],
    };
    let mut i: usize = 0;
    while i < src.count {
        encode_wire_str_elem(buf, hdrs_start + i * FIDL_VECTOR_HEADER_SIZE, ool, src.msg, &mut st)?;
        i += 1;
    }
    Ok(())
}

#[repr(C, u8)]
#[derive(Copy, Clone)]
enum OptStringVecInner<'a> {
    Wire(WireStrSpan<'a>) = 0,
    Slice(&'a [Option<&'a str>]) = 1,
}

/// Zero-copy validated cursor over a FIDL `vector<string?>`
/// (`#[repr(C)]`, 64 bytes, 8-byte aligned).
#[curry::opaque]
#[repr(C)]
#[derive(Copy, Clone)]
pub struct OptStringVec<'a> {
    inner: OptStringVecInner<'a>,
    index: usize,
}

const _: () = assert!(size_of::<OptStringVecInner<'_>>() == 56);
const _: () = assert!(align_of::<OptStringVecInner<'_>>() == 8);
const _: () = assert!(size_of::<OptStringVec<'_>>() == 64);
const _: () = assert!(align_of::<OptStringVec<'_>>() == 8);
const _: () = assert!(offset_of!(OptStringVec<'_>, inner) == 0);
const _: () = assert!(offset_of!(OptStringVec<'_>, index) == 56);

impl<'a> OptStringVec<'a> {
    /// Wrap a caller-supplied `&[Option<&str>]` slice as an [`OptStringVec`].
    #[inline(always)]
    pub const fn from_slice(s: &'a [Option<&'a str>]) -> Self {
        Self { inner: OptStringVecInner::Slice(s), index: 0 }
    }

    /// Wrap a wire `vector<string?>` header block and OOL start offset.
    ///
    /// Safe for arbitrary unvalidated inputs: every `next()` / `encode_at()`
    /// re-checks 8-byte alignment, bounds, presence markers, zero trailing
    /// padding, and RFC-3629 UTF-8.
    #[inline(always)]
    pub const fn from_wire(msg: &'a [u8], headers_off: usize, ool: usize, count: usize) -> Self {
        Self {
            inner: OptStringVecInner::Wire(WireStrSpan {
                msg,
                headers_off,
                start_ool: ool,
                cur_ool: ool,
                count,
            }),
            index: 0,
        }
    }

    /// Total number of elements in the vector.
    #[inline(always)]
    pub const fn len(&self) -> usize {
        match self.inner {
            OptStringVecInner::Wire(w) => w.count,
            OptStringVecInner::Slice(s) => s.len(),
        }
    }

    /// Returns `true` iff the vector has no elements.
    #[inline(always)]
    pub const fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Yield the next validated optional UTF-8 string element and advance the cursor.
    ///
    /// Returns `None` at end-of-vector or if the wire element fails validation.
    #[inline(always)]
    pub fn next(&mut self) -> Option<Option<&'a str>> {
        match &mut self.inner {
            OptStringVecInner::Wire(w) => {
                if self.index >= w.count {
                    return None;
                }
                let elem_off = self.index.checked_mul(FIDL_VECTOR_HEADER_SIZE)?;
                let hdr_off = w.headers_off.checked_add(elem_off)?;
                let present = vec_presence_at(w.msg, hdr_off)?;
                if !present {
                    self.index += 1;
                    return Some(None);
                }
                let s = take_str_present(w.msg, hdr_off, &mut w.cur_ool, usize::MAX)?;
                self.index += 1;
                Some(Some(s))
            }
            OptStringVecInner::Slice(s) => {
                let v = *s.get(self.index)?;
                self.index += 1;
                Some(v)
            }
        }
    }

    /// Encode the full [`OptStringVec`] (independent of cursor position) at
    /// `(buf, hdr_off)` with out-of-line cursor `ool`.
    #[curry::verified]
    pub fn encode_at(
        &self,
        buf: &mut [u8],
        hdr_off: usize,
        ool: &mut usize,
        elem_max: usize,
        max_len: usize,
    ) -> Result<(), Status> {
        match &self.inner {
            OptStringVecInner::Slice(s) => {
                write_opt_str_vec(buf, hdr_off, ool, s, elem_max, max_len)
            }
            OptStringVecInner::Wire(w) => {
                encode_wire_str_vec(buf, hdr_off, ool, w, elem_max, max_len, true)
            }
        }
    }
}

impl<'a> Iterator for OptStringVec<'a> {
    type Item = Option<&'a str>;

    #[inline(always)]
    fn next(&mut self) -> Option<Self::Item> {
        OptStringVec::next(self)
    }
}
