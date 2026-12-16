// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Exhaustive host unit tests for Layer-0 `//sdk/vx/vx_core`.

use core::num::IntErrorKind;
use std::mem::size_of;

use vx_core::ascii::{
    eq_ignore_ascii_case, is_ascii, is_ascii_alphabetic, is_ascii_alphanumeric, is_ascii_digit,
    is_ascii_hexdigit, is_ascii_lowercase, is_ascii_slice, is_ascii_uppercase, is_ascii_whitespace,
    to_ascii_lowercase, to_ascii_uppercase,
};
use vx_core::fmt::{BufOverflow, StrBuf, Write};
use vx_core::hash::{FNV1A_OFFSET_BASIS, FnvHasher, Hasher, SipHasher13, fnv1a_hash, siphash13};
use vx_core::num::{self, ParseFloatError, ParseIntError};
use vx_core::slice::{
    all_zero, copy_into, ends_with, read_u16_le, read_u32_le, read_u64_le, split_at_checked,
    starts_with, subslice, trim_ascii, trim_ascii_bounds, trim_ascii_end, trim_ascii_start,
    write_u16_le, write_u32_le, write_u64_le,
};
use vx_core::str::{Utf8Error, from_utf8, is_valid_utf8};

// ============================================================================
// vx_core::str - RFC-3629 UTF-8 & ZST Utf8Error ABI
// ============================================================================

#[test]
fn utf8_error_is_zst_and_result_fits_in_two_registers() {
    assert_eq!(size_of::<Utf8Error>(), 0);
    assert_eq!(size_of::<Result<&str, Utf8Error>>(), 16);
    assert_eq!(Utf8Error, Utf8Error);
    assert_eq!(format!("{:?}", Utf8Error), "Utf8Error");
}

#[test]
fn utf8_valid_boundaries_and_multibyte_sequences() {
    assert_eq!(from_utf8(b""), Ok(""));
    assert_eq!(from_utf8(b"\x00\x7fhello world"), Ok("\x00\x7fhello world"));

    // 2-byte boundaries: U+0080 (C2 80) .. U+07FF (DF BF)
    assert_eq!(from_utf8(&[0xC2, 0x80]), Ok("\u{0080}"));
    assert_eq!(from_utf8(&[0xDF, 0xBF]), Ok("\u{07FF}"));

    // 3-byte boundaries:
    // U+0800 (E0 A0 80) .. U+0FFF (E0 BF BF)
    assert_eq!(from_utf8(&[0xE0, 0xA0, 0x80]), Ok("\u{0800}"));
    assert_eq!(from_utf8(&[0xE0, 0xBF, 0xBF]), Ok("\u{0FFF}"));
    // U+1000 (E1 80 80) .. U+CFFF (EC BF BF)
    assert_eq!(from_utf8(&[0xE1, 0x80, 0x80]), Ok("\u{1000}"));
    assert_eq!(from_utf8(&[0xEC, 0xBF, 0xBF]), Ok("\u{CFFF}"));
    // U+D000 (ED 80 80) .. U+D7FF (ED 9F BF) (right before UTF-16 surrogates)
    assert_eq!(from_utf8(&[0xED, 0x80, 0x80]), Ok("\u{D000}"));
    assert_eq!(from_utf8(&[0xED, 0x9F, 0xBF]), Ok("\u{D7FF}"));
    // U+E000 (EE 80 80) .. U+FFFF (EF BF BF) (right after UTF-16 surrogates)
    assert_eq!(from_utf8(&[0xEE, 0x80, 0x80]), Ok("\u{E000}"));
    assert_eq!(from_utf8(&[0xEF, 0xBF, 0xBF]), Ok("\u{FFFF}"));

    // 4-byte boundaries:
    // U+10000 (F0 90 80 80) .. U+3FFFF (F0 BF BF BF)
    assert_eq!(from_utf8(&[0xF0, 0x90, 0x80, 0x80]), Ok("\u{10000}"));
    assert_eq!(from_utf8(&[0xF0, 0xBF, 0xBF, 0xBF]), Ok("\u{3FFFF}"));
    // U+40000 (F1 80 80 80) .. U+FFFFF (F3 BF BF BF)
    assert_eq!(from_utf8(&[0xF1, 0x80, 0x80, 0x80]), Ok("\u{40000}"));
    assert_eq!(from_utf8(&[0xF3, 0xBF, 0xBF, 0xBF]), Ok("\u{FFFFF}"));
    // U+100000 (F4 80 80 80) .. U+10FFFF (F4 8F BF BF)
    assert_eq!(from_utf8(&[0xF4, 0x80, 0x80, 0x80]), Ok("\u{100000}"));
    assert_eq!(from_utf8(&[0xF4, 0x8F, 0xBF, 0xBF]), Ok("\u{10FFFF}"));

    // Mixed ASCII + 2/3/4-byte text
    let sample = "a\u{00E9}\u{2603}\u{1F980}z";
    assert!(is_valid_utf8(sample.as_bytes()));
    assert_eq!(from_utf8(sample.as_bytes()), Ok(sample));
}

