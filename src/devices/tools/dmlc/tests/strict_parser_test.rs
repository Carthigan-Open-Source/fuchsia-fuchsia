// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use fidl_fuchsia_driver_metadata_common as fdr;
use strict_parser_test_generated::{
    EmptyMarker, ItemSpec, Mode, RequiredBox, ResetConfig, StrictConfig,
};

fn entry(key: &str, value: fdr::DictionaryValue) -> fdr::DictionaryEntry {
    fdr::DictionaryEntry { key: key.to_string(), value }
}

fn dict(entries: Vec<fdr::DictionaryEntry>) -> fdr::Dictionary {
    fdr::Dictionary { entries: Some(entries), ..Default::default() }
}

fn minimal_entries() -> Vec<fdr::DictionaryEntry> {
    vec![
        entry("enabled", fdr::DictionaryValue::Boolean(true)),
        entry("name", fdr::DictionaryValue::Str("dev".to_string())),
        entry("mode", fdr::DictionaryValue::Str("Low".to_string())),
        entry("modes._count", fdr::DictionaryValue::Int64(0)),
        entry("req_box.id", fdr::DictionaryValue::Int64(7)),
        entry("req_empty", fdr::DictionaryValue::Boolean(true)),
        entry("items._count", fdr::DictionaryValue::Int64(0)),
    ]
}

fn assert_err_contains(res: Result<StrictConfig, String>, needle: &str) {
    let err = match res {
        Ok(val) => panic!("expected error containing {needle:?}, got Ok({val:?})"),
        Err(err) => err,
    };
    assert!(err.contains(needle), "expected error containing {needle:?}, got: {err:?}");
}

#[test]
fn test_minimal_valid_config() {
    let d = dict(minimal_entries());
    let parsed = StrictConfig::parse_strict(&d).expect("minimal config should parse");
    assert_eq!(
        parsed,
        StrictConfig {
            enabled: true,
            name: "dev".to_string(),
            mode: Mode::Low,
            modes: vec![],
            req_box: RequiredBox { id: 7, label: None },
            req_empty: EmptyMarker {},
            items: vec![],
            ..Default::default()
        }
    );
}

