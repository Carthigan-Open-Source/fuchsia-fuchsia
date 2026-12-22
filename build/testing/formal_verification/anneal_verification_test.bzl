# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Bazel macro for formally verifying Fuchsia Rust core crates with Anneal and Lean 4."""

load("//build/bazel/platforms:constraints.bzl", "HOST_OS_CONSTRAINTS")
load("//build/bazel/rules/host_tests:host_test.bzl", "host_test")

visibility([
    "//build/...",
    "//sdk/...",
    "//src/...",
    "//vendor/...",
    "//zircon/...",
])

# Module roots owned by Anneal itself (trusted model, theory library, captured
# MIR, and generated proof obligation). Caller packages may not declare files
# under these roots, preventing shadowing of verifier-owned modules.
# `cargo-anneal` rejects its other reserved roots itself; these are checked
# here to fail at analysis time with a clearer message.
_RESERVED_ANNEAL_ROOTS = (
    "Anneal",
    "Captured",
    "Expected",
    "Init",
    "Lake",
    "Lean",
    "SpecPreflight",
    "Std",
    "Trusted",
    "TrustedBoundary",
)

_ASCII_LETTERS = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz"
_ASCII_DIGITS = "0123456789"

def _is_lean_ident_segment(segment):
    # ASCII only, matching `anneal_verify.py`'s `_LEAN_IDENT_SEGMENT_RE`;
    # Starlark's `isalpha`/`isalnum` would also accept non-ASCII letters.
    if not segment:
        return False
    if segment[0] not in _ASCII_LETTERS + "_":
        return False
    for ch in segment.elems():
        if ch not in _ASCII_LETTERS + _ASCII_DIGITS + "_":
            return False
    return True

def _derive_lean_module(label, role_dir):
    """Derives an Anneal Lean module name from a package-local `<role_dir>/*.lean` label."""
    if not label:
        fail("anneal_verification_test: empty Lean label in `{}_lean`".format(role_dir))
    rel = label[1:] if label.startswith(":") else label
    if "//" in rel or "@" in rel or ":" in rel:
        fail(
            ("anneal_verification_test: `{}_lean` label `{}` must be a package-local " +
             "file under `{}/` (cross-package labels are not permitted)").format(
                role_dir,
                label,
                role_dir,
            ),
        )
    prefix = role_dir + "/"
    if not rel.startswith(prefix) or not rel.endswith(".lean"):
        fail(
            "anneal_verification_test: `{}_lean` label `{}` must be a `.lean` file under `{}/`".format(
                role_dir,
                label,
                role_dir,
            ),
        )
    inner = rel[len(prefix):-len(".lean")]
    segments = inner.split("/")
    for seg in segments:
        if seg == ".." or not _is_lean_ident_segment(seg):
            fail(
                "anneal_verification_test: invalid Lean module segment `{}` in `{}`".format(
                    seg,
                    label,
                ),
            )
    if segments[0] in _RESERVED_ANNEAL_ROOTS:
        fail(
            "anneal_verification_test: Lean module `{}` uses reserved Anneal root `{}`".format(
                ".".join(segments),
                segments[0],
            ),
        )
    return ".".join(segments)

