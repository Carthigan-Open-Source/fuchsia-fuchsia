#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Focused CLI unit & smoke test for `//tools/fidl/fidlgen_curry:fidlgen_curry`.

Exercises:
1. Single-invocation `--out-dir=<dir> --emit=schema,ir-conformance,coding-table-rs,coding-table-lean --arch=arm64`
   mode emitting artifacts + deterministic `manifest.json` (paths + symbol metadata) in one pass.
2. Backwards-compatible underscore `--emit coding_table_rs,coding_table_lean` mode.
3. Arch-neutral `--out-dir` emission (`--arch=x86_64` and `--arch=riscv64`) with cross-spelling
   deduplication (`coding-table-rs,coding_table_rs`) and without `--crate-name` where unneeded.
4. Standalone `--out-schema` / `--emit-schema`, `--emit-ir-conformance`, and `--emit-spec-decoders`
   modes without `--crate-name`.
5. Fail-closed CLI diagnostics (unknown/retired `--emit` tokens, unknown `--arch` with or without
   `--out-dir`, conflicting `--coding-table-sym`, missing `--out-dir`, missing `--emit`).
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


def _assert_manifest_symbols_declared(
    out_dir: pathlib.Path, manifest: Mapping[str, Any]
):
    """Verify every artifact's namespace and EVERY manifest symbol is declared in its emitted file."""
    for art in manifest["artifacts"]:
        fname = art["file"]
        fpath = out_dir / fname
        assert fpath.is_file(), f"missing artifact {fpath}"
        src = fpath.read_text(encoding="utf-8")
        syms = art["symbols"]
        assert (
            isinstance(syms, list) and len(syms) > 0
        ), f"empty symbols in {art}"
        if fname.endswith(".lean"):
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
                ), f"{fname} does not declare manifest symbol {sym!r} (leaf {leaf!r})"
        elif fname.endswith(".rs"):
            assert (
                "namespace" not in art
            ), f"unexpected namespace on Rust artifact {art}"
            for sym in syms:
                pat = rf"^\s*pub\s+(?:static|const|fn)\s+{re.escape(sym)}\b"
                assert re.search(
                    pat, src, re.MULTILINE
                ), f"{fname} does not declare manifest Rust symbol {sym!r}"
        else:
            raise AssertionError(f"unexpected artifact extension: {fname}")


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


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="CLI smoke tests for fidlgen_curry."
    )
    parser.add_argument("--tool", required=True, type=pathlib.Path)
    parser.add_argument("--ir", required=True, type=pathlib.Path)
    parser.add_argument("--empty-ir", required=True, type=pathlib.Path)
    parser.add_argument("--verify-ir", required=True, type=pathlib.Path)
    args = parser.parse_args(sys.argv[1:] if argv is None else list(argv))
    tool_path = _resolve_runfile(args.tool)
    ir_path = _resolve_runfile(args.ir)
    empty_ir_path = _resolve_runfile(args.empty_ir)
    verify_ir_path = _resolve_runfile(args.verify_ir)

    for label, p in (
        ("tool", tool_path),
        ("ir", ir_path),
        ("empty-ir", empty_ir_path),
        ("verify-ir", verify_ir_path),
    ):
        if not p.is_file():
            print(f"ERROR: missing {label}: {p}", file=sys.stderr)
            return 2

    with tempfile.TemporaryDirectory(prefix="fidlgen_cli_test_") as tmp_str:
        tmp = pathlib.Path(tmp_str)

        # 1. Single-invocation `--out-dir=... --emit=... --arch=arm64` covering schema,
        #    ir-conformance, coding-table-rs, and coding-table-lean + determinism & manifest check.
        out_new1 = tmp / "new_bundle1"
        out_new2 = tmp / "new_bundle2"
        new_bundle_args = (
            "--ir",
            str(ir_path),
            "--namespace",
            "FidlGen.CliTest.Echo",
            "--crate-name",
            "echo_cli_fidl",
            "--schema-module",
            "tools.fidl.fidlgen_curry.tests.cli.Schema",
            "--coding-table-sym",
            "CODING_TABLE",
            "--emit=schema,ir-conformance,coding-table-rs,coding-table-lean",
            "--arch=arm64",
        )
        _assert_ok(
            _run_cli(tool_path, (f"--out-dir={out_new1}", *new_bundle_args)),
            "new_bundle1",
        )
        _assert_ok(
            _run_cli(tool_path, (f"--out-dir={out_new2}", *new_bundle_args)),
            "new_bundle2",
        )

        new_manifest_path = out_new1 / "manifest.json"
        if not new_manifest_path.is_file():
            raise AssertionError(
                "manifest.json was not created for new_bundle1"
            )
        new_manifest_text = new_manifest_path.read_text(encoding="utf-8")
        if new_manifest_text != (out_new2 / "manifest.json").read_text(
            encoding="utf-8"
        ):
            raise AssertionError(
                "manifest.json is not deterministic across identical runs"
            )

        new_manifest = json.loads(new_manifest_text)
        assert new_manifest["schema_version"] == 1, new_manifest
        assert (
            new_manifest["library"] == "fidl.examples.routing.echo"
        ), new_manifest
        assert new_manifest["namespace"] == "FidlGen.CliTest.Echo", new_manifest
        assert new_manifest["crate_name"] == "echo_cli_fidl", new_manifest
        assert (
            new_manifest["fidl_crate_name"] == "fidl_fidl_examples_routing_echo"
        ), new_manifest
        assert new_manifest["arch"] == "arm64", new_manifest
        assert new_manifest["protocols"] == [
            "fidl.examples.routing.echo/Echo"
        ], new_manifest
        assert (
            isinstance(new_manifest["coding_table_words"], int)
            and new_manifest["coding_table_words"] > 0
        ), new_manifest
        assert (
            new_manifest["coding_table_symbol"] == "CODING_TABLE"
        ), new_manifest
        expected_new_emit = [
            "schema",
            "ir_conformance",
            "coding_table_rs",
            "coding_table_lean",
        ]
        assert new_manifest["emit"] == expected_new_emit, new_manifest

        new_artifacts = {art["kind"]: art for art in new_manifest["artifacts"]}
        assert len(new_manifest["artifacts"]) == 4, new_manifest["artifacts"]
        expected_new_files = {
            "schema": "Schema.lean",
            "ir_conformance": "IrConformance.lean",
            "coding_table_rs": "coding_table.rs",
            "coding_table_lean": "CodingTable.lean",
        }
        for kind, fname in expected_new_files.items():
            art = new_artifacts[kind]
            assert art["file"] == fname, art
            f1 = out_new1 / fname
            f2 = out_new2 / fname
            assert f1.is_file(), f"missing {f1}"
            b1 = f1.read_bytes()
            b2 = f2.read_bytes()
            assert b1 == b2, f"{fname} not deterministic across runs"
            assert art["bytes"] == len(b1) and len(b1) > 0, art
            assert (
                isinstance(art["symbols"], list) and len(art["symbols"]) > 0
            ), art

        _assert_manifest_symbols_declared(out_new1, new_manifest)

        assert (
            "namespace" not in new_artifacts["coding_table_rs"]
        ), new_artifacts["coding_table_rs"]
        for sym in (
            "CODING_TABLE",
            "ECHO_ECHO_STRING_ORDINAL",
            "validate_echo_echo_string_request",
            "validate_echo_echo_string_response",
            "validate_request",
            "validate_response",
        ):
            assert (
                sym in new_artifacts["coding_table_rs"]["symbols"]
            ), f"coding_table_rs manifest missing symbol {sym!r}: {new_artifacts['coding_table_rs']}"

        assert (
            new_artifacts["coding_table_lean"]["namespace"]
            == "FidlGen.CliTest.Echo.Table"
        )
        for sym in (
            "FidlGen.CliTest.Echo.Table.codingTable",
            "FidlGen.CliTest.Echo.Table.codingBlob",
            "FidlGen.CliTest.Echo.Table.table_wellFormed",
            "FidlGen.CliTest.Echo.Table.table_denote",
            "FidlGen.CliTest.Echo.Table.codingBlob_eq",
            "FidlGen.CliTest.Echo.Table.codingMethodRoots",
            "FidlGen.CliTest.Echo.Table.codingMethodRoots_eq",
            "FidlGen.CliTest.Echo.Table.codingTypeRoots",
            "FidlGen.CliTest.Echo.Table.codingTypeRoots_eq",
            "FidlGen.CliTest.Echo.Table.codingTypeRoots_denote",
        ):
            assert (
                sym in new_artifacts["coding_table_lean"]["symbols"]
            ), new_artifacts["coding_table_lean"]
        ct_lean_src = (out_new1 / "CodingTable.lean").read_text(
            encoding="utf-8"
        )
        assert (
            "import tools.fidl.fidlgen_curry.codegen.coding_table.CodingTable"
            in ct_lean_src
        ), ct_lean_src
        assert "import sdk.vx.specs.fidl.CodingTable" not in ct_lean_src
        assert (
            "import tools.fidl.fidlgen_curry.tests.cli.Schema" in ct_lean_src
        ), ct_lean_src
        assert (
            "_root_.FidlGen.CliTest.Echo.protocols.flatMap" in ct_lean_src
        ), ct_lean_src
        assert "def expectedMethods" not in ct_lean_src, ct_lean_src

        # 2. Explicit `--fidl-crate-name` override reaches `manifest.json`, and empty
        #    `--table-namespace ""` falls back cleanly to `<namespace>.Table`.
        out_fidl_crate = tmp / "fidl_crate_override"
        _assert_ok(
            _run_cli(
                tool_path,
                (
                    "--ir",
                    str(ir_path),
                    "--namespace",
                    "FidlGen.CliTest.Echo",
                    "--table-namespace",
                    "",
                    "--crate-name",
                    "echo_cli_fidl",
                    "--fidl-crate-name",
                    "custom_echo_fidl_crate",
                    "--out-dir",
                    str(out_fidl_crate),
                    "--emit",
                    "coding_table_rs,coding_table_lean",
                    "--arch",
                    "x86_64",
                ),
            ),
            "--fidl-crate-name override",
        )
        fc_manifest = json.loads(
            (out_fidl_crate / "manifest.json").read_text(encoding="utf-8")
        )
        assert (
            fc_manifest["fidl_crate_name"] == "custom_echo_fidl_crate"
        ), fc_manifest
        fc_by_kind = {a["kind"]: a for a in fc_manifest["artifacts"]}
        assert (
            fc_by_kind["coding_table_lean"]["namespace"]
            == "FidlGen.CliTest.Echo.Table"
        ), fc_by_kind["coding_table_lean"]
        _assert_manifest_symbols_declared(out_fidl_crate, fc_manifest)
        fc_ct_lean_src = (out_fidl_crate / "CodingTable.lean").read_text(
            encoding="utf-8"
        )
        assert (
            "def expectedMethods : List FidlMethod" in fc_ct_lean_src
        ), fc_ct_lean_src

        # 3. Arch-neutral --out-dir mode without --crate-name (cross-spelling deduplication).
        out_neutral = tmp / "neutral"
        _assert_ok(
            _run_cli(
                tool_path,
                (
                    "--ir",
                    str(ir_path),
                    "--namespace",
                    "FidlGen.CliTest.Neutral",
                    "--out-dir",
                    str(out_neutral),
                    "--emit",
                    "schema,coding-table-rs,coding_table_lean,coding_table_rs,coding-table-lean",
                    "--arch",
                    "riscv64",
                ),
            ),
            "neutral riscv64 without --crate-name",
        )
        neutral_manifest = json.loads(
            (out_neutral / "manifest.json").read_text(encoding="utf-8")
        )
        assert neutral_manifest["arch"] == "riscv64", neutral_manifest
        assert "crate_name" not in neutral_manifest, neutral_manifest
        assert neutral_manifest["emit"] == [
            "schema",
            "coding_table_rs",
            "coding_table_lean",
        ], neutral_manifest
        assert (
            neutral_manifest["coding_table_symbol"] == "CODING_TABLE"
        ), neutral_manifest
        _assert_manifest_symbols_declared(out_neutral, neutral_manifest)
        assert (out_neutral / "Schema.lean").is_file()

        # 4. Standalone --out-schema / --emit-schema, --emit-spec-decoders, and --emit-ir-conformance.
        schema_out = tmp / "SchemaLegacy.lean"
        schema_alias_out = tmp / "SchemaAlias.lean"
        decoders_out = tmp / "Decoders.lean"
        _assert_ok(
            _run_cli(
                tool_path,
                (
                    "--ir",
                    str(ir_path),
                    "--namespace",
                    "FidlGen.CliTest.Legacy",
                    "--out-schema",
                    str(schema_out),
                ),
            ),
            "--out-schema without --crate-name",
        )
        _assert_ok(
            _run_cli(
                tool_path,
                (
                    "--ir",
                    str(ir_path),
                    "--namespace",
                    "FidlGen.CliTest.Legacy",
                    "--emit-schema",
                    str(schema_alias_out),
                ),
            ),
            "--emit-schema without --crate-name",
        )
        assert schema_out.read_bytes() == schema_alias_out.read_bytes()
        _assert_ok(
            _run_cli(
                tool_path,
                (
                    "--ir",
                    str(ir_path),
                    "--namespace",
                    "FidlGen.CliTest.Legacy",
                    "--schema-module",
                    "tools.fidl.fidlgen_curry.tests.cli.Schema",
                    "--emit-spec-decoders",
                    str(decoders_out),
                ),
            ),
            "--emit-spec-decoders without --crate-name",
        )
        assert decoders_out.is_file() and decoders_out.stat().st_size > 0

        ir_conf_out = tmp / "IrConformance.lean"
        _assert_ok(
            _run_cli(
                tool_path,
                (
                    "--ir",
                    str(ir_path),
                    "--namespace",
                    "FidlGen.CliTest.Legacy",
                    "--schema-module",
                    "tools.fidl.fidlgen_curry.tests.cli.Schema",
                    "--emit-ir-conformance",
                    str(ir_conf_out),
                ),
            ),
            "--emit-ir-conformance without --crate-name",
        )
        ir_conf_src = ir_conf_out.read_text(encoding="utf-8")
        for needle in (
            "import sdk.vx.tcb.fidl.Ir",
            "namespace FidlGen.CliTest.Legacy.IrConformance",
            "def irLibrary : IrLibraryDecl",
            "theorem library_matches_ir",
            "theorem ir_conformance_ok",
        ):
            assert (
                needle in ir_conf_src
            ), f"IrConformance.lean missing {needle!r}"
        assert (out_new1 / "IrConformance.lean").is_file()

        # 5. Negative fail-closed diagnostics (first-principles ordinal/layout checks, retired --emit kinds & flags).
        bad_ord_ir = json.loads(ir_path.read_text(encoding="utf-8"))
        bad_ord_ir["protocol_declarations"][0]["methods"][0]["ordinal"] = 42
        bad_ord_path = tmp / "echo_bad_ordinal.fidl.json"
        bad_ord_path.write_text(json.dumps(bad_ord_ir), encoding="utf-8")
        _assert_err(
            _run_cli(
                tool_path,
                (
                    "--ir",
                    str(bad_ord_path),
                    "--namespace",
                    "FidlGen.CliTest.Err",
                    "--out-schema",
                    str(tmp / "never_bad_ord.lean"),
                ),
            ),
            "method ordinal validation failed",
            "tampered method ordinal rejected by Verify.LayoutCheck",
        )

        for retired_emit in (
            "clean-spec",
            "clean-proof",
            "arm64-spec",
            "arm64-e2e",
            "vxcall-contract",
            "vxcall-proof",
            "vxcall_contract",
            "vxcall_proof",
        ):
            _assert_err(
                _run_cli(
                    tool_path,
                    (
                        "--ir",
                        str(ir_path),
                        "--namespace",
                        "FidlGen.CliTest.Err",
                        "--out-dir",
                        str(tmp / f"err_{retired_emit}"),
                        "--emit",
                        retired_emit,
                    ),
                ),
                "unknown --emit kind",
                f"retired --emit {retired_emit}",
            )
        for retired_flag in (
            "--clean-spec-module",
            "--verified-module",
            "--out-vectors",
            "--emit-vxcall-contract",
            "--emit-vxcall-proof",
            "--contract-module",
            "--proof-namespace",
            "--lift-module-prefix",
        ):
            _assert_err(
                _run_cli(
                    tool_path,
                    (
                        "--ir",
                        str(ir_path),
                        retired_flag,
                        "Some.Mod",
                    ),
                ),
                "unrecognized argument",
                f"retired CLI flag {retired_flag}",
            )
        _assert_err(
            _run_cli(
                tool_path,
                (
                    "--ir",
                    str(ir_path),
                    "--namespace",
                    "FidlGen.CliTest.Err",
                    "--out-dir",
                    str(tmp / "err2"),
                    "--emit",
                    "bogus_kind",
                ),
            ),
            "unknown --emit kind",
            "unknown emit kind",
        )
        _assert_err(
            _run_cli(
                tool_path,
                (
                    "--ir",
                    str(ir_path),
                    "--namespace",
                    "FidlGen.CliTest.Err",
                    "--out-dir",
                    str(tmp / "err2b"),
                    "--emit",
                    "coding-table_rs",
                ),
            ),
            "unknown --emit kind",
            "mixed kebab/snake emit kind rejected",
        )
        _assert_err(
            _run_cli(
                tool_path,
                (
                    "--ir",
                    str(ir_path),
                    "--namespace",
                    "FidlGen.CliTest.Err",
                    "--crate-name",
                    "err_fidl",
                    "--out-dir",
                    str(tmp / "err_sym"),
                    "--emit",
                    "coding-table-rs",
                    "--coding-table-sym",
                    "OTHER_TABLE",
                ),
            ),
            "conflicts with emitted Rust static",
            "conflicting --coding-table-sym with coding-table-rs",
        )
        _assert_err(
            _run_cli(
                tool_path,
                (
                    "--ir",
                    str(ir_path),
                    "--namespace",
                    "FidlGen.CliTest.Err",
                    "--out-dir",
                    str(tmp / "err3"),
                    "--emit",
                    "coding-table-rs",
                    "--arch=mips64",
                ),
            ),
            "unsupported --arch",
            "unsupported arch with --out-dir",
        )
        _assert_err(
            _run_cli(
                tool_path,
                (
                    "--ir",
                    str(ir_path),
                    "--namespace",
                    "FidlGen.CliTest.Err",
                    "--out-schema",
                    str(tmp / "never.lean"),
                    "--arch",
                    "sparc64",
                ),
            ),
            "unsupported --arch",
            "unsupported arch without --out-dir",
        )
        _assert_err(
            _run_cli(
                tool_path,
                (
                    "--ir",
                    str(ir_path),
                    "--namespace",
                    "FidlGen.CliTest.Err",
                    "--emit",
                    "coding-table-rs",
                ),
            ),
            "--emit requires --out-dir",
            "--emit without --out-dir",
        )
        _assert_err(
            _run_cli(
                tool_path,
                (
                    "--ir",
                    str(ir_path),
                    "--namespace",
                    "FidlGen.CliTest.Err",
                    "--out-dir",
                    str(tmp / "err4"),
                ),
            ),
            "--out-dir requires a non-empty --emit",
            "--out-dir without --emit",
        )

        # 6. Standalone `--extra-types` with no `--protocols` (and fail-closed unknown type).
        out_extra = tmp / "extra_only"
        _assert_ok(
            _run_cli(
                tool_path,
                (
                    "--ir",
                    str(empty_ir_path),
                    "--extra-types",
                    "test.fidlgen.curry.emptyprotocols/Standalone",
                    "--namespace",
                    "FidlGen.CliTest.ExtraOnly",
                    "--schema-module",
                    "tools.fidl.fidlgen_curry.tests.extra.Schema",
                    "--out-dir",
                    str(out_extra),
                    "--emit",
                    "schema,ir-conformance",
                ),
            ),
            "standalone --extra-types without --protocols",
        )
        extra_manifest = json.loads(
            (out_extra / "manifest.json").read_text(encoding="utf-8")
        )
        assert extra_manifest["protocols"] == [], extra_manifest
        extra_schema = (out_extra / "Schema.lean").read_text(encoding="utf-8")
        assert "def Standalone" in extra_schema, extra_schema
        assert "def Unused" not in extra_schema, extra_schema
        assert "ClosedEmpty" not in extra_schema, extra_schema
        _assert_ok(
            subprocess.run(
                [
                    sys.executable,
                    str(verify_ir_path),
                    "--ir",
                    str(empty_ir_path),
                    "--extra-types",
                    "test.fidlgen.curry.emptyprotocols/Standalone",
                    "--ir-conformance",
                    str(out_extra / "IrConformance.lean"),
                    "--namespace",
                    "FidlGen.CliTest.ExtraOnly",
                ],
                text=True,
                capture_output=True,
                check=False,
            ),
            "verify_ir_literal standalone --extra-types",
        )
        _assert_err(
            _run_cli(
                tool_path,
                (
                    "--ir",
                    str(empty_ir_path),
                    "--extra-types",
                    "test.fidlgen.curry.emptyprotocols/NoSuchType",
                    "--namespace",
                    "FidlGen.CliTest.ExtraErr",
                    "--out-schema",
                    str(tmp / "never_extra.lean"),
                ),
            ),
            "not found",
            "standalone --extra-types rejects unknown type",
        )
        _assert_err(
            subprocess.run(
                [
                    sys.executable,
                    str(verify_ir_path),
                    "--ir",
                    str(empty_ir_path),
                    "--extra-types",
                    "test.fidlgen.curry.emptyprotocols/NoSuchType",
                    "--ir-conformance",
                    str(out_extra / "IrConformance.lean"),
                    "--namespace",
                    "FidlGen.CliTest.ExtraOnly",
                ],
                text=True,
                capture_output=True,
                check=False,
            ),
            "not found",
            "verify_ir_literal standalone --extra-types rejects unknown type",
        )

    print(
        "PASS: fidlgen_curry CLI --out-dir, manifest.json, and error-mode smoke tests passed."
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
