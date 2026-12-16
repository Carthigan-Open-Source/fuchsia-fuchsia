// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Unit tests for the `check` module.

use super::*;
use fxt::blob::build_blob_record;
use serde_json::{Value, json};

/// Renders `report` as pretty-printed JSON (2-space indent).
fn to_json_string(report: &CheckReport) -> String {
    serde_json::to_string_pretty(report).unwrap()
}

// Full verbatim JSON snapshot pinning the complete report schema. Remaining
// tests assert full-report equality by merging per-test deltas onto
// `base_report_json()`.

// test_clean_trace
const GOLDEN_CLEAN_TRACE: &str = r#"{
  "verdict": "CLEAN",
  "reasons": [],
  "file_bytes": 120,
  "parsed_bytes": 120,
  "records": 5,
  "magic_ok": true,
  "parse_error": null,
  "records_without_provider": 0,
  "oversized_large_records": 0,
  "first_oversized_large_record_offset": null,
  "missing_providers": [],
  "providers": [
    {"provider_id": 7, "name": "starnix_kernel.cm", "records": 3, "bytes": 80, "buffer_full_events": 0}
  ],
  "perfetto": {
    "blobs": 2, "malformed_blobs": 0, "first_malformed_offset": null,
    "dropped_blobs": 0, "payload_bytes": 34, "packets": 2,
    "corrupt_offsets": [], "corruptions": 0,
    "bytes_after_first_corruption": 0, "trailing_missing_bytes": 0, "status": "OK"
  }
}"#;

use crate::dump::test_helpers::{
    STARNIX_NAME, STARNIX_PROVIDER_ID, buffer_full, magic, named_perfetto_blob, packet, pad,
    perfetto_blob, provider_info, provider_section,
};

const NO_EXPECTED_PROVIDERS: &[&str] = &[];

fn header(record_type: u64, size_words: u64, rest: u64) -> Vec<u8> {
    (record_type | (size_words << 4) | rest).to_le_bytes().to_vec()
}

fn initialization() -> Vec<u8> {
    [header(1, 2, 0), 1_000_000_000u64.to_le_bytes().to_vec()].concat()
}

/// The magic number, provider info for `starnix_kernel.cm` (id 7), then
/// `records`.
fn trace(records: &[Vec<u8>]) -> Vec<u8> {
    [magic(), provider_info(STARNIX_PROVIDER_ID, STARNIX_NAME), records.concat()].concat()
}

fn check(data: &[u8]) -> CheckReport {
    check_bytes(data, None, NO_EXPECTED_PROVIDERS)
}

fn provider(report: &CheckReport, provider_id: u32) -> &ProviderStats {
    report
        .providers
        .iter()
        .find(|p| p.provider_id() == provider_id)
        .unwrap_or_else(|| panic!("no provider {provider_id} in {report:?}"))
}

/// Compares the JSON report, as parsed values, with an expected report
/// from fxt_check.py. `path` is null for in-memory data and
/// `schema_version` is not in the Python output, so both are checked
/// separately.
fn assert_matches_golden(report: &CheckReport, golden: &str) {
    let mut actual: Value = serde_json::from_str(&to_json_string(&report)).unwrap();
    let fields = actual.as_object_mut().unwrap();
    assert_eq!(fields.remove("path"), Some(Value::Null));
    assert_eq!(fields.remove("schema_version"), Some(json!(SCHEMA_VERSION)));
    let expected: Value = serde_json::from_str(golden).unwrap();
    assert_eq!(actual, expected);
}

fn base_report_json() -> Value {
    json!({
        "verdict": "CLEAN",
        "reasons": [],
        "file_bytes": 0,
        "parsed_bytes": 0,
        "records": 0,
        "magic_ok": true,
        "parse_error": null,
        "records_without_provider": 0,
        "oversized_large_records": 0,
        "first_oversized_large_record_offset": null,
        "missing_providers": [],
        "providers": [],
        "perfetto": {
            "blobs": 0,
            "malformed_blobs": 0,
            "first_malformed_offset": null,
            "dropped_blobs": 0,
            "payload_bytes": 0,
            "packets": 0,
            "corrupt_offsets": [],
            "corruptions": 0,
            "bytes_after_first_corruption": 0,
            "trailing_missing_bytes": 0,
            "status": "ABSENT"
        }
    })
}

fn merge_json(base: &mut Value, delta: Value) {
    match (base, delta) {
        (Value::Object(base_map), Value::Object(delta_map)) => {
            for (k, v) in delta_map {
                merge_json(base_map.entry(k).or_insert(Value::Null), v);
            }
        }
        (slot, value) => *slot = value,
    }
}

/// Compares the full JSON report against `base_report_json()` with `delta`
/// merged in, checking `path` and `schema_version` as well.
fn assert_report_json(report: &CheckReport, delta: Value) {
    let mut actual: Value = serde_json::from_str(&to_json_string(&report)).unwrap();
    let fields = actual.as_object_mut().unwrap();
    assert_eq!(fields.remove("path"), Some(Value::Null));
    assert_eq!(fields.remove("schema_version"), Some(json!(SCHEMA_VERSION)));
    let mut expected = base_report_json();
    merge_json(&mut expected, delta);
    assert_eq!(actual, expected);
}

/// Keys of the JSON object printed at `indent`, in output order.
fn keys_at_indent(json: &str, indent: usize) -> Vec<String> {
    let prefix = format!("{}\"", " ".repeat(indent));
    json.lines()
        .filter_map(|line| line.strip_prefix(&prefix))
        .filter_map(|rest| rest.split_once("\":").map(|(key, _)| key.to_owned()))
        .collect()
}

// Ports of fxt_check_test.py `CheckFxtTest`.

#[test]
fn clean_trace() {
    let data = trace(&[
        initialization(),
        perfetto_blob(&packet(10)),
        named_perfetto_blob(&packet(20), b"perfetto", false),
    ]);
    let report = check_bytes(&data, None, &["starnix_kernel.cm"]);
    assert_eq!(report.verdict(), Verdict::Clean, "{:?}", report.reasons());
    assert_eq!(report.perfetto().status(), StreamStatus::Ok);
    assert_eq!(report.perfetto().packets(), 2);
    assert_eq!(report.parsed_bytes(), data.len() as u64);
    let starnix = provider(&report, STARNIX_PROVIDER_ID);
    assert_eq!(starnix.name(), "starnix_kernel.cm");
    assert_eq!(starnix.records(), 3);
    assert_eq!(starnix.bytes(), 80);
    assert_eq!(report.perfetto().blobs(), 2);
    assert_matches_golden(&report, GOLDEN_CLEAN_TRACE);
}

#[test]
fn no_perfetto_blobs() {
    let report = check(&trace(&[initialization()]));
    assert_eq!(report.perfetto().status(), StreamStatus::Absent);
    assert_eq!(report.verdict(), Verdict::Clean);
    assert_report_json(
        &report,
        json!({
                "file_bytes": 56,
                "parsed_bytes": 56,
                "records": 3,
                "providers": [
                        {
                                "provider_id": 7,
                                "name": "starnix_kernel.cm",
                                "records": 1,
                                "bytes": 16,
                                "buffer_full_events": 0
                        }
                ]
        }),
    );
}

