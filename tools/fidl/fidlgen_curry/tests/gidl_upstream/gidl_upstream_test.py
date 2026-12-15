#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Dual Rust + Lean `tcb/fidl` upstream FIDL GIDL conformance test suite (all 29 files).

Runs all 1,100 test vectors parsed from the 29 vendored upstream Fuchsia `.gidl` files
plus targeted RFC-0138 / RFC-0028 / RFC-0120 / OOL-depth probes against BOTH:
  1. Curry's Lean 4 FIDL TCB (`//sdk/vx/tcb/fidl/` + `//sdk/vx/specs/fidl:encoder`
     via `gidl_upstream_runner`), and
  2. Curry's `#![no_std]` Rust FIDL stack (`vx_fidl_wire`, `vx_fidl_walk`, `vx_fidl`,
     `vx_fidl_persist`, and build-time `fidlgen_curry` coding-table validators +
     full server `DecodeCursor` request bindings + `ConformanceAsyncProxy` event
     decoders + RFC-0120 `unpersist_*` persistence decoders, all with field-by-field
     value comparison and exact attenuated handle-rights checks via
     `libgidl_upstream_host_lib.so`).

Enforces shrink-only debt tracking against `known_debt.json`:
  - FAILS if ANY non-listed vector fails,
  - FAILS if ANY listed `BUG-*` (or `out_of_scope`) vector starts passing without
    being removed from `known_debt.json`,
  - FAILS if `known_debt.json` references any unknown or duplicated vector ID.
