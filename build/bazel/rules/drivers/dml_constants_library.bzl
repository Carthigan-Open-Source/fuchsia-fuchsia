# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Defines `dml_constants_library()`, a macro for generating C++ and Rust constant libraries from DML."""

load("//build/bazel/rules/cc:fx_cc_library.bzl", "fx_cc_library")
load("//build/bazel/rules/rust:rustc_library.bzl", "rustc_library")
load(":dml_common.bzl", "collect_dml_includes", "dmlc_generate_constants")
load(":providers.bzl", "DmlConstantsInfo")

visibility(["//..."])

def _validate_header_path(header_path):
    if "\\" in header_path:
        fail("dml_constants_library: `header_path` ('{}') must not contain backslashes.".format(header_path))
    for seg in header_path.split("/"):
        if seg in ("", ".", ".."):
            fail("dml_constants_library: `header_path` ('{}') must be a clean relative path without leading/trailing '/', '//', '.', or '..' segments.".format(header_path))

def _validate_crate_name(crate_name):
    if (
        "-" in crate_name or
        "." in crate_name or
        "/" in crate_name or
        " " in crate_name or
        "\t" in crate_name or
        "\n" in crate_name or
        "\r" in crate_name
    ):
        fail("dml_constants_library: `crate_name` ('{}') must not contain '-', '.', '/', or whitespace.".format(crate_name))

def _dml_constants_src_impl(ctx):
    transitive_sources = depset(
        [ctx.file.src],
        transitive = [collect_dml_includes(ctx, ctx.attr.includes)],
    )
    return [
        DefaultInfo(files = depset([ctx.file.src])),
        DmlConstantsInfo(transitive_sources = transitive_sources),
    ]

_dml_constants_src = rule(
    doc = "Exposes the `.dml` source file and transitive `.dml` includes of a `dml_constants_library()` target.",
    implementation = _dml_constants_src_impl,
    attrs = {
        "src": attr.label(
            doc = "The `.dml` constants source file.",
            mandatory = True,
            allow_single_file = [".dml"],
        ),
        "includes": attr.label_list(
            doc = "Additional `.dml` constant shards or `dml_constants_library()` targets transitively included by `src`.",
            allow_files = [".dml"],
        ),
    },
    provides = [DmlConstantsInfo],
)

def _dmlc_generate_constants_impl(ctx):
    language = ctx.attr.language
    includes = collect_dml_includes(ctx, ctx.attr.includes)
    if language == "cpp":
        if not ctx.attr.header_path:
            fail('{}: `header_path` must be non-empty when `language` is "cpp".'.format(ctx.label))
        out = dmlc_generate_constants(
            ctx,
            dmlc = ctx.executable._dmlc,
            src = ctx.file.src,
            language = language,
            out_path = ctx.label.name + "/" + ctx.attr.header_path,
            header_path = ctx.attr.header_path,
            namespace = ctx.attr.namespace,
            includes = includes,
        )
    elif language == "rust":
        out = dmlc_generate_constants(
            ctx,
            dmlc = ctx.executable._dmlc,
            src = ctx.file.src,
            language = language,
            out_path = ctx.label.name + ".rs",
            includes = includes,
        )
    else:
        fail("Unsupported language: {}".format(language))
    return [DefaultInfo(files = depset([out]))]

_dmlc_generate_constants = rule(
    doc = "Generates the C++ header or Rust source for a DML constants library with `dmlc`.",
    implementation = _dmlc_generate_constants_impl,
    attrs = {
        "src": attr.label(
            doc = "The `.dml` constants source file.",
            mandatory = True,
            allow_single_file = [".dml"],
        ),
        "includes": attr.label_list(
            doc = "Additional `.dml` constant shards or `dml_constants_library()` targets transitively included by `src`, added to the `dmlc` action sandbox.",
            allow_files = [".dml"],
        ),
        "language": attr.string(
            doc = "The language of the generated constants library.",
            mandatory = True,
            values = ["cpp", "rust"],
        ),
        "header_path": attr.string(
            doc = "Logical C++ header include path (required when `language` is `cpp`).",
        ),
        "namespace": attr.string(
            doc = 'Outer C++ namespace (may contain `::` separators; pass `""` for no outer wrapper).',
            default = "dml",
        ),
        "_dmlc": attr.label(
            default = "//src/devices/tools/dmlc:dmlc",
            executable = True,
            cfg = "exec",
        ),
    },
)