#[test]
fn buffer_full_event_truncates() {
    let report = check(&trace(&[buffer_full(7), buffer_full(7)]));
    assert_eq!(report.verdict(), Verdict::Truncated);
    assert_eq!(provider(&report, STARNIX_PROVIDER_ID).buffer_full_events(), 2);
    assert!(report.reasons()[0].contains("starnix_kernel.cm"));
    assert_report_json(
        &report,
        json!({
                "verdict": "TRUNCATED",
                "reasons": [
                        "provider 'starnix_kernel.cm' buffer filled 2 time(s); records dropped"
                ],
                "file_bytes": 56,
                "parsed_bytes": 56,
                "records": 4,
                "providers": [
                        {
                                "provider_id": 7,
                                "name": "starnix_kernel.cm",
                                "records": 0,
                                "bytes": 0,
                                "buffer_full_events": 2
                        }
                ]
        }),
    );
}

#[test]
fn inline_name_without_bytes_is_malformed() {
    let data =
        trace(&[named_perfetto_blob(&packet(30), b"name", true), perfetto_blob(&packet(10))]);
    let report = check(&data);
    assert_eq!(report.verdict(), Verdict::Truncated);
    assert_eq!(report.perfetto().malformed_blobs(), 1);
    // trace_processor reads payload bytes as the name, then the payload
    // runs past the record, so it drops the whole blob.
    assert_eq!(report.perfetto().dropped_blobs(), 1);
    assert_eq!(report.perfetto().status(), StreamStatus::Ok);
    assert_eq!(report.perfetto().packets(), 1);
    assert_report_json(
        &report,
        json!({
                "verdict": "TRUNCATED",
                "reasons": [
                        "1 of 2 Perfetto blobs are malformed (1 dropped by trace_processor)"
                ],
                "file_bytes": 104,
                "parsed_bytes": 104,
                "records": 4,
                "providers": [
                        {
                                "provider_id": 7,
                                "name": "starnix_kernel.cm",
                                "records": 2,
                                "bytes": 64,
                                "buffer_full_events": 0
                        }
                ],
                "perfetto": {
                        "blobs": 2,
                        "malformed_blobs": 1,
                        "first_malformed_offset": 40,
                        "dropped_blobs": 1,
                        "payload_bytes": 12,
                        "packets": 1,
                        "status": "OK"
                }
        }),
    );
}

#[test]
fn cut_off_last_packet() {
    let cut = packet(40);
    let data = trace(&[perfetto_blob(&packet(10)), perfetto_blob(&cut[..25])]);
    let report = check(&data);
    assert_eq!(report.perfetto().status(), StreamStatus::Trailing);
    assert_eq!(report.perfetto().trailing_missing_bytes(), 17);
    assert_eq!(report.perfetto().packets(), 1);
    assert_eq!(report.verdict(), Verdict::Truncated);
    assert_report_json(
        &report,
        json!({
                "verdict": "TRUNCATED",
                "reasons": [
                        "last Perfetto packet cut off (17 bytes missing)"
                ],
                "file_bytes": 104,
                "parsed_bytes": 104,
                "records": 4,
                "providers": [
                        {
                                "provider_id": 7,
                                "name": "starnix_kernel.cm",
                                "records": 2,
                                "bytes": 64,
                                "buffer_full_events": 0
                        }
                ],
                "perfetto": {
                        "blobs": 2,
                        "payload_bytes": 37,
                        "packets": 1,
                        "trailing_missing_bytes": 17,
                        "status": "TRAILING"
                }
        }),
    );
}

#[test]
fn corrupt_packet_resyncs_at_next_packet_start() {
    let data = trace(&[
        perfetto_blob(&packet(10)),
        perfetto_blob(b"\x12garbage"),
        perfetto_blob(&packet(10)),
        perfetto_blob(&packet(10)),
    ]);
    let report = check(&data);
    assert_eq!(report.perfetto().status(), StreamStatus::Corrupt);
    assert_eq!(report.perfetto().corruptions(), 1);
    assert_eq!(report.perfetto().corrupt_offsets(), [12]);
    assert_eq!(report.perfetto().packets(), 3);
    assert_eq!(report.perfetto().bytes_after_first_corruption(), 32);
    assert_report_json(
        &report,
        json!({
                "verdict": "TRUNCATED",
                "reasons": [
                        "Perfetto stream corrupt 1 time(s), first at stream offset 12; trace_processor misparses the 32 bytes after it"
                ],
                "file_bytes": 128,
                "parsed_bytes": 128,
                "records": 6,
                "providers": [
                        {
                                "provider_id": 7,
                                "name": "starnix_kernel.cm",
                                "records": 4,
                                "bytes": 88,
                                "buffer_full_events": 0
                        }
                ],
                "perfetto": {
                        "blobs": 4,
                        "payload_bytes": 44,
                        "packets": 3,
                        "corrupt_offsets": [
                                12
                        ],
                        "corruptions": 1,
                        "bytes_after_first_corruption": 32,
                        "status": "CORRUPT"
                }
        }),
    );
}

#[test]
fn packet_split_across_blobs() {
    // perfetto_consumer splits a long packet into 4096-byte blobs; the
    // continuation blobs don't start packets.
    let long = packet(5000);
    let data = trace(&[
        perfetto_blob(&long[..4096]),
        perfetto_blob(&long[4096..]),
        perfetto_blob(&packet(10)),
    ]);
    let report = check(&data);
    assert_eq!(report.perfetto().status(), StreamStatus::Ok, "{:?}", report.reasons());
    assert_eq!(report.perfetto().packets(), 2);
    assert_report_json(
        &report,
        json!({
                "file_bytes": 5088,
                "parsed_bytes": 5088,
                "records": 5,
                "providers": [
                        {
                                "provider_id": 7,
                                "name": "starnix_kernel.cm",
                                "records": 3,
                                "bytes": 5048,
                                "buffer_full_events": 0
                        }
                ],
                "perfetto": {
                        "blobs": 3,
                        "payload_bytes": 5015,
                        "packets": 2,
                        "status": "OK"
                }
        }),
    );
}

#[test]
fn resync_skips_continuation_blobs() {
    // A corrupt first chunk must not resync inside the same packet, even
    // when the continuation happens to start with the packet tag.
    let long = packet(5000);
    let garbage = [b"\x12".as_slice(), &long[1..4096]].concat();
    let continuation = [b"\x0a".as_slice(), &long[4097..]].concat();
    let data =
        trace(&[perfetto_blob(&garbage), perfetto_blob(&continuation), perfetto_blob(&packet(10))]);
    let report = check(&data);
    assert_eq!(report.perfetto().status(), StreamStatus::Corrupt);
    assert_eq!(report.perfetto().corruptions(), 1);
    assert_eq!(report.perfetto().packets(), 1);
    assert_report_json(
        &report,
        json!({
                "verdict": "TRUNCATED",
                "reasons": [
                        "Perfetto stream corrupt 1 time(s), first at stream offset 0; trace_processor misparses the 5015 bytes after it"
                ],
                "file_bytes": 5088,
                "parsed_bytes": 5088,
                "records": 5,
                "providers": [
                        {
                                "provider_id": 7,
                                "name": "starnix_kernel.cm",
                                "records": 3,
                                "bytes": 5048,
                                "buffer_full_events": 0
                        }
                ],
                "perfetto": {
                        "blobs": 3,
                        "payload_bytes": 5015,
                        "packets": 1,
                        "corrupt_offsets": [
                                0
                        ],
                        "corruptions": 1,
                        "bytes_after_first_corruption": 5015,
                        "status": "CORRUPT"
                }
        }),
    );
}

