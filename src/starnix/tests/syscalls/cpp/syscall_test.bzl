# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Symbolic macro for defining a Starnix C++ syscall test component."""

load("@bazel_skylib//rules:write_file.bzl", "write_file")
load("//build/bazel/rules/cc:fx_cc_test_binary.bzl", "fx_cc_test_binary")
load("//build/bazel/rules/components:cmc_merge.bzl", "cmc_merge")
load(
    "//src/lib/testing/expectation/rules:fx_test_component_with_expectations.bzl",
    "RUN_ONLY_CASES_WITH_ERROR_LOGS",
    "SKIP_CASES_WITH_ERROR_LOGS",
)
load(
    "//src/starnix/build:starnix_container_config_component.bzl",
    "starnix_container_config_component",
    "starnix_container_config_offers",
)
load("//src/starnix/containers:linux_resource.bzl", "linux_resource")
load(
    "//src/starnix/tests/build:starnix_linux_test_component.bzl",
    "starnix_linux_test_component",
)

visibility(["//src/starnix/tests/syscalls/cpp/..."])

_NOT_RISCV64 = select({
    "@platforms//cpu:riscv64": ["@platforms//:incompatible"],
    "//conditions:default": [],
})

_DEFAULT_CPP_DEPS = [
    Label("//sdk/lib/fit"),
    Label("//src/lib/files"),
    Label("//src/lib/fxl"),
    Label("//src/lib/fxl/test:gtest_main"),
    Label("//src/starnix/tests/syscalls/cpp:test_utils"),
    Label("@com_google_googletest//:gtest"),
    Label("//zircon/system/ulib/fbl"),
] + select({
    "@platforms//cpu:armv7": [],
    "//conditions:default": [Label("//sdk/fidl/fuchsia.fs:fuchsia.fs_cpp")],
})

# Omit `//build/config:rtti` because `@com_google_googletest//:gtest` is built
# with `-fno-rtti` in Bazel, so enabling RTTI causes undefined `typeinfo for
# testing::Test` linker errors.
_DEFAULT_CPP_BUILD_FLAGS = [
    Label("//build/config:thread_safety_annotations"),
]

_DEFAULT_STARNIX_INCLUDES = [
    Label("//src/starnix/tests/syscalls/cpp:meta/syscalls_gtest.cml"),
    Label("//src/power/system-activity-governor:meta/no-suspender-for-test-sag.shard.cml"),
    Label("//src/starnix/containers/debian:meta/debian_container_with_user_volume_for_test.shard.cml"),
]

def _syscall_test_impl(
        name,
        visibility,
        test_name,
        srcs,
        deps,
        defines,
        resources,
        executables,
        includes,
        container_config,
        test_target_kernel,
        expectations,
        unified_syscall_deps,
        treatment_of_cases_with_error_logs,
        testonly,
        tags,
        target_compatible_with):
    if testonly != None and not testonly:
        fail("`syscall_test()` targets are always testonly.")

    effective_test_name = test_name or name
    if effective_test_name != name:
        test_binary_name = "starnix_{}_{}_bin".format(name, effective_test_name)
    else:
        test_binary_name = "starnix_{}_bin".format(name)

    is_machina = test_target_kernel == "linux"
    if not is_machina and unified_syscall_deps != None:
        fail("`unified_syscall_deps` requires `test_target_kernel = 'linux'`.")
    if is_machina and executables:
        fail("`executables` is not supported when `test_target_kernel = 'linux'`.")
    tags = tags or []
    effective_target_compatible_with = target_compatible_with + _NOT_RISCV64

    bin_name = name + "_bin"
    fx_cc_test_binary(
        name = bin_name,
        srcs = srcs,
        defines = defines,
        # TODO(https://fxbug.dev/42085293): Delete and fix compiler warnings.
        copts = ["-Wno-vla-cxx-extension"],
        build_flags = _DEFAULT_CPP_BUILD_FLAGS,
        deps = _DEFAULT_CPP_DEPS + deps,
        tags = tags + ["manual"],
        target_compatible_with = _NOT_RISCV64,
    )

    program = {
        "binary": "data/tests/" + test_binary_name,
    }
    if test_target_kernel:
        program["test_target_kernel"] = test_target_kernel

    merge_srcs = []
    executable_resources = []
    config_component_name = name + "_config"

    if is_machina:
        program["test_type"] = "syscall_gtest"
        manifest_doc = {
            "include": ["//src/starnix/tests/machina_test_with_expectations.shard.cml"],
            "program": program,
        }
        manifest_includes = []
    else:
        starnix_container_config_component(
            name = config_component_name,
            config = container_config,
            testonly = True,
            visibility = visibility,
            tags = tags,
            target_compatible_with = effective_target_compatible_with,
        )

        config_shard_name = name + "_config_shard"
        starnix_container_config_offers(
            name = config_shard_name,
            offer_from = "#config",
            offer_to = [
                "#container",
                "#timekeeper",
                "#runner",
            ],
            testonly = True,
            tags = tags + ["manual"],
            target_compatible_with = effective_target_compatible_with,
        )
        merge_srcs.append(":" + config_shard_name)

        manifest_doc = {
            "include": ["//src/starnix/tests/syscalls/cpp/meta/syscalls_gtest.cml"],
            "program": program,
            "children": [
                {
                    "name": "config",
                    "url": "#meta/{}.cm".format(config_component_name),
                },
            ],
        }
        manifest_includes = _DEFAULT_STARNIX_INCLUDES

        for idx, exe in enumerate(executables):
            exec_res_name = "{}_exec_{}".format(name, idx)
            linux_resource(
                name = exec_res_name,
                src = exe,
                dest = "data/" + exe.name,
                testonly = True,
                tags = tags + ["manual"],
                target_compatible_with = effective_target_compatible_with,
            )
            executable_resources.append(":" + exec_res_name)

    program_name = name + ".program"
    write_file(
        name = program_name,
        out = name + ".program.cml",
        content = [json.encode_indent(manifest_doc, indent = "    ")],
        tags = tags + ["manual"],
    )

    manifest_merge_name = name + ".manifest_merge"
    cmc_merge(
        name = manifest_merge_name,
        output_name = name + ".cml",
        srcs = [":" + program_name] + merge_srcs + includes,
        testonly = True,
        tags = tags + ["manual"],
        target_compatible_with = effective_target_compatible_with,
    )

    if is_machina:
        component_deps = [unified_syscall_deps] if unified_syscall_deps != None else []
    else:
        component_deps = [
            ":" + config_component_name,
            Label("//src/starnix/tests/syscalls/cpp:null_renderer_config"),
        ] + executable_resources + resources

    effective_expectations = expectations
    if effective_expectations == None:
        effective_expectations = (
            Label("//src/starnix/tests/syscalls/cpp:linux_cpp_test_expectations") if is_machina else Label("//src/starnix/tests/syscalls/cpp:syscalls_cpp_test_expectations")
        )

    starnix_linux_test_component(
        name = name,
        test_label = ":" + bin_name,
        test_binary = test_binary_name,
        manifest = ":" + manifest_merge_name,
        includes = manifest_includes,
        uses_expectations = True,
        expectations = effective_expectations,
        treatment_of_cases_with_error_logs = treatment_of_cases_with_error_logs,
        is_machina_test = is_machina,
        test_type = "starnix",
        deps = component_deps,
        testonly = True,
        visibility = visibility,
        tags = tags,
        target_compatible_with = target_compatible_with,
    )

