// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Host compilation and literal FIDL v2 wire-byte conformance test for
//! `//tools/fidl/fidlgen_curry/codegen/rust/facets/persist`:
//! 1. `decode_at` / `unpersist_*` field mapping against hand-constructed literal FIDL v2 wire
//!    bytes on `PaddedRecord`, `ConfigTable` (including skipping unknown inline & out-of-line
//!    envelopes at ordinal 2), and `ConfigUnion` / `StrictChoice`.
//! 2. RFC-0120 8-byte `WireMetadata` header framing (`[0x00, 0x01, 0x02, 0x00, 0, 0, 0, 0]`)
//!    and negative rejection of bad disambiguator, bad magic, missing V2 wire-format bit,
//!    non-zero reserved metadata bytes, non-zero inter-field/tail padding, and trailing bytes.
//! 3. Unknown flexible `enum` (`0x7fu32`) lossless decode/re-encode vs. strict `enum` rejection.
//! 4. Unknown flexible `bits` (`0x0081u16`) lossless decode/re-encode vs. strict `bits` rejection.

#![forbid(unsafe_code)]
#![deny(warnings)]

use fidl_persist_fixture::{
    AlignedBuf, ConfigTable, ConfigUnion, FIDL_PERSIST_HEADER_SIZE, FIDL_PERSIST_HEADER_V2,
    FlexBitsHolder, FlexEnumHolder, FlexFlags, FlexMode, FlexScalars, PERSIST_MAGIC_HEADER_V2,
    PaddedRecord, Status, StrictBitsHolder, StrictChoice, StrictEnumHolder, StrictFlags,
    StrictMode, StrictScalars, decode_persisted_padded_record,
    fidl_persist_fixture_validate_persist_header, fidl_persist_fixture_write_persist_header,
    persist_config_table, persist_config_union, persist_flex_bits_holder, persist_flex_enum_holder,
    persist_flex_scalars, persist_padded_record, persist_strict_bits_holder, persist_strict_choice,
    unpersist_config_table, unpersist_config_union, unpersist_flex_bits_holder,
    unpersist_flex_enum_holder, unpersist_flex_scalars, unpersist_padded_record,
    unpersist_strict_bits_holder, unpersist_strict_choice, unpersist_strict_enum_holder,
    unpersist_strict_scalars, validate_persisted_config_table, validate_persisted_config_union,
    validate_persisted_flex_bits_holder, validate_persisted_flex_enum_holder,
    validate_persisted_flex_scalars, validate_persisted_padded_record,
    validate_persisted_strict_bits_holder, validate_persisted_strict_choice,
    validate_persisted_strict_enum_holder, validate_persisted_strict_scalars,
};

#[repr(C, align(8))]
#[derive(Copy, Clone)]
struct Aligned<const N: usize>([u8; N]);

const RFC0120_V2_HEADER: [u8; 8] = [0x00, 0x01, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00];

/// Literal 48-byte RFC-0120 persisted `PaddedRecord`:
/// - `0..8`:   RFC-0120 V2 `WireMetadata`
/// - `8`:      `tag = 0x5au8`
/// - `9..12`:  inter-field zero padding (`1..4`)
/// - `12..16`: `count = 0x1234_5678u32` LE
/// - `16..18`: `code = 0xcdefu16` LE
/// - `18..24`: inter-field zero padding (`10..16`)
/// - `24..40`: `label` string header (`len = 5`, `FIDL_ALLOC_PRESENT`)
/// - `40..48`: `"curry"` + 3 zero OOL tail-padding bytes
const PADDED_RECORD_WIRE: Aligned<48> = Aligned([
    // 0..8: RFC-0120 WireMetadata
    0x00, 0x01, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, // 8..12: tag = 0x5a + 3 pad bytes
    0x5a, 0x00, 0x00, 0x00, // 12..16: count = 0x1234_5678 LE
    0x78, 0x56, 0x34, 0x12, // 16..24: code = 0xcdef LE + 6 pad bytes
    0xef, 0xcd, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // 24..32: label length = 5u64 LE
    0x05, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // 32..40: FIDL_ALLOC_PRESENT
    0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, // 40..48: "curry" + 3 zero pad bytes
    b'c', b'u', b'r', b'r', b'y', 0x00, 0x00, 0x00,
]);

fn unwrap_status<T>(r: Result<T, Status>) -> T {
    match r {
        Ok(v) => v,
        Err(st) => panic!("unexpected FIDL status error: {}", st.into_raw()),
    }
}