#[test]
fn test_full_valid_config_unsorted_entries() {
    let mut entries = vec![
        entry("provider", fdr::DictionaryValue::Int64(42)),
        entry("enabled", fdr::DictionaryValue::Boolean(false)),
        entry("opt_flag", fdr::DictionaryValue::Boolean(true)),
        entry("u8_val", fdr::DictionaryValue::Int64(i64::from(u8::MAX))),
        entry("u16_val", fdr::DictionaryValue::Int64(i64::from(u16::MAX))),
        entry("u32_val", fdr::DictionaryValue::Int64(i64::from(u32::MAX))),
        entry("u64_val", fdr::DictionaryValue::Int64(i64::MAX)),
        entry("i8_val", fdr::DictionaryValue::Int64(i64::from(i8::MIN))),
        entry("i16_val", fdr::DictionaryValue::Int64(i64::from(i16::MIN))),
        entry("i32_val", fdr::DictionaryValue::Int64(i64::from(i32::MIN))),
        entry("i64_val", fdr::DictionaryValue::Int64(i64::MIN)),
        entry("name", fdr::DictionaryValue::Str("primary".to_string())),
        entry("opt_name", fdr::DictionaryValue::Str("secondary".to_string())),
        entry("mode", fdr::DictionaryValue::Int64(2)),
        entry("opt_mode", fdr::DictionaryValue::Str("Off".to_string())),
        entry("i8_vec", fdr::DictionaryValue::Int64Vec(vec![-128, 0, 127])),
        entry("i16_vec", fdr::DictionaryValue::Int64Vec(vec![-32768, 32767])),
        entry(
            "i32_vec",
            fdr::DictionaryValue::Int64Vec(vec![i64::from(i32::MIN), i64::from(i32::MAX)]),
        ),
        entry("i64_vec", fdr::DictionaryValue::Int64Vec(vec![i64::MIN, 0, i64::MAX])),
        entry("u8_vec", fdr::DictionaryValue::Int64Vec(vec![0, 255])),
        entry("u16_vec", fdr::DictionaryValue::Int64Vec(vec![0, 65535])),
        entry("u32_vec", fdr::DictionaryValue::Int64Vec(vec![0, i64::from(u32::MAX)])),
        entry("u64_vec", fdr::DictionaryValue::Int64Vec(vec![0, i64::MAX])),
        entry("str_vec", fdr::DictionaryValue::StrVec(vec!["a".to_string(), "b".to_string()])),
        entry("modes", fdr::DictionaryValue::StrVec(vec!["Off".to_string(), "High".to_string()])),
        entry("opt_modes", fdr::DictionaryValue::Int64Vec(vec![1, 2])),
        entry("reset.timeout_ms", fdr::DictionaryValue::Int64(500)),
        entry("reset.ignored_error_codes", fdr::DictionaryValue::Int64Vec(vec![-1, -5])),
        entry("req_box.id", fdr::DictionaryValue::Int64(10)),
        entry("req_box.label", fdr::DictionaryValue::Str("main".to_string())),
        entry("opt_box.id", fdr::DictionaryValue::Int64(20)),
        entry("req_empty", fdr::DictionaryValue::Boolean(true)),
        entry("opt_empty", fdr::DictionaryValue::Boolean(true)),
        entry("items._count", fdr::DictionaryValue::Int64(2)),
        entry("items.0.id", fdr::DictionaryValue::Int64(100)),
        entry("items.0.mode", fdr::DictionaryValue::Str("High".to_string())),
        entry("items.0.reset.timeout_ms", fdr::DictionaryValue::Int64(25)),
        entry("items.1.id", fdr::DictionaryValue::Int64(101)),
        entry("items.1.reset", fdr::DictionaryValue::Boolean(true)),
        entry("opt_items._count", fdr::DictionaryValue::Int64(1)),
        entry("opt_items.0.id", fdr::DictionaryValue::Int64(200)),
        entry("empty_items._count", fdr::DictionaryValue::Int64(2)),
        entry("empty_items.0", fdr::DictionaryValue::Boolean(true)),
        entry("empty_items.1", fdr::DictionaryValue::Boolean(true)),
    ];
    // Scramble entry order to exercise heapsort and binary search thoroughly.
    entries.reverse();
    entries.rotate_left(13);

    let parsed = StrictConfig::parse_strict(&dict(entries)).expect("full config should parse");
    assert_eq!(parsed.provider_id, Some(42));
    assert!(!parsed.enabled);
    assert_eq!(parsed.opt_flag, Some(true));
    assert_eq!(parsed.u8_val, Some(u8::MAX));
    assert_eq!(parsed.u16_val, Some(u16::MAX));
    assert_eq!(parsed.u32_val, Some(u32::MAX));
    assert_eq!(parsed.u64_val, Some(i64::MAX as u64));
    assert_eq!(parsed.i8_val, Some(i8::MIN));
    assert_eq!(parsed.i16_val, Some(i16::MIN));
    assert_eq!(parsed.i32_val, Some(i32::MIN));
    assert_eq!(parsed.i64_val, Some(i64::MIN));
    assert_eq!(parsed.name, "primary");
    assert_eq!(parsed.opt_name.as_deref(), Some("secondary"));
    assert_eq!(parsed.mode, Mode::High);
    assert_eq!(parsed.opt_mode, Some(Mode::Off));
    assert_eq!(parsed.i8_vec, Some(vec![-128, 0, 127]));
    assert_eq!(parsed.i16_vec, Some(vec![-32768, 32767]));
    assert_eq!(parsed.i32_vec, Some(vec![i32::MIN, i32::MAX]));
    assert_eq!(parsed.i64_vec, Some(vec![i64::MIN, 0, i64::MAX]));
    assert_eq!(parsed.u8_vec, Some(vec![0, 255]));
    assert_eq!(parsed.u16_vec, Some(vec![0, 65535]));
    assert_eq!(parsed.u32_vec, Some(vec![0, u32::MAX]));
    assert_eq!(parsed.u64_vec, Some(vec![0, i64::MAX as u64]));
    assert_eq!(parsed.str_vec, Some(vec!["a".to_string(), "b".to_string()]));
    assert_eq!(parsed.modes, vec![Mode::Off, Mode::High]);
    assert_eq!(parsed.opt_modes, Some(vec![Mode::Low, Mode::High]));
    assert_eq!(
        parsed.reset,
        Some(ResetConfig { timeout_ms: Some(500), ignored_error_codes: Some(vec![-1, -5]) })
    );
    assert_eq!(parsed.req_box, RequiredBox { id: 10, label: Some("main".to_string()) });
    assert_eq!(parsed.opt_box, Some(RequiredBox { id: 20, label: None }));
    assert_eq!(parsed.req_empty, EmptyMarker {});
    assert_eq!(parsed.opt_empty, Some(EmptyMarker {}));
    assert_eq!(
        parsed.items,
        vec![
            ItemSpec {
                id: 100,
                mode: Some(Mode::High),
                reset: Some(ResetConfig { timeout_ms: Some(25), ignored_error_codes: None }),
            },
            ItemSpec {
                id: 101,
                mode: None,
                reset: Some(ResetConfig { timeout_ms: None, ignored_error_codes: None }),
            },
        ]
    );
    assert_eq!(parsed.opt_items, Some(vec![ItemSpec { id: 200, mode: None, reset: None }]));
    assert_eq!(parsed.empty_items, Some(vec![EmptyMarker {}, EmptyMarker {}]));
}