#[test]
fn bad_record_size_is_parse_error() {
    let data = trace(&[initialization(), header(4, 0, 0)]);
    let report = check(&data);
    assert_eq!(report.verdict(), Verdict::Truncated);
    assert!(report.parse_error().is_some());
    assert_eq!(report.parsed_bytes(), data.len() as u64 - 8);
    assert_report_json(
        &report,
        json!({
                "verdict": "TRUNCATED",
                "reasons": [
                        "FXT parse error (bad record size 0 (type 4) at offset 56); 8 bytes unread"
                ],
                "file_bytes": 64,
                "parsed_bytes": 56,
                "records": 3,
                "parse_error": "bad record size 0 (type 4) at offset 56",
                "providers": [
                        {
                                "provider_id": 7,
                                "name": "starnix_kernel.cm",
                                "records": 1,
                                "bytes": 16,
                                "buffer_full_events": 0
                        }
                ]
        }),
    );
}

#[test]
fn record_past_end_is_parse_error() {
    let report = check(&trace(&[header(4, 10, 0)]));
    assert!(report.parse_error().unwrap_or_default().contains("bad record size 80"));
    assert_report_json(
        &report,
        json!({
                "verdict": "TRUNCATED",
                "reasons": [
                        "FXT parse error (bad record size 80 (type 4) at offset 40); 8 bytes unread"
                ],
                "file_bytes": 48,
                "parsed_bytes": 40,
                "records": 2,
                "parse_error": "bad record size 80 (type 4) at offset 40",
                "providers": [
                        {
                                "provider_id": 7,
                                "name": "starnix_kernel.cm",
                                "records": 0,
                                "bytes": 0,
                                "buffer_full_events": 0
                        }
                ]
        }),
    );
}

#[test]
fn missing_magic_and_provider_unusable() {
    let data = provider_info(7, "scenic.cm");
    let report = check_bytes(&data, None, &["starnix_kernel.cm"]);
    assert_eq!(report.verdict(), Verdict::Unusable);
    assert_eq!(report.missing_providers(), ["starnix_kernel.cm"]);
    assert!(!report.magic_ok());
    assert_report_json(
        &report,
        json!({
                "verdict": "UNUSABLE",
                "reasons": [
                        "no FXT magic number at offset 0",
                        "providers missing: starnix_kernel.cm"
                ],
                "file_bytes": 24,
                "parsed_bytes": 24,
                "records": 1,
                "magic_ok": false,
                "missing_providers": [
                        "starnix_kernel.cm"
                ],
                "providers": [
                        {
                                "provider_id": 7,
                                "name": "scenic.cm",
                                "records": 0,
                                "bytes": 0,
                                "buffer_full_events": 0
                        }
                ]
        }),
    );
}

#[test]
fn provider_section_switches_provider() {
    let data = trace(&[
        provider_info(9, "scenic.cm"),
        initialization(),
        provider_section(7),
        initialization(),
        initialization(),
    ]);
    let report = check(&data);
    assert_eq!(provider(&report, 9).records(), 1);
    assert_eq!(provider(&report, STARNIX_PROVIDER_ID).records(), 2);
    assert_report_json(
        &report,
        json!({
                "file_bytes": 120,
                "parsed_bytes": 120,
                "records": 7,
                "providers": [
                        {
                                "provider_id": 7,
                                "name": "starnix_kernel.cm",
                                "records": 2,
                                "bytes": 32,
                                "buffer_full_events": 0
                        },
                        {
                                "provider_id": 9,
                                "name": "scenic.cm",
                                "records": 1,
                                "bytes": 16,
                                "buffer_full_events": 0
                        }
                ]
        }),
    );
}

#[test]
fn large_record_size_is_read_from_32_bit_field() {
    // Large BLOB record (type 15): size in bits 4..35.
    let large = [header(15, 3, 0), vec![0; 16]].concat();
    let data = trace(&[large, perfetto_blob(&packet(5))]);
    let report = check(&data);
    assert_eq!(report.parse_error(), None);
    assert_eq!(report.parsed_bytes(), data.len() as u64);
    assert_eq!(report.perfetto().packets(), 1);
    assert_report_json(
        &report,
        json!({
                "file_bytes": 80,
                "parsed_bytes": 80,
                "records": 4,
                "providers": [
                        {
                                "provider_id": 7,
                                "name": "starnix_kernel.cm",
                                "records": 2,
                                "bytes": 40,
                                "buffer_full_events": 0
                        }
                ],
                "perfetto": {
                        "blobs": 1,
                        "payload_bytes": 7,
                        "packets": 1,
                        "status": "OK"
                }
        }),
    );
}

#[test]
fn oversized_large_record_truncates() {
    // trace_processor reads only the low 12 size bits (4..15), so it
    // misreads a large record of 0x1000 words or more.
    let size_words = 0x1000;
    let large = [header(15, size_words, 0), vec![0; size_words as usize * 8 - 8]].concat();
    let data = trace(&[large, perfetto_blob(&packet(5))]);
    let report = check(&data);
    assert_eq!(report.parse_error(), None);
    assert_eq!(report.oversized_large_records(), 1);
    assert_eq!(report.verdict(), Verdict::Truncated);
    assert!(report.reasons()[0].contains("large record"));
    assert_report_json(
        &report,
        json!({
                "verdict": "TRUNCATED",
                "reasons": [
                        "1 large record(s) of 32 KiB or more, which trace_processor misreads; it misparses the trace from offset 40"
                ],
                "file_bytes": 32824,
                "parsed_bytes": 32824,
                "records": 4,
                "oversized_large_records": 1,
                "first_oversized_large_record_offset": 40,
                "providers": [
                        {
                                "provider_id": 7,
                                "name": "starnix_kernel.cm",
                                "records": 2,
                                "bytes": 32784,
                                "buffer_full_events": 0
                        }
                ],
                "perfetto": {
                        "blobs": 1,
                        "payload_bytes": 7,
                        "packets": 1,
                        "status": "OK"
                }
        }),
    );
}