#[test]
fn padded_record_literal_wire_field_mapping_and_roundtrip() {
    assert!(!fidl_persist_fixture::CODING_TABLE.is_empty());
    assert!(validate_persisted_padded_record(&PADDED_RECORD_WIRE.0));

    let decoded = unwrap_status(unpersist_padded_record(&PADDED_RECORD_WIRE.0));
    assert_eq!(decoded.tag, 0x5a);
    assert_eq!(decoded.count, 0x1234_5678);
    assert_eq!(decoded.code, 0xcdef);
    assert_eq!(decoded.label, "curry");

    let via_decode_fn = unwrap_status(decode_persisted_padded_record(&PADDED_RECORD_WIRE.0));
    assert!(via_decode_fn == decoded);
    let via_method = unwrap_status(PaddedRecord::unpersist(&PADDED_RECORD_WIRE.0));
    assert!(via_method == decoded);

    // Re-encoding produces the exact 48 literal wire bytes.
    let mut out_buf: AlignedBuf<64> = AlignedBuf::uninit();
    let out_slice = out_buf.as_zeroed_mut();
    let written = unwrap_status(persist_padded_record(&decoded, out_slice));
    assert_eq!(written, 48);
    assert_eq!(&out_slice[..written], &PADDED_RECORD_WIRE.0);
}

#[test]
fn rfc0120_metadata_padding_and_trailing_bytes_rejections() {
    assert_eq!(FIDL_PERSIST_HEADER_SIZE, 8);
    assert_eq!(PERSIST_MAGIC_HEADER_V2, FIDL_PERSIST_HEADER_V2);
    assert_eq!(PERSIST_MAGIC_HEADER_V2.to_le_bytes(), RFC0120_V2_HEADER);

    let mut hdr_buf: AlignedBuf<16> = AlignedBuf::uninit();
    let hdr_slice = hdr_buf.as_zeroed_mut();
    let hdr_n = unwrap_status(fidl_persist_fixture_write_persist_header(hdr_slice));
    assert_eq!(hdr_n, 8);
    assert_eq!(&hdr_slice[..8], &RFC0120_V2_HEADER);
    assert!(fidl_persist_fixture_validate_persist_header(&hdr_slice[..8]));

    // 1. Bad disambiguator (byte 0 != 0).
    let mut bad_disambig = PADDED_RECORD_WIRE;
    bad_disambig.0[0] = 0x01;
    assert!(!validate_persisted_padded_record(&bad_disambig.0));
    assert!(unpersist_padded_record(&bad_disambig.0) == Err(Status::INVALID_ARGS));

    // 2. Bad magic number (byte 1 != 1).
    for bad_magic_val in [0x00u8, 0x02u8, 0xffu8] {
        let mut bad_magic = PADDED_RECORD_WIRE;
        bad_magic.0[1] = bad_magic_val;
        assert!(!validate_persisted_padded_record(&bad_magic.0));
        assert!(unpersist_padded_record(&bad_magic.0) == Err(Status::INVALID_ARGS));
    }

    // 3. Missing V2 wire-format bit in at_rest_flags[0] ((byte 2 & 0x02) == 0).
    for missing_v2 in [0x00u8, 0x01u8] {
        let mut no_v2 = PADDED_RECORD_WIRE;
        no_v2.0[2] = missing_v2;
        assert!(!validate_persisted_padded_record(&no_v2.0));
        assert!(unpersist_padded_record(&no_v2.0) == Err(Status::INVALID_ARGS));
    }

    // 4. Non-zero reserved WireMetadata bytes (bytes 4..8 != 0).
    for reserved_idx in 4..8 {
        let mut bad_reserved = PADDED_RECORD_WIRE;
        bad_reserved.0[reserved_idx] = 0x01;
        assert!(!validate_persisted_padded_record(&bad_reserved.0));
        assert!(unpersist_padded_record(&bad_reserved.0) == Err(Status::INVALID_ARGS));
    }

    // 5. Non-zero struct inter-field padding bytes (offsets 1..4 and 10..16 inside struct body).
    for struct_pad_off in [1usize, 2, 3, 10, 11, 12, 13, 14, 15] {
        let mut bad_pad = PADDED_RECORD_WIRE;
        bad_pad.0[8 + struct_pad_off] = 0xa5;
        assert!(!validate_persisted_padded_record(&bad_pad.0));
        assert!(unpersist_padded_record(&bad_pad.0) == Err(Status::INVALID_ARGS));
    }

    // 6. Non-zero string out-of-line tail padding bytes (bytes 45..48).
    for str_pad_idx in 45..48 {
        let mut bad_str_pad = PADDED_RECORD_WIRE;
        bad_str_pad.0[str_pad_idx] = 0x01;
        assert!(!validate_persisted_padded_record(&bad_str_pad.0));
        assert!(unpersist_padded_record(&bad_str_pad.0) == Err(Status::INVALID_ARGS));
    }

    // 7. Trailing unconsumed bytes (48 valid bytes + 8 extra zero bytes).
    let mut with_trailing = Aligned([0u8; 56]);
    with_trailing.0[..48].copy_from_slice(&PADDED_RECORD_WIRE.0);
    assert!(!validate_persisted_padded_record(&with_trailing.0));
    assert!(unpersist_padded_record(&with_trailing.0) == Err(Status::INVALID_ARGS));

    // 8. Truncated buffers.
    for trunc_len in [0usize, 7, 8, 24, 40, 47] {
        assert!(!validate_persisted_padded_record(&PADDED_RECORD_WIRE.0[..trunc_len]));
        assert!(
            unpersist_padded_record(&PADDED_RECORD_WIRE.0[..trunc_len])
                == Err(Status::INVALID_ARGS)
        );
    }
}