#[test]
fn test_duplicate_keys_rejected() {
    let mut entries = minimal_entries();
    entries.push(entry("enabled", fdr::DictionaryValue::Boolean(false)));
    assert_err_contains(StrictConfig::parse_strict(&dict(entries)), "duplicate key 'enabled'");

    let mut nested = minimal_entries();
    nested.push(entry("req_box.id", fdr::DictionaryValue::Int64(8)));
    assert_err_contains(StrictConfig::parse_strict(&dict(nested)), "duplicate key 'req_box.id'");
}

#[test]
fn test_unexpected_keys_and_prefix_boundaries_rejected() {
    for bogus_key in [
        "unknown_top_level",
        "req_box.unknown_child",
        "opt_empty.extra",
        // Keys sharing the "reset" prefix with characters before and after '.' in ASCII.
        "reset-extra",
        "reset_extra",
    ] {
        let mut entries = minimal_entries();
        entries.push(entry(bogus_key, fdr::DictionaryValue::Int64(1)));
        assert_err_contains(
            StrictConfig::parse_strict(&dict(entries)),
            &format!("unexpected key '{bogus_key}'"),
        );
    }
}

#[test]
fn test_missing_required_fields() {
    // Missing each top-level required key in turn.
    for (remove_key, expected_err) in [
        ("enabled", "missing required key 'enabled'"),
        ("name", "missing required key 'name'"),
        ("mode", "missing required key 'mode'"),
        ("modes._count", "missing required key 'modes'"),
        ("req_box.id", "missing required struct 'req_box'"),
        ("req_empty", "missing required struct 'req_empty'"),
        ("items._count", "missing required key 'items'"),
    ] {
        let entries: Vec<_> =
            minimal_entries().into_iter().filter(|e| e.key != remove_key).collect();
        assert_err_contains(StrictConfig::parse_strict(&dict(entries)), expected_err);
    }

    // Struct present via optional sibling key, but required child key missing.
    let mut entries: Vec<_> =
        minimal_entries().into_iter().filter(|e| e.key != "req_box.id").collect();
    entries.push(entry("req_box.label", fdr::DictionaryValue::Str("orphan".to_string())));
    assert_err_contains(
        StrictConfig::parse_strict(&dict(entries)),
        "missing required key 'req_box.id'",
    );
}

