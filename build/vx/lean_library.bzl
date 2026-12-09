# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Bazel rule for compiling VX Lean 4 libraries with trust-role enforcement."""

load(
    "//build/vx:lean_compile.bzl",
    "LEAN_TOOLCHAIN_ATTR",
    "LeanInfo",
    "collect_lean_deps",
    "lean_module_name",
    "package_relative_stem",
    "run_lean_compile",
)
load("//build/vx:lean_roles.bzl", "VALID_LEAN_ROLES", "check_lean_role")

visibility([
    "//build/vx/...",
    "//sdk/vx/...",
])

def _lean_library_impl(ctx):
    dep_roles = [(str(dep.label), dep[LeanInfo].role) for dep in ctx.attr.deps]
    role = check_lean_role(
        ctx.label,
        ctx.attr.role,
        dep_roles,
        warnings_as_errors = ctx.attr.warnings_as_errors,
    )

    src = ctx.file.src
    stem = package_relative_stem(ctx.label, src)
    mod_name = lean_module_name(src)
    out_olean = ctx.actions.declare_file(stem + ".olean")
    out_olean_root = ctx.bin_dir.path
    deps = collect_lean_deps(ctx.attr.deps)

    run_lean_compile(
        ctx,
        ctx.file._lean_toolchain,
        src,
        mod_name,
        role,
        deps.direct_oleans,
        deps.oleans,
        deps.olean_roots,
        out_olean,
        out_olean_root,
        warnings_as_errors = ctx.attr.warnings_as_errors,
    )

    return [
        DefaultInfo(files = depset([out_olean])),
        LeanInfo(
            role = role,
            oleans = depset(direct = [out_olean], transitive = [deps.oleans]),
            olean_roots = depset(direct = [out_olean_root], transitive = [deps.olean_roots]),
            module_roles = depset(
                direct = [(mod_name, role)],
                transitive = [deps.module_roles],
            ),
            direct_olean = out_olean,
        ),
    ]

lean_library = rule(
    doc = """Compiles a single Lean 4 module to a kernel-replayed `.olean` file.

    Enforces strict direct imports (`lean --deps`), independent kernel replay
    (`leanchecker`), and the VX 4-role trust lattice
    (`trusted <- spec <- proof <- test`) based on package placement and `role`.
    """,
    implementation = _lean_library_impl,
    attrs = {
        "src": attr.label(
            allow_single_file = [".lean"],
            mandatory = True,
            doc = "The `.lean` source file to compile.",
        ),
        "deps": attr.label_list(
            providers = [LeanInfo],
            doc = "Direct `lean_library` dependencies.",
        ),
        "role": attr.string(
            default = "",
            values = [""] + list(VALID_LEAN_ROLES),
            doc = "Trust role (`trusted`, `spec`, `proof`, or `test`); inferred from the package path when empty.",
        ),
        "warnings_as_errors": attr.bool(
            default = True,
            doc = "Treat Lean compiler warnings as errors (required for `trusted` and `spec`).",
        ),
        "_lean_toolchain": LEAN_TOOLCHAIN_ATTR,
    },
)