#[test]
fn config_table_literal_wire_and_unknown_ordinal_skipping() {
    // Case A: Known sparse ordinals 1 (`count = 0x1122_3344`) and 3 (`label = "table"`),
    //         absent zero envelope at ordinal 2 (72 bytes).
    let sparse_wire = Aligned([
        // 0..8: RFC-0120 WireMetadata
        0x00, 0x01, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00,
        // 8..24: table vector header (max_ordinal = 3, FIDL_ALLOC_PRESENT)
        0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        0xff, // 24..32: ordinal 1 inline u32 = 0x1122_3344 (num_handles = 0, flags = 1)
        0x44, 0x33, 0x22, 0x11, 0x00, 0x00, 0x01, 0x00,
        // 32..40: ordinal 2 absent zero envelope
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        // 40..48: ordinal 3 OOL string envelope (num_bytes = 24, num_handles = 0, flags = 0)
        24, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        // 48..64: string header (len = 5, FIDL_ALLOC_PRESENT)
        0x05, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        0xff, // 64..72: "table\0\0\0"
        b't', b'a', b'b', b'l', b'e', 0x00, 0x00, 0x00,
    ]);
    assert!(validate_persisted_config_table(&sparse_wire.0));
    let dec_sparse = unwrap_status(unpersist_config_table(&sparse_wire.0));
    assert_eq!(dec_sparse.count, Some(0x1122_3344));
    assert_eq!(dec_sparse.label, Some("table"));

    let mut out_buf: AlignedBuf<128> = AlignedBuf::uninit();
    let out_slice = out_buf.as_zeroed_mut();
    let sparse_n = unwrap_status(persist_config_table(&dec_sparse, out_slice));
    assert_eq!(sparse_n, 72);
    assert_eq!(&out_slice[..sparse_n], &sparse_wire.0);

    // Case B: Unknown INLINE envelope at ordinal 2 (`0xcafe_babe`, flags = 1) skipped cleanly.
    let unk_inline_wire = Aligned([
        // 0..8: RFC-0120 WireMetadata
        0x00, 0x01, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00,
        // 8..24: max_ordinal = 3, FIDL_ALLOC_PRESENT
        0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        0xff, // 24..32: ordinal 1 inline u32 = 0xdead_beef
        0xef, 0xbe, 0xad, 0xde, 0x00, 0x00, 0x01, 0x00,
        // 32..40: ordinal 2 UNKNOWN inline envelope (0xcafe_babe, flags = 1)
        0xbe, 0xba, 0xfe, 0xca, 0x00, 0x00, 0x01, 0x00,
        // 40..48: ordinal 3 OOL string envelope (num_bytes = 32)
        32, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        // 48..64: string header (len = 12, FIDL_ALLOC_PRESENT)
        12, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        0xff, // 64..80: "after-inline\0\0\0\0"
        b'a', b'f', b't', b'e', b'r', b'-', b'i', b'n', b'l', b'i', b'n', b'e', 0x00, 0x00, 0x00,
        0x00,
    ]);
    assert!(validate_persisted_config_table(&unk_inline_wire.0));
    let dec_unk_inl = unwrap_status(unpersist_config_table(&unk_inline_wire.0));
    assert!(dec_unk_inl == ConfigTable { count: Some(0xdead_beef), label: Some("after-inline") });

    // Case C: Unknown OUT-OF-LINE envelope at ordinal 2 (`num_bytes = 16`, filled with `0xff`
    //         non-UTF8 bytes at 48..64) skipped before decoding ordinal 3 at 64..96!
    let unk_ool_wire = Aligned([
        // 0..8: RFC-0120 WireMetadata
        0x00, 0x01, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00,
        // 8..24: max_ordinal = 3, FIDL_ALLOC_PRESENT
        0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        0xff, // 24..32: ordinal 1 inline u32 = 0x0102_0304
        0x04, 0x03, 0x02, 0x01, 0x00, 0x00, 0x01, 0x00,
        // 32..40: ordinal 2 UNKNOWN OOL envelope (num_bytes = 16, flags = 0)
        16, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        // 40..48: ordinal 3 OOL string envelope (num_bytes = 32, flags = 0)
        32, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        // 48..64: ordinal 2's 16 unknown OOL bytes (non-UTF8 0xff)
        0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        0xff, // 64..80: ordinal 3's string header (len = 9, FIDL_ALLOC_PRESENT)
        9, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        0xff, // 80..96: "after-ool\0\0\0\0\0\0\0"
        b'a', b'f', b't', b'e', b'r', b'-', b'o', b'o', b'l', 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00,
    ]);
    assert!(validate_persisted_config_table(&unk_ool_wire.0));
    let dec_unk_ool = unwrap_status(unpersist_config_table(&unk_ool_wire.0));
    assert!(dec_unk_ool == ConfigTable { count: Some(0x0102_0304), label: Some("after-ool") });
}