#[test]
fn test_non_canonical_and_out_of_range_indices() {
    // Skipped index: _count = 2 with items.0 and items.2 (missing items.1).
    let mut skipped = minimal_entries();
    skipped.retain(|e| e.key != "items._count");
    skipped.extend([
        entry("items._count", fdr::DictionaryValue::Int64(2)),
        entry("items.0.id", fdr::DictionaryValue::Int64(1)),
        entry("items.2.id", fdr::DictionaryValue::Int64(2)),
    ]);
    assert_err_contains(
        StrictConfig::parse_strict(&dict(skipped)),
        "missing required struct 'items.1'",
    );

    // Extra out-of-range trailing index: _count = 1 with items.0 and items.1.
    let mut extra = minimal_entries();
    extra.retain(|e| e.key != "items._count");
    extra.extend([
        entry("items._count", fdr::DictionaryValue::Int64(1)),
        entry("items.0.id", fdr::DictionaryValue::Int64(1)),
        entry("items.1.id", fdr::DictionaryValue::Int64(2)),
    ]);
    assert_err_contains(StrictConfig::parse_strict(&dict(extra)), "unexpected key 'items.1.id'");

    // Non-canonical leading-zero index alongside valid index 0.
    let mut leading_zero = minimal_entries();
    leading_zero.retain(|e| e.key != "items._count");
    leading_zero.extend([
        entry("items._count", fdr::DictionaryValue::Int64(1)),
        entry("items.0.id", fdr::DictionaryValue::Int64(1)),
        entry("items.00.id", fdr::DictionaryValue::Int64(1)),
    ]);
    assert_err_contains(
        StrictConfig::parse_strict(&dict(leading_zero)),
        "unexpected key 'items.00.id'",
    );

    // Elements present when _count = 0.
    let mut zero_with_elem = minimal_entries();
    zero_with_elem.push(entry("items.0.id", fdr::DictionaryValue::Int64(1)));
    assert_err_contains(
        StrictConfig::parse_strict(&dict(zero_with_elem)),
        "unexpected key 'items.0.id'",
    );

    // Elements present for optional struct vec without _count.
    let mut missing_count = minimal_entries();
    missing_count.push(entry("opt_items.0.id", fdr::DictionaryValue::Int64(1)));
    assert_err_contains(
        StrictConfig::parse_strict(&dict(missing_count)),
        "unexpected key 'opt_items.0.id'",
    );
}

#[test]
fn test_malformed_optionals_rejected() {
    let cases = [
        ("opt_flag", fdr::DictionaryValue::Int64(1), "expected bool for 'opt_flag', got int64"),
        (
            "opt_name",
            fdr::DictionaryValue::Boolean(true),
            "expected string for 'opt_name', got bool",
        ),
        (
            "u32_val",
            fdr::DictionaryValue::Str("42".to_string()),
            "expected int64 for 'u32_val', got string",
        ),
        (
            "provider",
            fdr::DictionaryValue::Str("1".to_string()),
            "expected int64 for 'provider', got string",
        ),
        (
            "opt_mode",
            fdr::DictionaryValue::Boolean(false),
            "expected enum string or int64 for 'opt_mode', got bool",
        ),
        (
            "str_vec",
            fdr::DictionaryValue::Int64Vec(vec![1, 2, 3]),
            "expected str_vec for 'str_vec', got int64_vec",
        ),
        (
            "i64_vec",
            fdr::DictionaryValue::StrVec(vec!["x".to_string()]),
            "expected int64_vec for 'i64_vec', got str_vec",
        ),
        (
            "opt_modes",
            fdr::DictionaryValue::Boolean(true),
            "expected enum str_vec or int64_vec for 'opt_modes', got bool",
        ),
    ];

    for (key, value, expected_err) in cases {
        let mut entries = minimal_entries();
        entries.push(entry(key, value));
        assert_err_contains(StrictConfig::parse_strict(&dict(entries)), expected_err);
    }
}

