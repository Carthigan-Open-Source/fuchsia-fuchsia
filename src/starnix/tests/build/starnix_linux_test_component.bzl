# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Symbolic macro for defining a Starnix Linux test component."""

load(
    "//build/bazel/rules/components:fx_component.bzl",
    "fx_component_manifest",
    "fx_test_component",
)
load(
    "//src/lib/testing/expectation/rules:fx_test_component_with_expectations.bzl",
    "RUN_ONLY_CASES_WITH_ERROR_LOGS",
    "SKIP_CASES_WITH_ERROR_LOGS",
    "fx_component_manifest_with_expectations",
    "fx_test_component_with_expectations",
)
load("//src/starnix/containers:linux_resource.bzl", "linux_resource")

visibility([
    "//src/connectivity/network/tests/benchmarks/socket-loopback/...",
    "//src/starnix/...",
    "//src/tests/microbenchmarks/...",
    "//vendor/google/...",
])

# Starnix Linux C++/Rust test binaries are not supported on riscv64.
_NOT_RISCV64 = select({
    "@platforms//cpu:riscv64": ["@platforms//:incompatible"],
    "//conditions:default": [],
})

def _starnix_linux_test_component_impl(
        name,
        test_label,
        test_binary,
        manifest,
        component_name,
        includes,
        restricted_features,
        uses_expectations,
        expectations,
        treatment_of_cases_with_error_logs,
        is_starnix_benchmark,
        is_machina_test,
        deps,
        testonly,
        visibility,
        tags,
        target_compatible_with,
        **kwargs):
    if testonly != None and not testonly:
        fail("`starnix_linux_test_component()` targets are always testonly.")
    if is_machina_test and not uses_expectations:
        fail("`is_machina_test` requires `uses_expectations = True`.")
    if is_starnix_benchmark and uses_expectations:
        fail("`is_starnix_benchmark` cannot be combined with `uses_expectations = True`.")
    if uses_expectations and expectations == None:
        fail("`expectations` is required when `uses_expectations = True`.")
    if not uses_expectations and expectations != None:
        fail("`expectations` requires `uses_expectations = True`.")
    if not uses_expectations and treatment_of_cases_with_error_logs:
        fail("`treatment_of_cases_with_error_logs` requires `uses_expectations = True`.")

    tags = tags or []
    effective_test_binary = test_binary or name
    effective_component_name = component_name or name
    effective_target_compatible_with = (
        target_compatible_with if target_compatible_with != None else ["@platforms//os:fuchsia"]
    ) + _NOT_RISCV64

    resource_name = name + ".resource"
    linux_resource(
        name = resource_name,
        src = test_label,
        dest = "data/tests/" + effective_test_binary,
        testonly = True,
        tags = tags + ["manual"],
        target_compatible_with = effective_target_compatible_with,
    )

    if uses_expectations:
        if is_machina_test:
            shard_cml = Label("//src/starnix/tests:machina_test_with_expectations.shard")
            shard_expect_includes = Label("//src/starnix/tests:machina_test_with_expectations")
        else:
            shard_cml = Label("//src/starnix/tests:starnix_test_with_expectations.shard")
            shard_expect_includes = Label("//src/starnix/tests:starnix_test_with_expectations")
    elif is_starnix_benchmark:
        shard_cml = Label("//src/starnix/tests:starnix_benchmark.shard")
        shard_expect_includes = Label("//src/starnix/tests:starnix_benchmark")
    else:
        shard_cml = Label("//src/starnix/tests:starnix_test.shard")
        shard_expect_includes = Label("//src/starnix/tests:starnix_test")

    manifest_includes = [shard_cml] + includes
    manifest_name = name + ".manifest"
    component_deps = (deps if deps != None else []) + [
        ":" + resource_name,
        shard_expect_includes,
    ]

    if uses_expectations:
        fx_component_manifest_with_expectations(
            name = manifest_name,
            manifest = manifest,
            component_name = effective_component_name,
            includes = manifest_includes,
            restricted_features = restricted_features,
            tags = tags + ["manual"],
            target_compatible_with = effective_target_compatible_with,
        )
        fx_test_component_with_expectations(
            name = name,
            compiled_manifest = ":" + manifest_name,
            expectations = expectations,
            treatment_of_cases_with_error_logs = treatment_of_cases_with_error_logs,
            deps = component_deps,
            testonly = True,
            visibility = visibility,
            tags = tags,
            target_compatible_with = effective_target_compatible_with,
            **kwargs
        )
    else:
        fx_component_manifest(
            name = manifest_name,
            manifest = manifest,
            component_name = effective_component_name,
            includes = manifest_includes,
            restricted_features = restricted_features,
            testonly = True,
            tags = tags + ["manual"],
            target_compatible_with = effective_target_compatible_with,
        )
        fx_test_component(
            name = name,
            compiled_manifest = ":" + manifest_name,
            deps = component_deps,
            testonly = True,
            visibility = visibility,
            tags = tags,
            target_compatible_with = effective_target_compatible_with,
            **kwargs
        )