def _dml_constants_library_impl(
        name,
        visibility,
        src,
        includes,
        header_path,
        namespace,
        crate_name,
        package_metadata,
        tags,
        target_compatible_with,
        testonly,
        **kwargs):
    if header_path:
        _validate_header_path(header_path)
    if crate_name:
        _validate_crate_name(crate_name)

    resolved_header_path = header_path if header_path else "dml/" + name + ".h"
    resolved_crate_name = crate_name if crate_name else "dml_" + name.replace("-", "_").replace(".", "_")

    inner_tags = list(tags) if tags != None else []
    if "manual" not in inner_tags:
        inner_tags.append("manual")

    # Keep the target names, include path, and crate name in sync with
    # `dml_constants_library()` in //build/drivers/dml.gni, so that labels
    # resolve to the same targets in both build systems.
    _dml_constants_src(
        name = name,
        src = src,
        includes = includes,
        package_metadata = package_metadata,
        tags = tags,
        target_compatible_with = target_compatible_with,
        testonly = testonly,
        visibility = visibility,
        **kwargs
    )

    cpp_gen_name = name + "_cpp_header_gen"
    _dmlc_generate_constants(
        name = cpp_gen_name,
        src = src,
        includes = includes,
        language = "cpp",
        header_path = resolved_header_path,
        namespace = namespace,
        package_metadata = package_metadata,
        tags = inner_tags,
        target_compatible_with = target_compatible_with,
        testonly = testonly,
        visibility = ["//visibility:private"],
    )

    fx_cc_library(
        name = name + "_cpp",
        hdrs = [":" + cpp_gen_name],
        strip_include_prefix = cpp_gen_name,
        package_metadata = package_metadata,
        tags = tags,
        target_compatible_with = target_compatible_with,
        testonly = testonly,
        visibility = visibility,
    )

    rust_gen_name = name + "_rust_file_gen"
    _dmlc_generate_constants(
        name = rust_gen_name,
        src = src,
        includes = includes,
        language = "rust",
        package_metadata = package_metadata,
        tags = inner_tags,
        target_compatible_with = target_compatible_with,
        testonly = testonly,
        visibility = ["//visibility:private"],
    )

    rustc_library(
        name = name + "_rust",
        crate_name = resolved_crate_name,
        srcs = [":" + rust_gen_name],
        edition = "2024",
        build_flags = ["//build/config/rust/lints:deny_unused_results"],
        # The code is generated.
        disable_clippy = True,
        package_metadata = package_metadata,
        tags = tags,
        target_compatible_with = target_compatible_with,
        testonly = testonly,
        visibility = visibility,
    )

dml_constants_library = macro(
    doc = """Declares a DML constants library and its generated C++ and Rust bindings.

    For a library named `example`, it defines:

    * `:example`: Exposes the `.dml` source file in `DefaultInfo.files` and
      transitive `.dml` sources in `DmlConstantsInfo.transitive_sources`.
    * `:example_cpp`: The C++ header library. Include it with
      `#include <{header_path}>` (default `#include <dml/example.h>`).
    * `:example_rust`: The Rust library crate, named `{crate_name}` (default
      `dml_example`, with `-` and `.` replaced by `_`).

    GN equivalent: `dml_constants_library()` in //build/drivers/dml.gni.
    """,
    implementation = _dml_constants_library_impl,
    inherit_attrs = _dml_constants_src,
    attrs = {
        "src": attr.label(
            doc = """The `.dml` constants source file.
            GN equivalent: `source`
            """,
            mandatory = True,
            allow_single_file = [".dml"],
        ),
        "includes": attr.label_list(
            doc = """Additional `.dml` constant shards or `dml_constants_library()` targets transitively included by `src`, added to the `dmlc` action sandbox.
            Bazel-only; GN discovers includes through depfiles.
            """,
            allow_files = [".dml"],
        ),
        "header_path": attr.string(
            doc = """Logical C++ header include path under the library's include directories. Defaults to `"dml/{name}.h"`.
            GN equivalent: `header_path`
            """,
            configurable = False,
        ),
        "namespace": attr.string(
            doc = """Outer C++ namespace (may contain `::` separators; pass `""` for no outer namespace wrapper). Defaults to `"dml"`.
            GN equivalent: `namespace`
            """,
            default = "dml",
            configurable = False,
        ),
        "crate_name": attr.string(
            doc = """Rust crate name for `{name}_rust`. Defaults to `"dml_" + name` with `-` and `.` replaced by `_`.
            GN equivalent: `crate_name`
            """,
            configurable = False,
        ),
    },
)