#[test]
fn test_integer_and_enum_bounds() {
    let int_cases = [
        ("u8_val", -1, "out of range for u8 at 'u8_val'"),
        ("u8_val", 256, "out of range for u8 at 'u8_val'"),
        ("u16_val", -1, "out of range for u16 at 'u16_val'"),
        ("u16_val", 65536, "out of range for u16 at 'u16_val'"),
        ("u32_val", -1, "out of range for u32 at 'u32_val'"),
        ("u32_val", i64::from(u32::MAX) + 1, "out of range for u32 at 'u32_val'"),
        ("u64_val", -1, "out of range for u64 at 'u64_val'"),
        ("i8_val", -129, "out of range for i8 at 'i8_val'"),
        ("i8_val", 128, "out of range for i8 at 'i8_val'"),
        ("i16_val", -32769, "out of range for i16 at 'i16_val'"),
        ("i16_val", 32768, "out of range for i16 at 'i16_val'"),
        ("i32_val", i64::from(i32::MIN) - 1, "out of range for i32 at 'i32_val'"),
        ("i32_val", i64::from(i32::MAX) + 1, "out of range for i32 at 'i32_val'"),
        ("provider", -1, "out of range for u32 at 'provider'"),
        ("provider", i64::from(u32::MAX) + 1, "out of range for u32 at 'provider'"),
    ];
    for (key, val, expected_err) in int_cases {
        let mut entries = minimal_entries();
        entries.push(entry(key, fdr::DictionaryValue::Int64(val)));
        assert_err_contains(StrictConfig::parse_strict(&dict(entries)), expected_err);
    }

    let vec_int_cases = [
        ("u8_vec", vec![0, 256], "out of range for u8 at 'u8_vec'"),
        ("i8_vec", vec![-129], "out of range for i8 at 'i8_vec'"),
        ("u64_vec", vec![1, -1], "out of range for u64 at 'u64_vec'"),
    ];
    for (key, vals, expected_err) in vec_int_cases {
        let mut entries = minimal_entries();
        entries.push(entry(key, fdr::DictionaryValue::Int64Vec(vals)));
        assert_err_contains(StrictConfig::parse_strict(&dict(entries)), expected_err);
    }

    let enum_cases = [
        (
            "opt_mode",
            fdr::DictionaryValue::Str("Invalid".to_string()),
            "invalid enum value 'Invalid' for 'opt_mode'",
        ),
        ("opt_mode", fdr::DictionaryValue::Int64(3), "invalid enum value 3 for 'opt_mode'"),
        ("opt_mode", fdr::DictionaryValue::Int64(-1), "invalid enum value -1 for 'opt_mode'"),
        ("opt_mode", fdr::DictionaryValue::Int64(256), "invalid enum value 256 for 'opt_mode'"),
        (
            "opt_modes",
            fdr::DictionaryValue::StrVec(vec!["Off".to_string(), "Bogus".to_string()]),
            "invalid enum value 'Bogus' for 'opt_modes'",
        ),
        (
            "opt_modes",
            fdr::DictionaryValue::Int64Vec(vec![0, 99]),
            "invalid enum value 99 for 'opt_modes'",
        ),
        (
            "opt_modes",
            fdr::DictionaryValue::Int64Vec(vec![0, -1]),
            "invalid enum value -1 for 'opt_modes'",
        ),
        (
            "opt_modes",
            fdr::DictionaryValue::Int64Vec(vec![256]),
            "invalid enum value 256 for 'opt_modes'",
        ),
    ];
    for (key, val, expected_err) in enum_cases {
        let mut entries = minimal_entries();
        entries.push(entry(key, val));
        assert_err_contains(StrictConfig::parse_strict(&dict(entries)), expected_err);
    }
}