syscall_test = macro(
    doc = """Defines a Starnix C++ syscall test component.

    Builds a C++ GTest binary for the Starnix Linux platform with standard
    syscall test dependencies (`test_utils`, gtest/gmock, fit, fbl, fxl),
    generates its component manifest merged with `syscalls_gtest.cml` and a
    per-test container config shard (or Machina shard when
    `test_target_kernel = "linux"`), and instantiates a
    `starnix_linux_test_component()` with test expectations.

    For Starnix kernel tests (`test_target_kernel != "linux"`), this macro also
    defines a companion `<name>_config` component (with forwarded `visibility`)
    and bundles it alongside
    `//src/starnix/tests/syscalls/cpp:null_renderer_config` in the test
    component's `deps`.
    """,
    implementation = _syscall_test_impl,
    attrs = {
        "test_name": attr.string(
            doc = "Logical test name used for packaged binary naming. Defaults to `name`.",
            default = "",
            configurable = False,
        ),
        "srcs": attr.label_list(
            doc = "C++ source files for the syscall test binary.",
            allow_files = True,
            mandatory = True,
        ),
        "deps": attr.label_list(
            doc = "Additional C++ dependencies for the test binary.",
            default = [],
        ),
        "defines": attr.string_list(
            doc = "Preprocessor defines passed to the C++ test binary.",
            default = [],
        ),
        "resources": attr.label_list(
            doc = "Package resources bundled with the Starnix kernel test component (ignored for Machina).",
            default = [],
        ),
        "executables": attr.label_list(
            doc = "Helper Linux executable targets packaged at `data/<target_name>` for Starnix kernel tests.",
            default = [],
            configurable = False,
        ),
        "includes": attr.label_list(
            doc = "Additional `.cml` shards merged into the generated test manifest.",
            allow_files = [".cml"],
            default = [],
        ),
        "container_config": attr.string(
            doc = "JSON-encoded object of Starnix container config overrides (ignored for Machina).",
            default = "{}",
            configurable = False,
        ),
        "test_target_kernel": attr.string(
            doc = "Target kernel (`\"\"` for Starnix, `\"linux\"` for Machina Linux VM).",
            default = "",
            values = [
                "",
                "linux",
            ],
            configurable = False,
        ),
        "expectations": attr.label(
            doc = """Expectations file or `fx_generated_expectations()` target.
            Defaults to `//src/starnix/tests/syscalls/cpp:linux_cpp_test_expectations`
            when `test_target_kernel = "linux"`, and
            `//src/starnix/tests/syscalls/cpp:syscalls_cpp_test_expectations`
            otherwise.
            """,
            allow_single_file = [".json5"],
            default = None,
        ),
        "unified_syscall_deps": attr.label(
            doc = "Unified syscall deps resource target bundled when `test_target_kernel = \"linux\"`.",
            default = None,
            configurable = False,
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
        "testonly": attr.bool(
            doc = "Always True for `syscall_test()` targets.",
            default = True,
            configurable = False,
        ),
        "tags": attr.string_list(
            doc = "Tags forwarded to the test component and companion config component.",
            default = [],
            configurable = False,
        ),
        "target_compatible_with": attr.label_list(
            doc = "Target compatibility constraints. Defaults to `[\"@platforms//os:fuchsia\"]`.",
            default = ["@platforms//os:fuchsia"],
        ),
    },
)
