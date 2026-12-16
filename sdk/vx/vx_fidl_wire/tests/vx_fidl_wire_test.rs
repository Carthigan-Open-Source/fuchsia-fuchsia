// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use vx_fidl_persist::{
    FIDL_PERSIST_HEADER_SIZE, strip_persist_header, validate_persist_header, write_persist_header,
};
use vx_fidl_walk::{
    OP_BOOL, OP_STRING, OP_STRUCT, struct_pad_op, type_header, validate, validate_transactional,
};
use vx_fidl_wire::{
    Envelope, EnvelopeKind, FIDL_ALLOC_PRESENT, FIDL_DYNAMIC_FLAGS_FLEXIBLE,
    FIDL_DYNAMIC_FLAGS_KNOWN_MASK, FIDL_DYNAMIC_FLAGS_STRICT, FIDL_EPITAPH_SIZE,
    FIDL_FRAMEWORK_ERR_REPLY_SIZE, FIDL_FRAMEWORK_ERR_UNION_ORDINAL,
    FIDL_FRAMEWORK_ERR_UNKNOWN_METHOD, FIDL_HEADER_SIZE, FIDL_ORDINAL_EPITAPH, Header, UnionHeader,
    ZX_OBJ_TYPE_NONE, ZX_RIGHT_SAME_RIGHTS, all_zero, check_header, check_header_with_flags,
    decode_epitaph_raw, is_valid_utf8, parse_header, validate_envelope, validate_handle_rights,
    validate_union_header, validate_vector_header, write_envelope_inline, write_envelope_ool,
    write_envelope_zero, write_header, write_union_absent, write_union_inline, write_union_ool,
    write_vec_header,
};

#[repr(C, align(8))]
struct Aligned64([u8; 64]);

#[test]
fn wire_header_envelope_and_persist_helpers() {
    let mut buf = Aligned64([0u8; 64]);
    let ordinal = 0x1122_3344_5566_7788u64;
    assert!(write_header(&mut buf.0[..FIDL_HEADER_SIZE], 7, ordinal, false));
    assert_eq!(check_header(&buf.0[..FIDL_HEADER_SIZE], ordinal, true), Some(7));
    assert_eq!(check_header(&buf.0[..FIDL_HEADER_SIZE], ordinal ^ 1, true), None);
    assert!(write_header(&mut buf.0[..FIDL_HEADER_SIZE], 0, ordinal, false));
    assert_eq!(check_header(&buf.0[..FIDL_HEADER_SIZE], ordinal, true), None);
    assert_eq!(check_header(&buf.0[..FIDL_HEADER_SIZE], ordinal, false), Some(0));

    // Envelopes: zero, inline (flags = 1), out-of-line (flags = 0, 8-byte aligned).
    let zero_env = Aligned64([0u8; 64]);
    assert!(validate_envelope(&zero_env.0[..8]) == Some(Envelope::Zero));

    let mut inline_env = Aligned64([0u8; 64]);
    assert!(write_envelope_inline(&mut inline_env.0, 0, 42, 0));
    assert!(!write_envelope_inline(&mut inline_env.0, 0, 42, 2));
    assert!(!write_envelope_inline(&mut inline_env.0[..7], 0, 42, 0));
    assert!(
        validate_envelope(&inline_env.0[..8])
            == Some(Envelope::Inline { value: 42, num_handles: 0 })
    );

    let mut fw_reply = Aligned64([0u8; 64]);
    assert!(!write_union_inline(&mut fw_reply.0, FIDL_HEADER_SIZE, 0, 0, 0));
    assert!(!write_union_inline(
        &mut fw_reply.0[..FIDL_HEADER_SIZE + 15],
        FIDL_HEADER_SIZE,
        3,
        0,
        0
    ));
    assert!(write_union_inline(
        &mut fw_reply.0[..FIDL_FRAMEWORK_ERR_REPLY_SIZE],
        FIDL_HEADER_SIZE,
        FIDL_FRAMEWORK_ERR_UNION_ORDINAL,
        FIDL_FRAMEWORK_ERR_UNKNOWN_METHOD as u32,
        0,
    ));
    assert!(
        validate_union_header(
            &fw_reply.0[FIDL_HEADER_SIZE..FIDL_FRAMEWORK_ERR_REPLY_SIZE],
            3,
            true,
            false
        ) == Some(UnionHeader::Known {
            ordinal: FIDL_FRAMEWORK_ERR_UNION_ORDINAL,
            env_kind: EnvelopeKind::Inline,
        })
    );

    // Persistence header round-trip.
    let mut pbuf = Aligned64([0u8; 64]);
    assert!(write_persist_header(&mut pbuf.0[..FIDL_PERSIST_HEADER_SIZE]).is_ok());
    assert!(validate_persist_header(&pbuf.0[..16]));
    assert_eq!(strip_persist_header(&pbuf.0[..16]).map(|s| s.len()), Some(8));
    pbuf.0[1] = 0;
    assert!(!validate_persist_header(&pbuf.0[..16]));

    assert!(all_zero(&[0; 8]));
    assert!(!all_zero(&[0, 1]));
    assert!(is_valid_utf8(b"fidl"));
    assert!(!is_valid_utf8(&[0xFF]));
}

