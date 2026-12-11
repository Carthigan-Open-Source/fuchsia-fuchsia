# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Bazel rules and macros for compiling native host Lean 4 binaries and executable tests."""

load("@fuchsia_build_config//:defs.bzl", "build_config")
load("@rules_cc//cc:find_cc_toolchain.bzl", "CC_TOOLCHAIN_ATTRS", "find_cc_toolchain", "use_cc_toolchain")
load("//build/bazel/rules/host_tests:host_test.bzl", "host_test")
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
    "//tools/fidl/fidlgen_curry/...",
])

_LEAN_HOST_CONSTRAINTS = [
    build_config.host_platform_os_constraint,
    build_config.host_platform_cpu_constraint,
]

_LeanObjectInfo = provider(
    doc = "Native `.o` object files compiled from a `lean_library` and its transitive dependencies.",
    fields = {
        "objects": "Depset of compiled `.o` `File` objects in link order.",
    },
)

_LEAN_EMIT_C_SH = """
set -euo pipefail
lean_dir="$1"
src="$2"
rel="$3"
out_c="$4"
dep_lean_path="$5"
shift 5

lean_bin_dir="$(cd "$lean_dir/bin" && pwd)"
export PATH="$lean_bin_dir:$PATH"
if [ -n "$dep_lean_path" ]; then
  export LEAN_PATH="$dep_lean_path"
else
  unset LEAN_PATH || true
fi

stage="$(mktemp -d)"
trap 'rm -rf "$stage"' EXIT
mkdir -p "$stage/$(dirname "$rel")"
cp "$src" "$stage/$rel"
"$lean_bin_dir/lean" -R "$stage" -c "$out_c" "$@" "$stage/$rel"
"""

_LEANC_COMPILE_SH = """
set -euo pipefail
lean_dir="$1"
clang_bin="$2"
sysroot="$3"
in_c="$4"
out_o="$5"

clang_abs="$clang_bin"
case "$clang_abs" in
  /*) ;;
  *) clang_abs="$PWD/$clang_abs" ;;
esac
clang_dir="$(dirname "$clang_abs")"
export PATH="$clang_dir:$PATH"
export LEAN_CC="$clang_abs"

sysroot_flag=()
if [ -n "$sysroot" ]; then
  case "$sysroot" in
    /*) sysroot_flag=("--sysroot=$sysroot") ;;
    *) sysroot_flag=("--sysroot=$PWD/$sysroot") ;;
  esac
fi

exec "$lean_dir/bin/leanc" "${sysroot_flag[@]}" -B"$clang_dir" -O2 -c "$in_c" -o "$out_o"
"""

_LEANC_LINK_SH = """
set -euo pipefail
lean_dir="$1"
clang_bin="$2"
sysroot="$3"
out_bin="$4"
shift 4

clang_abs="$clang_bin"
case "$clang_abs" in
  /*) ;;
  *) clang_abs="$PWD/$clang_abs" ;;
esac
clang_dir="$(dirname "$clang_abs")"
export PATH="$clang_dir:$PATH"
export LEAN_CC="$clang_abs"

sysroot_flag=()
if [ -n "$sysroot" ]; then
  case "$sysroot" in
    /*) sysroot_flag=("--sysroot=$sysroot") ;;
    *) sysroot_flag=("--sysroot=$PWD/$sysroot") ;;
  esac
fi

exec "$lean_dir/bin/leanc" "${sysroot_flag[@]}" -B"$clang_dir" -fuse-ld=lld -o "$out_bin" "$@"
"""

def _run_leanc_compile_action(ctx, lean_dir, cc_toolchain, label_hint, in_c, out_o):
    args = ctx.actions.args()
    args.add(lean_dir.path)
    args.add(cc_toolchain.compiler_executable)
    args.add(cc_toolchain.sysroot if cc_toolchain.sysroot else "")
    args.add(in_c)
    args.add(out_o)
    ctx.actions.run_shell(
        mnemonic = "LeanCCompile",
        progress_message = "Compiling Lean C " + label_hint,
        command = _LEANC_COMPILE_SH,
        arguments = [args],
        inputs = depset(direct = [in_c], transitive = [cc_toolchain.all_files]),
        tools = [lean_dir],
        outputs = [out_o],
    )

