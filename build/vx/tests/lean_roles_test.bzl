# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Starlark unit tests for `//build/vx:lean_roles.bzl` and `lean_compile.bzl`."""

load("@bazel_skylib//lib:unittest.bzl", "asserts", "unittest")
load(
    "//build/vx:lean_compile.bzl",
    "DEFAULT_ALLOWED_AXIOMS",
    "build_lean_env_audit_args",
    "resolve_lean_module_paths",
)
load("//build/vx:lean_roles.bzl", "validate_role_deps", "validate_role_for_package")

visibility(["//build/vx/tests"])

_VALID_PACKAGE_ROLE_CASES = [
    ("//sdk/vx/tcb/unicode:utf8", "sdk/vx/tcb/unicode", "", "Utf8.lean", "trusted"),
    ("//sdk/vx/tcb/unicode:utf8", "sdk/vx/tcb/unicode", "trusted", "Utf8.lean", "trusted"),
    ("//sdk/vx/tcb/zircon/types:zx", "sdk/vx/tcb/zircon/types", "trusted", "Zx.lean", "trusted"),
    ("//sdk/vx/tcb/zircon/types:types", "sdk/vx/tcb/zircon/types", "trusted", "Types.lean", "trusted"),
    ("//sdk/vx/tcb/unicode/tests:utf8_test", "sdk/vx/tcb/unicode/tests", "", "Utf8Test.lean", "test"),
    ("//sdk/vx/tcb/unicode/tests:utf8_test", "sdk/vx/tcb/unicode/tests", "test", "Utf8Test.lean", "test"),
    ("//sdk/vx/tcb/tests:tcb_test", "sdk/vx/tcb/tests", "", "TcbTest.lean", "test"),
    ("//sdk/vx/vx_core/specs:spec", "sdk/vx/vx_core/specs", "", "Spec.lean", "spec"),
    ("//sdk/vx/vx_core/specs:spec", "sdk/vx/vx_core/specs", "spec", "Spec.lean", "spec"),
    ("//src/foo/specs:spec", "src/foo/specs", "", "Spec.lean", "spec"),
    ("//examples/foo/specs:spec", "examples/foo/specs", "", "Spec.lean", "spec"),
    ("//sdk/vx/vx_core/proofs:proof", "sdk/vx/vx_core/proofs", "", "Proof.lean", "proof"),
    ("//sdk/vx/proof_lib/unicode:utf8_proofs", "sdk/vx/proof_lib/unicode", "", "Proofs.lean", "proof"),
    ("//sdk/vx/proof_lib/unicode:utf8_proofs", "sdk/vx/proof_lib/unicode", "proof", "Proofs.lean", "proof"),
    # `trusted/` is not a special directory role segment outside `//sdk/vx/tcb/`.
    ("//sdk/vx/vx_core/trusted:lib", "sdk/vx/vx_core/trusted", "", "Lib.lean", "proof"),
    ("//sdk/vx/vx_core/tests:core_test", "sdk/vx/vx_core/tests", "", "CoreTest.lean", "test"),
    ("//build/vx/tests/specs:fixture_spec", "build/vx/tests/specs", "", "Spec.lean", "spec"),
    ("//build/vx/tests/proofs:fixture_proof", "build/vx/tests/proofs", "", "Proof.lean", "proof"),
    # Vendored ISA package permits explicit `trusted` only on Linux-free ISA/Pure/Core files,
    # while defaulting omitted `role` to `proof` (including for `ProofLib`).
    (
        "//third_party/arm64-semantics:isa",
        "third_party/arm64-semantics",
        "trusted",
        "src/Arm64/Trusted/ISA.lean",
        "trusted",
    ),
    (
        "//third_party/arm64-semantics:isa_decode",
        "third_party/arm64-semantics",
        "trusted",
        "src/Arm64/Trusted/ISA/Decode.lean",
        "trusted",
    ),
    (
        "//third_party/arm64-semantics:pure_bytes",
        "third_party/arm64-semantics",
        "trusted",
        "src/Arm64/Trusted/Pure/Bytes.lean",
        "trusted",
    ),
    (
        "//third_party/arm64-semantics:specs_dsl_core",
        "third_party/arm64-semantics",
        "trusted",
        "src/Specs/Dsl/Core.lean",
        "trusted",
    ),
    (
        "//third_party/arm64-semantics:prooflib",
        "third_party/arm64-semantics",
        "",
        "src/ProofLib.lean",
        "proof",
    ),
    # FIDL TCB (`trusted`), FIDL specs (`spec`), and `fidlgen_curry` (`proof`/`test`).
    ("//sdk/vx/tcb/fidl:wire", "sdk/vx/tcb/fidl", "trusted", "Wire.lean", "trusted"),
    ("//sdk/vx/tcb/fidl:schema", "sdk/vx/tcb/fidl", "trusted", "Schema.lean", "trusted"),
    ("//sdk/vx/tcb/fidl:ir", "sdk/vx/tcb/fidl", "trusted", "Ir.lean", "trusted"),
    ("//sdk/vx/tcb/fidl:persist", "sdk/vx/tcb/fidl", "trusted", "Persist.lean", "trusted"),
    ("//sdk/vx/tcb/fidl/tests:fidl_tcb_conformance_test", "sdk/vx/tcb/fidl/tests", "", "FidlTcbConformanceTest.lean", "test"),
    ("//sdk/vx/specs/fidl:coding_table", "sdk/vx/specs/fidl", "spec", "CodingTable.lean", "spec"),
    ("//tools/fidl/fidlgen_curry/ir:ir", "tools/fidl/fidlgen_curry/ir", "", "Ir.lean", "proof"),
    ("//tools/fidl/fidlgen_curry/tests:smoke", "tools/fidl/fidlgen_curry/tests", "", "ArchitectureSmokeTest.lean", "test"),
]