#[test]
fn test_empty_object_markers_and_conflicts() {
    // Valid {} markers on all-optional and fieldless structs.
    let mut valid = minimal_entries();
    valid.push(entry("reset", fdr::DictionaryValue::Boolean(true)));
    valid.push(entry("opt_empty", fdr::DictionaryValue::Boolean(true)));
    let parsed = StrictConfig::parse_strict(&dict(valid)).expect("markers should parse");
    assert_eq!(parsed.reset, Some(ResetConfig::default()));
    assert_eq!(parsed.opt_empty, Some(EmptyMarker {}));

    // Marker on a struct with a required field fails with missing child key.
    let mut missing_child = minimal_entries();
    missing_child.push(entry("opt_box", fdr::DictionaryValue::Boolean(true)));
    assert_err_contains(
        StrictConfig::parse_strict(&dict(missing_child)),
        "missing required key 'opt_box.id'",
    );

    // Conflicting marker + subkeys.
    let mut conflict = minimal_entries();
    conflict.push(entry("reset", fdr::DictionaryValue::Boolean(true)));
    conflict.push(entry("reset.timeout_ms", fdr::DictionaryValue::Int64(10)));
    assert_err_contains(
        StrictConfig::parse_strict(&dict(conflict)),
        "conflicting 'reset' marker and 'reset.*' subkeys",
    );

    // Invalid markers: Boolean(false) and non-bool.
    let mut false_marker = minimal_entries();
    false_marker.push(entry("reset", fdr::DictionaryValue::Boolean(false)));
    assert_err_contains(
        StrictConfig::parse_strict(&dict(false_marker)),
        "invalid marker for 'reset': expected bool(true), got bool(false)",
    );

    let mut int_marker = minimal_entries();
    int_marker.push(entry("reset", fdr::DictionaryValue::Int64(1)));
    assert_err_contains(
        StrictConfig::parse_strict(&dict(int_marker)),
        "invalid marker for 'reset': expected bool(true), got int64",
    );

    // Conflicting marker + subkeys inside Vec<Struct>.
    let mut item_conflict = minimal_entries();
    item_conflict.retain(|e| e.key != "items._count");
    item_conflict.extend([
        entry("items._count", fdr::DictionaryValue::Int64(1)),
        entry("items.0", fdr::DictionaryValue::Boolean(true)),
        entry("items.0.id", fdr::DictionaryValue::Int64(1)),
    ]);
    assert_err_contains(
        StrictConfig::parse_strict(&dict(item_conflict)),
        "conflicting 'items.0' marker and 'items.0.*' subkeys",
    );
}

#[test]
fn test_empty_primitive_and_enum_vectors_and_conflicts() {
    // Valid empty primitive & enum vectors encoded via {key}._count = 0.
    let mut valid = minimal_entries();
    valid.extend([
        entry("i64_vec._count", fdr::DictionaryValue::Int64(0)),
        entry("u32_vec._count", fdr::DictionaryValue::Int64(0)),
        entry("str_vec._count", fdr::DictionaryValue::Int64(0)),
        entry("opt_modes._count", fdr::DictionaryValue::Int64(0)),
    ]);
    let parsed = StrictConfig::parse_strict(&dict(valid)).expect("empty vecs should parse");
    assert_eq!(parsed.i64_vec, Some(vec![]));
    assert_eq!(parsed.u32_vec, Some(vec![]));
    assert_eq!(parsed.str_vec, Some(vec![]));
    assert_eq!(parsed.opt_modes, Some(vec![]));

    // Conflicting key + {key}._count.
    for (key, val) in [
        ("u32_vec", fdr::DictionaryValue::Int64Vec(vec![1])),
        ("str_vec", fdr::DictionaryValue::StrVec(vec!["a".to_string()])),
        ("opt_modes", fdr::DictionaryValue::StrVec(vec!["Off".to_string()])),
    ] {
        let mut entries = minimal_entries();
        entries.push(entry(key, val));
        entries.push(entry(&format!("{key}._count"), fdr::DictionaryValue::Int64(0)));
        assert_err_contains(
            StrictConfig::parse_strict(&dict(entries)),
            &format!("conflicting '{key}' and '{key}._count'"),
        );
    }

    // Non-zero and negative {key}._count on primitive/enum vectors.
    for (key, count) in [("u32_vec._count", 2), ("str_vec._count", -1)] {
        let mut entries = minimal_entries();
        entries.push(entry(key, fdr::DictionaryValue::Int64(count)));
        assert_err_contains(
            StrictConfig::parse_strict(&dict(entries)),
            &format!("invalid count {count} for '{key}'"),
        );
    }

    // Non-int64 {key}._count on enum vector.
    let mut wrong_type = minimal_entries();
    wrong_type.push(entry("opt_modes._count", fdr::DictionaryValue::Boolean(true)));
    assert_err_contains(
        StrictConfig::parse_strict(&dict(wrong_type)),
        "expected int64(0) for 'opt_modes._count', got bool",
    );
}

