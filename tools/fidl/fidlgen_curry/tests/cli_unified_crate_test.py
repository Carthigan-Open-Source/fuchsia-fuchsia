#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Focused CLI integration tests for `--out-dir --emit unified-rs --facets ...`.

Exercises `//tools/fidl/fidlgen_curry:fidlgen_curry` unified Rust crate assembly:
1. Real-IR `echo.fidl.json` with `--out-dir --emit unified-rs --facets server,async_client,sync_client`,
   including automatic dependency closure (`types`, `coding_table`), determinism, `discoverables`
   wiring, `#![no_std]`/`#![forbid(unsafe_code)]`, and `manifest.json` path/facets/symbols checks.
2. Default `--facets` (omitted), `--emit=unified_rs` underscore alias, cross-spelling deduplication,
   `--fidl-crate-name` override, single-facet closures (`server`, `async-client`), and combined
   multi-artifact `--emit schema,coding-table-rs,unified-rs`.
3. Real-IR `fuchsia.component.decl.fidl.json` with `--facets persist` and `--facets types,persist`.
4. Architecture-neutrality (`--arch x86_64`, `--arch riscv64`) without `--namespace`/`--crate-name`.
5. Fail-closed CLI diagnostics (incompatible protocol+persist mixes, unknown/empty `--facets`,
   `--facets` without `--out-dir` or `--emit unified-rs`, conflicting `--coding-table-sym`).
