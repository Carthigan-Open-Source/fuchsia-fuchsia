# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Defines `fuzzer_component()`, a Fuchsia test component wrapping a fuzzer binary."""

load(
    "@fuchsia_rules_common//packages:providers.bzl",
    "FuchsiaPackageResourcesInfo",
)
load(
    "//build/bazel/platforms:validation.bzl",
    "FUCHSIA_PLATFORM_ONLY_ATTRS",
    "validate_fuchsia_platform_only",
)
load(
    "//build/bazel/rules/components:fx_component.bzl",
    "fx_component_manifest",
    "fx_test_component",
)
load(":providers.bzl", "FuzzerBinaryInfo")

visibility(["//..."])

_DEFAULT_LIBFUZZER_SHARDS = [
    Label("//src/sys/fuzzing/libfuzzer:default.shard"),
    Label("//src/sys/fuzzing/libfuzzer:starnix.shard"),
]

def _check_fuzzer_deps_impl(ctx):
    validate_fuchsia_platform_only(ctx, "fuzzer_component")

    fuzzers = [dep for dep in ctx.attr.deps if FuzzerBinaryInfo in dep]
    if len(fuzzers) != 1:
        fail(
            "{} must have exactly one fuzzer binary (`cc_fuzzer()` or `rustc_fuzzer()`) in `deps`, found {}: {}".format(
                ctx.attr.component,
                len(fuzzers),
                [str(f.label) for f in fuzzers],
            ),
        )
    return [DefaultInfo(), FuchsiaPackageResourcesInfo(resources = [])]

_check_fuzzer_deps = rule(
    doc = "Checks that a `fuzzer_component()` runs in `fuchsia_platform` and wraps exactly one fuzzer binary.",
    implementation = _check_fuzzer_deps_impl,
    attrs = {
        "component": attr.string(
            doc = "Label of the fuzzer component for error reporting.",
            mandatory = True,
        ),
        "deps": attr.label_list(
            doc = "Dependencies passed to `fuzzer_component()`.",
            mandatory = True,
        ),
    } | FUCHSIA_PLATFORM_ONLY_ATTRS,
)

def _fuzzer_component_impl(
        name,
        visibility,
        manifest,
        component_name,
        includes,
        restricted_features,
        deps,
        tags,
        target_compatible_with,
        testonly,
        **kwargs):
    if testonly != None and not testonly:
        fail("`fuzzer_component()` targets are always testonly.")
    if component_name == name:
        fail(
            "The specified `component_name` (`{}`) matches the default. `component_name` only needs to be specified when overriding `name`.".format(
                component_name,
            ),
        )

    resolved_component_name = component_name if component_name != "" else name
    resolved_deps = deps if deps != None else []
    inner_tags = ["manual"] + (tags if tags != None else [])
    comp_compatible_with = (
        target_compatible_with if target_compatible_with != None else ["@platforms//os:fuchsia"]
    )
    full_includes = includes + [
        shard
        for shard in _DEFAULT_LIBFUZZER_SHARDS
        if shard not in includes
    ]

    manifest_name = name + ".manifest"
    fx_component_manifest(
        name = manifest_name,
        manifest = manifest,
        component_name = resolved_component_name,
        includes = full_includes,
        restricted_features = restricted_features,
        tags = inner_tags,
        target_compatible_with = comp_compatible_with,
        testonly = True,
    )

    check_name = name + ".check_fuzzer_deps"
    _check_fuzzer_deps(
        name = check_name,
        component = "//{}:{}".format(native.package_name(), name),
        deps = resolved_deps,
        tags = inner_tags,
        target_compatible_with = comp_compatible_with,
        testonly = True,
    )

    fx_test_component(
        name = name,
        compiled_manifest = ":" + manifest_name,
        deps = resolved_deps + [":" + check_name],
        tags = tags,
        target_compatible_with = comp_compatible_with,
        testonly = True,
        visibility = visibility,
        **kwargs
    )

fuzzer_component = macro(
    doc = """Defines a Fuchsia component for a library fuzzer.

    Compiles `manifest` (automatically making `//src/sys/fuzzing/libfuzzer:default.shard`
    and `starnix.shard` available in the action sandbox), verifies expected
    manifest includes via `cmc check-includes`, checks that `deps` contains
    exactly one `cc_fuzzer()` or `rustc_fuzzer()`
    target, and produces a test component for `fuzzer_package()`.

    GN equivalent: `fuchsia_fuzzer_component()` in
    `//build/fuzzing/fuchsia_fuzzer_component.gni`.
    """,
    implementation = _fuzzer_component_impl,
    inherit_attrs = fx_test_component,
    attrs = {
        "manifest": attr.label(
            doc = "The component manifest (`.cml`) file for the fuzzer.",
            allow_single_file = [".cml"],
            mandatory = True,
            configurable = False,
        ),
        "component_name": attr.string(
            doc = "Optional component name (`meta/{component_name}.cm`). Defaults to `name`.",
            configurable = False,
        ),
        "includes": attr.label_list(
            doc = """Additional `.cml` / `cml_shard()` targets included by `manifest`.

            `//src/sys/fuzzing/libfuzzer:default.shard` and `starnix.shard` are
            included automatically. Bazel-only; omitted by `bazel2gn`.
            """,
            allow_files = [".cml"],
            default = [],
            configurable = False,
        ),
        "restricted_features": attr.string_list(
            doc = "Restricted CML features to allow; see `fx_component_manifest()`.",
            default = [],
            configurable = False,
        ),
        # Compiled internally from `manifest`.
        "compiled_manifest": None,
    },
)