#[test]
fn test_struct_vec_count_oom_safety_and_errors() {
    // Huge _count must not OOM or hang; it fails on the first missing item.
    let mut huge = minimal_entries();
    huge.push(entry("opt_items._count", fdr::DictionaryValue::Int64(i64::MAX)));
    assert_err_contains(
        StrictConfig::parse_strict(&dict(huge)),
        "missing required struct 'opt_items.0'",
    );

    // Negative _count rejected.
    let mut neg = minimal_entries();
    neg.push(entry("opt_items._count", fdr::DictionaryValue::Int64(-1)));
    assert_err_contains(
        StrictConfig::parse_strict(&dict(neg)),
        "invalid count -1 for 'opt_items._count'",
    );

    // Wrong type for _count rejected.
    let mut wrong_type = minimal_entries();
    wrong_type.push(entry("opt_items._count", fdr::DictionaryValue::Str("1".to_string())));
    assert_err_contains(
        StrictConfig::parse_strict(&dict(wrong_type)),
        "expected int64 for 'opt_items._count', got string",
    );
}

#[test]
fn test_parse_bytes_strict_and_legacy_parse() {
    let valid_dict = dict(vec![
        entry("enabled", fdr::DictionaryValue::Boolean(true)),
        entry("name", fdr::DictionaryValue::Str("persisted".to_string())),
        entry("mode", fdr::DictionaryValue::Str("High".to_string())),
        entry("modes", fdr::DictionaryValue::StrVec(vec!["Low".to_string()])),
        entry("reset.timeout_ms", fdr::DictionaryValue::Int64(10)),
        entry("req_box.id", fdr::DictionaryValue::Int64(9)),
        entry("req_empty", fdr::DictionaryValue::Boolean(true)),
        entry("opt_empty", fdr::DictionaryValue::Boolean(true)),
        entry("items._count", fdr::DictionaryValue::Int64(1)),
        entry("items.0.id", fdr::DictionaryValue::Int64(55)),
        entry("items.0.reset.timeout_ms", fdr::DictionaryValue::Int64(20)),
        entry("opt_items._count", fdr::DictionaryValue::Int64(0)),
        entry("empty_items._count", fdr::DictionaryValue::Int64(0)),
    ]);

    let bytes = fidl::persist(&valid_dict).expect("fidl::persist should succeed");
    let strict_from_dict = StrictConfig::parse_strict(&valid_dict).expect("parse_strict");
    let strict_from_bytes = StrictConfig::parse_bytes_strict(&bytes).expect("parse_bytes_strict");
    assert_eq!(strict_from_dict, strict_from_bytes);

    // Corrupt bytes fail with unpersist error.
    assert_err_contains(
        StrictConfig::parse_bytes_strict(&[0xff, 0x00, 0x01]),
        "failed to unpersist dictionary",
    );

    // Legacy parse / parse_bytes remain backwards-compatible and ignore extra unknown keys.
    let mut dict_with_extra = valid_dict;
    dict_with_extra
        .entries
        .as_mut()
        .unwrap()
        .push(entry("legacy_ignored_key", fdr::DictionaryValue::Int64(123)));
    let bytes_with_extra = fidl::persist(&dict_with_extra).expect("fidl::persist should succeed");
    assert_eq!(StrictConfig::parse(&dict_with_extra, ""), Some(strict_from_dict.clone()));
    assert_eq!(StrictConfig::parse_bytes(&bytes_with_extra), Some(strict_from_dict));

    // Helper structs also support standalone parse_strict.
    let sub_dict = dict(vec![entry("timeout_ms", fdr::DictionaryValue::Int64(10))]);
    assert_eq!(
        ResetConfig::parse_strict(&sub_dict).expect("helper parse_strict"),
        ResetConfig { timeout_ms: Some(10), ignored_error_codes: None }
    );
    assert_eq!(
        EmptyMarker::parse_strict(&dict(vec![])).expect("empty parse_strict"),
        EmptyMarker {}
    );
}
