#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""CLI entry point for Fuchsia Rust + Lean 4 formal verification via Anneal.

Invokes `cargo-anneal verify rustc` with explicit toolchains, logical Bazel
runfiles paths (without dereferencing symlinks), explicit `MOD=PATH` Lean
module mappings, clean artifact staging, and strict Receipt schema v3
validation.

Toolchains are developer-installed. With `--if-toolchains-present`, a run where
no Anneal toolchain is configured performs static Lean source checks only and
reports a skip: exit code 0 on CQ/Swarming, and `skipped_test_exit_code` (77)
locally, so `fx test` shows SKIPPED rather than PASSED.
"""

from __future__ import annotations

import argparse
import dataclasses
import json
import os
import pathlib
import platform
import re
import shutil
import subprocess
import sys
import tempfile
from collections.abc import Mapping, Sequence
from typing import Any

import lean_source_audit

_EXPECTED_RECEIPT_SCHEMA_VERSION = 3
_ALLOWED_ELABORATION_SANDBOXES = frozenset(
    ("linux_bwrap", "linux_landlock_seccomp")
)
_ALLOWED_AXIOMS = frozenset(("Classical.choice", "Quot.sound", "propext"))
_ALLOWED_CANDIDATE_FEATURES = frozenset(("mir_ast", "mir_semantics"))
_FATAL_SPEC_WARNING_CODES = frozenset(
    ("trivial_property", "unsatisfiable_safety", "vacuity_check_truncated")
)
_ARTIFACTS_CHILD_DIR = "anneal-artifacts"
_LEAN_IDENT_SEGMENT_RE = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*$")

# Pinned toolchain names that Anneal is built and audited against. They are used
# only to find default developer installations (elan and rustup).
_PINNED_LEAN_TOOLCHAIN = "leanprover--lean4---v4.35.0"
_PINNED_RUST_TOOLCHAIN = "nightly-2026-05-31-x86_64-unknown-linux-gnu"

_LOCAL_SKIP_EXIT_CODE = 77
_CI_ENV_VARS = (
    "SWARMING_TASK_ID",
    "LUCI_CONTEXT",
    "TEST_OUTPUT_SUMMARY_PATH",
)


def _is_ci_environment() -> bool:
    """Returns True when running under CQ/Swarming rather than `fx test`."""
    if os.environ.get("FUCHSIA_FX_TEST_RUN"):
        return False
    return any(os.environ.get(var) for var in _CI_ENV_VARS)


def _host_supported() -> bool:
    """Returns True on the only host Anneal capture supports (linux-x64)."""
    return platform.system() == "Linux" and platform.machine() in (
        "x86_64",
        "AMD64",
    )


def _elaboration_sandbox_available() -> bool:
    """Returns True if `bwrap` or a Landlock LSM is available for `ExecSeal`."""
    if shutil.which("bwrap"):
        return True
    try:
        lsms = pathlib.Path("/sys/kernel/security/lsm").read_text()
    except OSError:
        return False
    return "landlock" in lsms.strip().split(",")


def _env(name: str) -> str | None:
    """Returns a non-empty environment variable value, or None."""
    value = os.environ.get(name)
    return value if value else None


def _home_dir(env_var: str, default_subdir: str) -> pathlib.Path | None:
    """Returns `$env_var`, else `$HOME/<default_subdir>`, else None."""
    if (value := _env(env_var)) is not None:
        return pathlib.Path(value)
    if (home := _env("HOME")) is not None:
        return pathlib.Path(home) / default_subdir
    return None


def _default_pinned_lean() -> pathlib.Path | None:
    """Returns the elan-installed pinned `lean`, if present."""
    elan = _home_dir("ELAN_HOME", ".elan")
    if elan is None:
        return None
    lean = elan / "toolchains" / _PINNED_LEAN_TOOLCHAIN / "bin" / "lean"
    return lean if lean.is_file() else None


def _default_rust_sysroot(
    cargo_anneal_bin: pathlib.Path,
) -> pathlib.Path | None:
    """Returns a default Rust sysroot for `cargo-anneal`, if one exists.

    The Anneal CIPD package root (`bin/cargo-anneal`) is itself the capture
    sysroot. Otherwise, fall back to the rustup-installed pinned nightly.
    """
    package_root = cargo_anneal_bin.parent.parent
    if (
        cargo_anneal_bin.parent.name == "bin"
        and (package_root / "bin" / "rustc").is_file()
    ):
        return package_root
    rustup = _home_dir("RUSTUP_HOME", ".rustup")
    if rustup is None:
        return None
    sysroot = rustup / "toolchains" / _PINNED_RUST_TOOLCHAIN
    return sysroot if (sysroot / "bin" / "rustc").is_file() else None


@dataclasses.dataclass(frozen=True)
class ToolchainConfig:
    """Resolved logical paths to Anneal verification executables and sysroot."""

    cargo_anneal_bin: pathlib.Path
    capture_bin: pathlib.Path
    rust_sysroot: pathlib.Path
    lean_bin: pathlib.Path

    @classmethod
    def resolve(
        cls,
        *,
        cargo_anneal: str | None = None,
        capture: str | None = None,
        rustc: str | None = None,
        sysroot: str | None = None,
        lean: str | None = None,
        lean_bin_dir: str | None = None,
    ) -> ToolchainConfig:
        """Resolves all required toolchains, failing if any is missing."""
        config = cls.resolve_if_configured(
            cargo_anneal=cargo_anneal,
            capture=capture,
            rustc=rustc,
            sysroot=sysroot,
            lean=lean,
            lean_bin_dir=lean_bin_dir,
            allow_unconfigured=False,
        )
        assert config is not None
        return config

    @classmethod
    def resolve_if_configured(
        cls,
        *,
        cargo_anneal: str | None = None,
        capture: str | None = None,
        rustc: str | None = None,
        sysroot: str | None = None,
        lean: str | None = None,
        lean_bin_dir: str | None = None,
        allow_unconfigured: bool = True,
    ) -> ToolchainConfig | None:
        """Resolves all required toolchains fail-closed without dereferencing symlinks.

        Precedence: explicit flags, then environment variables
        (`CARGO_ANNEAL_BIN`, `ANNEAL_CAPTURE_BIN`, `ANNEAL_RUST_SYSROOT`,
        `ANNEAL_LEAN_BIN_DIR`), then `cargo-anneal` on `PATH`. The capture
        driver defaults to the sibling of `cargo-anneal`, the sysroot to the
        Anneal package root or the rustup-installed pinned nightly, and Lean to
        the elan-installed pinned toolchain. Ambient `LEAN_BIN_DIR` is
        deliberately not read; use `ANNEAL_LEAN_BIN_DIR` so unrelated host
        Lean installations cannot override Anneal's pinned Lean version.

        Returns None only if `allow_unconfigured` is set and no Anneal toolchain
        is configured at all. A partial configuration always fails.
        """
        if rustc and sysroot:
            raise ValueError(
                "Specify at most one of `--rustc` and `--sysroot`."
            )
        if lean and lean_bin_dir:
            raise ValueError(
                "Specify at most one of `--lean` and `--lean-bin-dir`."
            )

        explicit_cargo_anneal = (
            cargo_anneal
            or _env("CARGO_ANNEAL_BIN")
            or _env("ANNEAL_CARGO_ANNEAL_BIN")
        )
        explicit_capture = capture or _env("ANNEAL_CAPTURE_BIN")
        explicit_sysroot = sysroot or (
            None if rustc else _env("ANNEAL_RUST_SYSROOT")
        )
        explicit_lean_dir = lean_bin_dir or (
            None if lean else _env("ANNEAL_LEAN_BIN_DIR")
        )
        cargo_anneal_raw = explicit_cargo_anneal or shutil.which("cargo-anneal")

        configured = any(
            (
                cargo_anneal_raw,
                explicit_capture,
                rustc,
                explicit_sysroot,
                lean,
                explicit_lean_dir,
            )
        )
        if not configured and allow_unconfigured:
            return None

        cargo_anneal_bin = (
            _resolve_logical_path(cargo_anneal_raw)
            if cargo_anneal_raw
            else None
        )

        capture_bin: pathlib.Path | None = None
        if explicit_capture:
            capture_bin = _resolve_logical_path(explicit_capture)
        elif cargo_anneal_bin is not None:
            sibling = cargo_anneal_bin.parent / "anneal-rustc-capture"
            if sibling.is_file():
                capture_bin = sibling

        rust_sysroot: pathlib.Path | None = None
        if rustc:
            rustc_bin = _resolve_logical_path(rustc)
            if not rustc_bin.is_file():
                raise ValueError(
                    f"Configured rustc binary does not exist: {rustc_bin}"
                )
            # Derive the sysroot lexically from `.../rust/bin/rustc` without
            # dereferencing Bazel CAS symlinks.
            rust_sysroot = rustc_bin.parent.parent
        elif explicit_sysroot:
            rust_sysroot = _resolve_logical_path(explicit_sysroot)
        elif cargo_anneal_bin is not None:
            rust_sysroot = _default_rust_sysroot(cargo_anneal_bin)

        lean_bin: pathlib.Path | None = None
        if lean:
            lean_bin = _resolve_logical_path(lean)
        elif explicit_lean_dir:
            lean_bin = _resolve_logical_path(explicit_lean_dir) / "lean"
        else:
            lean_bin = _default_pinned_lean()

        missing: list[str] = []
        if cargo_anneal_bin is None:
            missing.append(
                "--cargo-anneal / CARGO_ANNEAL_BIN / `cargo-anneal` on PATH"
            )
        if capture_bin is None:
            missing.append(
                "--capture / ANNEAL_CAPTURE_BIN / sibling anneal-rustc-capture"
            )
        if rust_sysroot is None:
            missing.append(
                "--rustc / --sysroot / ANNEAL_RUST_SYSROOT / rustup "
                + _PINNED_RUST_TOOLCHAIN
            )
        if lean_bin is None:
            missing.append(
                "--lean / --lean-bin-dir / ANNEAL_LEAN_BIN_DIR / elan "
                + _PINNED_LEAN_TOOLCHAIN
            )
        if missing:
            raise ValueError(
                "Missing required Anneal verification toolchain configuration: "
                + ", ".join(missing)
            )

        assert cargo_anneal_bin is not None
        assert capture_bin is not None
        assert rust_sysroot is not None
        assert lean_bin is not None

        for label, binary in (
            ("cargo-anneal", cargo_anneal_bin),
            ("anneal-rustc-capture", capture_bin),
            ("lean", lean_bin),
        ):
            if not binary.is_file():
                raise ValueError(
                    f"Configured {label} binary does not exist: {binary}"
                )
            if not os.access(binary, os.X_OK):
                raise ValueError(
                    f"Configured {label} binary is not executable: {binary}"
                )

        if not rust_sysroot.is_dir():
            raise ValueError(
                f"Configured Rust sysroot directory does not exist: {rust_sysroot}"
            )
        rustc_bin_in_sysroot = rust_sysroot / "bin" / "rustc"
        if not rustc_bin_in_sysroot.is_file():
            raise ValueError(
                f"Configured Rust sysroot does not contain bin/rustc: {rust_sysroot}"
            )
        if not os.access(rustc_bin_in_sysroot, os.X_OK):
            raise ValueError(
                "Configured rustc binary in sysroot is not executable: "
                f"{rustc_bin_in_sysroot}"
            )

        return cls(
            cargo_anneal_bin=cargo_anneal_bin,
            capture_bin=capture_bin,
            rust_sysroot=rust_sysroot,
            lean_bin=lean_bin,
        )


def parse_args(argv: Sequence[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Fuchsia Rust + Lean 4 formal verification runner (Anneal)."
    )
    parser.add_argument("--crate-name", required=True)
    parser.add_argument("--edition", required=True)
    parser.add_argument("--target", default="x86_64-unknown-linux-gnu")
    parser.add_argument("--crate-root", default=None)
    parser.add_argument(
        "--crate-src", action="append", dest="crate_srcs", required=True
    )
    parser.add_argument("--cfg", action="append", dest="cfgs", default=None)
    parser.add_argument(
        "--spec-file",
        action="append",
        dest="spec_files",
        required=True,
        metavar="MOD=PATH",
    )
    parser.add_argument(
        "--proof-file",
        action="append",
        dest="proof_files",
        required=True,
        metavar="MOD=PATH",
    )
    parser.add_argument("--spec-decl", default="Spec:Spec.specs")
    parser.add_argument("--theorem", default="Proof:Proof.verify")
    parser.add_argument(
        "--select", action="append", dest="selects", default=None
    )
    parser.add_argument("--cargo-anneal", default=None)
    parser.add_argument("--capture", default=None)
    parser.add_argument("--rustc", default=None)
    parser.add_argument("--sysroot", default=None)
    parser.add_argument("--lean", default=None)
    parser.add_argument("--lean-bin-dir", default=None)
    parser.add_argument(
        "--allow-unpinned-lean",
        action="store_true",
        default=False,
        help=(
            "Allow an unpinned Lean (expects a tainted receipt). Also enabled by "
            "ANNEAL_ALLOW_UNPINNED_LEAN=1."
        ),
    )
    parser.add_argument(
        "--if-toolchains-present",
        action="store_true",
        default=False,
        help=(
            "Skip after static Lean checks when no Anneal toolchain is "
            "configured or the host cannot run Anneal."
        ),
    )
    parser.add_argument(
        "--panic",
        choices=("unwind", "abort"),
        default=None,
        help="Panic strategy passed to capture (cargo-anneal default: unwind).",
    )
    parser.add_argument("--lean-memory-mb", type=int, default=None)
    parser.add_argument(
        "--olean-cache-dir",
        default=None,
        help=(
            "Directory passed to `cargo-anneal --olean-cache-dir`. "
            "Overrides ANNEAL_OLEAN_CACHE_DIR and the TEST_TMPDIR fallback."
        ),
    )
    parser.add_argument(
        "--keep-workdir",
        default=None,
        help=(
            "Persist Anneal verification artifacts under <dir>/anneal-artifacts "
            "and export compiled .olean files for interactive Lean editing."
        ),
    )
    return parser.parse_args(argv)


def _logical_abspath(path: pathlib.Path) -> pathlib.Path:
    """Returns a lexical absolute path without dereferencing symlinks."""
    return lean_source_audit.logical_abspath(path)


def _resolve_logical_path(raw_path: str) -> pathlib.Path:
    """Resolves a workspace or Bazel runfiles path without dereferencing symlinks."""
    return lean_source_audit.resolve_runfiles_path(
        raw_path,
        script_file=__file__,
        runfiles_dir_name="anneal_verify",
    )


def select_crate_root(
    crate_srcs: Sequence[pathlib.Path],
    explicit_root: pathlib.Path | None = None,
) -> tuple[pathlib.Path, list[pathlib.Path]]:
    """Selects the crate root and deduplicated extra source files."""
    deduped: list[pathlib.Path] = []
    seen: set[pathlib.Path] = set()
    for src in crate_srcs:
        if src not in seen:
            seen.add(src)
            deduped.append(src)

    if explicit_root is not None:
        if not explicit_root.is_file():
            raise ValueError(
                f"Configured crate root does not exist: {explicit_root}"
            )
        extra = [src for src in deduped if src != explicit_root]
        return explicit_root, extra

    lib_rs_matches = [src for src in deduped if src.name == "lib.rs"]
    if not lib_rs_matches:
        raise ValueError(
            "Could not infer crate root: no `lib.rs` found in --crate-src "
            "and --crate-root was not specified."
        )
    if len(lib_rs_matches) > 1:
        joined = ", ".join(str(p) for p in lib_rs_matches)
        raise ValueError(
            f"Ambiguous crate root: multiple `lib.rs` files in --crate-src "
            f"({joined}); specify --crate-root explicitly."
        )

    root = lib_rs_matches[0]
    extra = [src for src in deduped if src != root]
    return root, extra


def _parse_module_file_arg(raw: str) -> tuple[str, pathlib.Path]:
    """Parses and validates one `MOD=PATH` argument without dereferencing symlinks."""
    if "=" not in raw:
        raise ValueError(f"Expected `MOD=PATH` mapping, got: {raw!r}")
    module, raw_path = raw.split("=", 1)
    segments = module.split(".")
    if not module or not all(
        _LEAN_IDENT_SEGMENT_RE.match(seg) for seg in segments
    ):
        raise ValueError(f"Invalid Lean module name `{module}` in {raw!r}")
    if not raw_path:
        raise ValueError(f"Missing file path for Lean module `{module}`")
    resolved = _resolve_logical_path(raw_path)
    if not resolved.is_file():
        raise ValueError(
            f"Required Lean input file for `{module}` does not exist: {resolved}"
        )
    return module, resolved


def parse_module_file_args(
    spec_files: Sequence[str],
    proof_files: Sequence[str],
) -> tuple[list[tuple[str, pathlib.Path]], list[tuple[str, pathlib.Path]]]:
    """Parses explicit `MOD=PATH` Lean arguments and rejects duplicate modules."""
    if not spec_files:
        raise ValueError("At least one `--spec-file` mapping is required.")
    if not proof_files:
        raise ValueError("At least one `--proof-file` mapping is required.")

    spec_mappings = [_parse_module_file_arg(entry) for entry in spec_files]
    proof_mappings = [_parse_module_file_arg(entry) for entry in proof_files]

    seen_modules: dict[str, pathlib.Path] = {}
    for module, path in (*spec_mappings, *proof_mappings):
        if module in seen_modules:
            raise ValueError(
                f"Lean module name collision for `{module}`: "
                f"{seen_modules[module]} and {path}"
            )
        seen_modules[module] = path

    return spec_mappings, proof_mappings


def _resolve_olean_cache_dir(
    explicit: str | None = None,
    env: Mapping[str, str] | None = None,
) -> pathlib.Path | None:
    """Determines `--olean-cache-dir` without probing the host filesystem.

    Precedence:
    1. Explicit `--olean-cache-dir` flag.
    2. `ANNEAL_OLEAN_CACHE_DIR` environment variable.
    3. `<TEST_TMPDIR>/anneal-olean-cache` when running under Bazel/test sandboxes
       (do not pre-create: `cargo-anneal` creates the directory `0700` and checks
       ownership).
    4. `None` (omit flag on non-Bazel invocations where `TEST_TMPDIR` is unset,
       letting `cargo-anneal` use its default cache location).
    """
    environ = os.environ if env is None else env
    if explicit:
        return _logical_abspath(pathlib.Path(explicit))
    if env_dir := environ.get("ANNEAL_OLEAN_CACHE_DIR"):
        return _logical_abspath(pathlib.Path(env_dir))
    if test_tmpdir := environ.get("TEST_TMPDIR"):
        return _logical_abspath(
            pathlib.Path(test_tmpdir) / "anneal-olean-cache"
        )
    return None


def validate_receipt(
    receipt: dict[str, Any],
    *,
    selected: bool,
    allow_unpinned_lean: bool,
) -> list[dict[str, Any]]:
    """Strictly validates a passing Anneal Receipt schema v3 payload.

    Returns any non-fatal advisory `spec_warnings` entries so callers can surface
    them visibly instead of discarding them.
    """
    schema_version = receipt.get("schema_version")
    if (
        type(schema_version) is not int
        or schema_version != _EXPECTED_RECEIPT_SCHEMA_VERSION
    ):
        raise ValueError(
            f"Unexpected Anneal receipt schema_version: {schema_version!r} "
            f"(expected {_EXPECTED_RECEIPT_SCHEMA_VERSION})"
        )

    base_status = "selected_unit_verified" if selected else "crate_verified"
    expected_status = (
        f"tainted_{base_status}" if allow_unpinned_lean else base_status
    )
    actual_status = receipt.get("status")
    if actual_status != expected_status:
        raise ValueError(
            f"Unexpected Anneal receipt status: {actual_status!r} "
            f"(expected {expected_status!r})"
        )

    expected_taint: list[str] = ["unpinned_lean"] if allow_unpinned_lean else []
    actual_taint = receipt.get("taint_reasons")
    if actual_taint != expected_taint:
        raise ValueError(
            f"Unexpected Anneal receipt taint_reasons: {actual_taint!r} "
            f"(expected {expected_taint!r})"
        )

    elaboration_sandbox = receipt.get("elaboration_sandbox")
    if (
        not isinstance(elaboration_sandbox, str)
        or elaboration_sandbox not in _ALLOWED_ELABORATION_SANDBOXES
    ):
        raise ValueError(
            "Unexpected Anneal receipt elaboration_sandbox: "
            f"{elaboration_sandbox!r} "
            f"(expected one of {sorted(_ALLOWED_ELABORATION_SANDBOXES)!r})"
        )

    if allow_unpinned_lean:
        if not isinstance(receipt.get("unpinned_lean"), dict):
            raise ValueError(
                "Tainted Anneal receipt is missing `unpinned_lean` metadata object."
            )
    else:
        if "unpinned_lean" in receipt:
            raise ValueError(
                "Pinned Anneal receipt unexpectedly contains `unpinned_lean` metadata."
            )

    # Keys gated on flags this harness never passes must be absent.
    for forbidden_key in ("sorry_declarations", "unstable_features"):
        if forbidden_key in receipt:
            raise ValueError(
                f"Anneal receipt unexpectedly contains `{forbidden_key}`: "
                f"{receipt.get(forbidden_key)!r}"
            )

    configuration = receipt.get("configuration")
    if isinstance(configuration, dict):
        assumed_stubs = configuration.get("assumed_stubs")
        if assumed_stubs:
            raise ValueError(
                "Anneal receipt unexpectedly relies on `configuration.assumed_stubs`: "
                f"{assumed_stubs!r}"
            )

    if "candidate_features" not in receipt:
        raise ValueError("Anneal receipt is missing `candidate_features` list.")
    raw_candidate_features = receipt["candidate_features"]
    if not isinstance(raw_candidate_features, list) or not all(
        isinstance(feat, str) for feat in raw_candidate_features
    ):
        raise ValueError(
            "Anneal receipt `candidate_features` must be a list of strings: "
            f"{raw_candidate_features!r}"
        )
    candidate_features: list[str] = raw_candidate_features
    if sorted(set(candidate_features)) != candidate_features:
        raise ValueError(
            "Anneal receipt `candidate_features` must be sorted and unique: "
            f"{candidate_features!r}"
        )
    disallowed_features = sorted(
        set(candidate_features) - _ALLOWED_CANDIDATE_FEATURES
    )
    if disallowed_features:
        raise ValueError(
            "Anneal receipt uses unallowed candidate_features: "
            f"{disallowed_features!r} "
            f"(allowed: {sorted(_ALLOWED_CANDIDATE_FEATURES)!r})"
        )

    if "experimental" not in receipt:
        raise ValueError("Anneal receipt is missing `experimental` bool.")
    experimental = receipt["experimental"]
    if type(experimental) is not bool:
        raise ValueError(
            f"Anneal receipt `experimental` must be a bool: {experimental!r}"
        )
    if experimental != bool(candidate_features):
        raise ValueError(
            "Anneal receipt `experimental` disagrees with `candidate_features`: "
            f"experimental={experimental!r}, "
            f"candidate_features={candidate_features!r}"
        )

    audit = receipt.get("audit")
    if not isinstance(audit, dict):
        raise ValueError(f"Anneal receipt is missing `audit` object: {audit!r}")
    if audit.get("replay") is not True:
        raise ValueError(
            f"Anneal receipt `audit.replay` must be True: {audit.get('replay')!r}"
        )
    if audit.get("exactType") is not True:
        raise ValueError(
            "Anneal receipt `audit.exactType` must be True: "
            f"{audit.get('exactType')!r}"
        )
    audit_sorries = audit.get("sorryDeclarations")
    if audit_sorries != []:
        raise ValueError(
            "Anneal receipt `audit.sorryDeclarations` must be empty: "
            f"{audit_sorries!r}"
        )
    axioms = audit.get("axioms")
    if not isinstance(axioms, list) or not all(
        isinstance(ax, str) for ax in axioms
    ):
        raise ValueError(
            f"Anneal receipt `audit.axioms` must be a list of strings: {axioms!r}"
        )
    disallowed_axioms = sorted(set(axioms) - _ALLOWED_AXIOMS)
    if disallowed_axioms:
        raise ValueError(
            "Anneal receipt `audit.axioms` contains unallowed axioms: "
            f"{disallowed_axioms!r} (allowed: {sorted(_ALLOWED_AXIOMS)!r})"
        )

    census = receipt.get("census")
    if not isinstance(census, list):
        raise ValueError(f"Anneal receipt is missing `census` list: {census!r}")
    if not selected and not census:
        raise ValueError("Whole-crate Anneal receipt has an empty `census`.")
    for idx, entry in enumerate(census):
        if not isinstance(entry, dict):
            raise ValueError(
                f"Anneal receipt `census[{idx}]` must be an object: {entry!r}"
            )
        for field in ("has_body", "selected", "required"):
            if type(entry.get(field)) is not bool:
                raise ValueError(
                    f"Anneal receipt `census[{idx}].{field}` must be a bool: "
                    f"{entry.get(field)!r}"
                )
        if not selected and entry["required"] and not entry["selected"]:
            raise ValueError(
                "Whole-crate Anneal receipt has unverified required census item: "
                f"{entry.get('path') or entry.get('def_id')!r}"
            )

    advisory_warnings: list[dict[str, Any]] = []
    if "spec_warnings" not in receipt:
        if not allow_unpinned_lean:
            raise ValueError(
                "Pinned Anneal receipt is missing `spec_warnings` list."
            )
    else:
        spec_warnings = receipt["spec_warnings"]
        if not isinstance(spec_warnings, list):
            raise ValueError(
                "Anneal receipt `spec_warnings` must be a list: "
                f"{spec_warnings!r}"
            )
        for idx, warning in enumerate(spec_warnings):
            if not isinstance(warning, dict):
                raise ValueError(
                    f"Anneal receipt `spec_warnings[{idx}]` must be an object: "
                    f"{warning!r}"
                )
            code = warning.get("code")
            if isinstance(code, str) and code in _FATAL_SPEC_WARNING_CODES:
                decl = warning.get("declaration", "<unknown>")
                msg = warning.get("message", "")
                raise ValueError(
                    f"Anneal receipt reports fatal spec_warning `{code}` on "
                    f"`{decl}`: {msg}"
                )
            advisory_warnings.append(warning)

    return advisory_warnings


def _prepare_artifacts_dir(base_dir: pathlib.Path) -> pathlib.Path:
    """Prepares a clean, non-existent `anneal-artifacts` child under `base_dir`."""
    base_dir.mkdir(parents=True, exist_ok=True)
    artifacts_dir = base_dir / _ARTIFACTS_CHILD_DIR
    if artifacts_dir.is_symlink() or artifacts_dir.is_file():
        artifacts_dir.unlink()
    elif artifacts_dir.exists():
        shutil.rmtree(artifacts_dir)
    return artifacts_dir


def _query_lean_libdir(lean_bin: pathlib.Path) -> str:
    """Queries the resolved Lean binary directly for its standard-library dir."""
    proc = subprocess.run(
        [str(lean_bin), "--print-libdir"],
        check=True,
        capture_output=True,
        text=True,
    )
    libdir = proc.stdout.strip()
    if not libdir:
        raise ValueError(f"`{lean_bin} --print-libdir` returned empty output.")
    return libdir


def _print_exported_lean_path(
    artifacts_dir: pathlib.Path, lean_bin: pathlib.Path
) -> None:
    lean_lib_dir = artifacts_dir / "lean-lib"
    if lean_lib_dir.is_dir():
        libdir = _query_lean_libdir(lean_bin)
        print(f"LEAN_PATH={lean_lib_dir}:{libdir}")


def _build_command(
    *,
    args: argparse.Namespace,
    toolchains: ToolchainConfig,
    crate_root: pathlib.Path,
    extra_sources: Sequence[pathlib.Path],
    spec_mappings: Sequence[tuple[str, pathlib.Path]],
    proof_mappings: Sequence[tuple[str, pathlib.Path]],
    artifacts_dir: pathlib.Path,
    export_lean_lib: bool,
) -> list[str]:
    cmd: list[str] = [
        str(toolchains.cargo_anneal_bin),
        "verify",
        "rustc",
        str(crate_root),
        "--crate-name",
        args.crate_name,
        "--edition",
        args.edition,
        "--target",
        args.target,
        "--capture",
        str(toolchains.capture_bin),
        "--sysroot",
        str(toolchains.rust_sysroot),
        "--lean",
        str(toolchains.lean_bin),
        "--artifacts",
        str(artifacts_dir),
        # cargo-anneal prints a human-readable report by default; the runner
        # parses and validates the JSON receipt.
        "--format",
        "json",
        "--spec-decl",
        args.spec_decl,
        "--theorem",
        args.theorem,
    ]
    for src in extra_sources:
        cmd.extend(["--source-file", str(src)])
    for cfg in args.cfgs or ():
        cmd.extend(["--cfg", cfg])
    for mod, path in spec_mappings:
        cmd.extend(["--spec-file", f"{mod}={path}"])
    for mod, path in proof_mappings:
        cmd.extend(["--proof-file", f"{mod}={path}"])
    for item in args.selects or ():
        cmd.extend(["--select", item])
    if args.allow_unpinned_lean:
        cmd.append("--allow-unpinned-lean")
    if args.lean_memory_mb is not None:
        cmd.extend(["--lean-memory-mb", str(args.lean_memory_mb)])
    if args.panic is not None:
        cmd.extend(["--panic", args.panic])
    olean_cache_dir = _resolve_olean_cache_dir(args.olean_cache_dir)
    if olean_cache_dir is not None:
        cmd.extend(["--olean-cache-dir", str(olean_cache_dir)])
    if export_lean_lib:
        cmd.append("--export-lean-lib")
    return cmd


def _run_anneal(
    *,
    args: argparse.Namespace,
    toolchains: ToolchainConfig,
    crate_root: pathlib.Path,
    extra_sources: Sequence[pathlib.Path],
    spec_mappings: Sequence[tuple[str, pathlib.Path]],
    proof_mappings: Sequence[tuple[str, pathlib.Path]],
    artifacts_dir: pathlib.Path,
    export_lean_lib: bool,
) -> dict[str, Any]:
    cmd = _build_command(
        args=args,
        toolchains=toolchains,
        crate_root=crate_root,
        extra_sources=extra_sources,
        spec_mappings=spec_mappings,
        proof_mappings=proof_mappings,
        artifacts_dir=artifacts_dir,
        export_lean_lib=export_lean_lib,
    )
    proc = subprocess.run(cmd, check=False, capture_output=True, text=True)

    if export_lean_lib:
        if proc.returncode == 0:
            _print_exported_lean_path(artifacts_dir, toolchains.lean_bin)
        else:
            # Export LEAN_PATH best-effort on failure so interactive debugging
            # works without masking the underlying cargo-anneal failure receipt.
            try:
                _print_exported_lean_path(artifacts_dir, toolchains.lean_bin)
            except (subprocess.CalledProcessError, ValueError, OSError) as exc:
                print(
                    f"Warning: failed to compute exported LEAN_PATH: {exc}",
                    file=sys.stderr,
                )

    parsed_receipt: dict[str, Any] | None = None
    stdout_text = proc.stdout.strip()
    if stdout_text:
        try:
            loaded = json.loads(stdout_text)
            if isinstance(loaded, dict):
                parsed_receipt = loaded
        except json.JSONDecodeError:
            parsed_receipt = None

    if proc.returncode != 0:
        stderr_text = proc.stderr.strip()
        if parsed_receipt is not None:
            if stderr_text:
                sys.stderr.write(proc.stderr)
                if not proc.stderr.endswith("\n"):
                    sys.stderr.write("\n")
            status = parsed_receipt.get("status")
            phase = parsed_receipt.get("phase")
            detail = parsed_receipt.get("detail")
            stderr_suffix = f"\nstderr:\n{stderr_text}" if stderr_text else ""
            raise RuntimeError(
                f"cargo-anneal failed (exit {proc.returncode}, status={status!r}, "
                f"phase={phase!r}): {detail}{stderr_suffix}"
            )
        raise RuntimeError(
            f"cargo-anneal failed (exit {proc.returncode}): "
            f"{stderr_text or stdout_text or 'no output'}"
        )

    if parsed_receipt is None:
        raise ValueError(
            f"cargo-anneal exited 0 without a valid JSON receipt object: "
            f"{stdout_text!r}"
        )

    advisory_warnings = validate_receipt(
        parsed_receipt,
        selected=bool(args.selects),
        allow_unpinned_lean=bool(args.allow_unpinned_lean),
    )
    for warning in advisory_warnings:
        code = warning.get("code", "warning")
        decl = warning.get("declaration", "<unknown>")
        msg = warning.get("message", "")
        print(
            f"Warning: Anneal spec_warning `{code}` on `{decl}`: {msg}",
            file=sys.stderr,
        )
    return parsed_receipt


def _skip(
    reason: str,
    _spec_mappings: Sequence[tuple[str, pathlib.Path]] = (),
    _proof_mappings: Sequence[tuple[str, pathlib.Path]] = (),
) -> int:
    """Reports a skip (0 on CQ, 77 locally) after unconditional static Lean checks."""
    if _is_ci_environment():
        print(
            "SKIPPED FULL ANNEAL VERIFICATION ON CQ/SWARMING "
            f"(https://fxbug.dev/583932648): {reason}.\n"
            "Static Lean construct checks passed; exiting 0 until prebuilt "
            "Anneal and Lean 4 toolchains are rolled out."
        )
        return 0
    print(
        f"SKIPPED: {reason}.\n"
        "Static Lean construct checks passed, but Anneal capture and Lean 4 "
        "proof checking did NOT run.\n"
        "See //build/testing/formal_verification/TOOLCHAIN_SETUP.md to install "
        "Anneal and its pinned toolchains."
    )
    return _LOCAL_SKIP_EXIT_CODE


def main(argv: Sequence[str] | None = None) -> int:
    args = parse_args(argv)
    if os.environ.get("ANNEAL_ALLOW_UNPINNED_LEAN") == "1":
        args.allow_unpinned_lean = True

    crate_srcs = [_resolve_logical_path(p) for p in args.crate_srcs]
    explicit_root = (
        _resolve_logical_path(args.crate_root) if args.crate_root else None
    )

    for required_file in crate_srcs:
        if not required_file.is_file():
            raise ValueError(
                f"Required Rust input file does not exist: {required_file}"
            )

    crate_root, extra_sources = select_crate_root(crate_srcs, explicit_root)
    spec_mappings, proof_mappings = parse_module_file_args(
        args.spec_files, args.proof_files
    )
    # Run static forbidden-construct audit unconditionally on every invocation
    # (both skip mode and full verification, including unpinned runs).
    lean_source_audit.check_forbidden_lean_source_files(
        [path for _, path in spec_mappings],
        [path for _, path in proof_mappings],
    )

    toolchains = ToolchainConfig.resolve_if_configured(
        cargo_anneal=args.cargo_anneal,
        capture=args.capture,
        rustc=args.rustc,
        sysroot=args.sysroot,
        lean=args.lean,
        lean_bin_dir=args.lean_bin_dir,
        allow_unconfigured=args.if_toolchains_present,
    )
    if toolchains is None:
        return _skip(
            "no Anneal toolchain is configured", spec_mappings, proof_mappings
        )
    if args.if_toolchains_present and not _host_supported():
        return _skip(
            "Anneal capture supports only linux-x64 hosts",
            spec_mappings,
            proof_mappings,
        )
    if args.if_toolchains_present and not _elaboration_sandbox_available():
        return _skip(
            "neither `bwrap` nor a Landlock LSM is available for Anneal's "
            "elaboration sandbox",
            spec_mappings,
            proof_mappings,
        )

    if args.keep_workdir:
        base_dir = _logical_abspath(pathlib.Path(args.keep_workdir))
        artifacts_dir = _prepare_artifacts_dir(base_dir)
        receipt = _run_anneal(
            args=args,
            toolchains=toolchains,
            crate_root=crate_root,
            extra_sources=extra_sources,
            spec_mappings=spec_mappings,
            proof_mappings=proof_mappings,
            artifacts_dir=artifacts_dir,
            export_lean_lib=True,
        )
        print(
            f"Anneal verification succeeded: status={receipt['status']} "
            f"artifacts={artifacts_dir}"
        )
        return 0

    undeclared_outputs_dir = os.environ.get("TEST_UNDECLARED_OUTPUTS_DIR")
    if undeclared_outputs_dir:
        base_dir = _logical_abspath(pathlib.Path(undeclared_outputs_dir))
        artifacts_dir = _prepare_artifacts_dir(base_dir)
        receipt = _run_anneal(
            args=args,
            toolchains=toolchains,
            crate_root=crate_root,
            extra_sources=extra_sources,
            spec_mappings=spec_mappings,
            proof_mappings=proof_mappings,
            artifacts_dir=artifacts_dir,
            export_lean_lib=False,
        )
        print(f"Anneal verification succeeded: status={receipt['status']}")
        return 0

    with tempfile.TemporaryDirectory(
        prefix=f"fuchsia_anneal_{args.crate_name}_"
    ) as tmp:
        artifacts_dir = _prepare_artifacts_dir(pathlib.Path(tmp))
        receipt = _run_anneal(
            args=args,
            toolchains=toolchains,
            crate_root=crate_root,
            extra_sources=extra_sources,
            spec_mappings=spec_mappings,
            proof_mappings=proof_mappings,
            artifacts_dir=artifacts_dir,
            export_lean_lib=False,
        )
        print(f"Anneal verification succeeded: status={receipt['status']}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