#[test]
fn provider_info_name_overrun_is_parse_error() {
    let bad_info = header(0, 1, (1 << 16) | (5 << 20) | (16 << 52));
    let report = check(&trace(&[bad_info, initialization()]));
    assert!(report.parse_error().unwrap_or_default().contains("overruns"));
    assert_eq!(report.verdict(), Verdict::Truncated);
    // The overrunning record is counted, but the walk stops at its offset.
    assert_eq!(report.records(), 3);
    assert_eq!(report.parsed_bytes(), 40);
    assert_report_json(
        &report,
        json!({
                "verdict": "TRUNCATED",
                "reasons": [
                        "FXT parse error (provider info name (16 bytes) overruns its 8-byte record at offset 40); 24 bytes unread"
                ],
                "file_bytes": 64,
                "parsed_bytes": 40,
                "records": 3,
                "parse_error": "provider info name (16 bytes) overruns its 8-byte record at offset 40",
                "providers": [
                        {
                                "provider_id": 7,
                                "name": "starnix_kernel.cm",
                                "records": 0,
                                "bytes": 0,
                                "buffer_full_events": 0
                        }
                ]
        }),
    );
}

#[test]
fn varint_longer_than_64_bits_is_corrupt() {
    let overflow = [b"\x0a".as_slice(), &[0xff; 9], b"\x02"].concat();
    let data = trace(&[perfetto_blob(&overflow), perfetto_blob(&packet(5))]);
    let report = check(&data);
    assert_eq!(report.perfetto().status(), StreamStatus::Corrupt);
    assert_eq!(report.perfetto().packets(), 1);
    assert_report_json(
        &report,
        json!({
                "verdict": "TRUNCATED",
                "reasons": [
                        "Perfetto stream corrupt 1 time(s), first at stream offset 0; trace_processor misparses the 18 bytes after it"
                ],
                "file_bytes": 80,
                "parsed_bytes": 80,
                "records": 4,
                "providers": [
                        {
                                "provider_id": 7,
                                "name": "starnix_kernel.cm",
                                "records": 2,
                                "bytes": 40,
                                "buffer_full_events": 0
                        }
                ],
                "perfetto": {
                        "blobs": 2,
                        "payload_bytes": 18,
                        "packets": 1,
                        "corrupt_offsets": [
                                0
                        ],
                        "corruptions": 1,
                        "bytes_after_first_corruption": 18,
                        "status": "CORRUPT"
                }
        }),
    );
}

#[test]
fn length_overrunning_later_packets_is_corrupt() {
    // A first chunk whose continuation was lost: its length runs past the
    // next packet, so the stream is broken mid-stream, not cut off.
    let long = packet(5000);
    let data = trace(&[
        perfetto_blob(&long[..4096]),
        perfetto_blob(&packet(10)),
        perfetto_blob(&packet(10)),
    ]);
    let report = check(&data);
    assert_eq!(report.perfetto().status(), StreamStatus::Corrupt);
    assert_eq!(report.perfetto().trailing_missing_bytes(), 0);
    assert_report_json(
        &report,
        json!({
                "verdict": "TRUNCATED",
                "reasons": [
                        "Perfetto stream corrupt 1 time(s), first at stream offset 0; trace_processor misparses the 4120 bytes after it"
                ],
                "file_bytes": 4192,
                "parsed_bytes": 4192,
                "records": 5,
                "providers": [
                        {
                                "provider_id": 7,
                                "name": "starnix_kernel.cm",
                                "records": 3,
                                "bytes": 4152,
                                "buffer_full_events": 0
                        }
                ],
                "perfetto": {
                        "blobs": 3,
                        "payload_bytes": 4120,
                        "packets": 1,
                        "corrupt_offsets": [
                                0
                        ],
                        "corruptions": 1,
                        "bytes_after_first_corruption": 4120,
                        "status": "CORRUPT"
                }
        }),
    );
}

#[test]
fn frame_length_crossing_later_packet_start_before_eof_is_corrupt() {
    // First blob is short (< 4096 bytes) so the second blob starts a new packet.
    // The first frame claims 20 bytes of payload (crossing into the second blob)
    // while still ending well before EOF.
    let mut bad_frame = vec![PACKET_TAG, 20];
    bad_frame.extend_from_slice(&[b'a'; 6]);
    let p1 = packet(10);
    let p2 = packet(10);
    let data = trace(&[perfetto_blob(&bad_frame), perfetto_blob(&p1), perfetto_blob(&p2)]);
    let report = check(&data);
    assert_eq!(report.verdict(), Verdict::Truncated);
    assert_eq!(report.perfetto().status(), StreamStatus::Corrupt);
    assert_eq!(report.perfetto().corruptions(), 1);
    assert_eq!(report.perfetto().corrupt_offsets(), &[0]);
    assert_eq!(
        report.perfetto().bytes_after_first_corruption(),
        (bad_frame.len() + p1.len() + p2.len()) as u64
    );
    // Resyncs at the second blob and parses both subsequent packets cleanly.
    assert_eq!(report.perfetto().packets(), 2);
}

#[test]
fn max_normal_size_large_record_is_clean() {
    let size_words = MAX_NORMAL_RECORD_WORDS;
    let large = [header(15, size_words, 0), vec![0; size_words as usize * 8 - 8]].concat();
    let data = trace(&[large, perfetto_blob(&packet(5))]);
    let report = check(&data);
    assert_eq!(report.verdict(), Verdict::Clean);
    assert_eq!(report.oversized_large_records(), 0);
    assert_eq!(report.perfetto().packets(), 1);
}

#[test]
fn multiple_oversized_and_malformed_records_keep_first_offset() {
    let size_words = 0x1000;
    let large = [header(15, size_words, 0), vec![0; size_words as usize * 8 - 8]].concat();
    let bad_blob = named_perfetto_blob(&packet(5), b"name", true);
    let first_large_offset = trace(&[]).len() as u64;
    let first_malformed_offset = first_large_offset + (large.len() * 2) as u64;
    let data = trace(&[large.clone(), large, bad_blob.clone(), bad_blob]);
    let report = check(&data);
    assert_eq!(report.oversized_large_records(), 2);
    assert_eq!(report.first_oversized_large_record_offset, Some(first_large_offset));
    assert_eq!(report.perfetto().malformed_blobs(), 2);
    assert_eq!(report.perfetto().first_malformed_offset(), Some(first_malformed_offset));
}

#[test]
fn dropped_blob_does_not_mark_next_blob_as_packet_start() {
    let long = packet(5000);
    let continuation = [b"\x0a".as_slice(), &long[4097..]].concat();
    let data = trace(&[
        perfetto_blob(b"\x12bad"),
        // First chunk dropped by trace_processor (inline name, no bytes).
        named_perfetto_blob(&long[..4096], b"n", true),
        // Its continuation happens to start with the packet tag.
        perfetto_blob(&continuation),
        perfetto_blob(&packet(10)),
    ]);
    let report = check(&data);
    assert_eq!(report.perfetto().dropped_blobs(), 1);
    // The resync after the bad first blob skips the continuation.
    assert_eq!(report.perfetto().corruptions(), 1);
    assert_eq!(report.perfetto().packets(), 1);
    assert_report_json(
        &report,
        json!({
                "verdict": "TRUNCATED",
                "reasons": [
                        "1 of 4 Perfetto blobs are malformed (1 dropped by trace_processor)",
                        "Perfetto stream corrupt 1 time(s), first at stream offset 0; trace_processor misparses the 923 bytes after it"
                ],
                "file_bytes": 5104,
                "parsed_bytes": 5104,
                "records": 6,
                "providers": [
                        {
                                "provider_id": 7,
                                "name": "starnix_kernel.cm",
                                "records": 4,
                                "bytes": 5064,
                                "buffer_full_events": 0
                        }
                ],
                "perfetto": {
                        "blobs": 4,
                        "malformed_blobs": 1,
                        "first_malformed_offset": 56,
                        "dropped_blobs": 1,
                        "payload_bytes": 923,
                        "packets": 1,
                        "corrupt_offsets": [
                                0
                        ],
                        "corruptions": 1,
                        "bytes_after_first_corruption": 923,
                        "status": "CORRUPT"
                }
        }),
    );
}

