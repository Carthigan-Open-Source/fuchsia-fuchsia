# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Banjo C, C++, C++ mock, and Rust bindings backed by a FIDL library."""

load("//build/bazel/rules/cc:fx_cc_library.bzl", "fx_cc_library")
load("//build/bazel/rules/rust:rustc_library.bzl", "rustc_library")

visibility(["//build/bazel/rules/fidl/..."])

def _get_banjo_cc_deps(deps, suffix):
    """Converts FIDL library labels to Banjo `fx_cc_library()` labels with `suffix`."""
    result = []
    for dep in deps:
        dep_label = Label(dep)

        # Skip deps on the "zx" library. `fidlgen_banjo` omits `zx` includes
        # from generated C and C++ headers.
        if dep_label == Label("//zircon/vdso/zx"):
            continue
        result.append("//%s:%s_%s" % (dep_label.package, dep_label.name, suffix))
    return result

def _get_banjo_rust_deps(deps):
    """Converts FIDL library labels to Banjo `rustc_library()` dependency labels."""
    result = []
    has_zx_dep = False
    zx_label = Label("//zircon/vdso/zx")
    for dep in deps:
        dep_label = Label(dep)
        if dep_label == zx_label:
            has_zx_dep = True
        else:
            result.append("//%s:%s_banjo_rust" % (dep_label.package, dep_label.name))
    if has_zx_dep:
        result.append("//sdk/rust/zx-types")
    return result

def _fidlgen_banjo_impl(ctx):
    out = ctx.actions.declare_file(ctx.attr.output_path)
    args = ctx.actions.args()
    args.add("--ir", ctx.file.fidl_ir_json)
    args.add("--output", out)
    args.add("--backend", ctx.attr.backend)
    ctx.actions.run(
        executable = ctx.executable._fidlgen_tool,
        arguments = [args],
        inputs = [ctx.file.fidl_ir_json],
        outputs = [out],
        mnemonic = "FidlGenBanjo",
    )
    return [DefaultInfo(files = depset([out]))]

_fidlgen_banjo = rule(
    doc = "Runs fidlgen_banjo on a FIDL IR JSON file for a single Banjo backend.",
    implementation = _fidlgen_banjo_impl,
    attrs = {
        "fidl_ir_json": attr.label(
            doc = "The FIDL IR JSON file for which to generate Banjo bindings.",
            allow_single_file = True,
            mandatory = True,
        ),
        "backend": attr.string(
            doc = "The Banjo backend to invoke.",
            mandatory = True,
            values = ["c", "cpp", "cpp_internal", "cpp_mock", "rust"],
        ),
        "output_path": attr.string(
            doc = "Package-relative output path for the generated file.",
            mandatory = True,
        ),
        "_fidlgen_tool": attr.label(
            executable = True,
            cfg = "exec",
            default = Label("//src/devices/tools/fidlgen_banjo:bin"),
        ),
    },
)

