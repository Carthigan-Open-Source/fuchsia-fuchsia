// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use core::num::IntErrorKind;
use vx_core::fmt::{BufOverflow, StrBuf, Write};
use vx_core::hash::{FnvHasher, SipHasher13, fnv1a_hash};
use vx_core::{ascii, num, slice, str as vx_str};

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
fn slice_and_ascii_helpers() {
    let data = [0x01u8, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09];
    assert_eq!(slice::read_u16_le(&data, 0), Some(0x0201));
    assert_eq!(slice::read_u16_le(&data, 7), Some(0x0908));
    assert_eq!(slice::read_u16_le(&data, 8), None);
    assert_eq!(slice::read_u16_le(&data, usize::MAX), None);
    assert_eq!(slice::read_u32_le(&data, 1), Some(0x0504_0302));
    assert_eq!(slice::read_u32_le(&data, 6), None);
    assert_eq!(slice::read_u64_le(&data, 1), Some(0x0908_0706_0504_0302));
    assert_eq!(slice::read_u64_le(&data, 2), None);

    assert_eq!(slice::subslice(&data, 2, 3), Some(&[3, 4, 5][..]));
    assert_eq!(slice::subslice(&data, usize::MAX, 1), None);
    assert_eq!(slice::split_at_checked(&data, 4), Some((&data[..4], &data[4..])));
    assert_eq!(slice::split_at_checked(&data, 10), None);
    assert!(slice::starts_with(&data, &[1, 2, 3]));
    assert!(!slice::starts_with(&data, &[1, 2, 4]));
    assert!(slice::ends_with(&data, &[8, 9]));
    assert!(!slice::ends_with(&data, &[7, 9]));
    assert!(slice::all_zero(&[0; 16]));
    assert!(!slice::all_zero(&[0, 0, 1, 0]));
    assert_eq!(slice::trim_ascii(b" \t\r\nhello world\n "), b"hello world");
    assert_eq!(slice::trim_ascii_bounds(b"  ab "), (2, 4));

    assert!(ascii::is_ascii_slice(b"Hello123!"));
    assert!(!ascii::is_ascii_slice(&[0x7f, 0x80]));
    assert!(ascii::eq_ignore_ascii_case(b"InFiNiTy", b"infinity"));
    assert!(!ascii::eq_ignore_ascii_case(b"inf", b"inft"));
}

#[test]
fn utf8_strbuf_and_hashers() {
    assert_eq!(
        vx_str::from_utf8(b"hello \xC3\xA9 \xE2\x82\xAC \xF0\x9F\xA6\x80"),
        Ok("hello é € 🦀")
    );
    // Overlong, surrogate, out-of-range, and truncated UTF-8 must be rejected.
    for bad in [
        &[0xC0, 0xAF][..],
        &[0xE0, 0x80, 0xAF][..],
        &[0xED, 0xA0, 0x80][..],
        &[0xF4, 0x90, 0x80, 0x80][..],
        &[0xF0, 0x9F, 0xA6][..],
    ] {
        assert!(!vx_str::is_valid_utf8(bad));
        assert!(vx_str::from_utf8(bad).is_err());
    }

    let mut sb = StrBuf::<8>::new();
    assert!(sb.is_empty());
    sb.push_str("abcd").unwrap();
    write!(&mut sb, "ef").unwrap();
    assert_eq!(sb.as_str(), "abcdef");
    assert_eq!(sb.push_str("ghi"), Err(BufOverflow));
    assert_eq!(sb.as_str(), "abcdef");

    let mut fnv = FnvHasher::new();
    fnv.write_bytes(b"fuchsia");
    assert_eq!(fnv.finish_hash(), fnv1a_hash(b"fuchsia"));
    let mut sip1 = SipHasher13::new_with_keys(1, 2);
    sip1.write_bytes(b"vx");
    let mut sip2 = SipHasher13::new_with_keys(1, 3);
    sip2.write_bytes(b"vx");
    assert_ne!(sip1.finish_hash(), sip2.finish_hash());
}