#[test]
fn records_before_provider() {
    let report = check(&[magic(), initialization()].concat());
    assert_eq!(report.records_without_provider(), 1);
    assert_report_json(
        &report,
        json!({
                "file_bytes": 24,
                "parsed_bytes": 24,
                "records": 2,
                "records_without_provider": 1
        }),
    );
}

#[test]
fn expect_providers_reports_missing_ones_as_unusable() {
    let report = check_bytes(&trace(&[]), None, &["starnix_kernel.cm", "scenic.cm"]);
    assert_eq!(report.missing_providers(), ["scenic.cm"]);
    assert_eq!(report.verdict(), Verdict::Unusable);
    assert_report_json(
        &report,
        json!({
                "verdict": "UNUSABLE",
                "reasons": [
                        "providers missing: scenic.cm"
                ],
                "file_bytes": 40,
                "parsed_bytes": 40,
                "records": 2,
                "missing_providers": [
                        "scenic.cm"
                ],
                "providers": [
                        {
                                "provider_id": 7,
                                "name": "starnix_kernel.cm",
                                "records": 0,
                                "bytes": 0,
                                "buffer_full_events": 0
                        }
                ]
        }),
    );
}

#[test]
fn unusable_report_has_zeroed_fields_and_single_reason() {
    let path = "/tmp/dir/trace.fxt.gz";
    let report = CheckReport::unusable(path, format!("{path}: cannot read"));
    let json: Value = serde_json::from_str(&to_json_string(&report)).unwrap();
    assert_eq!(json["verdict"], "UNUSABLE");
    assert_eq!(json["reasons"], json!([format!("{path}: cannot read")]));
    assert_eq!(json["path"], path);
    assert_eq!(json["schema_version"], 1);
    assert_eq!(json["file_bytes"], 0);
    assert_eq!(json["magic_ok"], false);
    assert_eq!(json["parse_error"], Value::Null);
    assert_eq!(json["missing_providers"], json!([]));
    assert_eq!(json["providers"], json!([]));
    assert_eq!(json["perfetto"]["status"], "ABSENT");
    assert_eq!(json["perfetto"]["first_malformed_offset"], Value::Null);
}

#[test]
fn trailing_zero_length_perfetto_blob_keeps_cutoff_packet_trailing() {
    let cutoff = &packet(10)[..6];
    let data = trace(&[perfetto_blob(cutoff), perfetto_blob(b"")]);
    let report = check(&data);
    assert_eq!(report.verdict(), Verdict::Truncated);
    assert_eq!(report.perfetto().status(), StreamStatus::Trailing);
    assert_eq!(report.perfetto().corruptions(), 0);
    assert_eq!(report.perfetto().trailing_missing_bytes(), 6);
}

// Additional edge cases.

#[test]
fn empty_input_is_unusable() {
    let report = check(&[]);
    assert_eq!(report.verdict(), Verdict::Unusable);
    assert_eq!(report.parse_error(), None);
    assert_report_json(
        &report,
        json!({
                "verdict": "UNUSABLE",
                "reasons": [
                        "no FXT magic number at offset 0"
                ],
                "magic_ok": false
        }),
    );
}

#[test]
fn trailing_partial_word_is_parse_error() {
    let data = [trace(&[initialization()]), vec![1, 2, 3]].concat();
    let report = check(&data);
    assert_eq!(report.parse_error(), Some("3 trailing bytes at offset 56"));
    assert_eq!(report.verdict(), Verdict::Truncated);
    assert_report_json(
        &report,
        json!({
                "verdict": "TRUNCATED",
                "reasons": [
                        "FXT parse error (3 trailing bytes at offset 56); 3 bytes unread"
                ],
                "file_bytes": 59,
                "parsed_bytes": 56,
                "records": 3,
                "parse_error": "3 trailing bytes at offset 56",
                "providers": [
                        {
                                "provider_id": 7,
                                "name": "starnix_kernel.cm",
                                "records": 1,
                                "bytes": 16,
                                "buffer_full_events": 0
                        }
                ]
        }),
    );
}

#[test]
fn varint_cut_at_end_of_stream_is_trailing() {
    let report = check(&trace(&[perfetto_blob(b"\x0a\x80")]));
    assert_eq!(report.perfetto().status(), StreamStatus::Trailing);
    assert_eq!(report.perfetto().trailing_missing_bytes(), 1);
    assert_report_json(
        &report,
        json!({
                "verdict": "TRUNCATED",
                "reasons": [
                        "last Perfetto packet cut off (1 bytes missing)"
                ],
                "file_bytes": 56,
                "parsed_bytes": 56,
                "records": 3,
                "providers": [
                        {
                                "provider_id": 7,
                                "name": "starnix_kernel.cm",
                                "records": 1,
                                "bytes": 16,
                                "buffer_full_events": 0
                        }
                ],
                "perfetto": {
                        "blobs": 1,
                        "payload_bytes": 2,
                        "trailing_missing_bytes": 1,
                        "status": "TRAILING"
                }
        }),
    );
}

#[test]
fn corrupt_and_trailing_coexist() {
    let cut = packet(40);
    let report = check(&trace(&[perfetto_blob(b"\x12x"), perfetto_blob(&cut[..20])]));
    // The resync lands on a cut-off packet: the status stays CORRUPT, but
    // the missing bytes are still reported.
    assert_eq!(report.perfetto().status(), StreamStatus::Corrupt);
    assert_eq!(report.perfetto().trailing_missing_bytes(), 22);
    assert_eq!(report.reasons().len(), 1);
    assert_report_json(
        &report,
        json!({
                "verdict": "TRUNCATED",
                "reasons": [
                        "Perfetto stream corrupt 1 time(s), first at stream offset 0; trace_processor misparses the 22 bytes after it"
                ],
                "file_bytes": 88,
                "parsed_bytes": 88,
                "records": 4,
                "providers": [
                        {
                                "provider_id": 7,
                                "name": "starnix_kernel.cm",
                                "records": 2,
                                "bytes": 48,
                                "buffer_full_events": 0
                        }
                ],
                "perfetto": {
                        "blobs": 2,
                        "payload_bytes": 22,
                        "corrupt_offsets": [
                                0
                        ],
                        "corruptions": 1,
                        "bytes_after_first_corruption": 22,
                        "trailing_missing_bytes": 22,
                        "status": "CORRUPT"
                }
        }),
    );
}

