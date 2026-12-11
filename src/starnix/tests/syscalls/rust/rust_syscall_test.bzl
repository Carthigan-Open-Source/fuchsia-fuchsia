# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Symbolic macro for defining a Starnix Rust syscall test component."""

load("@bazel_skylib//rules:write_file.bzl", "write_file")
load("//build/bazel/rules/components:cmc_merge.bzl", "cmc_merge")
load("//build/bazel/rules/rust:rustc_test.bzl", "rustc_test")
load(
    "//src/lib/testing/expectation/rules:fx_test_component_with_expectations.bzl",
    "RUN_ONLY_CASES_WITH_ERROR_LOGS",
    "SKIP_CASES_WITH_ERROR_LOGS",
)
load(
    "//src/starnix/tests/build:starnix_linux_test_component.bzl",
    "starnix_linux_test_component",
)

visibility(["//src/starnix/tests/syscalls/rust/..."])

_NOT_RISCV64 = select({
    "@platforms//cpu:riscv64": ["@platforms//:incompatible"],
    "//conditions:default": [],
})

def _rust_syscall_test_impl(
        name,
        visibility,
        test_name,
        crate_root,
        srcs,
        deps,
        resources,
        includes,
        test_target_kernel,
        expectations,
        unified_syscall_deps,
        treatment_of_cases_with_error_logs,
        testonly,
        tags,
        target_compatible_with):
    if testonly != None and not testonly:
        fail("`rust_syscall_test()` targets are always testonly.")

    effective_test_name = test_name or name
    if effective_test_name != name:
        test_binary_name = "starnix_rust_{}_{}_bin".format(name, effective_test_name)
    else:
        test_binary_name = "starnix_rust_{}_bin".format(name)

    if crate_root == None and not srcs:
        fail("`rust_syscall_test()` requires `crate_root` or `srcs`.")
    effective_crate_root = crate_root if crate_root != None else (srcs[0] if len(srcs) == 1 else None)
    effective_srcs = srcs if srcs else [effective_crate_root]

    is_machina = test_target_kernel == "linux"
    tags = tags or []
    effective_target_compatible_with = target_compatible_with + _NOT_RISCV64

    bin_name = name + "_bin"
    rustc_test(
        name = bin_name,
        edition = "2024",
        crate_root = effective_crate_root,
        srcs = effective_srcs,
        deps = deps,
        tags = tags + ["manual"],
        target_compatible_with = _NOT_RISCV64,
    )

    program = {
        "binary": "data/tests/" + test_binary_name,
    }
    if test_target_kernel:
        program["test_target_kernel"] = test_target_kernel
    if is_machina:
        program["test_type"] = "syscall_libtest"

    base_shard_path = (
        "//src/starnix/tests/machina_test_with_expectations.shard.cml" if is_machina else "//src/starnix/tests/syscalls/rust/meta/syscalls_libtest.shard.cml"
    )
    manifest_includes = (
        [] if is_machina else [Label("//src/starnix/tests/syscalls/rust:meta/syscalls_libtest.shard")]
    )

    program_name = name + ".program"
    write_file(
        name = program_name,
        out = name + ".program.cml",
        content = [
            json.encode_indent(
                {
                    "include": [base_shard_path],
                    "program": program,
                },
                indent = "    ",
            ),
        ],
        tags = tags + ["manual"],
    )

    manifest_merge_name = name + ".manifest_merge"
    cmc_merge(
        name = manifest_merge_name,
        output_name = name + ".cml",
        srcs = [":" + program_name] + includes,
        testonly = True,
        tags = tags + ["manual"],
        target_compatible_with = effective_target_compatible_with,
    )

    if is_machina:
        component_deps = [unified_syscall_deps] if unified_syscall_deps != None else []
    else:
        if unified_syscall_deps != None:
            fail("`unified_syscall_deps` is only supported for Machina tests.")
        component_deps = resources

    starnix_linux_test_component(
        name = name,
        test_label = ":" + bin_name,
        test_binary = test_binary_name,
        manifest = ":" + manifest_merge_name,
        includes = manifest_includes,
        uses_expectations = True,
        expectations = expectations,
        treatment_of_cases_with_error_logs = treatment_of_cases_with_error_logs,
        is_machina_test = is_machina,
        test_type = "starnix",
        deps = component_deps,
        testonly = True,
        visibility = visibility,
        tags = tags,
        target_compatible_with = target_compatible_with,
    )

rust_syscall_test = macro(
    doc = """Defines a Starnix Rust syscall test component.

    Builds a Rust test binary for the Starnix Linux platform, generates its
    component manifest merged with the Starnix libtest shard (or Machina shard
    when `test_target_kernel = "linux"`), and instantiates a
    `starnix_linux_test_component()` with test expectations.
    """,
    implementation = _rust_syscall_test_impl,
    attrs = {
        "test_name": attr.string(
            doc = "Logical test name used for default source path and binary naming. Defaults to `name`.",
            default = "",
            configurable = False,
        ),
        "crate_root": attr.label(
            doc = "Rust crate root source file. Defaults to the sole entry of `srcs` when omitted.",
            allow_single_file = [".rs"],
            default = None,
            configurable = False,
        ),
        "srcs": attr.label_list(
            doc = "Rust source files for the test binary. Defaults to `[crate_root]`.",
            allow_files = [".rs"],
            default = [],
            configurable = False,
        ),
        "deps": attr.label_list(
            doc = "Rust dependencies for the test binary.",
            default = [],
        ),
        "resources": attr.label_list(
            doc = "Package resources bundled with the Starnix kernel test component (ignored for Machina).",
            default = [],
        ),
        "includes": attr.label_list(
            doc = "Additional `.cml` shards merged into the generated test manifest.",
            allow_files = [".cml"],
            default = [],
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
            doc = "Expectations file or `fx_generated_expectations()` target.",
            allow_single_file = [".json5"],
            default = Label("//src/starnix/tests/syscalls/rust:syscalls_rust_test_expectations"),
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
            doc = "Always True for `rust_syscall_test()` targets.",
            default = True,
            configurable = False,
        ),
        "tags": attr.string_list(
            doc = "Tags forwarded to the test component.",
            default = [],
            configurable = False,
        ),
        "target_compatible_with": attr.label_list(
            doc = "Target compatibility constraints. Defaults to `[\"@platforms//os:fuchsia\"]`.",
            default = ["@platforms//os:fuchsia"],
        ),
    },
)