#[test]
fn utf8_rejects_overlong_surrogates_out_of_range_and_truncation() {
    let invalid_cases: &[&[u8]] = &[
        // Lone continuation bytes
        &[0x80],
        &[0xBF],
        &[b'a', 0x80],
        // Overlong 2-byte encodings (C0, C1)
        &[0xC0, 0x80],
        &[0xC0, 0xAF],
        &[0xC1, 0xBF],
        // Truncated 2-byte
        &[0xC2],
        &[0xDF],
        // Bad continuation in 2-byte
        &[0xC2, 0x7F],
        &[0xC2, 0xC0],
        // Overlong 3-byte (E0 80..9F xx)
        &[0xE0, 0x80, 0x80],
        &[0xE0, 0x9F, 0xBF],
        // UTF-16 surrogates U+D800..U+DFFF (ED A0..BF xx)
        &[0xED, 0xA0, 0x80],
        &[0xED, 0xAD, 0xBF],
        &[0xED, 0xAE, 0x80],
        &[0xED, 0xAF, 0xBF],
        &[0xED, 0xB0, 0x80],
        &[0xED, 0xBF, 0xBF],
        // Truncated 3-byte
        &[0xE0],
        &[0xE0, 0xA0],
        &[0xE1, 0x80],
        &[0xED, 0x80],
        &[0xEF, 0xBF],
        // Bad continuation in 3-byte
        &[0xE1, 0x7F, 0x80],
        &[0xE1, 0x80, 0x7F],
        &[0xE1, 0x80, 0xC0],
        // Overlong 4-byte (F0 80..8F xx xx)
        &[0xF0, 0x80, 0x80, 0x80],
        &[0xF0, 0x8F, 0xBF, 0xBF],
        // Out of Unicode range > U+10FFFF (F4 90..BF xx xx, F5..FF)
        &[0xF4, 0x90, 0x80, 0x80],
        &[0xF4, 0xBF, 0xBF, 0xBF],
        &[0xF5, 0x80, 0x80, 0x80],
        &[0xF8, 0x88, 0x80, 0x80, 0x80],
        &[0xFC, 0x84, 0x80, 0x80, 0x80, 0x80],
        &[0xFE],
        &[0xFF],
        // Truncated 4-byte
        &[0xF0],
        &[0xF0, 0x90],
        &[0xF0, 0x90, 0x80],
        &[0xF4, 0x8F, 0xBF],
        // Bad continuation in 4-byte
        &[0xF1, 0x7F, 0x80, 0x80],
        &[0xF1, 0x80, 0x7F, 0x80],
        &[0xF1, 0x80, 0x80, 0xC0],
        // Valid prefix followed by invalid trailer
        &[b'o', b'k', 0xED, 0xA0, 0x80],
        &[0xC2, 0x80, 0xF4, 0x90, 0x80, 0x80],
    ];

    for &case in invalid_cases {
        assert!(!is_valid_utf8(case), "expected invalid UTF-8: {case:02x?}");
        assert_eq!(from_utf8(case), Err(Utf8Error), "expected Err: {case:02x?}");
        assert!(
            std::str::from_utf8(case).is_err(),
            "test vector unexpectedly valid in std: {case:02x?}"
        );
    }
}

