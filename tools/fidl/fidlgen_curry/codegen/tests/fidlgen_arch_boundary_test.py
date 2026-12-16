#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Architecture-boundary test for `tools/fidl/fidlgen_curry/{ir,schema,codegen}/**` and `arch/Target.lean`.

Enforces architecture-neutral isolation:
Outside `arch/<isa>/`, nothing may:
  - import or depend on `Arm64`, `ProofLib`, `proof_lib`, `arm64[-_]verification[-_]engine`,
    `zircon[/.]process[/.]proofs`, or `FuchsiaSepWP`/`FuchsiaFnContract`,
  - reference ISA registers (`x0`-`x30`, `w0`-`w30`, `.lr`, `.sp`, `tpidrEl0`, `readReg64/32`),
  - reference `rust_aarch64_*` build rules,
  - introduce unsound/non-total Lean constructs (`sorry`, `admit`, `partial def`, `native_decide`).
"""

import os
import pathlib
import re
import sys
from collections.abc import Sequence

_FORBIDDEN_PATTERNS = (
    ("Arm64 module/symbol reference", re.compile(r"\bArm64\b")),
    (
        "ProofLib / proof_lib reference",
        re.compile(
            r"(?<!Sdk\.Vx\.)\bProofLib\b(?!\.FidlWire)|proof_lib(?![/.]fidl_wire)"
        ),
    ),
    (
        "arm64-verification-engine dep",
        re.compile(r"arm64[-_]verification[-_]engine"),
    ),
    ("zircon/process/proofs dep", re.compile(r"zircon[/.]process[/.]proofs")),
    (
        "AArch64 SepWP / FnContract symbol",
        re.compile(r"\bFuchsia(?:SepWP|FnContract)\b"),
    ),
    ("rust_aarch64_* Bazel rule", re.compile(r"\brust_aarch64_[A-Za-z0-9_]*")),
    (
        "ISA register token (.xN/.wN/.lr/.sp)",
        re.compile(r"\.(?:x[0-9]{1,2}|w[0-9]{1,2}|lr|sp)\b"),
    ),
    (
        "AArch64 CPU state helper",
        re.compile(
            r"\b(?:readReg64|readReg32|tpidrEl0|tpidr_el0|spAligned|SpecFuchsiaAbiPreserved)\b"
        ),
    ),
)

_FORBIDDEN_LEAN_HYGIENE = (
    ("sorry / admit", re.compile(r"\b(?:sorry|admit)\b")),
    ("partial definition", re.compile(r"\bpartial\s+def\b")),
    (
        "native_decide / bv_decide",
        re.compile(r"\b(?:native_decide|bv_decide)\b"),
    ),
    ("axiom declaration", re.compile(r"^\s*axiom\b")),
)


def _scan_text(rel_path: str, text: str) -> Sequence[str]:
    patterns = (
        _FORBIDDEN_PATTERNS + _FORBIDDEN_LEAN_HYGIENE
        if rel_path.endswith(".lean")
        else _FORBIDDEN_PATTERNS
    )
    return tuple(
        f"{rel_path}:{lineno}: forbidden {desc}: {line.strip()}"
        for lineno, line in enumerate(text.splitlines(), start=1)
        for desc, rx in patterns
        if rx.search(line)
    )


def _run_self_tests():
    """Verify the boundary scanner catches synthetic leaks and allows neutral code."""
    bad_samples = (
        ("bad.lean", "import Arm64\n"),
        ("bad.lean", "import sdk.vx.proof_lib.CleanWP\n"),
        ("bad.lean", "import legacy.zircon.process.proofs.SepWP\n"),
        ("bad.lean", "def f := s.readReg64 .x0\n"),
        ("bad.lean", "def g := s.tpidrEl0\n"),
        ("BUILD.bazel", 'load("//build/rust:defs.bzl", "rust_aarch64_rlib")\n'),
        ("BUILD.bazel", 'deps = ["@arm64_verification_engine//:arm64"]\n'),
        (
            "BUILD.bazel",
            'deps = ["//third_party/arm64-verification-engine:arm64"]\n',
        ),
        ("BUILD.bazel", 'deps = ["//sdk/vx/proof_lib:clean_wp"]\n'),
        ("BUILD.bazel", 'deps = ["//legacy/zircon/process/proofs:tactics"]\n'),
        ("bad.lean", "partial def loop (n : Nat) : Nat := loop n\n"),
    )
    for path, sample in bad_samples:
        hits = _scan_text(path, sample)
        if not hits:
            raise AssertionError(
                f"Self-test failed: expected violation for {path!r}: {sample!r}"
            )

    clean_sample = (
        'def targetName : String := "arm64"\n'
        "def maxRegReturnBytes : Nat := 16\n"
        "import sdk.vx.proof_lib.fidl_wire.SchemaProofs\n"
        "open Sdk.Vx.ProofLib.FidlWire.SchemaProofs\n"
    )
    clean_hits = _scan_text("Target.lean", clean_sample)
    if clean_hits:
        raise AssertionError(
            f"Self-test failed: unexpected violation on clean sample: {clean_hits}"
        )


def _resolve_runfile(arg: str) -> pathlib.Path:
    path = pathlib.Path(arg)
    if path.is_file():
        return path
    if (runfiles_dir := os.environ.get("RUNFILES_DIR")) is not None:
        cand = pathlib.Path(runfiles_dir) / "_main" / arg
        if cand.is_file():
            return cand
    return path


def main(argv: list[str] | None = None) -> int:
    raw_args = sys.argv[1:] if argv is None else argv
    args = tuple(tok for raw in raw_args for tok in raw.split())
    _run_self_tests()
    if not args:
        print(
            "ERROR: expected at least one source file path to audit",
            file=sys.stderr,
        )
        return 2

    resolved_files = []
    for arg in args:
        path = _resolve_runfile(arg)
        if not path.is_file():
            print(f"ERROR: file not found: {arg}", file=sys.stderr)
            return 2
        resolved_files.append((arg, path))

    all_violations = tuple(
        violation
        for arg, path in resolved_files
        for violation in _scan_text(arg, path.read_text(encoding="utf-8"))
    )

    if all_violations:
        print(
            "FAIL: fidlgen_arch_boundary_test detected architecture leaks:",
            file=sys.stderr,
        )
        for violation in all_violations:
            print(f"  {violation}", file=sys.stderr)
        return 1

    print(
        f"PASS: fidlgen_arch_boundary_test audited {len(resolved_files)} architecture-neutral files (0 leaks)"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