def _lean_c_object_aspect_impl(target, ctx):
    info = target[LeanInfo]
    cc_toolchain = find_cc_toolchain(ctx)
    lean_dir = ctx.file._lean_toolchain

    stem = target.label.name + "_leanc/" + info.stage_rel.removesuffix(".lean").replace("/", "_")
    out_c = ctx.actions.declare_file(stem + ".c")
    out_o = ctx.actions.declare_file(stem + ".o")

    c_args = ctx.actions.args()
    c_args.add(lean_dir.path)
    c_args.add(info.src)
    c_args.add(info.stage_rel)
    c_args.add(out_c)
    c_args.add_joined(info.dep_olean_roots, join_with = ":", omit_if_empty = False)
    if info.warnings_as_errors:
        c_args.add("-DwarningAsError=true")

    ctx.actions.run_shell(
        mnemonic = "LeanEmitC",
        progress_message = "Emitting Lean C " + info.src.short_path,
        command = _LEAN_EMIT_C_SH,
        arguments = [c_args],
        inputs = depset(direct = [info.src], transitive = [info.dep_oleans]),
        tools = [lean_dir],
        outputs = [out_c],
    )

    _run_leanc_compile_action(ctx, lean_dir, cc_toolchain, info.src.short_path, out_c, out_o)

    dep_obj_sets = [
        dep[_LeanObjectInfo].objects
        for dep in getattr(ctx.rule.attr, "deps", [])
        if _LeanObjectInfo in dep
    ]
    return [
        _LeanObjectInfo(
            objects = depset(direct = [out_o], transitive = dep_obj_sets),
        ),
    ]

_lean_c_object_aspect = aspect(
    doc = "On-demand aspect compiling `lean_library` targets to native `.o` files when linked into a `lean_binary`.",
    implementation = _lean_c_object_aspect_impl,
    attr_aspects = ["deps"],
    attrs = CC_TOOLCHAIN_ATTRS | {
        "_lean_toolchain": LEAN_TOOLCHAIN_ATTR,
    },
    toolchains = use_cc_toolchain(),
)

def _lean_binary_impl(ctx):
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

    mod_name = lean_module_name(src)
    deps = collect_lean_deps(ctx.attr.deps)
    lean_dir = ctx.file._lean_toolchain
    cc_toolchain = find_cc_toolchain(ctx)

    build_prefix = ctx.label.name + "_leanc/" + stem
    out_olean = ctx.actions.declare_file(stem + ".olean")
    out_olean_root = ctx.bin_dir.path
    out_c = ctx.actions.declare_file(build_prefix + ".c")
    out_o = ctx.actions.declare_file(build_prefix + ".o")
    out_bin = ctx.actions.declare_file(ctx.label.name)

    run_lean_compile(
        ctx,
        lean_dir,
        src,
        mod_name,
        role,
        deps.direct_oleans,
        deps.oleans,
        deps.olean_roots,
        out_olean,
        out_olean_root,
        warnings_as_errors = ctx.attr.warnings_as_errors,
        out_c = out_c,
    )

    _run_leanc_compile_action(ctx, lean_dir, cc_toolchain, src.short_path, out_c, out_o)

    dep_obj_sets = [dep[_LeanObjectInfo].objects for dep in ctx.attr.deps]
    all_objects = depset(direct = [out_o], transitive = dep_obj_sets)

    link_args = ctx.actions.args()
    link_args.add(lean_dir.path)
    link_args.add(cc_toolchain.compiler_executable)
    link_args.add(cc_toolchain.sysroot if cc_toolchain.sysroot else "")
    link_args.add(out_bin)
    link_args.add_all(all_objects)

    ctx.actions.run_shell(
        mnemonic = "LeanLink",
        progress_message = "Linking Lean binary " + out_bin.short_path,
        command = _LEANC_LINK_SH,
        arguments = [link_args],
        inputs = depset(transitive = [all_objects, cc_toolchain.all_files]),
        tools = [lean_dir],
        outputs = [out_bin],
    )

    return [
        DefaultInfo(
            executable = out_bin,
            files = depset([out_bin]),
            runfiles = ctx.runfiles(files = ctx.files.data).merge_all(
                [d[DefaultInfo].default_runfiles for d in ctx.attr.data],
            ),
        ),
    ]