#[test]
fn utf8_matches_std_exhaustively_for_all_1_and_2_byte_sequences() {
    for b0 in 0u8..=255 {
        let s = [b0];
        assert_eq!(is_valid_utf8(&s), std::str::from_utf8(&s).is_ok());
    }
    for b0 in 0u8..=255 {
        for b1 in 0u8..=255 {
            let s = [b0, b1];
            assert_eq!(
                is_valid_utf8(&s),
                std::str::from_utf8(&s).is_ok(),
                "mismatch on [{b0:#04x}, {b1:#04x}]"
            );
        }
    }
}

#[test]
fn utf8_matches_std_for_all_unicode_scalar_values() {
    let mut buf = [0u8; 4];
    for cp in 0u32..=0x10_FFFF {
        if let Some(ch) = char::from_u32(cp) {
            let s = ch.encode_utf8(&mut buf);
            assert_eq!(from_utf8(s.as_bytes()), Ok(s as &str));
        }
    }
}

// ============================================================================
// vx_core::slice - Non-panicking readers & helpers
// ============================================================================

#[test]
fn slice_le_readers_and_bounds() {
    let data = [0x01u8, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09];
    assert_eq!(read_u16_le(&data, 0), Some(0x0201));
    assert_eq!(read_u16_le(&data, 7), Some(0x0908));
    assert_eq!(read_u16_le(&data, 8), None);
    assert_eq!(read_u16_le(&data, usize::MAX), None);

    assert_eq!(read_u32_le(&data, 0), Some(0x0403_0201));
    assert_eq!(read_u32_le(&data, 5), Some(0x0908_0706));
    assert_eq!(read_u32_le(&data, 6), None);
    assert_eq!(read_u32_le(&data, usize::MAX - 2), None);

    assert_eq!(read_u64_le(&data, 0), Some(0x0807_0605_0403_0201));
    assert_eq!(read_u64_le(&data, 1), Some(0x0908_0706_0504_0302));
    assert_eq!(read_u64_le(&data, 2), None);
    assert_eq!(read_u64_le(&data, usize::MAX - 4), None);
}

#[test]
fn slice_le_writers_and_bounds() {
    let mut buf = [0u8; 9];
    assert!(write_u16_le(&mut buf, 1, 0x0302));
    assert_eq!(read_u16_le(&buf, 1), Some(0x0302));
    assert!(!write_u16_le(&mut buf, 8, 0xFFFF));
    assert!(!write_u16_le(&mut buf, usize::MAX, 0xFFFF));

    assert!(write_u32_le(&mut buf, 4, 0x0807_0605));
    assert_eq!(read_u32_le(&buf, 4), Some(0x0807_0605));
    assert!(!write_u32_le(&mut buf, 6, 0xFFFF_FFFF));
    assert!(!write_u32_le(&mut buf, usize::MAX - 2, 0xFFFF_FFFF));

    assert!(write_u64_le(&mut buf, 1, 0x1817_1615_1413_1211));
    assert_eq!(read_u64_le(&buf, 1), Some(0x1817_1615_1413_1211));
    assert_eq!(buf[0], 0);
    assert!(!write_u64_le(&mut buf, 2, 0));
    assert!(!write_u64_le(&mut buf, usize::MAX - 4, 0));
}

