# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Bazel rule for compiling VX Lean 4 libraries with trust-role enforcement."""

load(
    "//build/vx:lean_compile.bzl",
    "LEAN_MODULE_EXTRA_SUFFIXES",
    "LEAN_TOOLCHAIN_ATTR",
    "LeanInfo",
    "collect_lean_deps",
    "package_relative_stem",
    "resolve_lean_module_paths",
    "run_lean_compile",
)
load("//build/vx:lean_roles.bzl", "VALID_LEAN_ROLES", "check_lean_role")

visibility([
    "//build/vx/...",
    "//sdk/vx/...",
    "//third_party/arm64-semantics",
    "//tools/fidl/fidlgen_curry/...",
])

def _lean_library_impl(ctx):
    src = ctx.file.src
    stem = package_relative_stem(ctx.label, src)
    src_rel = stem + ".lean"

    dep_roles = [(str(dep.label), dep[LeanInfo].role) for dep in ctx.attr.deps]
    role = check_lean_role(
        ctx.label,
        ctx.attr.role,
        dep_roles,
        warnings_as_errors = ctx.attr.warnings_as_errors,
        src_rel = src_rel,
    )

    mod_paths, err = resolve_lean_module_paths(
        str(ctx.label),
        ctx.label.package,
        stem,
        ctx.attr.strip_import_prefix,
    )
    if err != None:
        fail(err)

    mod_name = mod_paths.module_name
    out_olean_root = (
        ctx.bin_dir.path + "/" + mod_paths.olean_root_rel if mod_paths.olean_root_rel else ctx.bin_dir.path
    )
    out_olean = ctx.actions.declare_file(stem + ".olean")
    c_stem = ctx.label.name + "_leanc/" + mod_paths.stage_rel.removesuffix(".lean").replace("/", "_")
    out_c = ctx.actions.declare_file(c_stem + ".c")
    extra_outputs = [
        ctx.actions.declare_file(stem + suffix)
        for suffix in LEAN_MODULE_EXTRA_SUFFIXES
    ] if ctx.attr.is_module else []
    direct_outputs = [out_olean] + extra_outputs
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
        is_module = ctx.attr.is_module,
        stage_rel = mod_paths.stage_rel,
        extra_outputs = extra_outputs,
        out_c = out_c,
    )

    return [
        DefaultInfo(files = depset(direct_outputs)),
        OutputGroupInfo(c_src = depset([out_c])),
        LeanInfo(
            role = role,
            oleans = depset(direct = direct_outputs, transitive = [deps.oleans]),
            olean_roots = depset(direct = [out_olean_root], transitive = [deps.olean_roots]),
            module_roles = depset(
                direct = [(mod_name, role, out_olean.short_path)],
                transitive = [deps.module_roles],
            ),
            direct_olean = out_olean,
            c_src = out_c,
        ),
    ]

lean_library = rule(
    doc = """Compiles a single Lean 4 module to a kernel-replayed `.olean` file.

    Supports Lean 4 `module` outputs (`is_module = True`) and package-relative
    `strip_import_prefix` in `//third_party/` packages. Enforces strict direct
    imports (`lean --deps`), independent kernel replay (`leanchecker`), and the
    VX 4-role trust lattice (`trusted <- spec <- proof <- test`) based on
    package placement and `role`.
    """,
    implementation = _lean_library_impl,
    attrs = {
        "src": attr.label(
            allow_single_file = [".lean"],
            mandatory = True,
            doc = "The `.lean` source file to compile (must live in the current package).",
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
        "strip_import_prefix": attr.string(
            default = "",
            doc = "Optional normalized package-relative directory prefix stripped when computing the Lean module root in `//third_party/` packages (e.g., `src`).",
        ),
        "is_module": attr.bool(
            default = False,
            doc = "Set to `True` for Lean 4 `module` files that also emit `.olean.server`, `.olean.private`, `.ir`, and `.ir.sig`.",
        ),
        "warnings_as_errors": attr.bool(
            default = True,
            doc = "Treat Lean compiler warnings as errors (required for `trusted` and `spec`).",
        ),
        "_lean_toolchain": LEAN_TOOLCHAIN_ATTR,
    },
)