starnix_linux_test_component = macro(
    doc = """Defines a Fuchsia test component containing a Starnix Linux test binary.

    Builds `test_label` for the `linux_starnix_<cpu>` platform via
    `linux_resource()`, installs it at `data/tests/<test_binary>`, compiles
    `manifest` with the required Starnix test runner shard, and creates an
    `fx_test_component()` (or `fx_test_component_with_expectations()` when
    `uses_expectations = True`).
    """,
    implementation = _starnix_linux_test_component_impl,
    inherit_attrs = fx_test_component,
    attrs = {
        "test_label": attr.label(
            doc = "The Linux test binary target to build and package under `data/tests/`.",
            mandatory = True,
            allow_single_file = True,
        ),
        "test_binary": attr.string(
            doc = "Filename of the packaged binary under `data/tests/`. Defaults to `name`.",
            default = "",
            configurable = False,
        ),
        "manifest": attr.label(
            doc = "Component manifest file (`.cml`) or target.",
            allow_single_file = [".cml"],
            mandatory = True,
            configurable = False,
        ),
        "component_name": attr.string(
            doc = "Optional component name. Defaults to `name`.",
            default = "",
            configurable = False,
        ),
        "includes": attr.label_list(
            doc = "Additional `.cml` shards included by `manifest` for sandboxed `cmc` compilation.",
            allow_files = [".cml"],
            default = [],
        ),
        "restricted_features": attr.string_list(
            doc = "Restricted CML features passed to component manifest compilation.",
            default = [],
        ),
        "uses_expectations": attr.bool(
            doc = "Set to True if this test uses expectations via `fx_test_component_with_expectations()`.",
            default = False,
            configurable = False,
        ),
        "expectations": attr.label(
            doc = "A `.json5` file, `fx_expectations()`, or `fx_generated_expectations()` target (required when `uses_expectations = True`).",
            allow_single_file = [".json5"],
        ),
        "treatment_of_cases_with_error_logs": attr.string(
            doc = """How test cases expected to generate error logs should be run
            (`"SKIP_CASES_WITH_ERROR_LOGS"` or `"RUN_ONLY_CASES_WITH_ERROR_LOGS"`).""",
            values = [
                "",
                SKIP_CASES_WITH_ERROR_LOGS,
                RUN_ONLY_CASES_WITH_ERROR_LOGS,
            ],
            default = "",
            configurable = False,
        ),
        "is_starnix_benchmark": attr.bool(
            doc = "Set to True if this test is a Starnix benchmark using `//src/starnix/tests:starnix_benchmark`.",
            default = False,
            configurable = False,
        ),
        "is_machina_test": attr.bool(
            doc = "Set to True if this test runs on a Machina Linux guest VM (requires `uses_expectations = True`).",
            default = False,
            configurable = False,
        ),
        # Managed internally by the macro.
        "compiled_manifest": None,
        "check_includes": None,
    },
)