#[test]
fn walk_validates_struct_padding_and_utf8_string() {
    // Struct (24 bytes):
    //   +0: bool (1B)
    //   +1..+8: 7B zero padding
    //   +8..+24: required UTF-8 string (max 16 bytes)
    let tables: [u32; 11] = [
        // idx 0: OP_BOOL
        type_header(OP_BOOL, 0, 1),
        // idx 1: OP_STRING (max_len = 16)
        type_header(OP_STRING, 0, 16),
        16,
        // idx 3: OP_STRUCT (inline_size = 24, 3 ops)
        type_header(OP_STRUCT, 0, 24),
        3,
        0,
        0, // field at +0 -> idx 0 (bool)
        struct_pad_op(1),
        7, // 7B pad at +1..+8
        8,
        1, // field at +8 -> idx 1 (string)
    ];

    let mut msg = Aligned64([0u8; 64]);
    let ordinal = 0x55AA_55AA_1234_5678u64;
    assert!(write_header(&mut msg.0[..16], 1, ordinal, false));
    // Body starts at +16: bool = true at +16, zero pad +17..+24, string header at +24..+40.
    msg.0[16] = 1;
    msg.0[24..32].copy_from_slice(&3u64.to_le_bytes());
    msg.0[32..40].copy_from_slice(&FIDL_ALLOC_PRESENT.to_le_bytes());
    // OOL string payload at +40..+48: "hey" + 5 zero pad bytes.
    msg.0[40..43].copy_from_slice(b"hey");

    assert!(validate(&tables, 3, &msg.0[16..48], &[]));
    assert!(
        validate_transactional(&tables, Some(3), true, false, ordinal, &msg.0[..48], &[])
            == Some(1)
    );

    // Non-zero struct padding must fail.
    let mut bad_pad = Aligned64(msg.0);
    bad_pad.0[17] = 1;
    assert!(!validate(&tables, 3, &bad_pad.0[16..48], &[]));

    // Non-canonical bool (2) must fail.
    let mut bad_bool = Aligned64(msg.0);
    bad_bool.0[16] = 2;
    assert!(!validate(&tables, 3, &bad_bool.0[16..48], &[]));

    // Invalid UTF-8 in string must fail.
    let mut bad_utf8 = Aligned64(msg.0);
    bad_utf8.0[40] = 0xFF;
    assert!(!validate(&tables, 3, &bad_utf8.0[16..48], &[]));
}

