# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Defines `bind_library()`, the Bazel equivalent of GN `bind_library()`."""

load("@fuchsia_rules_common//bind:bindc.bzl", "bindc_generate")
load("@fuchsia_rules_common//bind:providers.bzl", "FuchsiaBindLibraryInfo")
load("//build/bazel/rules/cc:fx_cc_library.bzl", "fx_cc_library")
load("//build/bazel/rules/rust:rustc_library.bzl", "rustc_library")

visibility([
    "//build/bazel/rules/bind/...",
    "//examples/...",
    "//sdk/...",
    "//src/...",
    "//vendor/...",
    "//zircon/...",
])

def _bind_library_rule_impl(ctx):
    return [
        DefaultInfo(files = depset([ctx.file.source])),
        FuchsiaBindLibraryInfo(
            name = ctx.label.name,
            transitive_sources = depset(
                [ctx.file.source],
                transitive = [dep[FuchsiaBindLibraryInfo].transitive_sources for dep in ctx.attr.deps],
            ),
        ),
    ]

_bind_library_rule = rule(
    doc = "Provides the sources of a bind library and of the libraries it includes.",
    implementation = _bind_library_rule_impl,
    attrs = {
        "source": attr.label(
            doc = "The `.bind` source file of the library.",
            mandatory = True,
            allow_single_file = [".bind"],
        ),
        "deps": attr.label_list(
            doc = "Other bind libraries that the library includes.",
            providers = [FuchsiaBindLibraryInfo],
        ),
    },
)

def _bindc_generate_impl(ctx):
    out = bindc_generate(
        ctx,
        bindc = ctx.executable._bindc,
        language = ctx.attr.language,
        library_name = ctx.attr.library_name,
        source = ctx.file.source,
        mnemonic = "BindcGenerate",
    )
    return [DefaultInfo(files = depset([out]))]

_bindc_generate = rule(
    doc = "Generates the C++ header or Rust source for a bind library with `bindc`.",
    implementation = _bindc_generate_impl,
    attrs = {
        "source": attr.label(
            doc = "The `.bind` source file of the library.",
            mandatory = True,
            allow_single_file = [".bind"],
        ),
        "library_name": attr.string(
            doc = "Name of the bind library, e.g. `fuchsia.example`.",
            mandatory = True,
        ),
        "language": attr.string(
            doc = "The language of the generated bindings.",
            mandatory = True,
            values = ["cpp", "rust"],
        ),
        "_bindc": attr.label(
            default = "//tools/bindc:bin",
            executable = True,
            cfg = "exec",
        ),
    },
)

def _bind_library_impl(
        name,
        source,
        public_deps,
        sdk_category,  # buildifier: disable=unused-variable - For GN conversion only.
        sdk_area,  # buildifier: disable=unused-variable - For GN conversion only.
        testonly,
        visibility):
    # Keep the target names, include path and crate name in sync with
    # `_bind_library_cpp()` and `_bind_library_rust()` in
    # //build/bind/bind.gni, so that labels resolve to the same targets in both
    # build systems.
    _bind_library_rule(
        name = name,
        source = source,
        deps = public_deps,
        testonly = testonly,
        visibility = visibility,
    )

    cpp_gen_name = name + "_cpp_header_gen"
    _bindc_generate(
        name = cpp_gen_name,
        source = source,
        library_name = name,
        language = "cpp",
        testonly = testonly,
        visibility = ["//visibility:private"],
    )

    # The header is included as `<bind/{library/name/with/slashes}/cpp/bind.h>`.
    fx_cc_library(
        name = name + "_cpp",
        hdrs = [":" + cpp_gen_name],
        strip_include_prefix = cpp_gen_name,
        deps = [dep.same_package_label(dep.name + "_cpp") for dep in public_deps],
        testonly = testonly,
        visibility = visibility,
    )

    rust_gen_name = name + "_rust_file_gen"
    _bindc_generate(
        name = rust_gen_name,
        source = source,
        library_name = name,
        language = "rust",
        testonly = testonly,
        visibility = ["//visibility:private"],
    )

    rustc_library(
        name = name + "_rust",
        crate_name = "bind_" + name.replace(".", "_"),
        srcs = [":" + rust_gen_name],
        deps = [dep.same_package_label(dep.name + "_rust") for dep in public_deps],
        edition = "2024",
        build_flags = ["//build/config/rust/lints:deny_unused_results"],
        # The code is generated.
        disable_clippy = True,
        testonly = testonly,
        visibility = visibility,
    )

bind_library = macro(
    doc = """Declares a bind library and its C++ and Rust bindings.

    Equivalent to GN `bind_library()` in //build/bind/bind.gni, which bazel2gn
    converts it to. For a library named `fuchsia.example`, it defines:

    * `:fuchsia.example`: The library itself, which provides the same
      `FuchsiaBindLibraryInfo` as `fuchsia_bind_library()`. Use it in the
      `public_deps` of other bind libraries and in the `deps` of bind rules.
    * `:fuchsia.example_cpp`: The C++ bindings. Include them with
      `#include <bind/fuchsia/example/cpp/bind.h>`.
    * `:fuchsia.example_rust`: The Rust bindings, in the `bind_fuchsia_example`
      crate.

    For more details about bind libraries, see //tools/bindc/README.md.
    """,
    implementation = _bind_library_impl,
    attrs = {
        "source": attr.label(
            doc = "The `.bind` source file of the library.",
            mandatory = True,
            allow_single_file = [".bind"],
            configurable = False,
        ),
        "public_deps": attr.label_list(
            doc = "Other `bind_library()` targets that the library includes.",
            default = [],
            configurable = False,
        ),
        "sdk_category": attr.string(
            doc = """Unused in Bazel, for GN conversion only.

Publication level of the library in the IDK. Bazel does not define IDK atoms
for bind libraries yet, so the GN `bind_library()` that bazel2gn generates
still adds the library to the IDK.""",
            configurable = False,
        ),
        "sdk_area": attr.string(
            doc = "Unused in Bazel, for GN conversion only. See `sdk_category`.",
            configurable = False,
        ),
        "testonly": attr.bool(
            doc = "Standard meaning.",
            default = False,
            configurable = False,
        ),
    },
)
