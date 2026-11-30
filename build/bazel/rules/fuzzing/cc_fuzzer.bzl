# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Defines `cc_fuzzer()`, a C/C++ library fuzzer and fuzzer smoke test."""

load("//build/bazel/rules/cc:fx_cc_test_binary.bzl", "fx_cc_test_binary")
load(":fuzzer_binary.bzl", "create_fuzzer_binary_targets")

visibility(["//..."])

_DEFAULT_EXPECT_INCLUDES = [
    Label("//src/sys/fuzzing/libfuzzer:libfuzzer_includes"),
]

def _cc_fuzzer_impl(
        name,
        visibility,
        output_name,
        expect_includes_deps,
        deps,
        linkopts,
        tags,
        target_compatible_with,
        testonly,
        **kwargs):
    create_fuzzer_binary_targets(
        macro_name = "cc_fuzzer",
        name = name,
        visibility = visibility,
        output_name = output_name,
        expect_includes_deps = expect_includes_deps,
        is_rust = False,
        deps = deps,
        linkopts = linkopts,
        tags = tags,
        target_compatible_with = target_compatible_with,
        testonly = testonly,
        cc_kwargs = kwargs,
    )

cc_fuzzer = macro(
    doc = """Defines a C/C++ libFuzzer binary and smoke-test target.

    In Bazel, this macro compiles the fuzzer against Clang's `libclang_rt.fuzzer`
    on Fuchsia (installed at `test/{output_name}` alongside `bin/libfuzzer_engine`
    for `fuzzer_component()` and `fuzzer_package()` smoke tests) and against
    `//src/lib/fuzzing/cpp:fuzzer_test` on host (`:{name}_bin`, runnable with
    `host_test()`).

    `bazel2gn` converts `cc_fuzzer()` to GN's `cpp_fuzzer()` (which dispatches to
    `fuchsia_library_fuzzer()` on Fuchsia and `host_library_fuzzer()` on host) so
    GN's `asan-fuzzer` builders continue building sanitizer- and
    coverage-instrumented fuzzers.
    """,
    implementation = _cc_fuzzer_impl,
    inherit_attrs = fx_cc_test_binary,
    attrs = {
        "output_name": attr.string(
            doc = "Name of the fuzzer executable installed under `test/`. Defaults to `name`.",
            configurable = False,
        ),
        "expect_includes_deps": attr.label_list(
            doc = """`expect_includes()` targets enforced on any `fuzzer_component()` packaging this fuzzer.

            Defaults to `["//src/sys/fuzzing/libfuzzer:libfuzzer_includes"]`, matching GN's
            `fuchsia_library_fuzzer()`.
            """,
            default = _DEFAULT_EXPECT_INCLUDES,
            configurable = False,
        ),
        # `cc_fuzzer()` uses `output_name` directly in both Bazel and GN.
        "gn_output_name": None,
    },
)
