# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Shared implementation for `cc_fuzzer()` and `rustc_fuzzer()`."""

load(
    "@fuchsia_rules_common//debug_symbols:debug_symbols.bzl",
    "merge_debug_symbol_infos",
)
load(
    "@fuchsia_rules_common//debug_symbols:providers.bzl",
    "FuchsiaDebugSymbolInfo",
)
load(
    "@fuchsia_rules_common//packages:providers.bzl",
    "FuchsiaPackageResourcesInfo",
)
load("//build/bazel/rules/cc:fx_cc_test_binary.bzl", "fx_cc_test_binary")
load("//build/bazel/rules/packages:fx_packaged_binary.bzl", "fx_packaged_binary")
load(":providers.bzl", "FuzzerBinaryInfo")

visibility("private")

_LIBFUZZER_ENGINE_PACKAGED = Label("//src/sys/fuzzing/libfuzzer:engine-bin_packaged_bin")
_HOST_FUZZER_TEST_HARNESS = Label("//src/lib/fuzzing/cpp:fuzzer_test")

def _fuzzer_binary_impl(ctx):
    binary = ctx.attr.binary
    return [
        DefaultInfo(
            files = binary[DefaultInfo].files,
            runfiles = binary[DefaultInfo].default_runfiles,
        ),
        merge_debug_symbol_infos(binary, ctx.attr.deps),
        # `find_and_process_unstripped_binaries()` strips and installs
        # `test/{binary_name}` and `bin/libfuzzer_engine`; return an empty
        # `FuchsiaPackageResourcesInfo` so `component_common()` does not also
        # add the unstripped binary to `FuchsiaComponentInfo.resources`.
        FuchsiaPackageResourcesInfo(resources = []),
        FuzzerBinaryInfo(
            binary_name = ctx.attr.binary_name,
            is_rust = ctx.attr.is_rust,
        ),
    ]

fuzzer_binary = rule(
    doc = "Wraps a fuzzer binary with `libfuzzer_engine` and expected manifest includes.",
    implementation = _fuzzer_binary_impl,
    attrs = {
        "binary": attr.label(
            doc = "Packaged fuzzer binary on Fuchsia, or host gtest executable on host.",
            mandatory = True,
            providers = [DefaultInfo],
        ),
        "binary_name": attr.string(
            doc = "File name of the fuzzer executable installed under `test/`.",
            mandatory = True,
        ),
        "deps": attr.label_list(
            doc = "Packaged `libfuzzer_engine` binary and `expect_includes()` targets.",
            default = [],
        ),
        "is_rust": attr.bool(
            doc = "Whether this fuzzer was defined by a Rust fuzzer macro.",
            default = False,
        ),
    },
    provides = [
        FuchsiaDebugSymbolInfo,
        FuchsiaPackageResourcesInfo,
        FuzzerBinaryInfo,
    ],
)

def create_fuzzer_binary_targets(
        *,
        macro_name,
        name,
        visibility,
        output_name,
        expect_includes_deps,
        is_rust,
        deps,
        linkopts,
        tags,
        target_compatible_with,
        testonly,
        cc_kwargs = None):
    """Instantiates `{name}_bin`, `{name}.packaged`, and `{name}` (`fuzzer_binary`).

    On Fuchsia (`@platforms//os:fuchsia`), `{name}_bin` links `-lclang_rt.fuzzer`
    directly (matching GN's non-fuzzer variant `//src/sys/fuzzing/libfuzzer/testing:libfuzzer`
    without pulling sanitizer shared objects into `novariant` packages), is
    installed at `test/{output_name}`, and bundles `bin/libfuzzer_engine` plus
    `expect_includes_deps`.

    On host, `{name}_bin` links `//src/lib/fuzzing/cpp:fuzzer_test` to produce a
    standalone GoogleTest smoke-test executable that can be wrapped with
    `host_test(binary = ":{name}_bin")`.

    Args:
      macro_name: Public macro name for error messages.
      name: Target name.
      visibility: Target visibility.
      output_name: Optional binary file name override (defaults to `name`).
      expect_includes_deps: List of `expect_includes()` labels enforced on the component.
      is_rust: True for Rust fuzzers, False for C++ fuzzers.
      deps: `deps` for `{name}_bin`.
      linkopts: `linkopts` for `{name}_bin`.
      tags: Optional Bazel tags.
      target_compatible_with: Optional platform compatibility constraints.
      testonly: Inherited `testonly` value (must be `None` or `True`).
      cc_kwargs: Additional keyword arguments forwarded to `fx_cc_test_binary()`.
    """
    if testonly != None and not testonly:
        fail("`{}()` targets are always testonly.".format(macro_name))

    resolved_binary_name = (
        output_name if output_name != None and output_name != "" else name
    )
    bin_name = name + "_bin"
    packaged_name = name + ".packaged"
    extra_tags = tags if tags != None else []

    fx_cc_test_binary(
        name = bin_name,
        deps = (deps if deps != None else []) + select({
            "@platforms//os:fuchsia": [],
            "//conditions:default": [_HOST_FUZZER_TEST_HARNESS],
        }),
        linkopts = (linkopts if linkopts != None else []) + select({
            "@platforms//os:fuchsia": ["-lclang_rt.fuzzer"],
            "//conditions:default": [],
        }),
        tags = ["manual"] + extra_tags,
        target_compatible_with = target_compatible_with,
        testonly = True,
        # Visible to the calling package so `host_test(binary = ":{name}_bin")`
        # can run the host fuzzer smoke test.
        visibility = [native.package_relative_label(":__pkg__")],
        **(cc_kwargs if cc_kwargs != None else {})
    )

    fx_packaged_binary(
        name = packaged_name,
        binary = ":" + bin_name,
        binary_name = resolved_binary_name,
        install_root = "test/",
        tags = ["manual"],
        target_compatible_with = (
            target_compatible_with if target_compatible_with != None else ["@platforms//os:fuchsia"]
        ),
        testonly = True,
    )

    fuzzer_binary(
        name = name,
        binary = select({
            "@platforms//os:fuchsia": ":" + packaged_name,
            "//conditions:default": ":" + bin_name,
        }),
        binary_name = resolved_binary_name,
        deps = select({
            "@platforms//os:fuchsia": [_LIBFUZZER_ENGINE_PACKAGED] + expect_includes_deps,
            "//conditions:default": [],
        }),
        is_rust = is_rust,
        tags = tags,
        target_compatible_with = target_compatible_with,
        testonly = True,
        visibility = visibility,
    )