_lean_binary = rule(
    doc = "Internal rule backing the `lean_binary` symbolic macro.",
    implementation = _lean_binary_impl,
    executable = True,
    attrs = CC_TOOLCHAIN_ATTRS | {
        "src": attr.label(
            allow_single_file = [".lean"],
            mandatory = True,
            doc = "The `.lean` source file defining `main` (must live in the current package).",
        ),
        "deps": attr.label_list(
            providers = [LeanInfo],
            aspects = [_lean_c_object_aspect],
            doc = "Direct `lean_library` dependencies.",
        ),
        "data": attr.label_list(
            allow_files = True,
            doc = "Runtime data files and targets whose `default_runfiles` are merged into runfiles.",
        ),
        "role": attr.string(
            default = "",
            values = [""] + list(VALID_LEAN_ROLES),
            doc = "Trust role (`trusted`, `spec`, `proof`, or `test`); inferred from the package path when empty.",
        ),
        "warnings_as_errors": attr.bool(
            default = True,
            doc = "Treat Lean compiler warnings as errors.",
        ),
        "_lean_toolchain": LEAN_TOOLCHAIN_ATTR,
    },
    toolchains = use_cc_toolchain(),
)

def _lean_binary_macro_impl(name, visibility, target_compatible_with, **kwargs):
    if target_compatible_with == None:
        target_compatible_with = _LEAN_HOST_CONSTRAINTS
    _lean_binary(
        name = name,
        visibility = visibility,
        target_compatible_with = target_compatible_with,
        **kwargs
    )

lean_binary = macro(
    doc = """Compiles a Lean 4 `main` module and its `lean_library` dependencies into a native host executable.

    Verifies strict direct imports (`lean --deps`), trust-role boundaries, and
    kernel replay (`leanchecker`) on `src`, compiles `lean_library` dependencies
    to C/object files on demand via an aspect (so pure proof libraries pay zero C
    compilation overhead), and links against the Lean 4 runtime using Fuchsia's
    hermetic host C++ toolchain. Defaults `target_compatible_with` to the current
    host OS and CPU constraints (`build_config.host_platform_os_constraint` and
    `build_config.host_platform_cpu_constraint`).

    Each `.lean` source file in a package must be compiled by at most one Lean
    rule target (matching `lean_library` and `lean_proof_test`, since `.olean`
    outputs are staged at `<package>/<stem>.olean` in `ctx.bin_dir.path`). When
    multiple `host_test` targets share a test driver binary, declare one
    `lean_binary` target wrapped by multiple `host_test` targets.
    """,
    implementation = _lean_binary_macro_impl,
    inherit_attrs = _lean_binary,
)

def _lean_test_impl(
        name,
        visibility,
        src,
        deps,
        warnings_as_errors,
        target_compatible_with,
        **kwargs):
    effective_target_compat = _LEAN_HOST_CONSTRAINTS if target_compatible_with == None else target_compatible_with
    bin_name = name + ".bin"
    _lean_binary(
        name = bin_name,
        src = src,
        deps = deps,
        role = "test",
        warnings_as_errors = warnings_as_errors,
        target_compatible_with = effective_target_compat,
        tags = ["manual"],
        testonly = True,
        visibility = ["//visibility:private"],
    )
    host_test(
        name = name,
        binary = ":" + bin_name,
        target_compatible_with = effective_target_compat,
        visibility = visibility,
        **kwargs
    )

lean_test = macro(
    doc = """Defines a `host_test()` compiling and executing a native Lean 4 test binary.

    Compiles `src` and its `lean_library` `deps` via `lean_binary` with
    `role = "test"` and executes the linked binary under `host_test()` (supporting
    `test_args`, `data`, `env`, and `size`), defaulting `target_compatible_with`
    to the current host OS and CPU constraints.

    Each `.lean` source file in a package must be compiled by at most one Lean
    rule target (matching `lean_library` and `lean_proof_test`, since `.olean`
    outputs are staged at `<package>/<stem>.olean` in `ctx.bin_dir.path`). When
    multiple `host_test` targets share a test driver binary, declare one
    `lean_binary` target wrapped by multiple `host_test` targets.
    """,
    implementation = _lean_test_impl,
    inherit_attrs = host_test,
    attrs = {
        "binary": None,
        "src": attr.label(
            allow_single_file = [".lean"],
            mandatory = True,
            doc = "The `.lean` test driver defining `main` (must live in the current package).",
        ),
        "deps": attr.label_list(
            default = [],
            providers = [LeanInfo],
            doc = "Direct `lean_library` dependencies.",
        ),
        "warnings_as_errors": attr.bool(
            default = True,
            doc = "Treat Lean compiler warnings as errors.",
        ),
    },
)
