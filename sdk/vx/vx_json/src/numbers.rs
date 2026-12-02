// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! RFC 8259 JSON number scanner and integer parsers layered on `vx_core::num`
//! (zero floating-point instructions).

use vx_core::ascii::is_ascii_digit;
use vx_core::num::{i64 as vx_i64, u64 as vx_u64};
use vx_core::str::from_utf8;

use crate::types::{JsonCursor, JsonError, NumberSpan};

impl<'a> JsonCursor<'a> {
    #[curry::verified]
    fn scan_digits(&mut self) -> usize {
        let mut digits: usize = 0;
        while let Some(b) = self.peek() {
            if !is_ascii_digit(b) {
                break;
            }
            digits += 1;
            self.pos += 1;
        }
        digits
    }

    #[curry::verified]
    fn scan_exponent(&mut self, is_float: &mut bool) -> Result<(), JsonError> {
        if matches!(self.peek(), Some(b'e' | b'E')) {
            *is_float = true;
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if self.scan_digits() == 0 {
                return Err(JsonError::InvalidNumber);
            }
        }
        Ok(())
    }

    #[curry::verified]
    fn scan_number_body(&mut self, is_float: &mut bool) -> Result<(), JsonError> {
        let first = self.peek().ok_or(JsonError::InvalidNumber)?;
        if !is_ascii_digit(first) {
            return Err(JsonError::InvalidNumber);
        }
        if first == b'0' {
            self.pos += 1;
            if let Some(next) = self.peek()
                && is_ascii_digit(next)
            {
                return Err(JsonError::InvalidNumber);
            }
        } else {
            let _ = self.scan_digits();
        }
        if self.peek() == Some(b'.') {
            *is_float = true;
            self.pos += 1;
            if self.scan_digits() == 0 {
                return Err(JsonError::InvalidNumber);
            }
        }
        self.scan_exponent(is_float)
    }

    /// Scan an RFC 8259 JSON number token, writing its `[start..end)` span and
    /// `is_float` classification into `*out` without invoking any FP/SIMD ops.
    #[curry::verified]
    pub fn scan_number_span(&mut self, out: &mut NumberSpan) -> Result<(), JsonError> {
        self.skip_ws()?;
        let start = self.pos;
        let mut is_float = false;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        self.scan_number_body(&mut is_float)?;
        out.start = start;
        out.end = self.pos;
        out.is_float = is_float;
        Ok(())
    }

    /// Verified out-parameter core of [`JsonCursor::parse_i64`] (zero `SRET(x8)`).
    #[curry::verified]
    pub fn parse_i64_into(&mut self, out: &mut i64) -> Result<(), JsonError> {
        let mut span = NumberSpan { start: 0, end: 0, is_float: false };
        self.scan_number_span(&mut span)?;
        if span.is_float {
            return Err(JsonError::InvalidNumber);
        }
        let raw = self.input.get(span.start..span.end).ok_or(JsonError::InvalidNumber)?;
        let s = from_utf8(raw).map_err(|_| JsonError::InvalidUtf8)?;
        // `scan_number_span` already enforced strict RFC 8259 syntax (no leading `+` or zeros).
        *out = vx_i64::from_str(s).map_err(|_| JsonError::InvalidNumber)?;
        Ok(())
    }

    /// Scan and parse a signed 64-bit JSON integer (rejects fractional/exponent
    /// floats and out-of-range values).
    #[inline(always)]
    pub fn parse_i64(&mut self) -> Result<i64, JsonError> {
        let mut val: i64 = 0;
        self.parse_i64_into(&mut val)?;
        Ok(val)
    }

    /// Verified out-parameter core of [`JsonCursor::parse_u64`] (zero `SRET(x8)`).
    #[curry::verified]
    pub fn parse_u64_into(&mut self, out: &mut u64) -> Result<(), JsonError> {
        let mut span = NumberSpan { start: 0, end: 0, is_float: false };
        self.scan_number_span(&mut span)?;
        if span.is_float {
            return Err(JsonError::InvalidNumber);
        }
        let raw = self.input.get(span.start..span.end).ok_or(JsonError::InvalidNumber)?;
        let s = from_utf8(raw).map_err(|_| JsonError::InvalidUtf8)?;
        // `scan_number_span` already enforced strict RFC 8259 syntax (no leading `+` or zeros).
        *out = vx_u64::from_str(s).map_err(|_| JsonError::InvalidNumber)?;
        Ok(())
    }

    /// Scan and parse an unsigned 64-bit JSON integer (rejects negative numbers,
    /// fractional/exponent floats, and out-of-range values).
    #[inline(always)]
    pub fn parse_u64(&mut self) -> Result<u64, JsonError> {
        let mut val: u64 = 0;
        self.parse_u64_into(&mut val)?;
        Ok(val)
    }
}