# Generate C, C++, C++ mock, and optionally Rust Banjo bindings targets for a FIDL library.
def fidl_banjo_library(
        *,
        name,
        fidl_library_name,
        fidl_ir_json,
        deps,
        enable_rust,
        testonly,
        visibility):
    """Generates Banjo C, C++, C++ mock, and optionally Rust bindings targets for a FIDL library.

    Mirrors `//build/banjo/fidl_banjo.gni`.

    Args:
      name: String base name of the `fidl_library()` target.
      fidl_library_name: String name of the FIDL library.
      fidl_ir_json: `Label` or target name pointing to the FIDL IR JSON file.
      deps: List of `Label`s for FIDL libraries on which this library depends.
      enable_rust: Boolean indicating whether to define `<name>_banjo_rust`.
      testonly: Standard meaning.
      visibility: Standard meaning.
    """
    header_path = fidl_library_name.replace(".", "/").replace("_", "-")
    banjo_gen_dir = "%s_banjo_gen" % name

    # 1. C bindings (`<name>_banjo_c`)
    c_target_name = "%s_banjo_c" % name
    c_gen_name = "%s_generate" % c_target_name
    c_include_base = "%s/c" % banjo_gen_dir

    _fidlgen_banjo(
        name = c_gen_name,
        fidl_ir_json = fidl_ir_json,
        backend = "c",
        output_path = "%s/%s/c/banjo.h" % (c_include_base, header_path),
        testonly = testonly,
        visibility = ["//visibility:private"],
    )

    fx_cc_library(
        name = c_target_name,
        hdrs = [":" + c_gen_name],
        strip_include_prefix = c_include_base,
        deps = ["//src/lib/ddk"] + _get_banjo_cc_deps(deps, "banjo_c"),
        target_compatible_with = ["@platforms//os:fuchsia"],
        testonly = testonly,
        visibility = visibility,
    )

    # 2. C++ bindings (`<name>_banjo_cpp`)
    cpp_target_name = "%s_banjo_cpp" % name
    cpp_public_gen_name = "%s_public_generate" % cpp_target_name
    cpp_private_gen_name = "%s_private_generate" % cpp_target_name
    cpp_include_base = "%s/cpp" % banjo_gen_dir

    _fidlgen_banjo(
        name = cpp_public_gen_name,
        fidl_ir_json = fidl_ir_json,
        backend = "cpp",
        output_path = "%s/%s/cpp/banjo.h" % (cpp_include_base, header_path),
        testonly = testonly,
        visibility = ["//visibility:private"],
    )

    _fidlgen_banjo(
        name = cpp_private_gen_name,
        fidl_ir_json = fidl_ir_json,
        backend = "cpp_internal",
        output_path = "%s/%s/cpp/banjo-internal.h" % (cpp_include_base, header_path),
        testonly = testonly,
        visibility = ["//visibility:private"],
    )

    fx_cc_library(
        name = cpp_target_name,
        hdrs = [
            ":" + cpp_public_gen_name,
            ":" + cpp_private_gen_name,
        ],
        strip_include_prefix = cpp_include_base,
        deps = [
            ":" + c_target_name,
            "//src/lib/ddk",
            "//src/lib/ddktl",
            "//src/zircon/lib/zircon",
            "//zircon/system/ulib/zx",
        ] + _get_banjo_cc_deps(deps, "banjo_cpp"),
        target_compatible_with = ["@platforms//os:fuchsia"],
        testonly = testonly,
        visibility = visibility,
    )

    # 3. C++ mock bindings (`<name>_banjo_cpp_mock`)
    cpp_mock_target_name = "%s_banjo_cpp_mock" % name
    cpp_mock_gen_name = "%s_generate" % cpp_mock_target_name
    cpp_mock_include_base = "%s/cpp_mock" % banjo_gen_dir

    _fidlgen_banjo(
        name = cpp_mock_gen_name,
        fidl_ir_json = fidl_ir_json,
        backend = "cpp_mock",
        output_path = "%s/%s/cpp/banjo-mock.h" % (cpp_mock_include_base, header_path),
        testonly = True,
        visibility = ["//visibility:private"],
    )

    fx_cc_library(
        name = cpp_mock_target_name,
        hdrs = [":" + cpp_mock_gen_name],
        strip_include_prefix = cpp_mock_include_base,
        deps = [
            ":" + cpp_target_name,
            "//zircon/system/ulib/fbl",
            "//zircon/system/ulib/mock-function",
            "//zircon/system/ulib/zxtest",
        ] + _get_banjo_cc_deps(deps, "banjo_cpp_mock"),
        target_compatible_with = ["@platforms//os:fuchsia"],
        testonly = True,
        visibility = visibility,
    )

    if not enable_rust:
        return

    # 4. Rust bindings (`<name>_banjo_rust`)
    # `fidlgen_banjo`'s Rust backend does not escape Rust keywords in struct
    # field names (for example, `pub type:` in `fuchsia.sysmem` and
    # `fuchsia.hardware.sdmmc`), so exclude `_banjo_rust` from wildcard builds
    # unless explicitly requested or depended on.
    rust_target_name = "%s_banjo_rust" % name
    rust_gen_name = "%s_generate" % rust_target_name
    rust_crate_name = "banjo_" + fidl_library_name.replace(".", "_")

    _fidlgen_banjo(
        name = rust_gen_name,
        fidl_ir_json = fidl_ir_json,
        backend = "rust",
        output_path = "%s/rust/%s.rs" % (banjo_gen_dir, rust_crate_name),
        tags = ["manual"],
        testonly = testonly,
        visibility = ["//visibility:private"],
    )

    rustc_library(
        name = rust_target_name,
        crate_name = rust_crate_name,
        srcs = [":" + rust_gen_name],
        deps = _get_banjo_rust_deps(deps),
        edition = "2024",
        version = "0.1.0",
        disable_clippy = True,
        build_flags = [
            "//build/config/rust/lints:deny_unused_results",
        ],
        tags = ["manual"],
        testonly = testonly,
        visibility = visibility,
    )
