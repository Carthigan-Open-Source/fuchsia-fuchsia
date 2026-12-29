# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Bazel rules and macros for compiling native host Lean 4 binaries and executable tests."""

load("@fuchsia_build_config//:defs.bzl", "build_config")
load("@rules_cc//cc:find_cc_toolchain.bzl", "CC_TOOLCHAIN_ATTRS", "find_cc_toolchain", "use_cc_toolchain")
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

# Without `LEAN_SYSROOT`, `leanc` resolves `/proc/self/exe` (following Bazel's
# sandbox symlinks outside `$PWD`) and injects `-I <abs_lean_dir>/include`,
# which `lean/lean.h` embeds via `__FILE__`. Exporting `LEAN_SYSROOT="$lean_dir"`
# makes `leanc` emit `-I $lean_dir/include` directly, while `prefix_flags` keeps
# compilation dirs and `$PWD`-relative sysroot/toolchain headers reproducible
# across local and RBE builds without putting host paths in Bazel's action argv.
export LEAN_SYSROOT="$lean_dir"
prefix_flags=(
  "-ffile-compilation-dir=."
  "-no-canonical-prefixes"
  "-ffile-prefix-map=$PWD/="
)

exec "$lean_dir/bin/leanc" "${sysroot_flag[@]}" -B"$clang_dir" "${prefix_flags[@]}" -O2 -c "$in_c" -o "$out_o"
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

    in_c = info.c_src
    out_o = ctx.actions.declare_file(in_c.basename.removesuffix(".c") + ".o", sibling = in_c)
    _run_leanc_compile_action(ctx, lean_dir, cc_toolchain, in_c.short_path, in_c, out_o)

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
    doc = "On-demand aspect compiling each `lean_library`'s single-pass `.c` output to a native `.o` file when linked into a `lean_binary`.",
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
    if role == "test" and not ctx.attr.audit_env:
        fail("{}: `audit_env = False` is forbidden for `role = \"test\"` targets.".format(ctx.label))
    if not ctx.attr.audit_env and ctx.attr.theorems:
        fail("{}: `theorems` requires `audit_env = True`.".format(ctx.label))

    mod_paths, out_olean, out_olean_root = declare_lean_module_outputs(ctx, stem)
    mod_name = mod_paths.module_name
    deps = collect_lean_deps(ctx.attr.deps)
    lean_dir = ctx.file._lean_toolchain
    cc_toolchain = find_cc_toolchain(ctx)

    build_prefix = ctx.label.name + "_leanc/" + stem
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
        stage_rel = mod_paths.stage_rel,
        out_c = out_c,
    )

    _run_leanc_compile_action(ctx, lean_dir, cc_toolchain, src.short_path, out_c, out_o)

    audit_inputs = []
    providers = []
    if ctx.attr.audit_env:
        audit_stamp = ctx.actions.declare_file(ctx.label.name + "_env_audit.ok")
        all_module_roles = deps.module_roles.to_list() + [(mod_name, role, out_olean.short_path)]
        all_oleans = depset(direct = [out_olean], transitive = [deps.oleans])
        all_olean_roots = depset(direct = [out_olean_root], transitive = [deps.olean_roots])
        run_lean_env_audit(
            ctx,
            lean_dir,
            ctx.file._lean_env_audit_driver,
            all_module_roles,
            ctx.attr.allowed_axioms,
            all_oleans,
            all_olean_roots,
            audit_stamp,
            required_theorems = ctx.attr.theorems,
        )
        audit_inputs = [audit_stamp]
        providers.append(OutputGroupInfo(_validation = depset([audit_stamp])))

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
        inputs = depset(direct = audit_inputs, transitive = [all_objects, cc_toolchain.all_files]),
        tools = [lean_dir],
        outputs = [out_bin],
    )

    providers.append(
        DefaultInfo(
            executable = out_bin,
            files = depset([out_bin]),
            runfiles = ctx.runfiles(files = ctx.files.data).merge_all(
                [d[DefaultInfo].default_runfiles for d in ctx.attr.data],
            ),
        ),
    )
    return providers

