# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Starlark unit tests for `//build/vx:lean_roles.bzl` and `lean_compile.bzl`."""

load("@bazel_skylib//lib:unittest.bzl", "asserts", "unittest")
load(
    "//build/vx:lean_compile.bzl",
    "DEFAULT_ALLOWED_AXIOMS",
    "build_lean_env_audit_args",
)
load("//build/vx:lean_roles.bzl", "validate_role_deps", "validate_role_for_package")

visibility(["//build/vx/tests"])

_VALID_PACKAGE_ROLE_CASES = [
    ("//sdk/vx/tcb/unicode:utf8", "sdk/vx/tcb/unicode", "", "trusted"),
    ("//sdk/vx/tcb/unicode:utf8", "sdk/vx/tcb/unicode", "trusted", "trusted"),
    ("//sdk/vx/tcb/unicode/tests:utf8_test", "sdk/vx/tcb/unicode/tests", "", "test"),
    ("//sdk/vx/tcb/unicode/tests:utf8_test", "sdk/vx/tcb/unicode/tests", "test", "test"),
    ("//sdk/vx/tcb/tests:tcb_test", "sdk/vx/tcb/tests", "", "test"),
    ("//sdk/vx/vx_core/specs:spec", "sdk/vx/vx_core/specs", "", "spec"),
    ("//sdk/vx/vx_core/specs:spec", "sdk/vx/vx_core/specs", "spec", "spec"),
    ("//src/foo/specs:spec", "src/foo/specs", "", "spec"),
    ("//examples/foo/specs:spec", "examples/foo/specs", "", "spec"),
    ("//sdk/vx/vx_core/proofs:proof", "sdk/vx/vx_core/proofs", "", "proof"),
    ("//sdk/vx/proof_lib/unicode:utf8_proofs", "sdk/vx/proof_lib/unicode", "", "proof"),
    ("//sdk/vx/proof_lib/unicode:utf8_proofs", "sdk/vx/proof_lib/unicode", "proof", "proof"),
    # `trusted/` is not a special directory role segment outside `//sdk/vx/tcb/`.
    ("//sdk/vx/vx_core/trusted:lib", "sdk/vx/vx_core/trusted", "", "proof"),
    ("//sdk/vx/vx_core/tests:core_test", "sdk/vx/vx_core/tests", "", "test"),
    ("//build/vx/tests/specs:fixture_spec", "build/vx/tests/specs", "", "spec"),
    ("//build/vx/tests/proofs:fixture_proof", "build/vx/tests/proofs", "", "proof"),
]

_INVALID_PACKAGE_ROLE_CASES = [
    # Unknown explicit role.
    ("//sdk/vx/vx_core/proofs:p", "sdk/vx/vx_core/proofs", "unknown"),
    # Explicit role conflicts with enclosing directory role.
    ("//sdk/vx/tcb/unicode:utf8", "sdk/vx/tcb/unicode", "proof"),
    ("//sdk/vx/tcb/unicode:utf8", "sdk/vx/tcb/unicode", "test"),
    ("//sdk/vx/tcb/unicode/tests:t", "sdk/vx/tcb/unicode/tests", "trusted"),
    ("//sdk/vx/vx_core/specs:s", "sdk/vx/vx_core/specs", "proof"),
    ("//sdk/vx/vx_core/proofs:p", "sdk/vx/vx_core/proofs", "spec"),
    # `trusted` is confined to `//sdk/vx/tcb/`.
    ("//sdk/vx/vx_core:lib", "sdk/vx/vx_core", "trusted"),
    ("//sdk/vx/vx_core/trusted:lib", "sdk/vx/vx_core/trusted", "trusted"),
    ("//src/foo/trusted:lib", "src/foo/trusted", "trusted"),
    # `spec` requires a `specs/` segment under an allowed root.
    ("//sdk/vx/vx_core:lib", "sdk/vx/vx_core", "spec"),
    ("//tools/foo/specs:s", "tools/foo/specs", ""),
    # Nested role directories are forbidden outside `//build/vx/tests/`.
    ("//sdk/vx/vx_core/specs/proofs:p", "sdk/vx/vx_core/specs/proofs", ""),
    ("//sdk/vx/vx_core/proofs/tests:t", "sdk/vx/vx_core/proofs/tests", ""),
    ("//sdk/vx/tcb/unicode/tests/proofs:p", "sdk/vx/tcb/unicode/tests/proofs", ""),
    ("//build/vx/tests/specs/proofs:p", "build/vx/tests/specs/proofs", ""),
]

