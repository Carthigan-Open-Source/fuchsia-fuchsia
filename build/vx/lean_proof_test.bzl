# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Bazel host-test macro for kernel-checking and auditing VX Lean 4 modules."""

load("//build/bazel/platforms:constraints.bzl", "HOST_OS_CONSTRAINTS")
load("//build/bazel/rules/host_tests:host_test.bzl", "host_test")
load(
    "//build/vx:lean_compile.bzl",
    "DEFAULT_ALLOWED_AXIOMS",
    "LEAN_ENV_AUDIT_DRIVER_ATTR",
    "LEAN_TOOLCHAIN_ATTR",
    "LeanInfo",
    "collect_lean_deps",
    "declare_lean_module_outputs",
    "package_relative_stem",
    "run_lean_compile",
    "run_lean_env_audit",
)
load("//build/vx:lean_roles.bzl", "check_lean_role")

visibility([
    "//build/vx/...",
    "//sdk/vx/...",
    "//src/power/broker/verification/...",
    "//tools/fidl/fidlgen_curry/...",
])

def _lean_proof_test_runner_impl(ctx):
    dep_roles = [(str(dep.label), dep[LeanInfo].role) for dep in ctx.attr.deps]
    check_lean_role(
        ctx.label,
        "test",
        dep_roles,
        warnings_as_errors = ctx.attr.warnings_as_errors,
    )

    src = ctx.file.src
    stem = package_relative_stem(ctx.label, src)
    mod_paths, out_olean, out_olean_root = declare_lean_module_outputs(ctx, stem)
    mod_name = mod_paths.module_name
    deps = collect_lean_deps(ctx.attr.deps)

    run_lean_compile(
        ctx,
        ctx.file._lean_toolchain,
        src,
        mod_name,
        "test",
        deps.direct_oleans,
        deps.oleans,
        deps.olean_roots,
        out_olean,
        out_olean_root,
        warnings_as_errors = ctx.attr.warnings_as_errors,
        stage_rel = mod_paths.stage_rel,
    )

    audit_stamp = ctx.actions.declare_file(ctx.label.name + "_env_audit.ok")
    all_module_roles = deps.module_roles.to_list() + [(mod_name, "test", out_olean.short_path)]
    all_oleans = depset(direct = [out_olean], transitive = [deps.oleans])
    all_olean_roots = depset(direct = [out_olean_root], transitive = [deps.olean_roots])

    run_lean_env_audit(
        ctx,
        ctx.file._lean_toolchain,
        ctx.file._lean_env_audit_driver,
        all_module_roles,
        ctx.attr.allowed_axioms,
        all_oleans,
        all_olean_roots,
        audit_stamp,
    )

    runner = ctx.actions.declare_file(ctx.label.name)
    ctx.actions.write(
        output = runner,
        content = (
            "#!/usr/bin/env bash\n" +
            "set -euo pipefail\n" +
            "rf=\"${{RUNFILES_DIR:-$0.runfiles}}/{ws}\"\n" +
            "test -f \"$rf/{olean}\"\n" +
            "test -f \"$rf/{stamp}\"\n" +
            "echo 'Verified Lean test module and transitive environment: {mod}'\n"
        ).format(
            ws = ctx.workspace_name,
            olean = out_olean.short_path,
            stamp = audit_stamp.short_path,
            mod = mod_name,
        ),
        is_executable = True,
    )

    return [
        DefaultInfo(
            executable = runner,
            files = depset([runner, out_olean, audit_stamp]),
            runfiles = ctx.runfiles(files = [out_olean, audit_stamp]),
        ),
    ]

_lean_proof_test_runner = rule(
    doc = "Compiles, kernel-replays, and semantically audits a `role = \"test\"` Lean 4 module.",
    implementation = _lean_proof_test_runner_impl,
    executable = True,
    attrs = {
        "src": attr.label(
            allow_single_file = [".lean"],
            mandatory = True,
            doc = "The `.lean` test module to verify (must live in the current package).",
        ),
        "deps": attr.label_list(
            providers = [LeanInfo],
            doc = "Direct `lean_library` dependencies.",
        ),
        "allowed_axioms": attr.string_list(
            default = list(DEFAULT_ALLOWED_AXIOMS),
            doc = "Permitted kernel axioms across the test and all transitive dependencies (`sorryAx` is always rejected).",
        ),
        "warnings_as_errors": attr.bool(
            default = True,
            doc = "Treat Lean compiler warnings as errors when compiling `src`.",
        ),
        "_lean_toolchain": LEAN_TOOLCHAIN_ATTR,
        "_lean_env_audit_driver": LEAN_ENV_AUDIT_DRIVER_ATTR,
    },
)

def _lean_proof_test_impl(
        name,
        visibility,
        src,
        deps,
        allowed_axioms,
        warnings_as_errors,
        target_compatible_with,
        **kwargs):
    effective_target_compat = HOST_OS_CONSTRAINTS if target_compatible_with == None else target_compatible_with
    runner_name = name + ".runner"
    _lean_proof_test_runner(
        name = runner_name,
        src = src,
        deps = deps,
        allowed_axioms = allowed_axioms,
        warnings_as_errors = warnings_as_errors,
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

lean_proof_test = macro(
    doc = """Defines a `host_test()` that kernel-checks and audits a Lean 4 test module.

    Enforces `role = "test"`, strict direct imports (`lean --deps`),
    independent kernel replay (`leanchecker`), and a standalone `lean --run`
    `Lean.Environment` audit rejecting `sorryAx`, `lcProof`, `axiom`,
    `@[extern]`, `@[implemented_by]`, `unsafe`, `initialize` / `@[init]` /
    `builtin_initialize` / `@[builtin_init]` hooks, unapproved axioms (such as
    `native_decide`), and (in `trusted`/`spec` dependencies) `Lean`/`Lake`
    imports, `opaque`, and `partial`.
    """,
    implementation = _lean_proof_test_impl,
    inherit_attrs = host_test,
    attrs = {
        "binary": None,
        "src": attr.label(
            allow_single_file = [".lean"],
            mandatory = True,
            doc = "The `.lean` test module to verify (must live in the current package).",
        ),
        "deps": attr.label_list(
            default = [],
            providers = [LeanInfo],
            doc = "Direct `lean_library` dependencies.",
        ),
        "allowed_axioms": attr.string_list(
            default = list(DEFAULT_ALLOWED_AXIOMS),
            doc = "Permitted kernel axioms across the test and all transitive dependencies (`sorryAx` is always rejected).",
        ),
        "warnings_as_errors": attr.bool(
            default = True,
            doc = "Treat Lean compiler warnings as errors when compiling `src`.",
        ),
    },
)