#[test]
fn slice_subslice_split_prefix_suffix_and_all_zero() {
    let data = b"fuchsia.io";
    assert_eq!(subslice(data, 0, 7), Some(&b"fuchsia"[..]));
    assert_eq!(subslice(data, 8, 2), Some(&b"io"[..]));
    assert_eq!(subslice(data, 10, 0), Some(&b""[..]));
    assert_eq!(subslice(data, 10, 1), None);
    assert_eq!(subslice(data, usize::MAX, 1), None);

    assert_eq!(split_at_checked(data, 7), Some((&b"fuchsia"[..], &b".io"[..])));
    assert_eq!(split_at_checked(data, 10), Some((&b"fuchsia.io"[..], &b""[..])));
    assert_eq!(split_at_checked(data, 11), None);

    assert!(starts_with(data, b""));
    assert!(starts_with(data, b"fuchsia"));
    assert!(!starts_with(data, b"fuchsia.io!"));
    assert!(!starts_with(data, b"Fuchsia"));

    assert!(ends_with(data, b""));
    assert!(ends_with(data, b".io"));
    assert!(!ends_with(data, b"afuchsia.io"));
    assert!(!ends_with(data, b".IO"));

    assert!(all_zero(b""));
    assert!(all_zero(&[0u8; 16]));
    assert!(!all_zero(&[0, 0, 1, 0]));

    assert_eq!(trim_ascii_start(b" \t\r\nhello "), b"hello ");
    assert_eq!(trim_ascii_end(b" hello\n\t "), b" hello");
    assert_eq!(trim_ascii(b" \t\r\nhello world\n "), b"hello world");
    assert_eq!(trim_ascii(b"   \t\n"), b"");
    assert_eq!(trim_ascii_bounds(b"  ab "), (2, 4));
    assert_eq!(trim_ascii_bounds(b"   "), (3, 3));
}

// ============================================================================
// vx_core::hash - FNV-1a & SipHash-1-3 official test vectors
// ============================================================================

#[test]
fn fnv1a_test_vectors_and_streaming() {
    // Standard IETF / Fowler-Noll-Vo 64-bit FNV-1a vectors
    assert_eq!(fnv1a_hash(b""), FNV1A_OFFSET_BASIS);
    assert_eq!(fnv1a_hash(b"a"), 0xaf63_dc4c_8601_ec8c);
    assert_eq!(fnv1a_hash(b"foobar"), 0x8594_4171_f739_67e8);

    let mut h = FnvHasher::new();
    h.write(b"foo");
    h.write(b"bar");
    assert_eq!(h.finish(), fnv1a_hash(b"foobar"));
    assert_eq!(h.finish_hash(), fnv1a_hash(b"foobar"));

    let mut seeded = FnvHasher::with_seed(0x1234_5678_9abc_def0);
    assert_eq!(seeded.finish_hash(), 0x1234_5678_9abc_def0);
    seeded.write(b"a");
    assert_eq!(
        seeded.finish_hash(),
        (0x1234_5678_9abc_def0 ^ (b'a' as u64)).wrapping_mul(0x0000_0100_0000_01b3)
    );
}

