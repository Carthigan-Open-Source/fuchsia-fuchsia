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
    Envelope, FIDL_ALLOC_PRESENT, FIDL_HEADER_SIZE, all_zero, check_header, is_valid_utf8,
    validate_envelope, write_header,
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
    inline_env.0[..4].copy_from_slice(&42u32.to_le_bytes());
    inline_env.0[6..8].copy_from_slice(&1u16.to_le_bytes());
    assert!(
        validate_envelope(&inline_env.0[..8])
            == Some(Envelope::Inline { value: 42, num_handles: 0 })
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