_INVALID_PACKAGE_ROLE_CASES = [
    # Unknown explicit role.
    ("//sdk/vx/vx_core/proofs:p", "sdk/vx/vx_core/proofs", "unknown", "P.lean"),
    # Explicit role conflicts with enclosing directory role.
    ("//sdk/vx/tcb/unicode:utf8", "sdk/vx/tcb/unicode", "proof", "Utf8.lean"),
    ("//sdk/vx/tcb/unicode:utf8", "sdk/vx/tcb/unicode", "test", "Utf8.lean"),
    ("//sdk/vx/tcb/unicode/tests:t", "sdk/vx/tcb/unicode/tests", "trusted", "T.lean"),
    ("//sdk/vx/vx_core/specs:s", "sdk/vx/vx_core/specs", "proof", "S.lean"),
    ("//sdk/vx/vx_core/proofs:p", "sdk/vx/vx_core/proofs", "spec", "P.lean"),
    # `trusted` is confined to `//sdk/vx/tcb/` and allowlisted Linux-free vendored ISA files.
    ("//sdk/vx/vx_core:lib", "sdk/vx/vx_core", "trusted", "Lib.lean"),
    ("//sdk/vx/vx_core/trusted:lib", "sdk/vx/vx_core/trusted", "trusted", "Lib.lean"),
    ("//src/foo/trusted:lib", "src/foo/trusted", "trusted", "Lib.lean"),
    ("//third_party/other:lib", "third_party/other", "trusted", "src/Arm64/Trusted/ISA.lean"),
    (
        "//third_party/arm64-semantics/sub:lib",
        "third_party/arm64-semantics/sub",
        "trusted",
        "src/Arm64/Trusted/ISA.lean",
    ),
    # Linux OS/syscall models and `ProofLib` in `third_party/arm64-semantics` cannot be `trusted`.
    (
        "//third_party/arm64-semantics:linux_state",
        "third_party/arm64-semantics",
        "trusted",
        "src/Arm64/Trusted/Linux/State.lean",
    ),
    (
        "//third_party/arm64-semantics:syscalls",
        "third_party/arm64-semantics",
        "trusted",
        "src/Arm64/Trusted/Syscalls/Common.lean",
    ),
    (
        "//third_party/arm64-semantics:process",
        "third_party/arm64-semantics",
        "trusted",
        "src/Arm64/Trusted/Process/Semantics.lean",
    ),
    (
        "//third_party/arm64-semantics:specs_linux",
        "third_party/arm64-semantics",
        "trusted",
        "src/Specs/Dsl/Linux.lean",
    ),
    (
        "//third_party/arm64-semantics:prooflib",
        "third_party/arm64-semantics",
        "trusted",
        "src/ProofLib.lean",
    ),
    # `spec` requires a `specs/` segment under an allowed root.
    ("//sdk/vx/vx_core:lib", "sdk/vx/vx_core", "spec", "Lib.lean"),
    ("//tools/foo/specs:s", "tools/foo/specs", "", "S.lean"),
    ("//tools/fidl/fidlgen_curry/ir:ir", "tools/fidl/fidlgen_curry/ir", "trusted", "Ir.lean"),
    ("//tools/fidl/fidlgen_curry/ir:ir", "tools/fidl/fidlgen_curry/ir", "spec", "Ir.lean"),
    # Nested role directories are forbidden outside `//build/vx/tests/`.
    ("//sdk/vx/vx_core/specs/proofs:p", "sdk/vx/vx_core/specs/proofs", "", "P.lean"),
    ("//sdk/vx/vx_core/proofs/tests:t", "sdk/vx/vx_core/proofs/tests", "", "T.lean"),
    ("//sdk/vx/tcb/unicode/tests/proofs:p", "sdk/vx/tcb/unicode/tests/proofs", "", "P.lean"),
    ("//build/vx/tests/specs/proofs:p", "build/vx/tests/specs/proofs", "", "P.lean"),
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

    for label_str, pkg, explicit, src_rel, expected_role in _VALID_PACKAGE_ROLE_CASES:
        role, err = validate_role_for_package(label_str, pkg, explicit, src_rel = src_rel)
        asserts.equals(
            env,
            None,
            err,
            "unexpected error for ({}, {}, {}, {}): {}".format(
                label_str,
                pkg,
                explicit,
                src_rel,
                err,
            ),
        )
        asserts.equals(
            env,
            expected_role,
            role,
            "wrong role for ({}, {}, {}, {})".format(label_str, pkg, explicit, src_rel),
        )

    for label_str, pkg, explicit, src_rel in _INVALID_PACKAGE_ROLE_CASES:
        _, err = validate_role_for_package(label_str, pkg, explicit, src_rel = src_rel)
        asserts.true(
            env,
            err != None,
            "expected error for ({}, {}, {}, {})".format(label_str, pkg, explicit, src_rel),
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

    cli_args, err = build_lean_env_audit_args(
        "//pkg:test",
        [
            ("sdk.vx.tcb.unicode.Utf8", "trusted", "sdk/vx/tcb/unicode/Utf8.olean"),
            ("sdk.vx.tcb.unicode.Utf8", "trusted", "sdk/vx/tcb/unicode/Utf8.olean"),
            ("sdk.vx.tcb.unicode.tests.Utf8Test", "test", "sdk/vx/tcb/unicode/tests/Utf8Test.olean"),
        ],
        DEFAULT_ALLOWED_AXIOMS,
    )
    asserts.equals(env, None, err)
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

    # Distinct `.olean` targets claiming the same module name must be rejected.
    _, dup_err = build_lean_env_audit_args(
        "//pkg:test",
        [
            ("Arm64.Trusted.ISA", "trusted", "third_party/arm64-semantics/src/Arm64/Trusted/ISA.olean"),
            ("Arm64.Trusted.ISA", "trusted", "third_party/other/src/Arm64/Trusted/ISA.olean"),
        ],
        DEFAULT_ALLOWED_AXIOMS,
    )
    asserts.true(env, dup_err != None, "expected duplicate module collision to fail")

    # `sorryAx` and `lcProof` must never be permitted in `allowed_axioms`.
    for banned_ax in ("sorryAx", "lcProof"):
        _, ax_err = build_lean_env_audit_args(
            "//pkg:test",
            [("sdk.vx.tcb.unicode.Utf8", "trusted", "sdk/vx/tcb/unicode/Utf8.olean")],
            list(DEFAULT_ALLOWED_AXIOMS) + [banned_ax],
        )
        asserts.true(
            env,
            ax_err != None,
            "expected `{}` in allowed_axioms to fail".format(banned_ax),
        )

    # Optional `--require-theorem` flags serialize deterministically when provided.
    ext_args, ext_err = build_lean_env_audit_args(
        "//pkg:test",
        [("sdk.vx.tcb.unicode.Utf8", "trusted", "sdk/vx/tcb/unicode/Utf8.olean")],
        DEFAULT_ALLOWED_AXIOMS,
        required_theorems = ["Sdk.Vx.Tcb.Unicode.isValidUtf8"],
    )
    asserts.equals(env, None, ext_err)
    asserts.true(env, "--require-theorem=Sdk.Vx.Tcb.Unicode.isValidUtf8" in ext_args)

    valid_module_paths = [
        ("sdk/vx/tcb/unicode", "Utf8", "", "sdk.vx.tcb.unicode.Utf8", "sdk/vx/tcb/unicode/Utf8.lean", ""),
        (
            "third_party/arm64-semantics",
            "src/Arm64/Trusted/Pure/Bytes",
            "src",
            "Arm64.Trusted.Pure.Bytes",
            "Arm64/Trusted/Pure/Bytes.lean",
            "third_party/arm64-semantics/src",
        ),
        (
            "third_party/arm64-semantics",
            "a/b/Foo",
            "a/b",
            "Foo",
            "Foo.lean",
            "third_party/arm64-semantics/a/b",
        ),
    ]
    for pkg, stem, strip_prefix, exp_mod, exp_stage, exp_root in valid_module_paths:
        res, err = resolve_lean_module_paths("//" + pkg + ":t", pkg, stem, strip_prefix)
        asserts.equals(env, None, err, "unexpected module path error: {}".format(err))
        asserts.equals(env, exp_mod, res.module_name)
        asserts.equals(env, exp_stage, res.stage_rel)
        asserts.equals(env, stem, res.olean_rel)
        asserts.equals(env, exp_root, res.olean_root_rel)

    dotted_res, dotted_err = resolve_lean_module_paths(
        "//sdk/fidl/fuchsia.buildinfo:fuchsia_buildinfo_schema",
        "sdk/fidl/fuchsia.buildinfo",
        "fuchsia_buildinfo_out/Schema",
        "",
        target_name = "fuchsia_buildinfo_schema",
    )
    asserts.equals(env, None, dotted_err)
    asserts.equals(
        env,
        "sdk.fidl.fuchsia.buildinfo.fuchsia_buildinfo_out.Schema",
        dotted_res.module_name,
    )
    asserts.equals(
        env,
        "sdk/fidl/fuchsia/buildinfo/fuchsia_buildinfo_out/Schema.lean",
        dotted_res.stage_rel,
    )
    asserts.equals(
        env,
        "fuchsia_buildinfo_schema_olean_root/sdk/fidl/fuchsia/buildinfo/fuchsia_buildinfo_out/Schema",
        dotted_res.olean_rel,
    )
    asserts.equals(
        env,
        "sdk/fidl/fuchsia.buildinfo/fuchsia_buildinfo_schema_olean_root",
        dotted_res.olean_root_rel,
    )
    _, dotted_no_name_err = resolve_lean_module_paths(
        "//sdk/fidl/fuchsia.buildinfo:t",
        "sdk/fidl/fuchsia.buildinfo",
        "Schema",
        "",
    )
    asserts.true(env, dotted_no_name_err != None, "expected dotted path without target_name to fail")

    for bad_prefix in ("/src", "src/", "src//sub", "../src", "src/../other", "other"):
        _, err = resolve_lean_module_paths(
            "//third_party/arm64-semantics:t",
            "third_party/arm64-semantics",
            "src/Arm64/Trusted/ISA",
            bad_prefix,
        )
        asserts.true(
            env,
            err != None,
            "expected error for strip_import_prefix = {}".format(repr(bad_prefix)),
        )

    # `strip_import_prefix` is forbidden outside `//third_party/` and cannot emit
    # reserved stdlib or first-party top-level module roots.
    _, non_tp_err = resolve_lean_module_paths(
        "//sdk/vx/foo:t",
        "sdk/vx/foo",
        "src/Arm64/Bar",
        "src",
    )
    asserts.true(env, non_tp_err != None, "expected non-third_party strip_import_prefix to fail")

    for reserved_root in ("Init", "Std", "Lean", "Lake", "sdk", "src", "tools", "build", "third_party"):
        _, shadow_err = resolve_lean_module_paths(
            "//third_party/arm64-semantics:t",
            "third_party/arm64-semantics",
            "src/" + reserved_root + "/Spoof",
            "src",
        )
        asserts.true(
            env,
            shadow_err != None,
            "expected reserved stripped root '{}' to fail".format(reserved_root),
        )

    return unittest.end(env)

lean_roles_test = unittest.make(_lean_roles_test_impl)
