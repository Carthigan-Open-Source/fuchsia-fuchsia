// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Core ABI-pinned types, dialect selector, errors, and cursor state for
//! `//sdk/vx/vx_json`.

use core::mem::{align_of, offset_of, size_of};

/// Maximum JSON container nesting depth permitted during iterative value
/// skipping and object validation (zero recursion, bounded stack).
pub const MAX_JSON_DEPTH: usize = 16;

/// JSON syntax dialect selector.
///
/// - [`JsonDialect::Strict`]: RFC 8259 strict JSON (rejects comments and
///   trailing commas).
/// - [`JsonDialect::Json5`]: JSON5-subset supporting `//` line comments,
///   `/* ... */` block comments, and trailing commas in objects/arrays.
#[curry::stable]
#[derive(Copy, Clone, Eq, PartialEq)]
#[repr(u8)]
pub enum JsonDialect {
    Strict = 0,
    Json5 = 1,
}

const _: () = assert!(size_of::<JsonDialect>() == 1);

/// Compact 1-byte JSON parse and encode error enum (zero `SRET(x8)`).
#[curry::stable]
#[derive(Copy, Clone, Eq, PartialEq)]
#[repr(u8)]
pub enum JsonError {
    UnexpectedEof = 1,
    UnexpectedToken = 2,
    InvalidString = 3,
    InvalidNumber = 4,
    InvalidEscape = 5,
    BufferTooSmall = 6,
    DepthExceeded = 7,
    InvalidUtf8 = 8,
}

const _: () = assert!(size_of::<JsonError>() == 1);
const _: () = assert!(size_of::<Result<(), JsonError>>() == 1);
const _: () = assert!(size_of::<Result<bool, JsonError>>() == 2);
const _: () = assert!(size_of::<Result<Option<u8>, JsonError>>() == 2);

/// Byte span and integer/float classification of a scanned JSON number token.
#[curry::stable]
#[derive(Copy, Clone, Eq, PartialEq)]
#[repr(C)]
pub struct NumberSpan {
    /// Start byte offset into the cursor's input slice (inclusive).
    pub start: usize,
    /// End byte offset into the cursor's input slice (exclusive).
    pub end: usize,
    /// `true` iff the scanned number contained a `.` fractional part or
    /// `e`/`E` exponent part.
    pub is_float: bool,
}

const _: () = assert!(offset_of!(NumberSpan, start) == 0);
const _: () = assert!(offset_of!(NumberSpan, end) == 8);
const _: () = assert!(offset_of!(NumberSpan, is_float) == 16);
const _: () = assert!(size_of::<NumberSpan>() == 24);
const _: () = assert!(align_of::<NumberSpan>() == 8);

/// Zero-allocation streaming cursor over a UTF-8 JSON / JSON5-subset byte slice.
#[curry::opaque]
#[derive(Copy, Clone)]
#[repr(C)]
pub struct JsonCursor<'a> {
    pub(crate) input: &'a [u8],
    pub(crate) pos: usize,
    pub(crate) dialect: JsonDialect,
}

const _: () = assert!(offset_of!(JsonCursor<'_>, input) == 0);
const _: () = assert!(offset_of!(JsonCursor<'_>, pos) == 16);
const _: () = assert!(offset_of!(JsonCursor<'_>, dialect) == 24);
const _: () = assert!(size_of::<JsonCursor<'_>>() == 32);
const _: () = assert!(align_of::<JsonCursor<'_>>() == 8);

impl<'a> JsonCursor<'a> {
    /// Construct a new cursor at byte offset `0` of `input`.
    #[curry::verified]
    pub const fn new(input: &'a [u8], dialect: JsonDialect) -> Self {
        Self { input, pos: 0, dialect }
    }

    /// Return the current byte offset into `input`.
    #[curry::verified]
    pub const fn pos(&self) -> usize {
        self.pos
    }

    /// Return the configured [`JsonDialect`].
    #[curry::verified]
    pub const fn dialect(&self) -> JsonDialect {
        self.dialect
    }

    /// Return the unconsumed tail of `input` starting at `self.pos`.
    #[curry::verified]
    pub fn remaining(&self) -> &'a [u8] {
        match self.input.get(self.pos..) {
            Some(tail) => tail,
            None => &[],
        }
    }

    /// Peek at the current byte without advancing.
    #[curry::verified]
    pub fn peek(&self) -> Option<u8> {
        self.input.get(self.pos).copied()
    }
}
