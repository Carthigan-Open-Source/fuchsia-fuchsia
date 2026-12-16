// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use vx_fidl_codec::align::pad8;
use vx_fidl_codec::vec_views::{BoolVec, OptStringVec, ScalarVec, StringVec};
use vx_fidl_codec::{enc, view};

#[test]
fn pad8_and_scalar_roundtrips() {
    assert_eq!(pad8(0), Some(0));
    assert_eq!(pad8(1), Some(8));
    assert_eq!(pad8(8), Some(8));
    assert_eq!(pad8(9), Some(16));
    assert_eq!(pad8(usize::MAX), None);

    let mut buf = [0u8; 32];
    assert!(enc::write_u8(&mut buf, 0, 0xAB));
    assert!(enc::write_bool(&mut buf, 1, true));
    assert!(enc::write_u16(&mut buf, 2, 0x1234));
    assert!(enc::write_i32(&mut buf, 4, -123456));
    assert!(enc::write_u64(&mut buf, 8, 0x0102_0304_0506_0708));
    assert!(enc::write_f64(&mut buf, 16, 3.25));

    assert_eq!(view::u8_at(&buf, 0), Some(0xAB));
    assert_eq!(view::bool_at(&buf, 1), Some(true));
    assert_eq!(view::u16_at(&buf, 2), Some(0x1234));
    assert_eq!(view::i32_at(&buf, 4), Some(-123456));
    assert_eq!(view::u64_at(&buf, 8), Some(0x0102_0304_0506_0708));
    assert_eq!(view::f64_at(&buf, 16), Some(3.25));

    // Non-canonical bool byte must decode as None.
    buf[1] = 2;
    assert_eq!(view::bool_at(&buf, 1), None);
}

#[test]
fn vec_views_encode_and_decode_roundtrips() {
    // ScalarVec<u32>
    let mut buf = [0u8; 128];
    let mut ool = 16usize;
    let nums = [10u32, 20, 30];
    let sv = ScalarVec::from_slice(&nums);
    assert!(sv.encode_at(&mut buf, 0, &mut ool, 16).is_ok());
    assert_eq!(ool, 16 + 16); // 3 * 4 = 12 padded to 16
    let wire_sv = ScalarVec::<u32>::from_wire(&buf[16..28], 3);
    assert_eq!(wire_sv.len(), 3);
    assert_eq!(wire_sv.get(0), Some(10));
    assert_eq!(wire_sv.get(1), Some(20));
    assert_eq!(wire_sv.get(2), Some(30));
    assert_eq!(wire_sv.get(3), None);

    // BoolVec
    let mut bbuf = [0u8; 64];
    let mut bool_ool = 16usize;
    let bools = [true, false, true];
    assert!(BoolVec::from_slice(&bools).encode_at(&mut bbuf, 0, &mut bool_ool, 16).is_ok());
    let wire_bv = BoolVec::from_wire(&bbuf[16..19]);
    assert_eq!(wire_bv.get(0), Some(true));
    assert_eq!(wire_bv.get(1), Some(false));
    assert_eq!(wire_bv.get(2), Some(true));

    // StringVec
    let mut sbuf = [0u8; 256];
    let mut str_ool = 16usize;
    let strs = ["hello", "vx"];
    assert!(StringVec::from_slice(&strs).encode_at(&mut sbuf, 0, &mut str_ool, 16, 32).is_ok());
    let mut wire_strs = StringVec::from_wire(&sbuf[..str_ool], 16, 16 + 32, 2);
    assert_eq!(wire_strs.next(), Some("hello"));
    assert_eq!(wire_strs.next(), Some("vx"));
    assert_eq!(wire_strs.next(), None);

    // OptStringVec
    let mut obuf = [0u8; 256];
    let mut opt_ool = 16usize;
    let opts = [Some("ok"), None, Some("end")];
    assert!(OptStringVec::from_slice(&opts).encode_at(&mut obuf, 0, &mut opt_ool, 16, 32).is_ok());
    let mut wire_opts = OptStringVec::from_wire(&obuf[..opt_ool], 16, 16 + 48, 3);
    assert_eq!(wire_opts.next(), Some(Some("ok")));
    assert_eq!(wire_opts.next(), Some(None));
    assert_eq!(wire_opts.next(), Some(Some("end")));
    assert_eq!(wire_opts.next(), None);
}
