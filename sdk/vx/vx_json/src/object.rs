// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! High-level top-level JSON object validation and streaming key-value string
//! extraction (for `hwinfo`, `regulatory_region`, and similar config parsers).

use vx_core::slice::starts_with;

use crate::cursor::validate_utf8_span;
use crate::types::{JsonCursor, JsonDialect, JsonError};

#[curry::verified]
fn match_key_bytes(dec: &[u8], target: &[u8], idx: &mut usize, matched: &mut bool) {
    if !*matched {
        return;
    }
    let start = *idx;
    let Some(rest) = target.get(start..) else {
        *matched = false;
        return;
    };
    if !starts_with(rest, dec) {
        *matched = false;
        return;
    }
    *idx = start + dec.len();
}

/// Decode one escape inside a JSON object key and stream-compare against
/// `target[*idx..]`.
#[curry::verified]
fn match_key_escape(
    cur: &mut JsonCursor<'_>,
    target: &[u8],
    idx: &mut usize,
    matched: &mut bool,
) -> Result<(), JsonError> {
    let mut esc_buf = [0u8; 4];
    let mut esc_len: usize = 0;
    cur.read_escape_into(&mut esc_buf, &mut esc_len)?;
    if let Some(dec) = esc_buf.get(..esc_len) {
        match_key_bytes(dec, target, idx, matched);
    } else {
        *matched = false;
    }
    Ok(())
}

/// Parse a JSON key string of arbitrary length, validate its raw UTF-8 span
/// (RFC 8259 §8.1) and escapes (including surrogate pairs), and compare it
/// against `target_key` without buffering the key.
#[curry::verified]
fn match_string_key(cur: &mut JsonCursor<'_>, target_key: &str) -> Result<bool, JsonError> {
    cur.expect_byte(b'"')?;
    let raw_start = cur.pos;
    let target = target_key.as_bytes();
    let mut matched = true;
    let mut idx: usize = 0;
    while let Some(b) = cur.peek() {
        let cur_pos = cur.pos;
        cur.pos = cur_pos + 1;
        if b == b'"' {
            validate_utf8_span(cur.input, raw_start, cur_pos)?;
            return Ok(matched && idx == target.len());
        }
        if b < 0x20 {
            return Err(JsonError::InvalidString);
        }
        if b == b'\\' {
            match_key_escape(cur, target, &mut idx, &mut matched)?;
        } else if matched && target.get(idx) == Some(&b) {
            idx += 1;
        } else {
            matched = false;
        }
    }
    Err(JsonError::UnexpectedEof)
}

#[curry::verified]
fn validate_object_member(cur: &mut JsonCursor<'_>) -> Result<(), JsonError> {
    cur.skip_string()?;
    cur.expect_byte(b':')?;
    cur.skip_value()
}

/// Validate that `input` is a syntactically well-formed top-level JSON object
/// `{ ... }` under `dialect` with bounded nesting depth (`MAX_JSON_DEPTH = 16`)
/// and no trailing tokens.
#[curry::verified]
pub fn is_valid_object(input: &[u8], dialect: JsonDialect) -> bool {
    let mut cur = JsonCursor::new(input, dialect);
    if cur.expect_byte(b'{').is_err() {
        return false;
    }
    let mut first = true;
    loop {
        let mut has_more = false;
        if cur.next_container_item(b'}', first, &mut has_more).is_err() {
            return false;
        }
        if !has_more {
            break;
        }
        first = false;
        if validate_object_member(&mut cur).is_err() {
            return false;
        }
    }
    matches!(cur.peek_token(), Ok(None))
}

#[repr(u8)]
#[derive(Copy, Clone, Eq, PartialEq)]
enum ExtractStep {
    Found = 0,
    Continue = 1,
    NotFound = 2,
}

#[curry::verified]
fn step_extract_member(
    cur: &mut JsonCursor<'_>,
    target_key: &str,
    out: &mut [u8],
    out_len: &mut usize,
) -> ExtractStep {
    let Ok(matched) = match_string_key(cur, target_key) else {
        return ExtractStep::NotFound;
    };
    if cur.expect_byte(b':').is_err() {
        return ExtractStep::NotFound;
    }
    if matched {
        if cur.read_string_into(out, out_len).is_ok() {
            return ExtractStep::Found;
        }
        return ExtractStep::NotFound;
    }
    if cur.skip_value().is_err() {
        return ExtractStep::NotFound;
    }
    ExtractStep::Continue
}

/// Extract a top-level string field named `target_key` from JSON object `input`
/// under `dialect`, writing its decoded UTF-8 value into `out` and returning
/// `Some(len)` on match.
///
/// Returns `None` if `input` is malformed up to the key, `target_key` is
/// absent, its value is not a JSON string, or the decoded value exceeds
/// `out.len()`.
#[curry::verified]
pub fn extract_top_level_string(
    input: &[u8],
    dialect: JsonDialect,
    target_key: &str,
    out: &mut [u8],
) -> Option<usize> {
    let mut cur = JsonCursor::new(input, dialect);
    if cur.expect_byte(b'{').is_err() {
        return None;
    }
    let mut first = true;
    let mut val_len: usize = 0;
    loop {
        let mut has_more = false;
        if cur.next_container_item(b'}', first, &mut has_more).is_err() {
            return None;
        }
        if !has_more {
            return None;
        }
        first = false;
        match step_extract_member(&mut cur, target_key, out, &mut val_len) {
            ExtractStep::Found => return Some(val_len),
            ExtractStep::Continue => {}
            ExtractStep::NotFound => return None,
        }
    }
}