_lean_binary = rule(
    doc = "Internal rule backing the `lean_binary` and `lean_test` symbolic macros.",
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
        "audit_env": attr.bool(
            default = True,
            doc = "Run `//build/vx:lean_env_audit.lean` over `src` and transitive `deps` before linking (always required for `role = \"test\"`).",
        ),
        "allowed_axioms": attr.string_list(
            default = list(DEFAULT_ALLOWED_AXIOMS),
            doc = "Permitted kernel axioms when `audit_env = True` (`sorryAx` is always rejected).",
        ),
        "theorems": attr.string_list(
            default = [],
            doc = "Optional fully-qualified `theorem` (or `lemma`) names required to be defined in an audited module.",
        ),
        "warnings_as_errors": attr.bool(
            default = True,
            doc = "Treat Lean compiler warnings as errors.",
        ),
        "_lean_toolchain": LEAN_TOOLCHAIN_ATTR,
        "_lean_env_audit_driver": LEAN_ENV_AUDIT_DRIVER_ATTR,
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
    kernel replay (`leanchecker`) on `src`, audits `src` and all transitive
    `deps` via `//build/vx:lean_env_audit.lean` by default (mandatory for
    `role = "test"`), compiles each `lean_library`'s single-pass `.c` output
    (from the same elaboration replayed by `leanchecker`) to `.o` via `leanc` on
    demand through an aspect (so pure proof libraries not linked into a binary
    skip C compilation), and links against the Lean 4 runtime using Fuchsia's
    hermetic host C++ toolchain. Defaults `target_compatible_with` to the
    current host OS and CPU constraints (`build_config.host_platform_os_constraint`
    and `build_config.host_platform_cpu_constraint`).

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
        allowed_axioms,
        theorems,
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
        audit_env = True,
        allowed_axioms = allowed_axioms,
        theorems = theorems,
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
    doc = """Defines a `host_test()` compiling, auditing, and executing a native Lean 4 test binary.

    Compiles `src` and its `lean_library` `deps` via `lean_binary` with
    `role = "test"`, runs `//build/vx:lean_env_audit.lean` over `src` and all
    transitive `deps` (rejecting `sorryAx`, `lcProof`, `native_decide`,
    unapproved `axiom`s, `@[extern]`, `@[implemented_by]`, `unsafe`,
    `initialize` / `@[init]` / `builtin_initialize` / `@[builtin_init]` hooks,
    and role-hygiene violations in `trusted` or `spec` dependencies), and
    executes the linked binary under `host_test()` (supporting `test_args`,
    `data`, `env`, and `size`).

    Prefer `lean_proof_test` for pure kernel-checked theorem and specification
    tests that need no runtime `main`, CLI arguments, or `data` runfiles (skipping
    `leanc` C compilation and linking). Use `lean_test` for executable Lean test
    drivers (`def main`) that perform runtime `IO` or golden/runfile checks.

    Each `.lean` source file in a package must be compiled by at most one Lean
    rule target (matching `lean_library` and `lean_proof_test`, since `.olean`
    outputs are staged at `<package>/<stem>.olean` in `ctx.bin_dir.path`). When
    multiple `host_test` targets share a test driver binary, declare one
    `lean_binary` target (which runs `lean_env_audit` by default and requires it
    for `role = "test"`) wrapped by multiple `host_test` targets.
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
        "allowed_axioms": attr.string_list(
            default = list(DEFAULT_ALLOWED_AXIOMS),
            doc = "Permitted kernel axioms across the test and all transitive dependencies (`sorryAx` is always rejected).",
        ),
        "theorems": attr.string_list(
            default = [],
            doc = "Optional fully-qualified `theorem` (or `lemma`) names required to be defined in an audited module.",
        ),
        "warnings_as_errors": attr.bool(
            default = True,
            doc = "Treat Lean compiler warnings as errors.",
        ),
    },
)
