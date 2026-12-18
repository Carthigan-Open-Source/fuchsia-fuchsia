// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Targeted Rust wire, header, and Zircon syscall probes complementing the GIDL suite.

use curry_gidl_util::{
    AlignedBytes, HandleSpec, ZX_DEFAULT_EVENT_RIGHTS, ZX_OBJ_TYPE_EVENT, assert_closed,
    create_handles, new_channel_pair, reset_env, take_typed,
};
use fidl_gidl_curry_bindings::{
    CONFORMANCE_CHECK_GIDL_WRAP_EMPTY_STRUCT_ORDINAL,
    CONFORMANCE_CHECK_RECURSIVE_OPTIONAL_STRUCT_WITH_STRING_ORDINAL,
    CONFORMANCE_CHECK_RECURSIVE_VECTOR_STRUCT_ORDINAL,
    CONFORMANCE_ON_GIDL_WRAP_EMPTY_STRUCT_ORDINAL, ConformanceAsyncProxy, ConformanceEventSender,
    ConformanceSynchronousProxy, StrictBitsUint8, StrictBitsUint16, StrictBitsUint32,
    StrictBitsUint64, validate_request,
};
use fidl_gidl_curry_persist as persist;
use fidl_gidl_curry_persist::unpersist_empty_struct;
use vx_fidl_wire::{FIDL_DYNAMIC_FLAGS_STRICT, check_header_with_flags};
use vx_zx::{AsHandleRef, Event, Status};

const ZX_RIGHTS_BASIC: u32 = 0xc003;

/// Present empty string at `ool_depth == 32` consumes 0 out-of-line bytes and
/// must be accepted by `vx_fidl_walk` (2 `BUG-R11` depth-32 probes).
#[test]
fn probe_depth32_empty_present_string() {
    let mut body = Vec::with_capacity(24 * 33);
    for _ in 0..32 {
        body.extend_from_slice(&[0xff; 8]);
        body.extend_from_slice(&[0x00; 16]);
    }
    body.extend_from_slice(&[0x00; 8]);
    body.extend_from_slice(&0u64.to_le_bytes());
    body.extend_from_slice(&u64::MAX.to_le_bytes());

    let msg = AlignedBytes::from_v2_msg(
        0,
        0,
        CONFORMANCE_CHECK_RECURSIVE_OPTIONAL_STRUCT_WITH_STRING_ORDINAL,
        &body,
    );
    assert!(
        validate_request(msg.as_slice(), &[]).is_some(),
        "vx_fidl_walk rejected empty present string at ool_depth=32"
    );
}

#[test]
fn probe_depth32_empty_present_vector() {
    let mut body = Vec::with_capacity(16 * 33);
    for _ in 0..32 {
        body.extend_from_slice(&1u64.to_le_bytes());
        body.extend_from_slice(&u64::MAX.to_le_bytes());
    }
    body.extend_from_slice(&0u64.to_le_bytes());
    body.extend_from_slice(&u64::MAX.to_le_bytes());

    let msg =
        AlignedBytes::from_v2_msg(0, 0, CONFORMANCE_CHECK_RECURSIVE_VECTOR_STRUCT_ORDINAL, &body);
    assert!(
        validate_request(msg.as_slice(), &[]).is_some(),
        "vx_fidl_walk rejected empty present vector at ool_depth=32"
    );
}

/// RFC-0138 `dynamic_flags` probes on `vx_fidl_wire::check_header_with_flags`.
#[test]
fn probe_rfc0138_strict_method_accepts_flexible_flag() {
    let ord = 0x1234_5678_9abc_def0u64;
    let msg = AlignedBytes::from_v2_msg(0, 0x80, ord, &[]);
    assert!(
        check_header_with_flags(msg.as_slice(), ord, false, FIDL_DYNAMIC_FLAGS_STRICT, 0).is_some(),
        "check_header_with_flags rejected dynamic_flags=0x80 on known strict ordinal"
    );
}