#[test]
fn siphash13_official_test_vectors_and_streaming() {
    use std::collections::hash_map::DefaultHasher;

    // Official SipHash-1-3 test vectors for key k = 00 01 02 ... 0f
    // (k0 = 0x0706050403020100, k1 = 0x0f0e0d0c0b0a0908) and inputs
    // [0, 1, ..., len-1] for len in 0..16.
    let k0: u64 = 0x0706_0504_0302_0100;
    let k1: u64 = 0x0f0e_0d0c_0b0a_0908;
    let expected: [u64; 16] = [
        0xabac_0158_050f_c4dc, // len 0
        0xc9f4_9bf3_7d57_ca93, // len 1
        0x82cb_9b02_4dc7_d44d, // len 2
        0x8bf8_0ab8_e7dd_f7fb, // len 3
        0xcf75_5760_88d3_8328, // len 4
        0xdef9_d52f_4953_3b67, // len 5
        0xc50d_2b50_c59f_22a7, // len 6
        0xd392_7d98_9bb1_1140, // len 7
        0x3690_9511_8d29_9a8e, // len 8
        0x25a4_8eb3_6c06_3de4, // len 9
        0x79de_85ee_92ff_097f, // len 10
        0x70c1_18c1_f94d_c352, // len 11
        0x78a3_84b1_57b4_d9a2, // len 12
        0x306f_760c_1229_ffa7, // len 13
        0x605a_a111_c0f9_5d34, // len 14
        0xd320_d86d_2a51_9956, // len 15
    ];

    let input: [u8; 16] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
    for (len, &want) in expected.iter().enumerate() {
        let got = siphash13(k0, k1, &input[..len]);
        assert_eq!(got, want, "SipHash-1-3 mismatch at len={len}");

        // Verify byte-by-byte streaming matches one-shot exactly, and finish() is non-mutating.
        let mut h = SipHasher13::new_with_keys(k0, k1);
        for &b in &input[..len] {
            h.write(&[b]);
        }
        assert_eq!(h.finish(), want, "streaming mismatch at len={len}");
        assert_eq!(h.finish(), want, "second finish() mutated state at len={len}");
    }

    // Cross-check zero-keyed SipHasher13::new() against std::collections::hash_map::DefaultHasher
    // (which uses SipHash-1-3 with keys (0, 0)) across lengths 0..=64.
    let msg64: Vec<u8> = (0u8..64).collect();
    for len in 0..=64 {
        let mut std_h = DefaultHasher::new();
        std_h.write(&msg64[..len]);
        assert_eq!(
            siphash13(0, 0, &msg64[..len]),
            std_h.finish(),
            "DefaultHasher (SipHash-1-3) mismatch at len={len}"
        );
    }

    // Verify arbitrary chunking across 8-byte boundaries (37 bytes)
    let msg: Vec<u8> = (0u8..37).collect();
    let oneshot = siphash13(k0, k1, &msg);
    let mut chunked = SipHasher13::new_with_keys(k0, k1);
    chunked.write(&msg[..3]);
    chunked.write(&msg[3..11]);
    chunked.write(&msg[11..12]);
    chunked.write(&msg[12..29]);
    chunked.write(&msg[29..]);
    assert_eq!(chunked.finish(), oneshot);

    // Verify out-parameter `init_with_keys_uninit` matches `new_with_keys` and `SipHasher13::new`.
    let mut slot = std::mem::MaybeUninit::<SipHasher13>::uninit();
    let uninit_h = SipHasher13::init_with_keys_uninit(&mut slot, k0, k1);
    uninit_h.write(&msg);
    assert_eq!(uninit_h.finish(), oneshot);

    let mut zero_h = SipHasher13::new();
    zero_h.write(&msg);
    assert_eq!(zero_h.finish(), siphash13(0, 0, &msg));
}

// ============================================================================
// vx_core::fmt - StrBuf<N> & BufOverflow
// ============================================================================

#[test]
fn str_buf_push_overflow_clear_and_fmt_write() {
    assert_eq!(size_of::<BufOverflow>(), 0);

    let mut sb = StrBuf::<16>::new();
    assert!(sb.is_empty());
    assert_eq!(sb.len(), 0);
    assert_eq!(sb.capacity(), 16);
    assert_eq!(sb.remaining(), 16);
    assert_eq!(sb.as_str(), "");

    assert_eq!(sb.push_str("fuchsia."), Ok(()));
    assert_eq!(sb.as_str(), "fuchsia.");
    assert_eq!(sb.len(), 8);
    assert_eq!(sb.remaining(), 8);

    // Overflow leaves buffer untouched
    assert_eq!(sb.push_str("component"), Err(BufOverflow));
    assert_eq!(sb.as_str(), "fuchsia.");
    assert_eq!(sb.len(), 8);

    // Exact capacity fit succeeds
    assert_eq!(sb.push_str("io.Dir12"), Ok(()));
    assert_eq!(&*sb, "fuchsia.io.Dir12");
    assert_eq!(sb.remaining(), 0);
    assert_eq!(sb.push_str(""), Ok(()));
    assert_eq!(sb.push_str("!"), Err(BufOverflow));

    // Clear and use core::fmt::Write
    sb.clear();
    assert!(sb.is_empty());
    assert!(sb.write_str("ok").is_ok());
    assert_eq!(sb.as_str(), "ok");
    assert!(sb.write_str("0123456789abcdef").is_err());
    assert_eq!(sb.as_str(), "ok");
}