#[test]
fn config_union_and_strict_choice_literal_wire_conformance() {
    // Variant 1 (`Code(0xaabb_ccdd)`), inline envelope (24 bytes).
    let code_wire = Aligned([
        0x00, 0x01, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, // ordinal = 1u64 LE
        0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        // inline u32 = 0xaabb_ccdd (flags = 1)
        0xdd, 0xcc, 0xbb, 0xaa, 0x00, 0x00, 0x01, 0x00,
    ]);
    assert!(validate_persisted_config_union(&code_wire.0));
    assert!(validate_persisted_strict_choice(&code_wire.0));
    let flex_code = unwrap_status(unpersist_config_union(&code_wire.0));
    let strict_code = unwrap_status(unpersist_strict_choice(&code_wire.0));
    assert!(flex_code == ConfigUnion::Code(0xaabb_ccdd));
    assert!(strict_code == StrictChoice::Code(0xaabb_ccdd));

    // Variant 2 (`Text("union-ool")`), OOL envelope (56 bytes).
    let text_wire = Aligned([
        0x00, 0x01, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, // ordinal = 2u64 LE
        0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // OOL envelope: num_bytes = 32
        32, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        // string header: len = 9, FIDL_ALLOC_PRESENT
        9, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        // "union-ool" + 7 zero pad bytes
        b'u', b'n', b'i', b'o', b'n', b'-', b'o', b'o', b'l', 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00,
    ]);
    assert!(validate_persisted_config_union(&text_wire.0));
    assert!(validate_persisted_strict_choice(&text_wire.0));
    let flex_text = unwrap_status(unpersist_config_union(&text_wire.0));
    let strict_text = unwrap_status(unpersist_strict_choice(&text_wire.0));
    assert!(flex_text == ConfigUnion::Text("union-ool"));
    assert!(strict_text == StrictChoice::Text("union-ool"));

    let mut out_buf: AlignedBuf<64> = AlignedBuf::uninit();
    let out_slice = out_buf.as_zeroed_mut();
    assert_eq!(unwrap_status(persist_config_union(&flex_text, out_slice)), 56);
    assert_eq!(&out_slice[..56], &text_wire.0);
    assert_eq!(unwrap_status(persist_strict_choice(&strict_text, out_slice)), 56);
    assert_eq!(&out_slice[..56], &text_wire.0);

    // Unknown ordinal 77 (inline & OOL): accepted by flexible `ConfigUnion`, rejected by `StrictChoice`.
    let unk_union_inl = Aligned([
        0x00, 0x01, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 77, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x11, 0x22, 0x33, 0x44, 0x00, 0x00, 0x01, 0x00,
    ]);
    assert!(validate_persisted_config_union(&unk_union_inl.0));
    assert!(
        unwrap_status(unpersist_config_union(&unk_union_inl.0))
            == ConfigUnion::Unknown { ordinal: 77 }
    );
    assert!(!validate_persisted_strict_choice(&unk_union_inl.0));
    assert!(unpersist_strict_choice(&unk_union_inl.0) == Err(Status::INVALID_ARGS));

    let unk_union_ool = Aligned([
        0x00, 0x01, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 77, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 16, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xfe, 0xfe, 0xfe, 0xfe, 0xfe, 0xfe,
        0xfe, 0xfe, 0xfe, 0xfe, 0xfe, 0xfe, 0xfe, 0xfe, 0xfe, 0xfe,
    ]);
    assert!(validate_persisted_config_union(&unk_union_ool.0));
    assert!(
        unwrap_status(unpersist_config_union(&unk_union_ool.0))
            == ConfigUnion::Unknown { ordinal: 77 }
    );
    assert!(!validate_persisted_strict_choice(&unk_union_ool.0));
    assert!(unpersist_strict_choice(&unk_union_ool.0) == Err(Status::INVALID_ARGS));
}