#[test]
fn probe_rfc0138_known_ordinal_ignores_unknown_bit() {
    let ord = 0x1234_5678_9abc_def0u64;
    let msg = AlignedBytes::from_v2_msg(0, 0x01, ord, &[]);
    assert!(
        check_header_with_flags(msg.as_slice(), ord, false, FIDL_DYNAMIC_FLAGS_STRICT, 0).is_some(),
        "check_header_with_flags rejected dynamic_flags=0x01 on known strict ordinal"
    );
}

/// RFC-0120 negative `WireMetadata` header probes on `unpersist_empty_struct`.
#[test]
fn probe_rfc0120_rejects_nonzero_disambiguator() {
    let msg = AlignedBytes::from_persisted_with_header(
        [0x01, 0x01, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00],
        &[0u8; 8],
    );
    assert!(unpersist_empty_struct(msg.as_slice()).is_err());
}

#[test]
fn probe_rfc0120_rejects_invalid_magic() {
    let msg = AlignedBytes::from_persisted_with_header(
        [0x00, 0x02, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00],
        &[0u8; 8],
    );
    assert!(unpersist_empty_struct(msg.as_slice()).is_err());
}

#[test]
fn probe_rfc0120_rejects_missing_v2_flag() {
    let msg = AlignedBytes::from_persisted_with_header(
        [0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
        &[0u8; 8],
    );
    assert!(unpersist_empty_struct(msg.as_slice()).is_err());
}

#[test]
fn probe_rfc0120_rejects_nonzero_reserved_byte() {
    let msg = AlignedBytes::from_persisted_with_header(
        [0x00, 0x01, 0x02, 0x00, 0x01, 0x00, 0x00, 0x00],
        &[0u8; 8],
    );
    assert!(unpersist_empty_struct(msg.as_slice()).is_err());
}

/// `AsyncProxy` negative event header probes (`txid=1` and wrong ordinal).
#[test]
fn probe_async_proxy_event_rejects_nonzero_txid() {
    let msg =
        AlignedBytes::from_v2_msg(1, 0, CONFORMANCE_ON_GIDL_WRAP_EMPTY_STRUCT_ORDINAL, &[0; 8]);
    assert!(ConformanceAsyncProxy::decode_on_gidl_wrap_empty_struct_event(msg.as_slice()).is_err());
}

#[test]
fn probe_async_proxy_event_rejects_wrong_ordinal() {
    let msg =
        AlignedBytes::from_v2_msg(0, 0, CONFORMANCE_CHECK_GIDL_WRAP_EMPTY_STRUCT_ORDINAL, &[0; 8]);
    assert!(ConformanceAsyncProxy::decode_on_gidl_wrap_empty_struct_event(msg.as_slice()).is_err());
}

/// RFC-0028 `AsyncProxy` `zx_channel_write_etc` vs `zx_channel_write` probes.
#[test]
fn probe_async_proxy_write_etc_event_default_rights() {
    reset_env();
    let (tx, peer) = new_channel_pair();
    let defs = create_handles(&[HandleSpec {
        obj_type: ZX_OBJ_TYPE_EVENT,
        rights: ZX_DEFAULT_EVENT_RIGHTS,
    }]);
    let proxy = ConformanceAsyncProxy::new(tx);
    let ev: Event = take_typed(&defs[0]);
    proxy
        .check_event_with_default_rights(ev)
        .unwrap_or_else(|e| panic!("check_event_with_default_rights failed: {}", e.into_raw()));
    let body = [0xff, 0xff, 0xff, 0xff, 0, 0, 0, 0];
    let want = AlignedBytes::from_v2_msg(
        0,
        0,
        fidl_gidl_curry_bindings::CONFORMANCE_CHECK_EVENT_WITH_DEFAULT_RIGHTS_ORDINAL,
        &body,
    );
    peer.assert_sent(
        want.as_slice(),
        &defs,
        &[(0, ZX_OBJ_TYPE_EVENT, ZX_DEFAULT_EVENT_RIGHTS)],
        true,
        "probe_async_proxy_write_etc_event_default_rights",
    );
    assert_closed(&[defs[0].raw], "probe_async_proxy_write_etc_event_default_rights");
}

#[test]
fn probe_async_proxy_write_etc_golden_basic_rights() {
    reset_env();
    let (tx, peer) = new_channel_pair();
    let defs = create_handles(&[HandleSpec {
        obj_type: ZX_OBJ_TYPE_EVENT,
        rights: ZX_DEFAULT_EVENT_RIGHTS,
    }]);
    let proxy = ConformanceAsyncProxy::new(tx);
    let ev: Event = take_typed(&defs[0]);
    proxy
        .check_golden_handle_basic_rights_struct(ev)
        .unwrap_or_else(|e| panic!("check_golden_handle_basic_rights failed: {}", e.into_raw()));
    let body = [0xff, 0xff, 0xff, 0xff, 0, 0, 0, 0];
    let want = AlignedBytes::from_v2_msg(
        0,
        0,
        fidl_gidl_curry_bindings::CONFORMANCE_CHECK_GOLDEN_HANDLE_BASIC_RIGHTS_STRUCT_ORDINAL,
        &body,
    );
    peer.assert_sent(
        want.as_slice(),
        &defs,
        &[(0, ZX_OBJ_TYPE_EVENT, ZX_RIGHTS_BASIC)],
        true,
        "probe_async_proxy_write_etc_golden_basic_rights",
    );
    assert_closed(&[defs[0].raw], "probe_async_proxy_write_etc_golden_basic_rights");
}

/// Strict `bits` with unknown bits set return `Err(Status::INVALID_ARGS)` across all encode facets.
#[test]
fn probe_strict_bits_encode_returns_invalid_args() {
    macro_rules! check_width {
        ($ty:ident, $st:ident, $srv:ident, $async_fn:ident, $sync_fn:ident, $persist_fn:ident) => {{
            reset_env();
            let bad = $ty::from_bits_retain(4);
            let mut buf = AlignedBytes::zeroed(256);

            let (tx, peer) = new_channel_pair();
            let sender = ConformanceEventSender::new(tx.as_handle_ref());
            assert!(sender.$srv(bad, buf.as_mut_slice()) == Err(Status::INVALID_ARGS));
            peer.assert_no_write(concat!(stringify!($ty), ": server"));

            assert!(
                ConformanceAsyncProxy::$async_fn(bad, buf.as_mut_slice())
                    == Err(Status::INVALID_ARGS)
            );

            let (tx, peer) = new_channel_pair();
            let proxy = ConformanceSynchronousProxy::new(tx);
            assert!(proxy.$sync_fn(bad) == Err(Status::INVALID_ARGS));
            peer.assert_no_write(concat!(stringify!($ty), ": sync"));

            let p_bad = persist::$st { b: persist::$ty::from_bits_retain(4) };
            assert!(persist::$persist_fn(&p_bad, buf.as_mut_slice()) == Err(Status::INVALID_ARGS));
        }};
    }
    check_width!(
        StrictBitsUint8,
        StrictBitsUint8Struct,
        send_on_strict_bits_uint8_struct_into,
        encode_check_strict_bits_uint8_struct_request_into,
        check_strict_bits_uint8_struct,
        persist_strict_bits_uint8_struct
    );
    check_width!(
        StrictBitsUint16,
        StrictBitsUint16Struct,
        send_on_strict_bits_uint16_struct_into,
        encode_check_strict_bits_uint16_struct_request_into,
        check_strict_bits_uint16_struct,
        persist_strict_bits_uint16_struct
    );
    check_width!(
        StrictBitsUint32,
        StrictBitsUint32Struct,
        send_on_strict_bits_uint32_struct_into,
        encode_check_strict_bits_uint32_struct_request_into,
        check_strict_bits_uint32_struct,
        persist_strict_bits_uint32_struct
    );
    check_width!(
        StrictBitsUint64,
        StrictBitsUint64Struct,
        send_on_strict_bits_uint64_struct_into,
        encode_check_strict_bits_uint64_struct_request_into,
        check_strict_bits_uint64_struct,
        persist_strict_bits_uint64_struct
    );
}