_ROLE_DEP_MATRIX = [
    # (role, warnings_as_errors, dep_role, expected_ok)
    ("trusted", True, "trusted", True),
    ("trusted", True, "spec", False),
    ("trusted", True, "proof", False),
    ("trusted", True, "test", False),
    ("trusted", False, "trusted", False),
    ("spec", True, "trusted", True),
    ("spec", True, "spec", True),
    ("spec", True, "proof", False),
    ("spec", True, "test", False),
    ("spec", False, "trusted", False),
    ("proof", True, "trusted", True),
    ("proof", True, "spec", True),
    ("proof", True, "proof", True),
    ("proof", True, "test", False),
    ("proof", False, "proof", True),
    ("test", True, "trusted", True),
    ("test", True, "spec", True),
    ("test", True, "proof", True),
    ("test", True, "test", True),
    ("test", False, "test", True),
]

def _lean_roles_test_impl(ctx):
    env = unittest.begin(ctx)

    for label_str, pkg, explicit, expected_role in _VALID_PACKAGE_ROLE_CASES:
        role, err = validate_role_for_package(label_str, pkg, explicit)
        asserts.equals(
            env,
            None,
            err,
            "unexpected error for ({}, {}, {}): {}".format(label_str, pkg, explicit, err),
        )
        asserts.equals(
            env,
            expected_role,
            role,
            "wrong role for ({}, {}, {})".format(label_str, pkg, explicit),
        )

    for label_str, pkg, explicit in _INVALID_PACKAGE_ROLE_CASES:
        _, err = validate_role_for_package(label_str, pkg, explicit)
        asserts.true(
            env,
            err != None,
            "expected error for ({}, {}, {})".format(label_str, pkg, explicit),
        )

    for role, warnings_as_errors, dep_role, expected_ok in _ROLE_DEP_MATRIX:
        err = validate_role_deps(
            "//pkg:target",
            role,
            [("//pkg:dep", dep_role)],
            warnings_as_errors = warnings_as_errors,
        )
        if expected_ok:
            asserts.equals(
                env,
                None,
                err,
                "expected ({}, werror={}) -> {} to pass, got: {}".format(
                    role,
                    warnings_as_errors,
                    dep_role,
                    err,
                ),
            )
        else:
            asserts.true(
                env,
                err != None,
                "expected ({}, werror={}) -> {} to fail".format(
                    role,
                    warnings_as_errors,
                    dep_role,
                ),
            )

    cli_args = build_lean_env_audit_args(
        "//pkg:test",
        [
            ("sdk.vx.tcb.unicode.Utf8", "trusted"),
            ("sdk.vx.tcb.unicode.Utf8", "trusted"),
            ("sdk.vx.tcb.unicode.tests.Utf8Test", "test"),
        ],
        DEFAULT_ALLOWED_AXIOMS,
    )
    asserts.equals(
        env,
        [
            "--allow-axiom=propext",
            "--allow-axiom=Classical.choice",
            "--allow-axiom=Quot.sound",
            "--module=sdk.vx.tcb.unicode.Utf8:trusted",
            "--module=sdk.vx.tcb.unicode.tests.Utf8Test:test",
        ],
        cli_args,
    )

    return unittest.end(env)

lean_roles_test = unittest.make(_lean_roles_test_impl)