#[test]
fn unknown_flexible_vs_strict_enum_literal_wire() {
    // Known discriminant `2u32` (`B`) accepted by both flexible and strict enum holders.
    let known_enum_wire = Aligned([
        0x00, 0x01, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00,
    ]);
    assert!(validate_persisted_flex_enum_holder(&known_enum_wire.0));
    let known_flex = unwrap_status(unpersist_flex_enum_holder(&known_enum_wire.0));
    assert!(known_flex == FlexEnumHolder { mode: FlexMode::B });
    assert!(!known_flex.mode.is_unknown());
    assert_eq!(known_flex.mode.into_raw(), 2);

    assert!(validate_persisted_strict_enum_holder(&known_enum_wire.0));
    let known_strict = unwrap_status(unpersist_strict_enum_holder(&known_enum_wire.0));
    assert!(known_strict == StrictEnumHolder { mode: StrictMode::B });

    // Unknown discriminant `0x7fu32` on the wire:
    let unknown_enum_wire = Aligned([
        0x00, 0x01, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x7f, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00,
    ]);
    assert!(validate_persisted_flex_enum_holder(&unknown_enum_wire.0));
    let unk_flex = unwrap_status(unpersist_flex_enum_holder(&unknown_enum_wire.0));
    assert!(unk_flex.mode.is_unknown());
    assert_eq!(unk_flex.mode.into_raw(), 0x7f);
    assert_eq!(unk_flex.mode.0, 0x7f);
    assert!(FlexMode::from_raw(0x7f).is_none());

    // Re-encodes lossless `0x7f` back to `[0x7f, 0x00, 0x00, 0x00]` at payload bytes `8..12`.
    let mut out_buf: AlignedBuf<32> = AlignedBuf::uninit();
    let out_slice = out_buf.as_zeroed_mut();
    let written = unwrap_status(persist_flex_enum_holder(&unk_flex, out_slice));
    assert_eq!(written, 16);
    assert_eq!(&out_slice[8..12], &[0x7f, 0x00, 0x00, 0x00]);
    assert_eq!(&out_slice[..16], &unknown_enum_wire.0);

    // Strict enum rejects `0x7fu32` in both validator and `unpersist_strict_enum_holder`.
    assert!(StrictMode::from_raw(0x7f).is_none());
    assert!(!validate_persisted_strict_enum_holder(&unknown_enum_wire.0));
    assert!(unpersist_strict_enum_holder(&unknown_enum_wire.0) == Err(Status::INVALID_ARGS));
}