"""

import ctypes
import hashlib
import json
import os
import pathlib
import struct
import subprocess
import sys
import tempfile
import unittest
from collections.abc import Mapping, Sequence, Set
from typing import Any


def _resolve_runfile(arg: str) -> str:
    p = pathlib.Path(arg)
    if p.is_file():
        return str(p)
    rf = os.environ.get("RUNFILES_DIR")
    if rf:
        cand = pathlib.Path(rf) / "_main" / arg
        if cand.is_file():
            return str(cand)
    return arg


_EXPECTED_29_GIDL_FILES = (
    "aliases.gidl",
    "alignment.gidl",
    "bits_flexible.gidl",
    "bits_strict.gidl",
    "bool.gidl",
    "conformance.gidl",
    "empty_struct.gidl",
    "enums_flexible.gidl",
    "enums_strict.gidl",
    "float.gidl",
    "golden.gidl",
    "handles.gidl",
    "integer.gidl",
    "memcpy_compatibility.gidl",
    "nonzero.gidl",
    "padding.gidl",
    "ported_from_walker_handles.gidl",
    "ported_from_walker_strings.gidl",
    "ported_from_walker_vectors.gidl",
    "protocol_endpoints.gidl",
    "recursive_depth.gidl",
    "recursive_types.gidl",
    "strings.gidl",
    "strings_utf8.gen.gidl",
    "tables.gidl",
    "transformer1.gidl",
    "transformer2.gidl",
    "union.gidl",
    "vectors.gidl",
)

# Representative subset covered by the handwritten Rust encode-disposition harness (`encode_binding`).
# Note: `test_rust_bindings_conformance` (decode + field-by-field value check + exact rights check)
# executes over ALL conformance types with zero type filter!
_ENCODE_HARNESS_TYPES = frozenset(
    {
        "EmptyValueTableThenHandle",
        "EventWithDefaultRights",
        "EventWithReducedRights",
        "FlexibleValueUnionSandwich",
        "FlexibleValueUnionThenResourceHandle",
        "GoldenHandleBasicRightsStruct",
        "GoldenTableStruct",
        "MultipleHandleSubtypes",
        "SingleHandle",
        "SingleOptionalHandle",
        "StructOfEmptyFlexibleUnion",
        "StructOfEndpoints",
        "StructOfInlineOnlyFlexibleUnion",
        "StructOfSimpleTable",
        "StructOfTableWith64Ordinals",
        "TestFlexibleUnionInStruct",
        "TestOptionalFlexibleUnionInStruct",
        "TestStrictUnionInStruct",
        "TestUnionInTable",
        "ValueTableThenResourceTable",
    }
)

_RFC0120_V2_WIRE_METADATA = b"\x00\x01\x02\x00\x00\x00\x00\x00"

_LIB = None
_RUNNER_BIN = ""
_VECTORS_PATH = ""
_DEBT_PATH = ""
_VECTORS: Sequence[Mapping[str, Any]] = ()
_DEBT: Mapping[str, Any] = {}


def _method_ordinal(type_short_name: str) -> int:
    h = hashlib.sha256(
        f"test.conformance/Conformance.Check{type_short_name}".encode()
    ).digest()
    val = int.from_bytes(h[:8], "little") & 0x7FFF_FFFF_FFFF_FFFF
    return val if val != 0 else 1


def _event_ordinal(type_short_name: str) -> int:
    h = hashlib.sha256(
        f"test.conformance/Conformance.On{type_short_name}".encode()
    ).digest()
    val = int.from_bytes(h[:8], "little") & 0x7FFF_FFFF_FFFF_FFFF
    return val if val != 0 else 1


def _make_v2_header(
    ordinal: int, dyn_flags: int = 0x00, txid: int = 0
) -> bytes:
    return struct.pack("<IBBBBQ", txid, 0x02, 0x00, dyn_flags, 0x01, ordinal)


def _make_aligned_buf_and_handles(msg: bytes, handles: Sequence[Sequence[int]]):
    buf = (ctypes.c_uint64 * ((len(msg) + 7) // 8 + 1))()
    if msg:
        ctypes.memmove(buf, msg, len(msg))
    infos = (ctypes.c_uint32 * (4 * len(handles) + 4))()
    for i, (h, obj_type, rights) in enumerate(handles):
        infos[4 * i + 0] = h
        infos[4 * i + 1] = obj_type
        infos[4 * i + 2] = rights
        infos[4 * i + 3] = 0
    return buf, infos


def _collect_debt_lane(
    lane_keys: Sequence[tuple[str, str]],
) -> dict[str, str]:
    """Collect `vector_id -> category_label` across `(section, subkey)` entries, rejecting duplicates."""
    mapping: dict[str, str] = {}
    for top_section in ("bugs", "out_of_scope"):
        sec = _DEBT.get(top_section, {})
        for cat_name, cat_obj in sec.items():
            for expected_sec, field_name in lane_keys:
                if expected_sec != top_section:
                    continue
                if field_name not in cat_obj:
                    continue
                label = f"{top_section}.{cat_name}.{field_name}"
                for vid in cat_obj[field_name]:
                    if vid in mapping:
                        raise AssertionError(
                            f"duplicate debt ID {vid!r} in {mapping[vid]} and {label}"
                        )
                    mapping[vid] = label
    return mapping


def _assert_shrink_only(
    tc: unittest.TestCase,
    lane_name: str,
    executed_ids: Set[str],
    actual_failures: Mapping[str, str],
    expected_debt: Mapping[str, str],
):
    unknown_ids = sorted(set(expected_debt.keys()) - executed_ids)
    unexpected_failures = sorted(
        set(actual_failures.keys()) - set(expected_debt.keys())
    )
    stale_debt = sorted(set(expected_debt.keys()) - set(actual_failures.keys()))

    errors: list[str] = []
    if unknown_ids:
        errors.append(
            f"[{lane_name}] {len(unknown_ids)} unknown ID(s) in known_debt.json "
            f"(not executed): {unknown_ids[:15]}"
        )
    if unexpected_failures:
        sample = [
            f"  {vid}: {actual_failures[vid]}"
            for vid in unexpected_failures[:25]
        ]
        errors.append(
            f"[{lane_name}] {len(unexpected_failures)} UNLISTED failure(s):\n"
            + "\n".join(sample)
        )
    if stale_debt:
        sample = [f"  {vid} ({expected_debt[vid]})" for vid in stale_debt[:25]]
        errors.append(
            f"[{lane_name}] {len(stale_debt)} STALE debt entry(ies) now PASSING "
            f"(shrink-only ratchet: remove from known_debt.json!):\n"
            + "\n".join(sample)
        )
    if errors:
        tc.fail("\n\n".join(errors))


class GidlUpstreamConformanceTest(unittest.TestCase):
    def test_all_29_gidl_files_and_hygiene(self):
        seen_files = tuple(sorted({v["file"] for v in _VECTORS}))
        self.assertSequenceEqual(
            seen_files,
            _EXPECTED_29_GIDL_FILES,
            "all 29 upstream Fuchsia .gidl files must be parsed",
        )
        self.assertEqual(
            len(_VECTORS), 1100, "expected all 1,100 upstream GIDL vectors"
        )

        # Verify required BUG and TCB unknown-envelope categories exist in known_debt.json.
        for bug_id in ("BUG-R5", "BUG-R6", "BUG-R10", "BUG-R11", "BUG-T7"):
            self.assertIn(
                bug_id,
                _DEBT["bugs"],
                f"missing {bug_id} section in known_debt.json",
            )
        self.assertIn(
            "tcb_preserves_unknown_envelopes",
            _DEBT["out_of_scope"],
            "missing tcb_preserves_unknown_envelopes in known_debt.json",
        )
        self.assertNotIn(
            "gidl_decode_meta_expr",
            _DEBT["out_of_scope"],
            "retired gidl_decode_meta_expr must not remain in known_debt.json",
        )

        # Hygiene: zero workstation-local paths.
        sep = "/"
        forbidden = (
            sep + "usr" + sep + "local" + sep,
            sep + "home" + sep,
            sep + "Users" + sep,
        )
        for path in (_DEBT_PATH, _VECTORS_PATH):
            with open(path) as f:
                raw = f.read()
            for bad in forbidden:
                self.assertNotIn(
                    bad, raw, f"workstation path {bad!r} leaked into {path}"
                )

    def test_lean_tcb_fidl_conformance(self):
        with tempfile.NamedTemporaryFile(suffix=".json", delete=False) as tf:
            report_path = tf.name
        try:
            proc = subprocess.run(
                [_RUNNER_BIN, _VECTORS_PATH, report_path],
                capture_output=True,
                text=True,
                check=False,
            )
            if proc.returncode != 0:
                self.fail(
                    f"Lean gidl_upstream_runner exited {proc.returncode}:\n"
                    f"{proc.stdout}\n{proc.stderr}"
                )
            with open(report_path) as f:
                report = json.load(f)
        finally:
            if os.path.exists(report_path):
                os.unlink(report_path)

        all_entries = (
            report["vectors"]
            + report["rfc0138_dynamic_flags"]
            + report["tcb_is_resource"]
        )
        executed = {e["id"] for e in all_entries}
        actual_failures = {
            e["id"]: e["detail"] for e in all_entries if not e["ok"]
        }
        expected_debt = _collect_debt_lane(
            [
                ("bugs", "lean"),
                ("bugs", "lean_float"),
                ("bugs", "lean_ool_depth"),
                ("bugs", "lean_is_resource"),
                ("bugs", "lean_handle_rights_attenuation"),
                ("bugs", "lean_handle_dispositions"),
                ("out_of_scope", "lean"),
            ]
        )
        _assert_shrink_only(
            self, "lean_tcb_fidl", executed, actual_failures, expected_debt
        )

        passed = len(all_entries) - len(actual_failures)
        print(
            f"PASS [lean_tcb_fidl]: {passed}/{len(all_entries)} passing, "
            f"{len(actual_failures)} accounted in shrink-only known_debt.json"
        )

    def test_rust_coding_table_conformance(self):
        assert _LIB is not None
        executed: set[str] = set()
        actual_failures: dict[str, str] = {}

        for v in _VECTORS:
            if v["kind"] not in ("success", "decode_success", "decode_failure"):
                continue
            vid = v["id"]
            executed.add(vid)
            want = 1 if v["kind"] in ("success", "decode_success") else 0
            msg = _make_v2_header(v["ordinal"]) + bytes.fromhex(v["bytes"])
            buf, infos = _make_aligned_buf_and_handles(msg, v["handles"])
            got_disp = _LIB.gidl_upstream_validate_request(
                ctypes.addressof(buf),
                len(msg),
                ctypes.addressof(infos),
                len(v["handles"]),
            )
            got_byord = _LIB.gidl_upstream_validate_by_ordinal(
                v["ordinal"],
                ctypes.addressof(buf),
                len(msg),
                ctypes.addressof(infos),
                len(v["handles"]),
            )
            if got_byord == 2:
                actual_failures[
                    vid
                ] = f"no coding-table validator for type {v['type']}"
            elif got_disp != want or got_byord != want:
                actual_failures[
                    vid
                ] = f"got_disp={got_disp} got_byord={got_byord} want={want} err={v['gidl_err']}"

        # Targeted BUG-R11 probes: present empty string/vector at ool_depth == 32 (0 OOL bytes).
        probe_empty_str_id = "bug_r11::empty_present_string_at_ool_depth_32"
        body_empty_str_d32 = (b"\xff" * 8 + b"\x00" * 16) * 32 + (
            b"\x00" * 8 + struct.pack("<QQ", 0, 0xFFFF_FFFF_FFFF_FFFF)
        )
        msg1 = (
            _make_v2_header(
                _method_ordinal("RecursiveOptionalStructWithString")
            )
            + body_empty_str_d32
        )
        buf1, infos1 = _make_aligned_buf_and_handles(msg1, [])
        executed.add(probe_empty_str_id)
        if (
            _LIB.gidl_upstream_validate_request(
                ctypes.addressof(buf1), len(msg1), ctypes.addressof(infos1), 0
            )
            != 1
        ):
            actual_failures[
                probe_empty_str_id
            ] = "vx_fidl_walk rejected empty present string at ool_depth=32"

        probe_empty_vec_id = "bug_r11::empty_present_vector_at_ool_depth_32"
        body_empty_vec_d32 = struct.pack(
            "<QQ", 1, 0xFFFF_FFFF_FFFF_FFFF
        ) * 32 + struct.pack("<QQ", 0, 0xFFFF_FFFF_FFFF_FFFF)
        msg2 = (
            _make_v2_header(_method_ordinal("RecursiveVectorStruct"))
            + body_empty_vec_d32
        )
        buf2, infos2 = _make_aligned_buf_and_handles(msg2, [])
        executed.add(probe_empty_vec_id)
        if (
            _LIB.gidl_upstream_validate_request(
                ctypes.addressof(buf2), len(msg2), ctypes.addressof(infos2), 0
            )
            != 1
        ):
            actual_failures[
                probe_empty_vec_id
            ] = "vx_fidl_walk rejected empty present vector at ool_depth=32"

        expected_debt = _collect_debt_lane(
            [
                ("bugs", "rust_coding_table"),
                ("out_of_scope", "rust_coding_table"),
            ]
        )
        _assert_shrink_only(
            self, "rust_coding_table", executed, actual_failures, expected_debt
        )

        passed = len(executed) - len(actual_failures)
        print(
            f"PASS [rust_coding_table]: {passed}/{len(executed)} passing, "
            f"{len(actual_failures)} accounted in shrink-only known_debt.json"
        )

    def test_rust_bindings_conformance(self):
        assert _LIB is not None
        executed: set[str] = set()
        actual_failures: dict[str, str] = {}
        attenuation_vectors_seen = 0

        for idx, v in enumerate(_VECTORS):
            if v["kind"] not in ("success", "decode_success", "decode_failure"):
                continue
            vid = v["id"]
            executed.add(vid)
            want = 1 if v["kind"] in ("success", "decode_success") else 0
            if want == 1 and v["meta"]["needs_rights_attenuation"]:
                attenuation_vectors_seen += 1

            msg = _make_v2_header(v["ordinal"]) + bytes.fromhex(v["bytes"])
            buf, infos = _make_aligned_buf_and_handles(msg, v["handles"])
            _LIB.gidl_upstream_log_reset()
            got = _LIB.gidl_upstream_decode_and_verify_binding(
                idx,
                ctypes.addressof(buf),
                len(msg),
                ctypes.addressof(infos),
                len(v["handles"]),
            )
            rep_cnt = _LIB.gidl_upstream_replace_count()
            val_mismatch = _LIB.gidl_upstream_last_verify_mismatch()
            if got != want:
                reason = (
                    "decoded value mismatch against GIDL expected value"
                    if val_mismatch != 0
                    else "decode_conformance_request"
                )
                actual_failures[vid] = (
                    f"{reason} got={got} want={want} "
                    f"handles={len(v['handles'])} err={v['gidl_err']}"
                )
            elif want == 1:
                got_replacements = [
                    [
                        _LIB.gidl_upstream_replace_entry_handle(i),
                        _LIB.gidl_upstream_replace_entry_rights(i),
                    ]
                    for i in range(rep_cnt)
                ]
                want_replacements = v["meta"].get(
                    "expected_attenuated_handles", []
                )
                if got_replacements != want_replacements:
                    actual_failures[vid] = (
                        f"zx_handle_replace log mismatch: got {got_replacements}, "
                        f"want {want_replacements}"
                    )

        self.assertEqual(
            attenuation_vectors_seen,
            6,
            "expected all 6 upstream RFC-0028 rights-attenuation decode vectors to run",
        )
        expected_debt = _collect_debt_lane(
            [
                ("bugs", "rust_bindings"),
                ("out_of_scope", "rust_bindings"),
            ]
        )
        _assert_shrink_only(
            self, "rust_bindings", executed, actual_failures, expected_debt
        )

        passed = len(executed) - len(actual_failures)
        print(
            f"PASS [rust_bindings]: {passed}/{len(executed)} passing across ALL conformance types "
            f"(field-by-field value check + exact zx_handle_replace rights check), "
            f"{len(actual_failures)} accounted in shrink-only known_debt.json"
        )

    def test_rust_persist_conformance(self):
        assert _LIB is not None
        executed: set[str] = set()
        actual_failures: dict[str, str] = {}

        for idx, v in enumerate(_VECTORS):
            if v["kind"] not in ("success", "decode_success", "decode_failure"):
                continue
            if v["handles"]:
                continue

            persisted = _RFC0120_V2_WIRE_METADATA + bytes.fromhex(v["bytes"])
            buf, _ = _make_aligned_buf_and_handles(persisted, ())
            type_ord = _method_ordinal(v["type"])
            got_byord = _LIB.gidl_upstream_unpersist_by_type_ord(
                type_ord, ctypes.addressof(buf), len(persisted)
            )
            if got_byord == 2:
                continue

            vid = v["id"]
            executed.add(vid)
            want = 1 if v["kind"] in ("success", "decode_success") else 0
            _LIB.gidl_upstream_log_reset()
            got_verify = _LIB.gidl_upstream_unpersist_and_verify(
                idx, ctypes.addressof(buf), len(persisted)
            )
            val_mismatch = _LIB.gidl_upstream_last_verify_mismatch()
            if got_byord != want or got_verify != want:
                reason = (
                    "unpersisted value mismatch against GIDL expected value"
                    if val_mismatch != 0
                    else f"unpersist_{v['type']}"
                )
                actual_failures[vid] = (
                    f"{reason} got_byord={got_byord} got_verify={got_verify} "
                    f"want={want} err={v['gidl_err']}"
                )

        # Negative RFC-0120 WireMetadata header probes on `EmptyStruct` (8B body).
        empty_body = b"\x00" * 8
        empty_ord = _method_ordinal("EmptyStruct")
        for bad_hdr in (
            b"\x01\x01\x02\x00\x00\x00\x00\x00",  # non-zero disambiguator
            b"\x00\x02\x02\x00\x00\x00\x00\x00",  # invalid magic number
            b"\x00\x01\x00\x00\x00\x00\x00\x00",  # missing V2 wire-format flag
            b"\x00\x01\x02\x00\x01\x00\x00\x00",  # non-zero reserved byte
        ):
            bad_msg = bad_hdr + empty_body
            bad_buf, _ = _make_aligned_buf_and_handles(bad_msg, ())
            self.assertEqual(
                _LIB.gidl_upstream_unpersist_by_type_ord(
                    empty_ord, ctypes.addressof(bad_buf), len(bad_msg)
                ),
                0,
                f"unpersist_empty_struct must reject malformed RFC-0120 header {bad_hdr.hex()}",
            )

        self.assertEqual(
            len(executed),
            _LIB.gidl_upstream_expected_persist_count(),
            "executed rust_persist vector count must exactly match IR-derived persistable count",
        )
        expected_debt = _collect_debt_lane(
            [
                ("bugs", "rust_persist"),
                ("out_of_scope", "rust_persist"),
            ]
        )
        _assert_shrink_only(
            self, "rust_persist", executed, actual_failures, expected_debt
        )

        passed = len(executed) - len(actual_failures)
        print(
            f"PASS [rust_persist]: {passed}/{len(executed)} passing "
            f"(RFC-0120 WireMetadata + field-by-field value check incl. flexible enums/bits), "
            f"{len(actual_failures)} accounted in shrink-only known_debt.json"
        )

    def test_rust_async_client_event_conformance(self):
        assert _LIB is not None
        executed: set[str] = set()
        actual_failures: dict[str, str] = {}
        typed_vectors_seen = 0
        typed_attenuation_seen = 0

        for idx, v in enumerate(_VECTORS):
            if v["kind"] not in ("success", "decode_success", "decode_failure"):
                continue
            ev_ord = _event_ordinal(v["rust_type"])
            msg = _make_v2_header(ev_ord) + bytes.fromhex(v["bytes"])
            buf, infos = _make_aligned_buf_and_handles(msg, v["handles"])
            _LIB.gidl_upstream_log_reset()
            got = _LIB.gidl_upstream_decode_and_verify_event(
                idx,
                ctypes.addressof(buf),
                len(msg),
                ctypes.addressof(infos),
                len(v["handles"]),
            )
            if got == 2:
                continue

            vid = v["id"]
            executed.add(vid)
            want = 1 if v["kind"] in ("success", "decode_success") else 0
            if got == 3:
                actual_failures[
                    vid
                ] = f"no ConformanceAsyncProxy event decoder for type {v['type']}"
                continue

            is_typed = _LIB.gidl_upstream_last_event_was_typed()
            rep_cnt = _LIB.gidl_upstream_replace_count()
            val_mismatch = _LIB.gidl_upstream_last_verify_mismatch()
            if got != want:
                reason = (
                    "decoded event value mismatch against GIDL expected value"
                    if val_mismatch != 0
                    else f"ConformanceAsyncProxy::decode_on_{v['rust_type']}_event"
                )
                actual_failures[vid] = (
                    f"{reason} got={got} want={want} "
                    f"handles={len(v['handles'])} err={v['gidl_err']}"
                )
            elif want == 1:
                typed_vectors_seen += int(is_typed)
                got_replacements = [
                    [
                        _LIB.gidl_upstream_replace_entry_handle(i),
                        _LIB.gidl_upstream_replace_entry_rights(i),
                    ]
                    for i in range(rep_cnt)
                ]
                want_replacements: list[list[int]] = []
                if is_typed != 0:
                    if v["meta"]["needs_rights_attenuation"]:
                        typed_attenuation_seen += 1
                    want_replacements = list(
                        v["meta"].get("expected_attenuated_handles", [])
                    )
                if got_replacements != want_replacements:
                    actual_failures[vid] = (
                        f"event zx_handle_replace log mismatch (typed={is_typed}): "
                        f"got {got_replacements}, want {want_replacements}"
                    )

        # Negative event header checks: non-zero txid or request ordinal on an event must fail.
        empty_ev_ord = _event_ordinal("GidlWrapEmptyStruct")
        empty_req_ord = _method_ordinal("GidlWrapEmptyStruct")
        bad_txid_msg = _make_v2_header(empty_ev_ord, txid=1) + (b"\x00" * 8)
        bad_txid_buf, bad_txid_hs = _make_aligned_buf_and_handles(
            bad_txid_msg, ()
        )
        self.assertEqual(
            _LIB.gidl_upstream_decode_event_by_ordinal(
                empty_ev_ord,
                ctypes.addressof(bad_txid_buf),
                len(bad_txid_msg),
                ctypes.addressof(bad_txid_hs),
                0,
            ),
            0,
            "decode_on_*_event must reject non-zero txid",
        )
        wrong_ord_msg = _make_v2_header(empty_req_ord, txid=0) + (b"\x00" * 8)
        wrong_ord_buf, wrong_ord_hs = _make_aligned_buf_and_handles(
            wrong_ord_msg, ()
        )
        self.assertEqual(
            _LIB.gidl_upstream_decode_event_by_ordinal(
                empty_ev_ord,
                ctypes.addressof(wrong_ord_buf),
                len(wrong_ord_msg),
                ctypes.addressof(wrong_ord_hs),
                0,
            ),
            0,
            "decode_on_*_event must reject mismatched header ordinal",
        )

        self.assertGreaterEqual(
            len(executed),
            900,
            "expected >= 900 upstream GIDL vectors to run through ConformanceAsyncProxy::decode_on_*_event",
        )
        self.assertEqual(
            typed_vectors_seen,
            _LIB.gidl_upstream_expected_typed_events_count(),
            "typed decode_on_*_event vector count must exactly match IR-derived count",
        )
        self.assertEqual(
            typed_attenuation_seen,
            2,
            "expected both direct-field RFC-0028 rights-attenuation vectors to run typed decode_on_*_event",
        )
        expected_debt = _collect_debt_lane(
            [
                ("bugs", "rust_async_client"),
                ("out_of_scope", "rust_async_client"),
            ]
        )
        _assert_shrink_only(
            self,
            "rust_async_client",
            executed,
            actual_failures,
            expected_debt,
        )

        passed = len(executed) - len(actual_failures)
        print(
            f"PASS [rust_async_client]: {passed}/{len(executed)} passing "
            f"({typed_vectors_seen} typed field-by-field + attenuated rights checks), "
            f"{len(actual_failures)} accounted in shrink-only known_debt.json"
        )

    def test_rust_bindings_encode_conformance(self):
        assert _LIB is not None
        executed: set[str] = set()
        actual_failures: dict[str, str] = {}

        out_cap = 4096
        out_disp_cap = 16
        out_buf = (ctypes.c_uint8 * out_cap)()
        out_len = ctypes.c_size_t(0)
        out_disps = (ctypes.c_uint32 * (3 * out_disp_cap))()
        out_disp_len = ctypes.c_size_t(0)

        for idx, v in enumerate(_VECTORS):
            if v["type"] not in _ENCODE_HARNESS_TYPES:
                continue
            if v["kind"] not in ("success", "encode_success", "encode_failure"):
                continue
            allow = v.get("bindings_allowlist")
            deny = v.get("bindings_denylist") or []
            if not (
                (allow is None or "rust" in allow) and ("rust" not in deny)
            ):
                continue

            vid = v["id"]
            executed.add(vid)
            want = 1 if v["kind"] in ("success", "encode_success") else 0
            _LIB.gidl_upstream_log_reset()
            got = _LIB.gidl_upstream_encode_binding(
                idx,
                ctypes.addressof(out_buf),
                out_cap,
                ctypes.byref(out_len),
                ctypes.addressof(out_disps),
                out_disp_cap,
                ctypes.byref(out_disp_len),
            )
            if got == 2:
                actual_failures[
                    vid
                ] = f"missing Rust encode harness arm for {v['type']}"
            elif got != want:
                actual_failures[
                    vid
                ] = f"encode_binding got={got} want={want} err={v['gidl_err']}"
            elif want == 1:
                got_bytes = bytes(out_buf[: out_len.value])
                want_bytes = bytes.fromhex(v["bytes"])
                got_disps = [
                    [
                        out_disps[3 * i],
                        out_disps[3 * i + 1],
                        out_disps[3 * i + 2],
                    ]
                    for i in range(out_disp_len.value)
                ]
                want_disps = v["expected_encode_dispositions"]
                if got_bytes != want_bytes:
                    actual_failures[vid] = (
                        f"encode_binding byte mismatch: got {got_bytes.hex()} ({len(got_bytes)}B), "
                        f"want {want_bytes.hex()} ({len(want_bytes)}B)"
                    )
                elif got_disps != want_disps:
                    actual_failures[
                        vid
                    ] = f"encode_binding handle disposition mismatch: got {got_disps}, want {want_disps}"

        self.assertGreaterEqual(
            len(executed),
            30,
            "expected all 30 Rust-applicable encode harness vectors to run",
        )
        _assert_shrink_only(
            self, "rust_bindings_encode", executed, actual_failures, {}
        )

        passed = len(executed) - len(actual_failures)
        print(
            f"PASS [rust_bindings_encode]: {passed}/{len(executed)} passing "
            f"(0 debt, exact wire bytes + RFC-0028 handle dispositions)"
        )

    def test_rust_rfc0138_and_write_etc_probes(self):
        assert _LIB is not None
        executed: set[str] = set()
        actual_failures: dict[str, str] = {}

        # BUG-R5: RFC-0138 dynamic_flags probes on vx_fidl_wire::check_header_with_flags.
        ord_test = 0x123456789ABCDEF0
        for probe_id, dyn in (
            (
                "rfc0138::dynamic_flags::strict_method_accepts_flexible_flag",
                0x80,
            ),
            ("rfc0138::dynamic_flags::known_ordinal_ignores_unknown_bit", 0x01),
        ):
            executed.add(probe_id)
            hdr = _make_v2_header(ord_test, dyn_flags=dyn)
            buf, _ = _make_aligned_buf_and_handles(hdr, [])
            got = _LIB.gidl_upstream_check_header_rfc0138(
                ctypes.addressof(buf), len(hdr), ord_test, 0
            )
            if got != 1:
                actual_failures[
                    probe_id
                ] = f"check_header_with_flags rejected dynamic_flags=0x{dyn:02x} on known strict ordinal"

        # BUG-R6: AsyncProxy handle write_etc probes (RFC-0028 handle dispositions).
        for probe_id, kind in (
            (
                "handles::encode_success::EncodeHandleTypeAndRightsComeFromFIDL",
                0,
            ),
            ("golden::encode_success::GoldenHandleBasicRightsStruct", 1),
        ):
            executed.add(probe_id)
            rc = _LIB.gidl_upstream_encode_handle_disp_probe(kind, 0x100)
            wk = _LIB.gidl_upstream_write_kind()
            if rc != 0 or wk != 2:
                actual_failures[
                    probe_id
                ] = f"AsyncProxy send used write_kind={wk} (1=zx_channel_write, want 2=zx_channel_write_etc), rc={rc}"

        expected_debt = _collect_debt_lane(
            [
                ("bugs", "rust"),
                ("bugs", "rust_write_etc"),
            ]
        )
        _assert_shrink_only(
            self,
            "rust_rfc0138_and_write_etc",
            executed,
            actual_failures,
            expected_debt,
        )

        passed = len(executed) - len(actual_failures)
        print(
            f"PASS [rust_rfc0138_and_write_etc]: {passed}/{len(executed)} passing, "
            f"{len(actual_failures)} accounted in shrink-only known_debt.json"
        )

    def test_shrink_only_ratchet_enforces_both_directions(self):
        # 1. Unlisted failure must fail CI.
        with self.assertRaises(AssertionError):
            _assert_shrink_only(
                self,
                "synthetic",
                {"a", "b"},
                {"a": "failed"},
                {},
            )
        # 2. Stale BUG-* debt that now passes must fail CI.
        with self.assertRaises(AssertionError):
            _assert_shrink_only(
                self,
                "synthetic",
                {"a", "b"},
                {},
                {"a": "bugs.BUG-R10.rust_bindings"},
            )
        # 3. Unknown debt ID not in executed set must fail CI.
        with self.assertRaises(AssertionError):
            _assert_shrink_only(
                self,
                "synthetic",
                {"a"},
                {},
                {"ghost": "bugs.BUG-R11.rust_coding_table"},
            )


def _configure_ctypes(lib: ctypes.CDLL):
    lib.gidl_upstream_validate_request.restype = ctypes.c_uint32
    lib.gidl_upstream_validate_request.argtypes = [
        ctypes.c_void_p,
        ctypes.c_size_t,
        ctypes.c_void_p,
        ctypes.c_size_t,
    ]
    lib.gidl_upstream_validate_by_ordinal.restype = ctypes.c_uint32
    lib.gidl_upstream_validate_by_ordinal.argtypes = [
        ctypes.c_uint64,
        ctypes.c_void_p,
        ctypes.c_size_t,
        ctypes.c_void_p,
        ctypes.c_size_t,
    ]
    lib.gidl_upstream_decode_binding.restype = ctypes.c_uint32
    lib.gidl_upstream_decode_binding.argtypes = [
        ctypes.c_void_p,
        ctypes.c_size_t,
        ctypes.c_void_p,
        ctypes.c_size_t,
    ]
    lib.gidl_upstream_decode_and_verify_binding.restype = ctypes.c_uint32
    lib.gidl_upstream_decode_and_verify_binding.argtypes = [
        ctypes.c_uint32,
        ctypes.c_void_p,
        ctypes.c_size_t,
        ctypes.c_void_p,
        ctypes.c_size_t,
    ]
    lib.gidl_upstream_unpersist_by_type_ord.restype = ctypes.c_uint32
    lib.gidl_upstream_unpersist_by_type_ord.argtypes = [
        ctypes.c_uint64,
        ctypes.c_void_p,
        ctypes.c_size_t,
    ]
    lib.gidl_upstream_unpersist_and_verify.restype = ctypes.c_uint32
    lib.gidl_upstream_unpersist_and_verify.argtypes = [
        ctypes.c_uint32,
        ctypes.c_void_p,
        ctypes.c_size_t,
    ]
    lib.gidl_upstream_decode_event_by_ordinal.restype = ctypes.c_uint32
    lib.gidl_upstream_decode_event_by_ordinal.argtypes = [
        ctypes.c_uint64,
        ctypes.c_void_p,
        ctypes.c_size_t,
        ctypes.c_void_p,
        ctypes.c_size_t,
    ]
    lib.gidl_upstream_decode_and_verify_event.restype = ctypes.c_uint32
    lib.gidl_upstream_decode_and_verify_event.argtypes = [
        ctypes.c_uint32,
        ctypes.c_void_p,
        ctypes.c_size_t,
        ctypes.c_void_p,
        ctypes.c_size_t,
    ]
    lib.gidl_upstream_encode_binding.restype = ctypes.c_uint32
    lib.gidl_upstream_encode_binding.argtypes = [
        ctypes.c_uint32,
        ctypes.c_void_p,
        ctypes.c_size_t,
        ctypes.c_void_p,
        ctypes.c_void_p,
        ctypes.c_size_t,
        ctypes.c_void_p,
    ]
    lib.gidl_upstream_check_header_rfc0138.restype = ctypes.c_uint32
    lib.gidl_upstream_check_header_rfc0138.argtypes = [
        ctypes.c_void_p,
        ctypes.c_size_t,
        ctypes.c_uint64,
        ctypes.c_uint32,
    ]
    lib.gidl_upstream_encode_handle_disp_probe.restype = ctypes.c_int32
    lib.gidl_upstream_encode_handle_disp_probe.argtypes = [
        ctypes.c_uint32,
        ctypes.c_uint32,
    ]
    lib.gidl_upstream_log_reset.restype = None
    lib.gidl_upstream_last_verify_mismatch.restype = ctypes.c_uint32
    lib.gidl_upstream_last_event_was_typed.restype = ctypes.c_uint32
    lib.gidl_upstream_expected_persist_count.restype = ctypes.c_uint32
    lib.gidl_upstream_expected_typed_events_count.restype = ctypes.c_uint32
    lib.gidl_upstream_replace_count.restype = ctypes.c_uint32
    lib.gidl_upstream_replace_entry_handle.restype = ctypes.c_uint32
    lib.gidl_upstream_replace_entry_handle.argtypes = [ctypes.c_uint32]
    lib.gidl_upstream_replace_entry_rights.restype = ctypes.c_uint32
    lib.gidl_upstream_replace_entry_rights.argtypes = [ctypes.c_uint32]
    lib.gidl_upstream_write_kind.restype = ctypes.c_uint32


def main(argv: Sequence[str] | None = None) -> int:
    global _LIB, _RUNNER_BIN, _VECTORS_PATH, _DEBT_PATH, _VECTORS, _DEBT
    args = sys.argv[1:] if argv is None else list(argv)
    loaded_lib = ctypes.CDLL(_resolve_runfile(args[0]))
    _configure_ctypes(loaded_lib)
    _LIB = loaded_lib
    _RUNNER_BIN = _resolve_runfile(args[1])
    _VECTORS_PATH = _resolve_runfile(args[2])
    _DEBT_PATH = _resolve_runfile(args[3])
    with open(_VECTORS_PATH) as f:
        _VECTORS = tuple(json.load(f))
    with open(_DEBT_PATH) as f:
        _DEBT = json.load(f)
    prog = unittest.main(module=__name__, argv=[sys.argv[0]], exit=False)
    return 0 if prog.result.wasSuccessful() else 1


if __name__ == "__main__":
    raise SystemExit(main())