#[test]
fn corrupt_offsets_are_capped() {
    let blobs: Vec<Vec<u8>> = (0..25).map(|_| perfetto_blob(b"\x12")).collect();
    let report = check(&trace(&blobs));
    assert_eq!(report.perfetto().corruptions(), 25);
    assert_eq!(report.perfetto().corrupt_offsets().len(), MAX_LISTED_OFFSETS);
    assert_report_json(
        &report,
        json!({
                "verdict": "TRUNCATED",
                "reasons": [
                        "Perfetto stream corrupt 25 time(s), first at stream offset 0; trace_processor misparses the 25 bytes after it"
                ],
                "file_bytes": 440,
                "parsed_bytes": 440,
                "records": 27,
                "providers": [
                        {
                                "provider_id": 7,
                                "name": "starnix_kernel.cm",
                                "records": 25,
                                "bytes": 400,
                                "buffer_full_events": 0
                        }
                ],
                "perfetto": {
                        "blobs": 25,
                        "payload_bytes": 25,
                        "corrupt_offsets": [
                                0,
                                1,
                                2,
                                3,
                                4,
                                5,
                                6,
                                7,
                                8,
                                9,
                                10,
                                11,
                                12,
                                13,
                                14,
                                15,
                                16,
                                17,
                                18,
                                19
                        ],
                        "corruptions": 25,
                        "bytes_after_first_corruption": 25,
                        "status": "CORRUPT"
                }
        }),
    );
}

#[test]
fn providers_keep_first_seen_order_and_lossy_names() {
    let lossy_info =
        [header(0, 2, (1 << 16) | (3 << 20) | (8 << 52)), b"\xff\xfeab\x00c\xc3\xa9".to_vec()]
            .concat();
    let data = [magic(), buffer_full(9), lossy_info, provider_section(5), buffer_full(5)].concat();
    let report = check(&data);
    let ids: Vec<u32> = report.providers_by_bytes().iter().map(|p| p.provider_id()).collect();
    assert_eq!(ids, [9, 3, 5]);
    assert_eq!(provider(&report, 3).name(), "\u{fffd}\u{fffd}ab\0c\u{e9}");
    assert_report_json(
        &report,
        json!({
                "verdict": "TRUNCATED",
                "reasons": [
                        "provider '9' buffer filled 1 time(s); records dropped",
                        "provider '5' buffer filled 1 time(s); records dropped"
                ],
                "file_bytes": 48,
                "parsed_bytes": 48,
                "records": 5,
                "providers": [
                        {
                                "provider_id": 9,
                                "name": "",
                                "records": 0,
                                "bytes": 0,
                                "buffer_full_events": 1
                        },
                        {
                                "provider_id": 3,
                                "name": "\u{fffd}\u{fffd}ab\u{0000}c\u{00e9}",
                                "records": 0,
                                "bytes": 0,
                                "buffer_full_events": 0
                        },
                        {
                                "provider_id": 5,
                                "name": "",
                                "records": 0,
                                "bytes": 0,
                                "buffer_full_events": 1
                        }
                ]
        }),
    );
}

#[test]
fn duplicate_expected_providers_are_all_listed() {
    let data = [magic(), provider_info(4, ""), buffer_full(4)].concat();
    let report = check_bytes(&data, None, &["a", "a"]);
    assert_eq!(report.missing_providers(), ["a", "a"]);
    assert_report_json(
        &report,
        json!({
                "verdict": "UNUSABLE",
                "reasons": [
                        "providers missing: a, a",
                        "provider '4' buffer filled 1 time(s); records dropped"
                ],
                "file_bytes": 24,
                "parsed_bytes": 24,
                "records": 3,
                "missing_providers": [
                        "a",
                        "a"
                ],
                "providers": [
                        {
                                "provider_id": 4,
                                "name": "",
                                "records": 0,
                                "bytes": 0,
                                "buffer_full_events": 1
                        }
                ]
        }),
    );
}

#[test]
fn blob_before_any_provider_is_joined() {
    let data = [
        magic(),
        perfetto_blob(&packet(5)),
        provider_info(7, "starnix_kernel.cm"),
        perfetto_blob(&packet(3)),
    ]
    .concat();
    let report = check(&data);
    assert_eq!(report.records_without_provider(), 1);
    assert_eq!(report.perfetto().packets(), 2);
    assert_report_json(
        &report,
        json!({
                "file_bytes": 72,
                "parsed_bytes": 72,
                "records": 4,
                "records_without_provider": 1,
                "providers": [
                        {
                                "provider_id": 7,
                                "name": "starnix_kernel.cm",
                                "records": 1,
                                "bytes": 16,
                                "buffer_full_events": 0
                        }
                ],
                "perfetto": {
                        "blobs": 2,
                        "payload_bytes": 12,
                        "packets": 2,
                        "status": "OK"
                }
        }),
    );
}

#[test]
fn all_blobs_dropped_is_ok_not_absent() {
    let report = check(&trace(&[named_perfetto_blob(&packet(30), b"name", true)]));
    assert_eq!(report.perfetto().status(), StreamStatus::Ok);
    assert_eq!(report.perfetto().payload_bytes(), 0);
    assert_report_json(
        &report,
        json!({
                "verdict": "TRUNCATED",
                "reasons": [
                        "1 of 1 Perfetto blobs are malformed (1 dropped by trace_processor)"
                ],
                "file_bytes": 80,
                "parsed_bytes": 80,
                "records": 3,
                "providers": [
                        {
                                "provider_id": 7,
                                "name": "starnix_kernel.cm",
                                "records": 1,
                                "bytes": 40,
                                "buffer_full_events": 0
                        }
                ],
                "perfetto": {
                        "blobs": 1,
                        "malformed_blobs": 1,
                        "first_malformed_offset": 40,
                        "dropped_blobs": 1,
                        "status": "OK"
                }
        }),
    );
}

#[test]
fn zero_length_blob_is_kept() {
    let report = check(&trace(&[perfetto_blob(b""), perfetto_blob(&packet(4))]));
    assert_eq!(report.verdict(), Verdict::Clean);
    assert_report_json(
        &report,
        json!({
                "file_bytes": 64,
                "parsed_bytes": 64,
                "records": 4,
                "providers": [
                        {
                                "provider_id": 7,
                                "name": "starnix_kernel.cm",
                                "records": 2,
                                "bytes": 24,
                                "buffer_full_events": 0
                        }
                ],
                "perfetto": {
                        "blobs": 2,
                        "payload_bytes": 6,
                        "packets": 1,
                        "status": "OK"
                }
        }),
    );
}