#[test]
fn unknown_flexible_vs_strict_bits_literal_wire() {
    // Known bits `0x0003u16` (`READ | WRITE`) accepted by both flexible and strict bits holders.
    let known_bits_wire = Aligned([
        0x00, 0x01, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00,
    ]);
    assert!(validate_persisted_flex_bits_holder(&known_bits_wire.0));
    let known_flex = unwrap_status(unpersist_flex_bits_holder(&known_bits_wire.0));
    assert!(known_flex == FlexBitsHolder { flags: FlexFlags::READ | FlexFlags::WRITE });
    assert!(validate_persisted_strict_bits_holder(&known_bits_wire.0));
    let known_strict = unwrap_status(unpersist_strict_bits_holder(&known_bits_wire.0));
    assert!(known_strict == StrictBitsHolder { flags: StrictFlags::READ | StrictFlags::WRITE });

    // Unknown bit `0x0080` combined with `READ` (`0x0001`) -> `0x0081u16` (`[0x81, 0x00]` LE):
    let unknown_bits_wire = Aligned([
        0x00, 0x01, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x81, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00,
    ]);
    assert!(validate_persisted_flex_bits_holder(&unknown_bits_wire.0));
    let unk_flex = unwrap_status(unpersist_flex_bits_holder(&unknown_bits_wire.0));
    let known_only = FlexFlags::from_bits_truncate(unk_flex.flags.bits());
    let unknown_bits = unk_flex.flags.bits() & !known_only.bits();
    let has_unknown_bits = unknown_bits != 0;
    assert!(has_unknown_bits);
    assert_eq!(unknown_bits, 0x0080);
    assert!(known_only == FlexFlags::READ);
    assert!(unk_flex.flags.contains(FlexFlags::READ));
    assert!(!unk_flex.flags.contains(FlexFlags::WRITE));
    assert_eq!(unk_flex.flags.bits(), 0x0081);

    // Re-encoding preserves raw `0x0081` (`[0x81, 0x00]` at payload bytes `8..10`).
    let mut out_buf: AlignedBuf<32> = AlignedBuf::uninit();
    let out_slice = out_buf.as_zeroed_mut();
    let written = unwrap_status(persist_flex_bits_holder(&unk_flex, out_slice));
    assert_eq!(written, 16);
    assert_eq!(&out_slice[8..10], &[0x81, 0x00]);
    assert_eq!(&out_slice[..16], &unknown_bits_wire.0);

    // Strict bits rejects `0x0081u16` in validator, `unpersist_strict_bits_holder`, and `persist_*`.
    assert!(!validate_persisted_strict_bits_holder(&unknown_bits_wire.0));
    assert!(unpersist_strict_bits_holder(&unknown_bits_wire.0) == Err(Status::INVALID_ARGS));
    assert!(
        persist_strict_bits_holder(
            &StrictBitsHolder { flags: StrictFlags::from_bits_retain(0x0081) },
            out_slice,
        ) == Err(Status::INVALID_ARGS)
    );

    // Combined multi-field `FlexScalars` vs `StrictScalars` (`mode @0`, `flags @4`, pad `6..8`).
    let combined_unk_wire = Aligned([
        0x00, 0x01, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x7f, 0x00, 0x00, 0x00, 0x81, 0x00, 0x00,
        0x00,
    ]);
    assert!(validate_persisted_flex_scalars(&combined_unk_wire.0));
    let dec_flex_scalars = unwrap_status(unpersist_flex_scalars(&combined_unk_wire.0));
    assert!(
        dec_flex_scalars
            == FlexScalars {
                mode: FlexMode::from_raw_allow_unknown(0x7f),
                flags: FlexFlags::from_bits_retain(0x0081),
            }
    );
    assert!(dec_flex_scalars.mode.is_unknown());
    assert_eq!(dec_flex_scalars.mode.into_raw(), 0x7f);
    assert_eq!(dec_flex_scalars.flags.bits(), 0x0081);
    assert_eq!(unwrap_status(persist_flex_scalars(&dec_flex_scalars, out_slice)), 16);
    assert_eq!(&out_slice[..16], &combined_unk_wire.0);

    assert!(!validate_persisted_strict_scalars(&combined_unk_wire.0));
    assert!(unpersist_strict_scalars(&combined_unk_wire.0) == Err(Status::INVALID_ARGS));

    // Non-zero struct tail padding (`6..8` inside `StrictScalars` / `FlexScalars`) rejected.
    let mut bad_tail_pad = Aligned([
        0x00, 0x01, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00,
        0xff,
    ]);
    assert!(!validate_persisted_flex_scalars(&bad_tail_pad.0));
    assert!(unpersist_flex_scalars(&bad_tail_pad.0) == Err(Status::INVALID_ARGS));
    bad_tail_pad.0[15] = 0x00;
    assert!(validate_persisted_strict_scalars(&bad_tail_pad.0));
    assert!(
        unwrap_status(unpersist_strict_scalars(&bad_tail_pad.0))
            == StrictScalars { mode: StrictMode::A, flags: StrictFlags::READ }
    );
}
