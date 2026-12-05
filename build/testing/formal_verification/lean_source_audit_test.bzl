# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Bazel macro for static Lean 4 forbidden-construct audits in CQ."""

load("//build/bazel/platforms:constraints.bzl", "HOST_OS_CONSTRAINTS")
load("//build/bazel/rules/host_tests:host_test.bzl", "host_test")

visibility([
    "//build/...",
    "//sdk/...",
    "//src/...",
    "//zircon/...",
])

def _validate_lean_label(label, role_dir):
    """Validates a package-local `.lean` label under `<role_dir>/`."""
    if type(label) != "string" or not label:
        fail(
            "lean_source_audit_test: empty or non-string Lean label in `{}_lean`".format(
                role_dir,
            ),
        )
    rel = label[1:] if label.startswith(":") else label
    if "//" in rel or "@" in rel or ":" in rel or "\\" in rel:
        fail(
            ("lean_source_audit_test: `{}_lean` label `{}` must be a package-local " +
             "file under `{}/` (cross-package labels are not permitted)").format(
                role_dir,
                label,
                role_dir,
            ),
        )
    prefix = role_dir + "/"
    if not rel.startswith(prefix) or not rel.endswith(".lean"):
        fail(
            "lean_source_audit_test: `{}_lean` label `{}` must be a `.lean` file under `{}/`".format(
                role_dir,
                label,
                role_dir,
            ),
        )
    inner = rel[len(prefix):-len(".lean")]
    if not inner:
        fail(
            "lean_source_audit_test: `{}_lean` label `{}` has an empty filename".format(
                role_dir,
                label,
            ),
        )
    for seg in inner.split("/"):
        if not seg or seg in (".", ".."):
            fail(
                "lean_source_audit_test: `{}_lean` label `{}` has invalid path segment `{}`".format(
                    role_dir,
                    label,
                    seg,
                ),
            )
    return rel

def lean_source_audit_test(
        name,
        spec_lean = [],
        proof_lean = [],
        tags = [],
        timeout = "short",
        visibility = ["//:__subpackages__"]):
    """Defines a host test that audits Lean sources for forbidden constructs.

    Runs `lean_source_audit_cli` unconditionally (never skipping) on staged
    package-local `spec/` and `proof/` Lean files, rejecting `axiom`, `opaque`,
    `unsafe`, `implemented_by`, `extern`, `native_decide`, `partial`, `admit`,
    `sorry`, `sorryAx`, and `debug_sorry` outside comments and string literals.

    Args:
        name: Name of the generated `host_test` target.
        spec_lean: Optional list of package-local `.lean` labels under `spec/`.
        proof_lean: Optional list of package-local `.lean` labels under `proof/`.
            At least one of `spec_lean` or `proof_lean` must be non-empty.
        tags: Optional Bazel test tags. Caller-supplied `"manual"` is rejected.
        timeout: Bazel test timeout category (default `"short"`).
        visibility: Target visibility.
    """
    if type(spec_lean) not in ("list", "tuple"):
        fail("lean_source_audit_test: `spec_lean` must be a list of labels")
    if type(proof_lean) not in ("list", "tuple"):
        fail("lean_source_audit_test: `proof_lean` must be a list of labels")
    if not spec_lean and not proof_lean:
        fail("lean_source_audit_test: at least one of `spec_lean` or `proof_lean` must be non-empty")
    if "manual" in tags:
        fail(
            "lean_source_audit_test: callers may not pass `\"manual\"` in `tags`; " +
            "targets must run whenever reached by CQ or fx test",
        )

    seen_paths = {}
    audit_args = []
    for spec in spec_lean:
        rel = _validate_lean_label(spec, "spec")
        if rel in seen_paths:
            fail(
                "lean_source_audit_test: duplicate Lean file `{}` (from `{}` and `{}`)".format(
                    rel,
                    seen_paths[rel],
                    spec,
                ),
            )
        seen_paths[rel] = spec
        audit_args.extend(["--spec-file", "$(rootpath {})".format(spec)])

    for proof in proof_lean:
        rel = _validate_lean_label(proof, "proof")
        if rel in seen_paths:
            fail(
                "lean_source_audit_test: duplicate Lean file `{}` (from `{}` and `{}`)".format(
                    rel,
                    seen_paths[rel],
                    proof,
                ),
            )
        seen_paths[rel] = proof
        audit_args.extend(["--proof-file", "$(rootpath {})".format(proof)])

    host_test(
        name = name,
        binary = "//build/testing/formal_verification:lean_source_audit_cli",
        test_args = audit_args,
        data = list(spec_lean) + list(proof_lean) + [
            "//build/bazel/rules/python:python_interpreter_as_test_data",
        ],
        host_test_wrapper_template = "//build/bazel:templates/template.host_py_test_wrapper.sh",
        host_test_wrapper_generator_args = [
            "--python-test-interpreter=test_data/python3",
        ],
        tags = tags,
        target_compatible_with = HOST_OS_CONSTRAINTS,
        timeout = timeout,
        visibility = visibility,
    )