#[test]
fn unknown_record_and_metadata_types_are_walked() {
    let data = trace(&[
        header(11, 1, 0),
        [header(14, 2, 0), vec![0; 8]].concat(),
        header(0, 1, 7 << 16),
        header(0, 1, (3 << 16) | (7 << 20) | (1 << 52)),
    ]);
    let report = check(&data);
    assert_eq!(report.records(), 6);
    assert_eq!(provider(&report, STARNIX_PROVIDER_ID).buffer_full_events(), 0);
    assert_report_json(
        &report,
        json!({
                "file_bytes": 80,
                "parsed_bytes": 80,
                "records": 6,
                "providers": [
                        {
                                "provider_id": 7,
                                "name": "starnix_kernel.cm",
                                "records": 2,
                                "bytes": 24,
                                "buffer_full_events": 0
                        }
                ]
        }),
    );
}

#[test]
fn non_perfetto_blob_is_ignored() {
    let data_blob = [header(5, 2, (1 << 16) | (5 << 32) | (1 << 48)), pad(b"hello")].concat();
    let report = check(&trace(&[data_blob]));
    assert_eq!(report.perfetto().status(), StreamStatus::Absent);
    assert_report_json(
        &report,
        json!({
                "file_bytes": 56,
                "parsed_bytes": 56,
                "records": 3,
                "providers": [
                        {
                                "provider_id": 7,
                                "name": "starnix_kernel.cm",
                                "records": 1,
                                "bytes": 16,
                                "buffer_full_events": 0
                        }
                ]
        }),
    );
}

#[test]
fn oversized_blob_record_is_malformed_but_kept() {
    let blob =
        [header(5, 3, (1 << 16) | (7 << 32) | (3 << 48)), pad(&packet(5)), vec![0; 8]].concat();
    let report = check(&trace(&[blob]));
    assert_eq!(report.perfetto().malformed_blobs(), 1);
    assert_eq!(report.perfetto().dropped_blobs(), 0);
    assert_eq!(report.perfetto().packets(), 1);
    assert_report_json(
        &report,
        json!({
                "verdict": "TRUNCATED",
                "reasons": [
                        "1 of 1 Perfetto blobs are malformed (0 dropped by trace_processor)"
                ],
                "file_bytes": 64,
                "parsed_bytes": 64,
                "records": 3,
                "providers": [
                        {
                                "provider_id": 7,
                                "name": "starnix_kernel.cm",
                                "records": 1,
                                "bytes": 24,
                                "buffer_full_events": 0
                        }
                ],
                "perfetto": {
                        "blobs": 1,
                        "malformed_blobs": 1,
                        "first_malformed_offset": 40,
                        "payload_bytes": 7,
                        "packets": 1,
                        "status": "OK"
                }
        }),
    );
}

#[test]
fn ten_byte_varint_length_does_not_overflow() {
    // A valid 10-byte varint encodes u64::MAX: computing the packet end
    // as `cursor + length` would overflow.
    let frame = [b"\x0a".as_slice(), &[0xff; 9], b"\x01"].concat();
    let report = check(&trace(&[perfetto_blob(&frame)]));
    assert_eq!(report.perfetto().status(), StreamStatus::Trailing);
    assert_eq!(report.perfetto().trailing_missing_bytes(), u64::MAX);
    assert_report_json(
        &report,
        json!({
                "verdict": "TRUNCATED",
                "reasons": [
                        "last Perfetto packet cut off (18446744073709551615 bytes missing)"
                ],
                "file_bytes": 64,
                "parsed_bytes": 64,
                "records": 3,
                "providers": [
                        {
                                "provider_id": 7,
                                "name": "starnix_kernel.cm",
                                "records": 1,
                                "bytes": 24,
                                "buffer_full_events": 0
                        }
                ],
                "perfetto": {
                        "blobs": 1,
                        "payload_bytes": 11,
                        "trailing_missing_bytes": u64::MAX,
                        "status": "TRAILING"
                }
        }),
    );
}

#[test]
fn length_overrun_from_last_packet_start_is_trailing() {
    let cut = packet(30);
    let report = check(&trace(&[perfetto_blob(&packet(10)), perfetto_blob(&cut[..10])]));
    assert_eq!(report.perfetto().status(), StreamStatus::Trailing);
    assert_report_json(
        &report,
        json!({
                "verdict": "TRUNCATED",
                "reasons": [
                        "last Perfetto packet cut off (22 bytes missing)"
                ],
                "file_bytes": 88,
                "parsed_bytes": 88,
                "records": 4,
                "providers": [
                        {
                                "provider_id": 7,
                                "name": "starnix_kernel.cm",
                                "records": 2,
                                "bytes": 48,
                                "buffer_full_events": 0
                        }
                ],
                "perfetto": {
                        "blobs": 2,
                        "payload_bytes": 22,
                        "packets": 1,
                        "trailing_missing_bytes": 22,
                        "status": "TRAILING"
                }
        }),
    );
}

#[test]
fn large_record_past_end_is_parse_error() {
    let report = check(&trace(&[header(15, 0x10_0000, 0)]));
    assert_eq!(report.parse_error(), Some("bad record size 8388608 (type 15) at offset 40"));
    assert_report_json(
        &report,
        json!({
                "verdict": "TRUNCATED",
                "reasons": [
                        "FXT parse error (bad record size 8388608 (type 15) at offset 40); 8 bytes unread"
                ],
                "file_bytes": 48,
                "parsed_bytes": 40,
                "records": 2,
                "parse_error": "bad record size 8388608 (type 15) at offset 40",
                "providers": [
                        {
                                "provider_id": 7,
                                "name": "starnix_kernel.cm",
                                "records": 0,
                                "bytes": 0,
                                "buffer_full_events": 0
                        }
                ]
        }),
    );
}

#[test]
fn varint_overflow_without_later_packet_start_is_corrupt() {
    // A 10th varint byte above 1 is corrupt even with nothing to resync to,
    // unlike a frame length that merely runs past the end.
    let overflow = [b"\x0a".as_slice(), &[0xff; 9], b"\x02"].concat();
    let report = check(&trace(&[perfetto_blob(&overflow)]));
    assert_eq!(report.perfetto().status(), StreamStatus::Corrupt);
    assert_eq!(report.perfetto().trailing_missing_bytes(), 0);
    assert_report_json(
        &report,
        json!({
                "verdict": "TRUNCATED",
                "reasons": [
                        "Perfetto stream corrupt 1 time(s), first at stream offset 0; trace_processor misparses the 11 bytes after it"
                ],
                "file_bytes": 64,
                "parsed_bytes": 64,
                "records": 3,
                "providers": [
                        {
                                "provider_id": 7,
                                "name": "starnix_kernel.cm",
                                "records": 1,
                                "bytes": 24,
                                "buffer_full_events": 0
                        }
                ],
                "perfetto": {
                        "blobs": 1,
                        "payload_bytes": 11,
                        "corrupt_offsets": [
                                0
                        ],
                        "corruptions": 1,
                        "bytes_after_first_corruption": 11,
                        "status": "CORRUPT"
                }
        }),
    );
}