"""

import argparse
import json
import os
import pathlib
import re
import subprocess
import sys
import tempfile
from collections.abc import Mapping, Sequence
from typing import Any


def _resolve_runfile(p: pathlib.Path) -> pathlib.Path:
    if p.is_file():
        return p
    rf = os.environ.get("RUNFILES_DIR")
    if rf:
        cand = pathlib.Path(rf) / "_main" / p
        if cand.is_file():
            return cand
    return p


def _run_cli(
    tool: pathlib.Path, args: Sequence[str]
) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [str(tool), *args],
        text=True,
        capture_output=True,
        check=False,
    )


def _assert_ok(proc: subprocess.CompletedProcess[str], label: str):
    if proc.returncode != 0:
        raise AssertionError(
            f"{label} failed (rc={proc.returncode}):\nstdout:\n{proc.stdout}\nstderr:\n{proc.stderr}"
        )


def _assert_err(
    proc: subprocess.CompletedProcess[str], expected_substr: str, label: str
):
    if proc.returncode == 0:
        raise AssertionError(
            f"{label} unexpectedly succeeded (expected error containing {expected_substr!r})"
        )
    combined = proc.stdout + "\n" + proc.stderr
    if expected_substr not in combined:
        raise AssertionError(
            f"{label} failed with unexpected output (expected {expected_substr!r}):\n{combined}"
        )


def _assert_unified_manifest_symbols_declared(
    out_dir: pathlib.Path, manifest: Mapping[str, Any]
):
    """Verify every artifact exists, has non-empty unique symbols, and declares every listed item."""
    top_level_pub_re = re.compile(
        r"^pub\s+(?:(?:const|unsafe)\s+)?(?:struct|enum|type|const|static(?:\s+mut)?|fn|mod)\s+"
        r"((?:r#)?[A-Za-z_][A-Za-z0-9_]*)\b",
        re.MULTILINE,
    )
    for art in manifest["artifacts"]:
        fname = art["file"]
        fpath = out_dir / fname
        assert fpath.is_file(), f"missing artifact {fpath}"
        raw = fpath.read_bytes()
        assert art["bytes"] == len(raw) and len(raw) > 0, art
        src = raw.decode("utf-8")
        syms = art["symbols"]
        assert (
            isinstance(syms, list) and len(syms) > 0
        ), f"empty symbols in {art}"
        assert len(syms) == len(set(syms)), f"duplicate symbols in {art}"
        if fname.endswith(".rs"):
            assert (
                "namespace" not in art
            ), f"unexpected namespace on Rust artifact {art}"
            for sym in syms:
                pat = (
                    rf"^pub\s+(?:(?:const|unsafe)\s+)?"
                    rf"(?:struct|enum|type|const|static(?:\s+mut)?|fn|mod)\s+{re.escape(sym)}\b"
                )
                assert re.search(
                    pat, src, re.MULTILINE
                ), f"{fname} does not declare manifest Rust symbol {sym!r}"
            emitted_pub = set(top_level_pub_re.findall(src))
            manifest_syms = set(syms)
            assert emitted_pub == manifest_syms, (
                f"{fname} top-level pub items mismatch manifest symbols: "
                f"extra_in_src={sorted(emitted_pub - manifest_syms)}, "
                f"missing_from_src={sorted(manifest_syms - emitted_pub)}"
            )
        elif fname.endswith(".lean"):
            ns = art.get("namespace")
            assert (
                isinstance(ns, str) and ns
            ), f"missing namespace for Lean artifact {art}"
            assert f"namespace {ns}" in src, f"{fname} missing 'namespace {ns}'"
            prefix = ns + "."
            for sym in syms:
                assert sym.startswith(
                    prefix
                ), f"symbol {sym!r} does not start with {prefix!r}"
                rel = sym[len(prefix) :]
                leaf = sym.rsplit(".", 1)[-1]
                names_pat = (
                    re.escape(rel)
                    if rel == leaf
                    else rf"(?:{re.escape(rel)}|{re.escape(leaf)})"
                )
                pat = (
                    rf"^\s*(?:noncomputable\s+)?"
                    rf"(?:def|abbrev|structure|inductive|theorem)\s+{names_pat}\b"
                )
                assert re.search(
                    pat, src, re.MULTILINE
                ), f"{fname} does not declare manifest Lean symbol {sym!r}"
        else:
            raise AssertionError(f"unexpected artifact extension: {fname}")


def _assert_no_unsafe_code(rs_src: str, label: str):
    """Ensure the emitted Rust crate forbids unsafe and contains zero `unsafe` blocks/fns."""
    assert (
        "#![forbid(unsafe_code)]" in rs_src
    ), f"{label}: missing #![forbid(unsafe_code)]"
    stripped = rs_src.replace("#![forbid(unsafe_code)]", "")
    assert not re.search(
        r"\bunsafe\b", stripped
    ), f"{label}: unexpected `unsafe` token in Rust output"


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="CLI unified-rs tests for fidlgen_curry."
    )
    parser.add_argument("--tool", required=True, type=pathlib.Path)
    parser.add_argument("--echo-ir", required=True, type=pathlib.Path)
    parser.add_argument("--decl-ir", required=True, type=pathlib.Path)
    parser.add_argument(
        "--decl-dep-ir", action="append", default=[], type=pathlib.Path
    )
    args = parser.parse_args(sys.argv[1:] if argv is None else list(argv))
    args.tool = _resolve_runfile(args.tool)
    args.echo_ir = _resolve_runfile(args.echo_ir)
    args.decl_ir = _resolve_runfile(args.decl_ir)
    decl_dep_irs = tuple(_resolve_runfile(p) for p in args.decl_dep_ir)
    decl_dep_flags = tuple(
        tok for p in decl_dep_irs for tok in ("--dep-ir", str(p))
    )

    for label, p in (
        ("tool", args.tool),
        ("echo-ir", args.echo_ir),
        ("decl-ir", args.decl_ir),
        *tuple((f"decl-dep-ir({d})", d) for d in decl_dep_irs),
    ):
        if not p.is_file():
            print(f"ERROR: missing {label}: {p}", file=sys.stderr)
            return 2

    with tempfile.TemporaryDirectory(
        prefix="fidlgen_unified_cli_test_"
    ) as tmp_str:
        tmp = pathlib.Path(tmp_str)

        # 1. Real-IR `echo.fidl.json`: `--out-dir --emit unified-rs --facets server,async_client,sync_client`
        #    with determinism check + full manifest.json & Rust output validation.
        out_echo1 = tmp / "echo1"
        out_echo2 = tmp / "echo2"
        echo_args = [
            "--ir",
            str(args.echo_ir),
            "--emit",
            "unified-rs",
            "--facets",
            "server,async_client,sync_client",
        ]
        _assert_ok(
            _run_cli(args.tool, ["--out-dir", str(out_echo1), *echo_args]),
            "echo unified-rs run 1",
        )
        _assert_ok(
            _run_cli(args.tool, ["--out-dir", str(out_echo2), *echo_args]),
            "echo unified-rs run 2",
        )

        m1_text = (out_echo1 / "manifest.json").read_text(encoding="utf-8")
        m2_text = (out_echo2 / "manifest.json").read_text(encoding="utf-8")
        assert (
            m1_text == m2_text
        ), "manifest.json is not deterministic across identical runs"

        rs1_bytes = (out_echo1 / "fidl.rs").read_bytes()
        rs2_bytes = (out_echo2 / "fidl.rs").read_bytes()
        assert (
            rs1_bytes == rs2_bytes
        ), "fidl.rs is not deterministic across identical runs"

        echo_manifest = json.loads(m1_text)
        assert echo_manifest["schema_version"] == 1, echo_manifest
        assert (
            echo_manifest["library"] == "fidl.examples.routing.echo"
        ), echo_manifest
        assert echo_manifest["arch"] == "arm64", echo_manifest
        assert (
            echo_manifest["fidl_crate_name"]
            == "fidl_fidl_examples_routing_echo"
        ), echo_manifest
        assert "namespace" not in echo_manifest, echo_manifest
        assert "crate_name" not in echo_manifest, echo_manifest
        assert (
            isinstance(echo_manifest["coding_table_words"], int)
            and echo_manifest["coding_table_words"] > 0
        ), echo_manifest
        assert (
            echo_manifest["coding_table_symbol"] == "CODING_TABLE"
        ), echo_manifest
        assert echo_manifest["protocols"] == [
            "fidl.examples.routing.echo/Echo"
        ], echo_manifest
        assert echo_manifest["emit"] == ["unified_rs"], echo_manifest
        assert len(echo_manifest["artifacts"]) == 1, echo_manifest

        art = echo_manifest["artifacts"][0]
        assert art["kind"] == "unified_rs", art
        assert art["file"] == "fidl.rs", art
        assert art["facets"] == [
            "types",
            "coding_table",
            "server",
            "async_client",
            "sync_client",
        ], art
        _assert_unified_manifest_symbols_declared(out_echo1, echo_manifest)

        for expected_sym in (
            "EchoMarker",
            "ECHO_PROTOCOL_NAME",
            "CODING_TABLE",
            "ECHO_ECHO_STRING_ORDINAL",
            "validate_echo_echo_string_request",
            "validate_echo_echo_string_response",
            "validate_request",
            "validate_response",
            "EchoRequest",
            "EchoEchoStringResponder",
            "decode_echo_request",
            "AsyncResponseFuture",
            "EchoAsyncProxy",
            "EncodedResponse",
            "EchoSynchronousProxy",
        ):
            assert (
                expected_sym in art["symbols"]
            ), f"missing symbol {expected_sym!r} in {art['symbols']}"

        echo_rs = rs1_bytes.decode("utf-8")
        _assert_no_unsafe_code(echo_rs, "echo unified_rs")
        for needle in (
            "#![no_std]",
            "pub use self as wire;",
            "pub struct EchoMarker;",
            "impl ProtocolMarker for EchoMarker",
            "type SynchronousProxy = EchoSynchronousProxy;",
            "impl DiscoverableProtocolMarker for EchoMarker",
            "impl FidlProtocol for EchoMarker",
            "impl AsyncProtocolMarker for EchoMarker",
            "pub static CODING_TABLE:",
            "pub fn decode_echo_request<'a>(",
            "pub struct EchoAsyncProxy",
            "pub struct EchoSynchronousProxy",
            "fn validate_reply(",
            "fn sync_validate_reply(",
        ):
            assert needle in echo_rs, f"echo fidl.rs missing {needle!r}"
        assert echo_rs.count("pub struct EchoMarker;") == 1
        assert echo_rs.count("pub static CODING_TABLE:") == 1
        assert echo_rs.count("pub use self as wire;") == 1

        # 2. Default `--facets` (omitted) + `--emit=unified_rs` alias + cross-spelling dedup
        #    matches explicit full protocol facet bundle byte-for-byte.
        out_default = tmp / "echo_default"
        _assert_ok(
            _run_cli(
                args.tool,
                [
                    "--ir",
                    str(args.echo_ir),
                    f"--out-dir={out_default}",
                    "--emit=unified_rs,unified-rs",
                ],
            ),
            "echo default facets + underscore alias + dedup",
        )
        assert (
            out_default / "fidl.rs"
        ).read_bytes() == rs1_bytes, "default --facets output should match explicit server,async_client,sync_client"
        default_manifest = json.loads(
            (out_default / "manifest.json").read_text(encoding="utf-8")
        )
        assert default_manifest["emit"] == ["unified_rs"], default_manifest
        assert default_manifest["artifacts"][0]["facets"] == [
            "types",
            "coding_table",
            "server",
            "async_client",
            "sync_client",
        ]

        # 2b. `--fidl-crate-name` override + server-only facet closure (`NoSyncProxy`).
        out_srv = tmp / "echo_server_only"
        _assert_ok(
            _run_cli(
                args.tool,
                [
                    "--ir",
                    str(args.echo_ir),
                    "--out-dir",
                    str(out_srv),
                    "--fidl-crate-name",
                    "custom_echo_crate",
                    "--emit",
                    "unified-rs",
                    "--facets=server",
                ],
            ),
            "echo server-only with --fidl-crate-name",
        )
        srv_manifest = json.loads(
            (out_srv / "manifest.json").read_text(encoding="utf-8")
        )
        assert (
            srv_manifest["fidl_crate_name"] == "custom_echo_crate"
        ), srv_manifest
        assert srv_manifest["artifacts"][0]["facets"] == [
            "types",
            "coding_table",
            "server",
        ], srv_manifest
        _assert_unified_manifest_symbols_declared(out_srv, srv_manifest)
        srv_rs = (out_srv / "fidl.rs").read_text(encoding="utf-8")
        _assert_no_unsafe_code(srv_rs, "echo server-only")
        assert "custom_echo_crate" in srv_rs
        assert "type SynchronousProxy = NoSyncProxy;" in srv_rs
        assert "EchoAsyncProxy" not in srv_rs
        assert "EchoSynchronousProxy" not in srv_rs

        # 2c. Kebab-case facet spelling (`--facets async-client`) & repeated `--facets` closure check.
        out_async = tmp / "echo_async_kebab"
        _assert_ok(
            _run_cli(
                args.tool,
                [
                    "--ir",
                    str(args.echo_ir),
                    "--out-dir",
                    str(out_async),
                    "--emit",
                    "unified-rs",
                    "--facets",
                    "async-client",
                ],
            ),
            "echo kebab-case async-client",
        )
        async_manifest = json.loads(
            (out_async / "manifest.json").read_text(encoding="utf-8")
        )
        assert async_manifest["artifacts"][0]["facets"] == [
            "types",
            "coding_table",
            "async_client",
        ], async_manifest
        _assert_unified_manifest_symbols_declared(out_async, async_manifest)
        async_rs = (out_async / "fidl.rs").read_text(encoding="utf-8")
        assert "EchoAsyncProxy" in async_rs
        assert "EchoSynchronousProxy" not in async_rs
        assert "decode_echo_request" not in async_rs

        # 2d. Minimal standalone `--facets types` (no coding table compiled) and `--facets coding_table`.
        out_types = tmp / "echo_types_only"
        _assert_ok(
            _run_cli(
                args.tool,
                [
                    "--ir",
                    str(args.echo_ir),
                    "--out-dir",
                    str(out_types),
                    "--emit",
                    "unified-rs",
                    "--facets",
                    "types",
                ],
            ),
            "echo types-only",
        )
        types_manifest = json.loads(
            (out_types / "manifest.json").read_text(encoding="utf-8")
        )
        assert "coding_table_words" not in types_manifest, types_manifest
        assert "coding_table_symbol" not in types_manifest, types_manifest
        assert types_manifest["artifacts"][0]["facets"] == [
            "types"
        ], types_manifest
        _assert_unified_manifest_symbols_declared(out_types, types_manifest)

        out_ct = tmp / "echo_ct_only"
        _assert_ok(
            _run_cli(
                args.tool,
                [
                    "--ir",
                    str(args.echo_ir),
                    "--out-dir",
                    str(out_ct),
                    "--emit",
                    "unified-rs",
                    "--facets",
                    "coding-table",
                ],
            ),
            "echo coding-table-only",
        )
        ct_manifest = json.loads(
            (out_ct / "manifest.json").read_text(encoding="utf-8")
        )
        assert (
            isinstance(ct_manifest["coding_table_words"], int)
            and ct_manifest["coding_table_words"] > 0
        )
        assert ct_manifest["coding_table_symbol"] == "CODING_TABLE"
        assert ct_manifest["artifacts"][0]["facets"] == [
            "coding_table"
        ], ct_manifest
        _assert_unified_manifest_symbols_declared(out_ct, ct_manifest)

        # 2e. Repeated `--facets` flags accumulate cleanly before closure.
        out_rep = tmp / "echo_repeated_facets"
        _assert_ok(
            _run_cli(
                args.tool,
                [
                    "--ir",
                    str(args.echo_ir),
                    "--out-dir",
                    str(out_rep),
                    "--emit",
                    "unified-rs",
                    "--facets",
                    "server",
                    "--facets=async_client",
                ],
            ),
            "echo repeated --facets flags",
        )
        rep_manifest = json.loads(
            (out_rep / "manifest.json").read_text(encoding="utf-8")
        )
        assert rep_manifest["artifacts"][0]["facets"] == [
            "types",
            "coding_table",
            "server",
            "async_client",
        ], rep_manifest
        _assert_unified_manifest_symbols_declared(out_rep, rep_manifest)

        # 3. Real-IR `fuchsia.component.decl.fidl.json` with `--facets persist` and `--facets types,persist`.
        out_decl_persist = tmp / "decl_persist"
        _assert_ok(
            _run_cli(
                args.tool,
                [
                    "--ir",
                    str(args.decl_ir),
                    *decl_dep_flags,
                    "--out-dir",
                    str(out_decl_persist),
                    "--emit",
                    "unified-rs",
                    "--facets",
                    "persist",
                ],
            ),
            "decl --facets persist",
        )
        decl_manifest = json.loads(
            (out_decl_persist / "manifest.json").read_text(encoding="utf-8")
        )
        assert (
            decl_manifest["library"] == "fuchsia.component.decl"
        ), decl_manifest
        assert (
            decl_manifest["fidl_crate_name"] == "fidl_fuchsia_component_decl"
        ), decl_manifest
        assert (
            isinstance(decl_manifest["coding_table_words"], int)
            and decl_manifest["coding_table_words"] > 0
        )
        assert decl_manifest["coding_table_symbol"] == "CODING_TABLE"
        assert decl_manifest["emit"] == ["unified_rs"], decl_manifest
        decl_art = decl_manifest["artifacts"][0]
        assert decl_art["file"] == "fidl.rs", decl_art
        assert decl_art["facets"] == [
            "types",
            "coding_table",
            "persist",
        ], decl_art
        _assert_unified_manifest_symbols_declared(
            out_decl_persist, decl_manifest
        )
        assert "PERSIST_MAGIC_HEADER_V2" in decl_art["symbols"], decl_art[
            "symbols"
        ]
        assert "CODING_TABLE" in decl_art["symbols"], decl_art["symbols"]
        assert "CONFIG_VALUE_CODING_ROOT_IDX" in decl_art["symbols"], decl_art[
            "symbols"
        ]
        assert "ConfigValue" in decl_art["symbols"], decl_art["symbols"]
        assert "ConfigSingleValue" in decl_art["symbols"], decl_art["symbols"]
        decl_rs = (out_decl_persist / "fidl.rs").read_text(encoding="utf-8")
        _assert_no_unsafe_code(decl_rs, "decl persist")
        assert "pub use self as wire;" in decl_rs
        assert "pub const PERSIST_MAGIC_HEADER_V2: u64" in decl_rs
        assert "pub enum ConfigValue<'a>" in decl_rs
        assert "pub enum ConfigSingleValue<'a>" in decl_rs

        out_decl_tp = tmp / "decl_types_persist"
        _assert_ok(
            _run_cli(
                args.tool,
                [
                    "--ir",
                    str(args.decl_ir),
                    *decl_dep_flags,
                    "--out-dir",
                    str(out_decl_tp),
                    "--emit",
                    "unified-rs",
                    "--facets",
                    "types,persist",
                ],
            ),
            "decl --facets types,persist",
        )
        decl_tp_manifest = json.loads(
            (out_decl_tp / "manifest.json").read_text(encoding="utf-8")
        )
        assert decl_tp_manifest["artifacts"][0]["facets"] == [
            "types",
            "coding_table",
            "persist",
        ], decl_tp_manifest
        _assert_unified_manifest_symbols_declared(out_decl_tp, decl_tp_manifest)
        decl_tp_rs = (out_decl_tp / "fidl.rs").read_text(encoding="utf-8")
        _assert_no_unsafe_code(decl_tp_rs, "decl types+persist")
        assert "pub const PERSIST_MAGIC_HEADER_V2: u64" in decl_tp_rs
        assert "pub enum ConfigValue<'a>" in decl_tp_rs

        # 4. Architecture-neutrality (`--arch x86_64` and combined multi-artifact `--arch riscv64`).
        out_x86 = tmp / "echo_x86_64"
        _assert_ok(
            _run_cli(
                args.tool,
                [
                    "--ir",
                    str(args.echo_ir),
                    "--out-dir",
                    str(out_x86),
                    "--emit",
                    "unified-rs",
                    "--facets",
                    "server,async_client,sync_client",
                    "--arch",
                    "x86_64",
                ],
            ),
            "echo unified-rs on x86_64",
        )
        x86_manifest = json.loads(
            (out_x86 / "manifest.json").read_text(encoding="utf-8")
        )
        assert x86_manifest["arch"] == "x86_64", x86_manifest
        assert x86_manifest["artifacts"][0]["facets"] == [
            "types",
            "coding_table",
            "server",
            "async_client",
            "sync_client",
        ], x86_manifest
        _assert_unified_manifest_symbols_declared(out_x86, x86_manifest)
        x86_rs = (out_x86 / "fidl.rs").read_text(encoding="utf-8")
        _assert_no_unsafe_code(x86_rs, "echo x86_64")
        assert "(target ABI `x86_64`)" in x86_rs

        out_multi = tmp / "echo_multi_riscv64"
        _assert_ok(
            _run_cli(
                args.tool,
                [
                    "--ir",
                    str(args.echo_ir),
                    "--namespace",
                    "FidlGen.UnifiedTest.Echo",
                    "--out-dir",
                    str(out_multi),
                    "--emit",
                    "schema,coding-table-rs,unified-rs",
                    "--facets",
                    "server",
                    "--arch",
                    "riscv64",
                ],
            ),
            "multi-artifact schema+coding-table-rs+unified-rs on riscv64",
        )
        multi_manifest = json.loads(
            (out_multi / "manifest.json").read_text(encoding="utf-8")
        )
        assert multi_manifest["arch"] == "riscv64", multi_manifest
        assert multi_manifest["emit"] == [
            "schema",
            "coding_table_rs",
            "unified_rs",
        ], multi_manifest
        _assert_unified_manifest_symbols_declared(out_multi, multi_manifest)
        multi_by_kind = {a["kind"]: a for a in multi_manifest["artifacts"]}
        assert "facets" not in multi_by_kind["schema"]
        assert "facets" not in multi_by_kind["coding_table_rs"]
        assert multi_by_kind["unified_rs"]["facets"] == [
            "types",
            "coding_table",
            "server",
        ]

        # 5. Single-crate `protocol + persist` composition and fail-closed CLI error diagnostics.
        for mix_facets in (
            "server,persist",
            "async_client,persist",
            "sync_client,persist",
        ):
            mix_dir = tmp / f"mix_{mix_facets.replace(',', '_')}"
            _assert_ok(
                _run_cli(
                    args.tool,
                    [
                        "--ir",
                        str(args.echo_ir),
                        "--out-dir",
                        str(mix_dir),
                        "--emit",
                        "unified-rs",
                        "--facets",
                        mix_facets,
                    ],
                ),
                f"echo --facets {mix_facets}",
            )
            mix_manifest = json.loads(
                (mix_dir / "manifest.json").read_text(encoding="utf-8")
            )
            _assert_unified_manifest_symbols_declared(mix_dir, mix_manifest)

        out_decl_mix = tmp / "mix_decl_server_persist"
        _assert_ok(
            _run_cli(
                args.tool,
                [
                    "--ir",
                    str(args.decl_ir),
                    *decl_dep_flags,
                    "--out-dir",
                    str(out_decl_mix),
                    "--emit",
                    "unified-rs",
                    "--facets",
                    "server,persist",
                ],
            ),
            "decl --facets server,persist",
        )
        decl_mix_manifest = json.loads(
            (out_decl_mix / "manifest.json").read_text(encoding="utf-8")
        )
        assert decl_mix_manifest["artifacts"][0]["facets"] == [
            "types",
            "coding_table",
            "server",
            "persist",
        ]
        _assert_unified_manifest_symbols_declared(
            out_decl_mix, decl_mix_manifest
        )
        _assert_err(
            _run_cli(
                args.tool,
                [
                    "--ir",
                    str(args.echo_ir),
                    "--out-dir",
                    str(tmp / "err_unknown_facet"),
                    "--emit",
                    "unified-rs",
                    "--facets",
                    "server,bogus_facet",
                ],
            ),
            "unknown --facets entry",
            "unknown facet",
        )
        _assert_err(
            _run_cli(
                args.tool,
                [
                    "--ir",
                    str(args.echo_ir),
                    "--out-dir",
                    str(tmp / "err_empty_facets"),
                    "--emit",
                    "unified-rs",
                    "--facets",
                    " , ",
                ],
            ),
            "--facets requires a non-empty",
            "empty --facets",
        )
        _assert_err(
            _run_cli(
                args.tool,
                [
                    "--ir",
                    str(args.echo_ir),
                    "--facets",
                    "server",
                ],
            ),
            "--facets requires --out-dir",
            "--facets without --out-dir",
        )
        _assert_err(
            _run_cli(
                args.tool,
                [
                    "--ir",
                    str(args.echo_ir),
                    "--namespace",
                    "FidlGen.Err",
                    "--out-dir",
                    str(tmp / "err_facets_no_unified"),
                    "--emit",
                    "schema",
                    "--facets",
                    "server",
                ],
            ),
            "--facets requires --emit unified-rs",
            "--facets without --emit unified-rs",
        )
        _assert_err(
            _run_cli(
                args.tool,
                [
                    "--ir",
                    str(args.echo_ir),
                    "--out-dir",
                    str(tmp / "err_ct_sym"),
                    "--emit",
                    "unified-rs",
                    "--facets",
                    "server",
                    "--coding-table-sym",
                    "OTHER_TABLE",
                ],
            ),
            "conflicts with emitted Rust static",
            "conflicting --coding-table-sym with unified-rs",
        )

    print(
        "PASS: fidlgen_curry CLI --emit unified-rs / --facets integration tests passed."
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
