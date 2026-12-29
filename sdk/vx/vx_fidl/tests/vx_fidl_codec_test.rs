// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use std::cell::RefCell;

use vx_fidl_codec::align::pad8;
use vx_fidl_codec::vec_views::{BoolVec, OptStringVec, ScalarVec, StringVec};
use vx_fidl_codec::{enc, view};
use vx_types::{ZX_HANDLE_INVALID, ZX_OK, ZxHandle, ZxStatus};
use vx_zx::{HandleInfo, NullableHandle, ObjectType, Rights};

thread_local! {
    static CLOSED_HANDLES: RefCell<Vec<ZxHandle>> = const { RefCell::new(Vec::new()) };
}

#[unsafe(no_mangle)]
pub extern "C" fn zx_handle_close(handle: ZxHandle) -> ZxStatus {
    if handle != ZX_HANDLE_INVALID {
        CLOSED_HANDLES.with(|c| c.borrow_mut().push(handle));
    }
    ZX_OK
}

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

#[repr(align(8))]
struct AlignedBuf<const N: usize>([u8; N]);

#[test]
fn decode_cursor_decoded_value_and_env_handle_helpers() {
    // Buffer layout (40 bytes):
    // - [0..8):   inline unknown envelope (flags=1, num_handles=1)
    // - [8..16):  OOL unknown envelope (num_bytes=8, num_handles=1, flags=0)
    // - [16..24): OOL unknown envelope (num_bytes=8, num_handles=2, flags=0)
    // - [24..32): OOL payload #1
    // - [32..40): OOL payload #2
    let mut buf = AlignedBuf([0u8; 40]);
    assert!(enc::write_envelope_inline(&mut buf.0, 0, 0xffff_ffff, 1));
    assert!(enc::write_envelope_ool(&mut buf.0, 8, 8, 1));
    assert!(enc::write_envelope_ool(&mut buf.0, 16, 8, 2));

    // Standard `DecodeCursor::new` with empty handles must keep rejecting
    // envelopes that carry handles (e.g. persisted messages).
    let mut strict = view::DecodeCursor::new(&buf.0, &mut [], 24).expect("strict cursor");
    assert!(!strict.skip_unknown_env(0));
    assert!(!strict.skip_unknown_env(8));
    assert!(!strict.close_env_handles(8));
    assert_eq!(strict.ool(), 24);

    // Standard `DecodeCursor::new` with handles closes exact envelope handle
    // counts and preserves handle state across `advance_ool_to`.
    CLOSED_HANDLES.with(|c| c.borrow_mut().clear());
    let mut handles = [
        // SAFETY: Test-only synthetic non-zero handles closed by the mock `zx_handle_close`.
        HandleInfo::new(unsafe { NullableHandle::from_raw(101) }, ObjectType::EVENT, Rights::NONE),
        HandleInfo::new(unsafe { NullableHandle::from_raw(102) }, ObjectType::EVENT, Rights::NONE),
    ];
    {
        let mut live = view::DecodeCursor::new(&buf.0, &mut handles, 24).expect("live cursor");
        assert!(live.close_env_handles(8));
        assert_eq!(live.handles_consumed(), 1);
        assert_eq!(live.handles_remaining(), 1);
        CLOSED_HANDLES.with(|c| assert_eq!(*c.borrow(), vec![101]));
        assert!(!live.advance_ool_to(16)); // backwards
        assert!(!live.advance_ool_to(28)); // unaligned
        assert!(!live.advance_ool_to(48)); // out of bounds
        assert!(live.advance_ool_to(32));
        assert_eq!(live.ool(), 32);
        assert_eq!(live.handles_consumed(), 1);
        assert_eq!(live.handles_remaining(), 1);
        assert!(!live.close_env_handles(16)); // needs 2 handles, only 1 left
        assert_eq!(live.handles_remaining(), 1);
        let trailing = live.take_handle_present().expect("trailing handle intact");
        assert_eq!(trailing.raw_handle(), 102);
        drop(trailing);
        CLOSED_HANDLES.with(|c| assert_eq!(*c.borrow(), vec![101, 102]));
    }
    drop(handles);
    CLOSED_HANDLES.with(|c| assert_eq!(*c.borrow(), vec![101, 102]));

    // `DecodeCursor::new_decoded_value` skips already-closed unknown handles
    // while still validating envelope bounds and rejecting known handle reads.
    CLOSED_HANDLES.with(|c| c.borrow_mut().clear());
    assert!(view::DecodeCursor::new_decoded_value(&buf.0, 20).is_none()); // unaligned
    assert!(view::DecodeCursor::new_decoded_value(&buf.0, 48).is_none()); // out of bounds
    let mut val = view::DecodeCursor::new_decoded_value(&buf.0, 24).expect("decoded value cursor");
    assert!(val.skip_unknown_env(0));
    assert_eq!(val.ool(), 24);
    assert!(val.skip_unknown_env(8));
    assert_eq!(val.ool(), 32);
    // Mode survives `advance_ool_to` and `close_env_handles`.
    assert!(val.advance_ool_to(32));
    assert!(val.close_env_handles(16));
    assert!(val.skip_unknown_env(16));
    assert_eq!(val.ool(), 40);
    // Out-of-bounds OOL unknown envelope is still rejected.
    assert!(!val.skip_unknown_env(8));
    // Known handle reads still fail closed on the empty handle slice.
    assert!(val.take_handle_present().is_none());
    assert!(val.take_handle_slice(1).is_none());
    assert!(val.take_env_handles(8).is_none());
    CLOSED_HANDLES.with(|c| assert!(c.borrow().is_empty()));
}