#[test]
fn provider_info_name_overrunning_by_less_than_a_word_is_parse_error() {
    // The name starts after the 8-byte header, so 12 name bytes don't fit
    // in a 16-byte record.
    let bad_info =
        [header(0, 2, (1 << 16) | (5 << 20) | (12 << 52)), b"abcdefgh".to_vec()].concat();
    let report = check(&trace(&[bad_info, initialization()]));
    assert_eq!(
        report.parse_error(),
        Some("provider info name (12 bytes) overruns its 16-byte record at offset 40")
    );
    assert_report_json(
        &report,
        json!({
                "verdict": "TRUNCATED",
                "reasons": [
                        "FXT parse error (provider info name (12 bytes) overruns its 16-byte record at offset 40); 32 bytes unread"
                ],
                "file_bytes": 72,
                "parsed_bytes": 40,
                "records": 3,
                "parse_error": "provider info name (12 bytes) overruns its 16-byte record at offset 40",
                "providers": [
                        {
                                "provider_id": 7,
                                "name": "starnix_kernel.cm",
                                "records": 0,
                                "bytes": 0,
                                "buffer_full_events": 0
                        }
                ]
        }),
    );
}

#[test]
fn max_large_record_size_does_not_overflow() {
    let report = check(&trace(&[header(15, 0xFFFF_FFFF, 0)]));
    assert_eq!(report.parse_error(), Some("bad record size 34359738360 (type 15) at offset 40"));
    assert_report_json(
        &report,
        json!({
                "verdict": "TRUNCATED",
                "reasons": [
                        "FXT parse error (bad record size 34359738360 (type 15) at offset 40); 8 bytes unread"
                ],
                "file_bytes": 48,
                "parsed_bytes": 40,
                "records": 2,
                "parse_error": "bad record size 34359738360 (type 15) at offset 40",
                "providers": [
                        {
                                "provider_id": 7,
                                "name": "starnix_kernel.cm",
                                "records": 0,
                                "bytes": 0,
                                "buffer_full_events": 0
                        }
                ]
        }),
    );
}

#[test]
fn large_record_is_never_a_perfetto_blob() {
    let large = [header(15, 2, 3 << 48), b"\x0a\x05".to_vec(), vec![0; 6]].concat();
    let report = check(&trace(&[large]));
    assert_eq!(report.perfetto().status(), StreamStatus::Absent);
    assert_report_json(
        &report,
        json!({
                "file_bytes": 56,
                "parsed_bytes": 56,
                "records": 3,
                "providers": [
                        {
                                "provider_id": 7,
                                "name": "starnix_kernel.cm",
                                "records": 1,
                                "bytes": 16,
                                "buffer_full_events": 0
                        }
                ]
        }),
    );
}

#[test]
fn blobs_built_by_fxt_crate_split_at_4096_bytes_are_clean() {
    // Same chunking as perfetto_consumer: chunks of at most 4096 bytes,
    // each in a blob record built by the fxt crate.
    let packets = [packet(10_000), packet(4096 - 3), packet(1)];
    let mut records = Vec::new();
    for frame in &packets {
        for chunk in frame.chunks(MAX_BLOB_PAYLOAD_BYTES as usize) {
            let words = build_blob_record("perfetto", fxt::BlobType::Perfetto, chunk).unwrap();
            records.push(words.iter().flat_map(|word| word.to_le_bytes()).collect());
        }
    }
    let report = check(&trace(&records));
    assert_eq!(report.verdict(), Verdict::Clean, "{:?}", report.reasons());
    assert_eq!(report.perfetto().packets(), 3);
    assert_eq!(report.perfetto().malformed_blobs(), 0);
    assert_eq!(
        report.perfetto().payload_bytes(),
        packets.iter().map(|frame| frame.len() as u64).sum::<u64>()
    );
}

#[test]
fn json_keys_match_fxt_check_order() {
    let report = check(&trace(&[buffer_full(7), perfetto_blob(&packet(5))]));
    let json = to_json_string(&report);
    assert_eq!(
        keys_at_indent(&json, 2),
        [
            "path",
            "schema_version",
            "verdict",
            "reasons",
            "file_bytes",
            "parsed_bytes",
            "records",
            "magic_ok",
            "parse_error",
            "records_without_provider",
            "oversized_large_records",
            "first_oversized_large_record_offset",
            "missing_providers",
            "providers",
            "perfetto",
        ]
    );
    assert_eq!(
        keys_at_indent(&json, 6),
        ["provider_id", "name", "records", "bytes", "buffer_full_events"]
    );
    assert_eq!(
        keys_at_indent(&json, 4),
        [
            "blobs",
            "malformed_blobs",
            "first_malformed_offset",
            "dropped_blobs",
            "payload_bytes",
            "packets",
            "corrupt_offsets",
            "corruptions",
            "bytes_after_first_corruption",
            "trailing_missing_bytes",
            "status",
        ]
    );
}

#[test]
fn path_is_reported() {
    let report = check_bytes(&trace(&[]), Some("-"), NO_EXPECTED_PROVIDERS);
    assert_eq!(report.path(), Some("-"));
    let json: Value = serde_json::from_str(&to_json_string(&report)).unwrap();
    assert_eq!(json["path"], "-");
}

#[test]
fn providers_are_listed_by_bytes_with_stable_ties() {
    let data = [
        magic(),
        provider_info(1, "small"),
        initialization(),
        provider_info(2, "tie_a"),
        initialization(),
        initialization(),
        provider_info(3, "big"),
        initialization(),
        initialization(),
        initialization(),
        provider_info(4, "tie_b"),
        initialization(),
        initialization(),
    ]
    .concat();
    let report = check(&data);
    let names: Vec<&str> = report.providers_by_bytes().iter().map(|p| p.name()).collect();
    assert_eq!(names, ["big", "tie_a", "tie_b", "small"]);
}

#[test]
fn any_truncation_or_bit_flip_is_handled_without_panic() {
    let long = packet(5000);
    let inputs = [
        trace(&[
            initialization(),
            perfetto_blob(&long[..4096]),
            perfetto_blob(&long[4096..]),
            buffer_full(7),
            provider_section(9),
            named_perfetto_blob(&packet(20), b"perfetto", false),
        ]),
        trace(&[[header(15, 3, 0), vec![0; 16]].concat(), perfetto_blob(&packet(5))]),
    ];
    let check_invariants = |data: &[u8]| {
        let report = check(data);
        assert_eq!(report.file_bytes(), data.len() as u64);
        assert!(report.parsed_bytes() <= report.file_bytes());
        assert!(report.perfetto().dropped_blobs() <= report.perfetto().malformed_blobs());
        assert!(report.perfetto().corrupt_offsets().len() <= MAX_LISTED_OFFSETS);
        assert_eq!(report.verdict() == Verdict::Clean, report.reasons().is_empty());
        serde_json::from_str::<Value>(&to_json_string(&report)).unwrap();
    };
    for data in &inputs {
        for len in 0..=data.len() {
            check_invariants(&data[..len]);
        }
        // Flip each bit of the first 256 bytes, which hold the headers of
        // the first records.
        for byte in 0..data.len().min(256) {
            for bit in 0..8 {
                let mut flipped = data.clone();
                flipped[byte] ^= 1 << bit;
                check_invariants(&flipped);
            }
        }
    }
}
