# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Defines `rustc_fuzzer()`, a Fuchsia and host Rust library fuzzer."""

load("//build/bazel/rules/rust:rustc_staticlib.bzl", "rustc_staticlib")
load(":fuzzer_binary.bzl", "create_fuzzer_binary_targets")

visibility(["//..."])

_ONE_CODEGEN_UNIT = Label("//build/config/rust:one_codegen_unit")
_DEFAULT_EXPECT_INCLUDES = [
    Label("//src/sys/fuzzing/libfuzzer:libfuzzer_includes"),
]

def _rustc_fuzzer_impl(
        name,
        visibility,
        rustfunction,
        output_name,
        crate_name,
        rustc_flags,
        build_flags,
        expect_includes_deps,
        tags,
        target_compatible_with,
        testonly,
        **kwargs):
    if testonly != None and not testonly:
        fail("`rustc_fuzzer()` targets are always testonly.")

    resolved_rustfunction = rustfunction if rustfunction != "" else name
    lib_name = name + ".lib"
    resolved_crate_name = (
        crate_name if crate_name != None and crate_name != "" else (name + "_lib").replace("-", "_")
    )
    extra_tags = tags if tags != None else []

    fuzzer_rustc_flags = (rustc_flags if rustc_flags != None else []) + [
        "--cfg=fuzz",
        "--cfg=fuzz_target=\"{}\"".format(resolved_rustfunction),
    ]

    # https://fxbug.dev/42176112: multiple codegen units are incompatible with fuzzing.
    fuzzer_build_flags = (build_flags if build_flags != None else []) + [
        _ONE_CODEGEN_UNIT,
    ]

    rustc_staticlib(
        name = lib_name,
        crate_name = resolved_crate_name,
        rustc_flags = fuzzer_rustc_flags,
        build_flags = fuzzer_build_flags,
        tags = ["manual"] + extra_tags,
        target_compatible_with = target_compatible_with,
        testonly = True,
        **kwargs
    )

    create_fuzzer_binary_targets(
        macro_name = "rustc_fuzzer",
        name = name,
        visibility = visibility,
        output_name = output_name,
        expect_includes_deps = expect_includes_deps,
        is_rust = True,
        deps = [":" + lib_name],
        # Match //build/config/fuchsia:large_rust_stack (2 MiB main-thread stack):
        # rustc_staticlib drops rustc link args, and the final binary is linked as
        # a C++ executable whose default Zircon main-thread stack is only 256 KiB.
        linkopts = select({
            "@platforms//os:fuchsia": ["-Wl,-zstack-size=0x200000"],
            "//conditions:default": [],
        }),
        tags = tags,
        target_compatible_with = target_compatible_with,
        testonly = True,
    )

rustc_fuzzer = macro(
    doc = """Defines a Rust libFuzzer binary and smoke-test target.

    Compiles a `rustc_staticlib()` with `--cfg=fuzz` and
    `--cfg=fuzz_target="{rustfunction}"` (pass `//src/lib/fuzzing/rust:fuzz` in
    `proc_macro_deps`), then links it into a fuzzer binary installed at
    `test/{output_name}` alongside `bin/libfuzzer_engine` on Fuchsia (and
    exposes `:{name}_bin` on host for `host_test()`).

    Defines:
      * `{name}.lib`: a macro-private `rustc_staticlib()` compiled with
        `--cfg=fuzz`, `--cfg=fuzz_target="{rustfunction}"`, and one codegen unit.
      * `{name}_bin`: the package-visible fuzzer executable (or host GoogleTest
        smoke-test binary on host).
      * `{name}.packaged`: an `fx_packaged_binary()` installing `test/{output_name}`.
      * `{name}`: the `fuzzer_binary()` target for `fuzzer_component(deps = [...])`.

    `bazel2gn` converts `rustc_fuzzer()` to GN's `rustc_fuzzer()` in
    `//build/rust/rustc_fuzzer.gni` so GN's `asan-fuzzer` and `ubsan-fuzzer`
    builders continue building sanitizer- and coverage-instrumented fuzzers.
    """,
    implementation = _rustc_fuzzer_impl,
    inherit_attrs = rustc_staticlib,
    attrs = {
        "rustfunction": attr.string(
            doc = """Name of the `#[fuzz]` Rust function exported as `LLVMFuzzerTestOneInput`.

            Defaults to `name`, matching GN's `rustc_fuzzer()`.
            """,
            configurable = False,
        ),
        "output_name": attr.string(
            doc = "Name of the fuzzer executable installed under `test/`. Defaults to `name`.",
            configurable = False,
        ),
        "crate_name": attr.string(
            doc = "Rust crate name of the internal static library. Defaults to `{name}_lib` with `-` replaced by `_`.",
            configurable = False,
        ),
        "expect_includes_deps": attr.label_list(
            doc = """`expect_includes()` targets enforced on any `fuzzer_component()` packaging this fuzzer.

            Defaults to `["//src/sys/fuzzing/libfuzzer:libfuzzer_includes"]`.
            """,
            default = _DEFAULT_EXPECT_INCLUDES,
            configurable = False,
        ),
    },
)