#[test]
fn validate_handle_rights_handles_same_rights_and_obj_type() {
    const ZX_OBJ_TYPE_VMO: u32 = 3;
    const ZX_OBJ_TYPE_CHANNEL: u32 = 4;
    const ZX_RIGHT_DUPLICATE: u32 = 0x0000_0001;
    const ZX_RIGHT_TRANSFER: u32 = 0x0000_0002;
    const ZX_RIGHT_READ: u32 = 0x0000_0004;
    const ZX_RIGHT_WRITE: u32 = 0x0000_0008;
    const RW: u32 = ZX_RIGHT_READ | ZX_RIGHT_WRITE;

    // `ZX_RIGHT_SAME_RIGHTS` (`0x8000_0000`) is the FIDL IR wildcard for
    // unconstrained handle rights and must accept any `rights` (including 0).
    assert_eq!(ZX_RIGHT_SAME_RIGHTS, 0x8000_0000);
    assert_eq!(vx_fidl_walk::ZX_RIGHT_SAME_RIGHTS, ZX_RIGHT_SAME_RIGHTS);
    assert!(validate_handle_rights(0, 0, ZX_OBJ_TYPE_NONE, ZX_RIGHT_SAME_RIGHTS));
    assert!(validate_handle_rights(
        ZX_OBJ_TYPE_CHANNEL,
        0,
        ZX_OBJ_TYPE_CHANNEL,
        ZX_RIGHT_SAME_RIGHTS,
    ));
    assert!(validate_handle_rights(
        ZX_OBJ_TYPE_VMO,
        ZX_RIGHT_READ,
        ZX_OBJ_TYPE_VMO,
        ZX_RIGHT_SAME_RIGHTS,
    ));
    assert!(validate_handle_rights(ZX_OBJ_TYPE_VMO, 0, ZX_OBJ_TYPE_NONE, ZX_RIGHT_SAME_RIGHTS,));
    // Object type mismatch must still be rejected even with `ZX_RIGHT_SAME_RIGHTS`.
    assert!(!validate_handle_rights(
        ZX_OBJ_TYPE_VMO,
        RW,
        ZX_OBJ_TYPE_CHANNEL,
        ZX_RIGHT_SAME_RIGHTS,
    ));

    // Concrete required rights: superset accepted, missing bit rejected.
    assert!(validate_handle_rights(
        ZX_OBJ_TYPE_CHANNEL,
        RW | ZX_RIGHT_TRANSFER | ZX_RIGHT_DUPLICATE,
        ZX_OBJ_TYPE_CHANNEL,
        RW,
    ));
    assert!(validate_handle_rights(ZX_OBJ_TYPE_CHANNEL, RW, ZX_OBJ_TYPE_NONE, RW));
    assert!(validate_handle_rights(ZX_OBJ_TYPE_CHANNEL, 0, ZX_OBJ_TYPE_CHANNEL, 0));
    assert!(!validate_handle_rights(ZX_OBJ_TYPE_CHANNEL, ZX_RIGHT_READ, ZX_OBJ_TYPE_CHANNEL, RW));
    assert!(!validate_handle_rights(ZX_OBJ_TYPE_CHANNEL, 0, ZX_OBJ_TYPE_CHANNEL, ZX_RIGHT_READ));
    assert!(!validate_handle_rights(ZX_OBJ_TYPE_VMO, RW, ZX_OBJ_TYPE_CHANNEL, RW));

    // Non-sentinel high bit combinations (e.g. `ZX_RIGHT_SAME_RIGHTS | ZX_RIGHT_READ`)
    // are NOT the exact `ZX_RIGHT_SAME_RIGHTS` sentinel and require matching bits.
    let combined = ZX_RIGHT_SAME_RIGHTS | ZX_RIGHT_READ;
    assert!(!validate_handle_rights(
        ZX_OBJ_TYPE_CHANNEL,
        ZX_RIGHT_READ,
        ZX_OBJ_TYPE_CHANNEL,
        combined
    ));
    assert!(validate_handle_rights(ZX_OBJ_TYPE_CHANNEL, combined, ZX_OBJ_TYPE_CHANNEL, combined));
}

#[test]
fn dynamic_flags_rfc0138_accepts_all_values_on_known_ordinal() {
    assert_eq!(FIDL_DYNAMIC_FLAGS_KNOWN_MASK, FIDL_DYNAMIC_FLAGS_FLEXIBLE);

    let ordinal = 0x1122_3344_5566_7788u64;
    let mut buf = Aligned64([0u8; 64]);
    assert!(write_header(&mut buf.0[..FIDL_HEADER_SIZE], 42, ordinal, false));

    // Per RFC-0138 (`0138_handling_unknown_interactions.md:513-515`) and Fuchsia dynsuite
    // (`CLOSED_SERVER_TEST 14`, `OPEN_SERVER_TEST 35/37/39/41/43`), on a known ordinal
    // bindings must accept all 256 `dynamic_flags` values (both unknown lower bits 0x01..=0x7f
    // and mismatched strictness bit 0x80).
    for flags in 0u8..=0xff {
        buf.0[6] = flags;
        assert_eq!(
            check_header(&buf.0[..FIDL_HEADER_SIZE], ordinal, true),
            Some(42),
            "check_header must accept dynamic_flags=0x{flags:02x} on known ordinal"
        );
        assert_eq!(
            check_header_with_flags(
                &buf.0[..FIDL_HEADER_SIZE],
                ordinal,
                true,
                FIDL_DYNAMIC_FLAGS_STRICT,
                0,
            ),
            Some(42),
            "check_header_with_flags(strict) must accept dynamic_flags=0x{flags:02x}"
        );
        assert_eq!(
            check_header_with_flags(
                &buf.0[..FIDL_HEADER_SIZE],
                ordinal,
                true,
                FIDL_DYNAMIC_FLAGS_FLEXIBLE,
                0,
            ),
            Some(42),
            "check_header_with_flags(flexible) must accept dynamic_flags=0x{flags:02x}"
        );
        assert_eq!(
            validate_transactional(
                &[],
                None,
                true,
                false,
                ordinal,
                &buf.0[..FIDL_HEADER_SIZE],
                &[],
            ),
            Some(42),
            "validate_transactional(strict) must accept dynamic_flags=0x{flags:02x}"
        );
        assert_eq!(
            validate_transactional(&[], None, true, true, ordinal, &buf.0[..FIDL_HEADER_SIZE], &[],),
            Some(42),
            "validate_transactional(flexible) must accept dynamic_flags=0x{flags:02x}"
        );
    }

    // Wrong ordinal must still be rejected regardless of dynamic_flags.
    buf.0[6] = FIDL_DYNAMIC_FLAGS_FLEXIBLE;
    assert_eq!(check_header(&buf.0[..FIDL_HEADER_SIZE], ordinal ^ 1, true), None);
    assert_eq!(
        validate_transactional(&[], None, true, true, ordinal ^ 1, &buf.0[..FIDL_HEADER_SIZE], &[]),
        None
    );
}