// ============================================================================
// vx_core::ascii
// ============================================================================

#[test]
fn ascii_predicates_and_case_folding() {
    for b in 0u8..=255 {
        assert_eq!(is_ascii(b), b.is_ascii());
        assert_eq!(is_ascii_digit(b), b.is_ascii_digit());
        assert_eq!(is_ascii_hexdigit(b), b.is_ascii_hexdigit());
        assert_eq!(is_ascii_uppercase(b), b.is_ascii_uppercase());
        assert_eq!(is_ascii_lowercase(b), b.is_ascii_lowercase());
        assert_eq!(is_ascii_alphabetic(b), b.is_ascii_alphabetic());
        assert_eq!(is_ascii_alphanumeric(b), b.is_ascii_alphanumeric());
        assert_eq!(is_ascii_whitespace(b), b.is_ascii_whitespace());
        assert_eq!(to_ascii_lowercase(b), b.to_ascii_lowercase());
        assert_eq!(to_ascii_uppercase(b), b.to_ascii_uppercase());
    }

    assert!(is_ascii_slice(b""));
    assert!(is_ascii_slice(b"Hello, Fuchsia! 0123\n"));
    assert!(!is_ascii_slice(b"hello\x80world"));

    assert!(eq_ignore_ascii_case(b"", b""));
    assert!(eq_ignore_ascii_case(b"Fuchsia.IO/Dir", b"fuchsia.io/dir"));
    assert!(!eq_ignore_ascii_case(b"abc", b"abcd"));
    assert!(!eq_ignore_ascii_case(b"abc", b"abd"));
    assert!(eq_ignore_ascii_case(&[0xC0, b'A'], &[0xC0, b'a']));
    assert!(!eq_ignore_ascii_case(&[0xC0], &[0xE0]));
}

// ============================================================================
// vx_core::num - Typed integer & floating-point parsers (upstream Fuchsia)
// ============================================================================

#[test]
fn parse_error_layouts_and_debug() {
    assert_eq!(size_of::<ParseIntError>(), 1);
    assert_eq!(size_of::<Result<u64, ParseIntError>>(), 16);
    assert_eq!(size_of::<Result<i64, ParseIntError>>(), 16);
    assert_eq!(size_of::<ParseFloatError>(), 0);
    assert_eq!(size_of::<Result<f64, ParseFloatError>>(), 16);
    assert_eq!(format!("{:?}", ParseFloatError), "ParseFloatError");
    let err_empty = num::u64::from_str("").unwrap_err();
    let err_invalid = num::u64::from_str("xyz").unwrap_err();
    let err_pos_ovf = num::u64::from_str("99999999999999999999999").unwrap_err();
    let err_neg_ovf = num::i64::from_str("-99999999999999999999999").unwrap_err();
    assert_eq!(err_empty.kind(), &core::num::IntErrorKind::Empty);
    assert_eq!(err_invalid.kind(), &core::num::IntErrorKind::InvalidDigit);
    assert_eq!(err_pos_ovf.kind(), &core::num::IntErrorKind::PosOverflow);
    assert_eq!(err_neg_ovf.kind(), &core::num::IntErrorKind::NegOverflow);
    assert_ne!(err_empty, err_invalid);
    assert_eq!(format!("{err_empty:?}"), "ParseIntError { kind: Empty }");
    assert_eq!(format!("{err_invalid:?}"), "ParseIntError { kind: InvalidDigit }");
    assert_eq!(format!("{err_pos_ovf:?}"), "ParseIntError { kind: PosOverflow }");
    assert_eq!(format!("{err_neg_ovf:?}"), "ParseIntError { kind: NegOverflow }");
}