def anneal_verification_test(
        name,
        crate_name,
        crate_srcs,
        edition,
        spec_lean,
        proof_lean,
        crate_root = None,
        cfg = [],
        spec_decl = "Spec:Spec.specs",
        theorem = "Proof:Proof.verify",
        select = [],
        panic = None,
        lean_memory_mb = None,
        tags = [],
        timeout = "long",
        visibility = None):
    """Defines an Anneal formal verification host test for a Rust core crate.

    Subject-only attributes describe the verified Rust crate and its reviewed
    Lean specification (`spec/*.lean`) and proof (`proof/*.lean`) sources.

    The test runs against developer-installed toolchains (see `TOOLCHAIN_SETUP.md`): `cargo-anneal`,
    `anneal-rustc-capture`, the pinned nightly Rust sysroot, and the pinned
    Lean 4. When none is configured, `anneal_verify.py` runs static Lean source
    checks and exits with code `77` locally (`SKIPPED` under
    `fx test`) or 0 on CQ.

    Args:
        name: Name of the generated `host_test` target.
        crate_name: Rust crate name (e.g. `"ebpf_core"`).
        crate_srcs: List of labels for the Rust source files in the crate.
        edition: Required Rust edition matching the production crate (e.g. `"2024"`).
        spec_lean: List of package-local labels for specification Lean files under `spec/`.
        proof_lean: List of package-local labels for proof Lean files under `proof/`.
        crate_root: Optional label for the crate root Rust file. When omitted,
            `anneal_verify.py` defaults to the unique `lib.rs` in `crate_srcs` and
            fails closed if absent or ambiguous.
        cfg: Optional list of conditional-compilation `cfg` flags matching the
            production crate.
        spec_decl: Specification declaration (`[MODULE:]DECL`, default `"Spec:Spec.specs"`).
        theorem: Proof theorem declaration (`[MODULE:]DECL`, default `"Proof:Proof.verify"`).
        select: Optional list of crate-relative Rust item paths to verify; omit
            to require whole-crate verification.
        panic: Optional panic strategy (`"unwind"` or `"abort"`) matching the
            production crate. When omitted, `cargo-anneal` captures with
            `"unwind"`.
        lean_memory_mb: Optional per-Lean-process memory limit in MiB, passed
            to `cargo-anneal` for proofs that need more than its default.
        tags: Optional Bazel test tags. Caller-supplied `"manual"` is rejected.
        timeout: Bazel test timeout category (default `"long"`).
        visibility: Target visibility.
    """
    if not crate_name:
        fail("anneal_verification_test: `crate_name` must be non-empty")
    if not crate_srcs:
        fail("anneal_verification_test: `crate_srcs` must be non-empty")
    if edition not in ("2015", "2018", "2021", "2024"):
        fail(
            "anneal_verification_test: `edition` must be one of " +
            "2015, 2018, 2021, 2024, got `{}`".format(edition),
        )
    if not spec_lean:
        fail("anneal_verification_test: `spec_lean` must be non-empty")
    if not proof_lean:
        fail("anneal_verification_test: `proof_lean` must be non-empty")
    if panic not in (None, "unwind", "abort"):
        fail("anneal_verification_test: `panic` must be `unwind` or `abort`")
    if lean_memory_mb != None and (type(lean_memory_mb) != "int" or lean_memory_mb <= 0):
        fail("anneal_verification_test: `lean_memory_mb` must be a positive integer")

    # Reject caller-supplied `"manual"` tags so individual crates cannot opt
    # themselves out of CQ, where the test runs its static checks.
    if "manual" in tags:
        fail(
            "anneal_verification_test: callers may not pass `\"manual\"` in `tags`; " +
            "CQ enablement is managed centrally by //build/testing/formal_verification",
        )

    seen_modules = {}
    spec_mappings = []
    for spec in spec_lean:
        mod = _derive_lean_module(spec, "spec")
        if mod in seen_modules:
            fail(
                "anneal_verification_test: duplicate Lean module `{}` from `{}` and `{}`".format(
                    mod,
                    seen_modules[mod],
                    spec,
                ),
            )
        seen_modules[mod] = spec
        spec_mappings.append((mod, spec))

    proof_mappings = []
    for proof in proof_lean:
        mod = _derive_lean_module(proof, "proof")
        if mod in seen_modules:
            fail(
                "anneal_verification_test: duplicate Lean module `{}` from `{}` and `{}`".format(
                    mod,
                    seen_modules[mod],
                    proof,
                ),
            )
        seen_modules[mod] = proof
        proof_mappings.append((mod, proof))

    all_inputs = list(crate_srcs)
    if crate_root != None and crate_root not in all_inputs:
        all_inputs.append(crate_root)
    all_inputs.extend(spec_lean)
    all_inputs.extend(proof_lean)

    verify_args = [
        "--crate-name",
        crate_name,
        "--edition",
        edition,
        "--spec-decl",
        spec_decl,
        "--theorem",
        theorem,
    ]

    if crate_root != None:
        verify_args.extend(["--crate-root", "$(rootpath {})".format(crate_root)])

    for src in crate_srcs:
        verify_args.extend(["--crate-src", "$(rootpath {})".format(src)])

    for flag in cfg:
        verify_args.extend(["--cfg", flag])

    for mod, spec in spec_mappings:
        verify_args.extend(["--spec-file", "{}=$(rootpath {})".format(mod, spec)])

    for mod, proof in proof_mappings:
        verify_args.extend(["--proof-file", "{}=$(rootpath {})".format(mod, proof)])

    for item in select:
        verify_args.extend(["--select", item])

    if panic != None:
        verify_args.extend(["--panic", panic])

    if lean_memory_mb != None:
        verify_args.extend(["--lean-memory-mb", str(lean_memory_mb)])

    host_test(
        name = name,
        binary = "//build/testing/formal_verification:anneal_verify",
        test_args = verify_args + ["--if-toolchains-present"],
        data = all_inputs + [
            "//build/bazel/rules/python:python_interpreter_as_test_data",
        ],
        host_test_wrapper_template = "//build/bazel:templates/template.host_py_test_wrapper.sh",
        host_test_wrapper_generator_args = [
            "--python-test-interpreter=test_data/python3",
        ],
        skipped_test_exit_code = 77,
        tags = tags,
        target_compatible_with = HOST_OS_CONSTRAINTS,
        timeout = timeout,
        visibility = visibility,
    )