#[test]
fn parse_header_epitaph_and_wire_writers() {
    let mut buf = Aligned64([0xFFu8; 64]);
    let ordinal = 0x0102_0304_0506_0708u64;
    assert!(write_header(&mut buf.0[..FIDL_HEADER_SIZE], 9, ordinal, true));
    assert!(
        parse_header(&buf.0[..FIDL_HEADER_SIZE])
            == Some(Header {
                ordinal: core::num::NonZeroU64::new(ordinal).unwrap(),
                txid: 9,
                dynamic_flags: FIDL_DYNAMIC_FLAGS_FLEXIBLE,
            })
    );
    assert!(parse_header(&buf.0[1..FIDL_HEADER_SIZE + 1]).is_none());
    assert!(parse_header(&buf.0[..FIDL_HEADER_SIZE - 1]).is_none());
    assert!(write_header(&mut buf.0[..FIDL_HEADER_SIZE], 1, 0, false));
    assert!(parse_header(&buf.0[..FIDL_HEADER_SIZE]).is_none());

    // Epitaph decoding.
    buf.0.fill(0);
    assert!(write_header(&mut buf.0[..FIDL_EPITAPH_SIZE], 0, FIDL_ORDINAL_EPITAPH, false));
    buf.0[16..20].copy_from_slice(&(-25i32).to_le_bytes());
    assert_eq!(decode_epitaph_raw(&buf.0[..FIDL_EPITAPH_SIZE]), Some(-25));
    buf.0[20] = 1; // Non-zero trailing padding rejected.
    assert_eq!(decode_epitaph_raw(&buf.0[..FIDL_EPITAPH_SIZE]), None);
    buf.0[20] = 0;
    assert!(write_header(&mut buf.0[..FIDL_EPITAPH_SIZE], 1, FIDL_ORDINAL_EPITAPH, false));
    assert_eq!(decode_epitaph_raw(&buf.0[..FIDL_EPITAPH_SIZE]), None);
    assert_eq!(decode_epitaph_raw(&buf.0[..FIDL_EPITAPH_SIZE + 8]), None);

    // Vector, envelope, and union writers moved from `enc`.
    assert!(write_vec_header(&mut buf.0, 0, 5, true));
    assert_eq!(validate_vector_header(&buf.0[..16], 10, 1, false), Some(Some(5)));
    assert!(write_vec_header(&mut buf.0, 0, 0, false));
    assert_eq!(validate_vector_header(&buf.0[..16], 10, 1, true), Some(None));
    assert!(!write_vec_header(&mut buf.0, 0, 1, false));

    assert!(write_envelope_zero(&mut buf.0, 0));
    assert!(validate_envelope(&buf.0[..8]) == Some(Envelope::Zero));
    assert!(write_envelope_ool(&mut buf.0, 0, 16, 2));
    assert!(
        validate_envelope(&buf.0[..8])
            == Some(Envelope::OutOfLine { num_bytes: 16, num_handles: 2 })
    );
    assert!(!write_envelope_ool(&mut buf.0, 0, 12, 0));
    assert!(!write_envelope_ool(&mut buf.0, 0, 8, 3));

    assert!(write_union_absent(&mut buf.0, 0));
    assert!(validate_union_header(&buf.0[..16], 4, false, true) == Some(UnionHeader::Absent));
    assert!(write_union_ool(&mut buf.0, 0, 2, 24, 1));
    assert!(
        validate_union_header(&buf.0[..16], 4, false, false)
            == Some(UnionHeader::Known { ordinal: 2, env_kind: EnvelopeKind::OutOfLine })
    );
    assert!(!write_union_ool(&mut buf.0, 0, 0, 24, 0));
}