#[test]
fn u64_from_str_matches_core() {
    let cases = [
        "",
        "+",
        "-",
        "0",
        "+0",
        "-0",
        "000042",
        "+000042",
        "18446744073709551615",
        "+18446744073709551615",
        "18446744073709551616",
        "99999999999999999999999",
        "-1",
        " 1",
        "1 ",
        "1_000",
        "12a",
        "a12",
    ];
    for s in cases {
        let expected = s.parse::<u64>();
        let actual = num::u64::from_str(s);
        match (actual, expected) {
            (Ok(a), Ok(e)) => assert_eq!(a, e, "input={s:?}"),
            (Err(a), Err(e)) => assert_eq!(a.kind(), e.kind(), "input={s:?}"),
            (a, e) => panic!("mismatch for {s:?}: actual={a:?}, expected={e:?}"),
        }
    }
}

#[test]
fn u64_from_str_radix_matches_core_and_invalid_radix_does_not_panic() {
    let cases = [
        ("0", 2),
        ("101101", 2),
        ("+101101", 2),
        ("102", 2),
        ("777", 8),
        ("deadBEEF", 16),
        ("+ffff_ffff", 16),
        ("ffffffffffffffff", 16),
        ("10000000000000000", 16),
        ("zzzz", 36),
        ("ZZZZ", 36),
        ("", 16),
        ("+", 16),
    ];
    for (s, radix) in cases {
        let expected = u64::from_str_radix(s, radix);
        let actual = num::u64::from_str_radix(s, radix);
        match (actual, expected) {
            (Ok(a), Ok(e)) => assert_eq!(a, e, "input={s:?}, radix={radix}"),
            (Err(a), Err(e)) => assert_eq!(a.kind(), e.kind(), "input={s:?}, radix={radix}"),
            (a, e) => panic!("mismatch for {s:?} radix {radix}: actual={a:?}, expected={e:?}"),
        }
    }
    for bad_radix in [0, 1, 37, u32::MAX] {
        let err = num::u64::from_str_radix("1", bad_radix).unwrap_err();
        assert_eq!(*err.kind(), IntErrorKind::InvalidDigit);
    }
}

#[test]
fn i64_from_str_and_radix_matches_core() {
    let cases = [
        ("", 10),
        ("+", 10),
        ("-", 10),
        ("0", 10),
        ("+0", 10),
        ("-0", 10),
        ("+42", 10),
        ("-42", 10),
        ("9223372036854775807", 10),
        ("+9223372036854775807", 10),
        ("9223372036854775808", 10),
        ("-9223372036854775808", 10),
        ("-9223372036854775809", 10),
        ("--1", 10),
        ("-+1", 10),
        ("+-1", 10),
        ("-7fffffffffffffff", 16),
        ("-8000000000000000", 16),
        ("-8000000000000001", 16),
        ("7fffffffffffffff", 16),
        ("8000000000000000", 16),
        ("-z", 36),
    ];
    for (s, radix) in cases {
        let expected = i64::from_str_radix(s, radix);
        let actual = num::i64::from_str_radix(s, radix);
        match (actual, expected) {
            (Ok(a), Ok(e)) => assert_eq!(a, e, "input={s:?}, radix={radix}"),
            (Err(a), Err(e)) => assert_eq!(a.kind(), e.kind(), "input={s:?}, radix={radix}"),
            (a, e) => panic!("mismatch for {s:?} radix {radix}: actual={a:?}, expected={e:?}"),
        }
        if radix == 10 {
            assert_eq!(num::i64::from_str(s), actual);
        }
    }
    for bad_radix in [0, 1, 37] {
        let err = num::i64::from_str_radix("0", bad_radix).unwrap_err();
        assert_eq!(*err.kind(), IntErrorKind::InvalidDigit);
    }
}

