# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Bazel host-test macro for auditing Lean 4 `lean_library` environments and theorems."""

load("//build/bazel/platforms:constraints.bzl", "HOST_OS_CONSTRAINTS")
load("//build/bazel/rules/host_tests:host_test.bzl", "host_test")
load(
    "//build/vx:lean_compile.bzl",
    "DEFAULT_ALLOWED_AXIOMS",
    "LEAN_ENV_AUDIT_DRIVER_ATTR",
    "LEAN_TOOLCHAIN_ATTR",
    "LeanInfo",
    "collect_lean_deps",
    "run_lean_env_audit",
)
load("//build/vx:lean_roles.bzl", "check_lean_role")

visibility([
    "//build/vx/...",
    "//sdk/vx/...",
    "//tools/fidl/fidlgen_curry/...",
])

def _lean_axiom_test_runner_impl(ctx):
    dep_roles = [(str(dep.label), dep[LeanInfo].role) for dep in ctx.attr.deps]
    check_lean_role(
        ctx.label,
        "test",
        dep_roles,
        warnings_as_errors = True,
    )

    deps = collect_lean_deps(ctx.attr.deps)
    audit_stamp = ctx.actions.declare_file(ctx.label.name + "_env_audit.ok")
    run_lean_env_audit(
        ctx,
        ctx.file._lean_toolchain,
        ctx.file._lean_env_audit_driver,
        deps.module_roles.to_list(),
        ctx.attr.allowed_axioms,
        deps.oleans,
        deps.olean_roots,
        audit_stamp,
        required_theorems = ctx.attr.theorems,
    )

    runner = ctx.actions.declare_file(ctx.label.name)
    ctx.actions.write(
        output = runner,
        content = (
            "#!/usr/bin/env bash\n" +
            "set -euo pipefail\n" +
            "test -f \"${{RUNFILES_DIR:-$0.runfiles}}/{ws}/{stamp}\"\n" +
            "echo 'Audited Lean environment and theorems for {label}'\n"
        ).format(
            ws = ctx.workspace_name,
            stamp = audit_stamp.short_path,
            label = ctx.label,
        ),
        is_executable = True,
    )

    return [
        DefaultInfo(
            executable = runner,
            files = depset([runner, audit_stamp]),
            runfiles = ctx.runfiles(files = [audit_stamp]),
        ),
    ]

_lean_axiom_test_runner = rule(
    doc = "Audits the transitive Lean 4 environment of `deps` and checks required theorems via `//build/vx:lean_env_audit.lean`.",
    implementation = _lean_axiom_test_runner_impl,
    executable = True,
    attrs = {
        "deps": attr.label_list(
            providers = [LeanInfo],
            mandatory = True,
            doc = "`lean_library` targets whose transitive environments are audited.",
        ),
        "theorems": attr.string_list(
            default = [],
            doc = "Fully-qualified `theorem` (or `lemma`) names required to be defined in an audited module.",
        ),
        "allowed_axioms": attr.string_list(
            default = list(DEFAULT_ALLOWED_AXIOMS),
            doc = "Permitted kernel axioms across all transitive dependencies (`sorryAx` and `lcProof` are always rejected).",
        ),
        "_lean_toolchain": LEAN_TOOLCHAIN_ATTR,
        "_lean_env_audit_driver": LEAN_ENV_AUDIT_DRIVER_ATTR,
    },
)

def _lean_axiom_test_impl(
        name,
        visibility,
        deps,
        theorems,
        allowed_axioms,
        target_compatible_with,
        **kwargs):
    effective_target_compat = HOST_OS_CONSTRAINTS if target_compatible_with == None else target_compatible_with
    runner_name = name + ".runner"
    _lean_axiom_test_runner(
        name = runner_name,
        deps = deps,
        theorems = theorems,
        allowed_axioms = allowed_axioms,
        target_compatible_with = effective_target_compat,
        tags = ["manual"],
        testonly = True,
        visibility = ["//visibility:private"],
    )
    host_test(
        name = name,
        binary = ":" + runner_name,
        target_compatible_with = effective_target_compat,
        visibility = visibility,
        **kwargs
    )

lean_axiom_test = macro(
    doc = """Defines a `host_test()` auditing `lean_library` `deps` via `//build/vx:lean_env_audit.lean`.

    Verifies that the transitive `.olean` closure of `deps` satisfies all
    `lean_env_audit` soundness checks (no `sorryAx`, `lcProof`, `axiom`,
    `@[extern]`, `@[implemented_by]`, `unsafe`, `initialize` hooks, or
    unapproved axioms; and in `trusted`/`spec` modules no `Lean`/`Lake` imports,
    `opaque`, or `partial`) and asserts every entry of `theorems` is a
    `theorem` (or `lemma`) declaration defined in one of the audited modules.
    """,
    implementation = _lean_axiom_test_impl,
    inherit_attrs = host_test,
    attrs = {
        "binary": None,
        "deps": attr.label_list(
            providers = [LeanInfo],
            mandatory = True,
            doc = "`lean_library` targets whose transitive environments are audited.",
        ),
        "theorems": attr.string_list(
            default = [],
            doc = "Fully-qualified `theorem` (or `lemma`) names required to be defined in an audited module.",
        ),
        "allowed_axioms": attr.string_list(
            default = list(DEFAULT_ALLOWED_AXIOMS),
            doc = "Permitted kernel axioms across all transitive dependencies (`sorryAx` and `lcProof` are always rejected).",
        ),
    },
)
