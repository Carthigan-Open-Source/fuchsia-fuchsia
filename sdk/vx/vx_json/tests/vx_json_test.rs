// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use vx_json::{
    JsonCursor, JsonDialect, JsonError, MAX_JSON_DEPTH, NumberSpan, extract_top_level_string,
    is_valid_object, write_escaped_json_string_into,
};

#[test]
fn cursor_numbers_enforce_rfc8259() {
    let mut cur = JsonCursor::new(b"  -9223372036854775808 ", JsonDialect::Strict);
    assert_eq!(cur.parse_i64().ok(), Some(i64::MIN));

    let mut cur = JsonCursor::new(b"18446744073709551615", JsonDialect::Strict);
    assert_eq!(cur.parse_u64().ok(), Some(u64::MAX));

    // Leading `+`, leading zeros, floats, and overflow must be rejected for JSON integers.
    for bad in [&b"+42"[..], b"01", b"1.5", b"1e2", b"9223372036854775808"] {
        let mut c = JsonCursor::new(bad, JsonDialect::Strict);
        assert!(c.parse_i64() == Err(JsonError::InvalidNumber));
    }
    let mut neg_u = JsonCursor::new(b"-1", JsonDialect::Strict);
    assert!(neg_u.parse_u64() == Err(JsonError::InvalidNumber));

    // Floating-point spans are classified without FP instructions.
    let mut fcur = JsonCursor::new(b"-12.5e+2", JsonDialect::Strict);
    let mut span = NumberSpan { start: 0, end: 0, is_float: false };
    assert!(fcur.scan_number_span(&mut span).is_ok());
    assert!(span == NumberSpan { start: 0, end: 8, is_float: true });
}

#[test]
fn dialects_strings_objects_and_depth_limit() {
    let json5 = b"{ // line comment\n /* block */ \"k\": \"hi\\n\\u20AC\", }";
    assert!(!is_valid_object(json5, JsonDialect::Strict));
    assert!(is_valid_object(json5, JsonDialect::Json5));

    let mut out = [0u8; 32];
    let len = extract_top_level_string(json5, JsonDialect::Json5, "k", &mut out).unwrap();
    assert_eq!(&out[..len], "hi\n€".as_bytes());
    assert!(extract_top_level_string(json5, JsonDialect::Json5, "missing", &mut out).is_none());

    // Bounded string draining keeps cursor synchronized.
    let mut cur = JsonCursor::new(b"\"abcdefgh\" true", JsonDialect::Strict);
    let mut small = [0u8; 4];
    let mut out_len = 99;
    let mut overflow = false;
    assert!(cur.read_string_bounded(&mut small, &mut out_len, &mut overflow).is_ok());
    assert_eq!(out_len, 0);
    assert!(overflow);
    assert!(cur.read_bool() == Ok(true));

    // Nesting deeper than MAX_JSON_DEPTH fails closed with DepthExceeded.
    let mut deep = Vec::new();
    for _ in 0..=MAX_JSON_DEPTH {
        deep.push(b'[');
    }
    for _ in 0..=MAX_JSON_DEPTH {
        deep.push(b']');
    }
    let mut dcur = JsonCursor::new(&deep, JsonDialect::Strict);
    assert!(dcur.skip_value() == Err(JsonError::DepthExceeded));
}

#[test]
fn escape_encoder_and_atomic_overflow() {
    let mut buf = [0u8; 64];
    let mut pos = 0;
    assert!(write_escaped_json_string_into("a\"b\\c\n\x01", &mut buf, &mut pos).is_ok());
    assert_eq!(&buf[..pos], b"\"a\\\"b\\\\c\\n\\u0001\"");

    let mut tiny = [0u8; 4];
    let mut tiny_pos = 1;
    assert!(
        write_escaped_json_string_into("hello", &mut tiny, &mut tiny_pos)
            == Err(JsonError::BufferTooSmall)
    );
    assert_eq!(tiny_pos, 1);
}

#[test]
fn rfc8259_rejects_invalid_utf8_in_skip_and_bounded_strings() {
    // RFC 8259 §8.1: invalid UTF-8 bytes inside skipped string values/keys must fail validation.
    assert!(!is_valid_object(b"{\"a\":\"\xff\"}", JsonDialect::Strict));
    assert!(!is_valid_object(b"{\"a\":\"\xff\"}", JsonDialect::Json5));
    assert!(!is_valid_object(b"{\"\xff\":\"a\"}", JsonDialect::Strict));
    assert!(is_valid_object("{\"a\":\"é☃😀\"}".as_bytes(), JsonDialect::Strict));

    let mut skip_cur = JsonCursor::new(b"\"abc\xffdef\"", JsonDialect::Strict);
    assert!(skip_cur.skip_string() == Err(JsonError::InvalidUtf8));

    // Bounded string read must also reject invalid UTF-8 when overflowing the output buffer.
    let mut bcur = JsonCursor::new(b"\"abcdef\xff\"", JsonDialect::Strict);
    let mut small = [0u8; 4];
    let mut out_len = 77;
    let mut overflow = false;
    assert!(
        bcur.read_string_bounded(&mut small, &mut out_len, &mut overflow)
            == Err(JsonError::InvalidUtf8)
    );
    assert_eq!(out_len, 77);
    assert!(!overflow);
}