#[test]
fn f64_from_str_grammar_and_specials() {
    assert_eq!(num::f64::from_str("0").unwrap(), 0.0);
    assert!(num::f64::from_str("0.0").unwrap().is_sign_positive());
    assert!(num::f64::from_str("+0.0").unwrap().is_sign_positive());
    assert!(num::f64::from_str("-0.0").unwrap().is_sign_negative());
    assert_eq!(num::f64::from_str("+1.5").unwrap(), 1.5);
    assert_eq!(num::f64::from_str("-2.25").unwrap(), -2.25);
    assert_eq!(num::f64::from_str(".5").unwrap(), 0.5);
    assert_eq!(num::f64::from_str("1.").unwrap(), 1.0);
    assert_eq!(num::f64::from_str("1e3").unwrap(), 1000.0);
    assert_eq!(num::f64::from_str("1E+3").unwrap(), 1000.0);
    assert_eq!(num::f64::from_str("5e-1").unwrap(), 0.5);
    assert_eq!(num::f64::from_str("5e-324").unwrap().to_bits(), 1);

    // Special values (case-insensitive + signed).
    for s in ["inf", "+inf", "INF", "infinity", "+Infinity"] {
        let v = num::f64::from_str(s).unwrap();
        assert!(v.is_infinite() && v.is_sign_positive(), "input={s:?}");
    }
    for s in ["-inf", "-INF", "-infinity", "-InFiNiTy"] {
        let v = num::f64::from_str(s).unwrap();
        assert!(v.is_infinite() && v.is_sign_negative(), "input={s:?}");
    }
    for s in ["nan", "+nan", "NaN"] {
        let v = num::f64::from_str(s).unwrap();
        assert!(v.is_nan() && v.is_sign_positive(), "input={s:?}");
    }
    for s in ["-nan", "-NaN"] {
        let v = num::f64::from_str(s).unwrap();
        assert!(v.is_nan() && v.is_sign_negative(), "input={s:?}");
    }

    // Overflow & underflow.
    let ov = num::f64::from_str("1e400").unwrap();
    assert!(ov.is_infinite() && ov.is_sign_positive());
    let neg_ov = num::f64::from_str("-1e400").unwrap();
    assert!(neg_ov.is_infinite() && neg_ov.is_sign_negative());
    let uf = num::f64::from_str("-1e-400").unwrap();
    assert!(uf == 0.0 && uf.is_sign_negative());

    // Invalid inputs.
    for bad in ["", "+", "-", ".", "+.", "-.", "1e", "1e+", "1e-", "1.2.3", "infx", "nan0", " 1.0"]
    {
        assert!(num::f64::from_str(bad).is_err(), "expected Err for {bad:?}");
    }
}

#[test]
fn slice_copy_into_and_zst_helpers() {
    let mut dst = [0xAAu8; 4];
    assert_eq!(copy_into(b"hi", &mut dst), Some(2));
    assert_eq!(dst, [b'h', b'i', 0xAA, 0xAA]);
    assert_eq!(copy_into(b"toolong", &mut dst), None);
    assert_eq!(dst, [b'h', b'i', 0xAA, 0xAA]);
    assert_eq!(copy_into(b"", &mut dst[..0]), Some(0));

    let add_one = |x: u32| x + 1;
    fn run_zst<F: Fn(u32) -> u32 + Copy + 'static>(_witness: F, v: u32) -> u32 {
        vx_core::assert_zst::<F>();
        // SAFETY: `_witness` proves `F` is inhabited.
        let f = unsafe { vx_core::instantiate_zst::<F>() };
        f(v)
    }
    assert_eq!(run_zst(add_one, 41), 42);
}
