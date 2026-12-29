# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Analysis tests for IDK macros."""

load("@bazel_skylib//lib:unittest.bzl", "analysistest", "asserts")
load("@rules_cc//cc/common:cc_info.bzl", "CcInfo")
load("//build/bazel/rules:current_platform_info.bzl", "CurrentPlatformInfo")
load("//build/bazel/rules/idk:idk_cc_prebuilt_library.bzl", "idk_cc_shared_library")
load(
    "//build/bazel/rules/idk:providers.bzl",
    "FuchsiaIdkAtomInfo",
    "FuchsiaIdkMoleculeInfo",
)
load("//build/bazel/rules/idk/private:idk_atom.bzl", "idk_atom")

def _failure_test_impl(ctx):
    env = analysistest.begin(ctx)
    asserts.expect_failure(env, ctx.attr.expected_message)
    return analysistest.end(env)

# Defines a test that expects the target under test to fail analysis with the specified error.
failure_test = analysistest.make(
    _failure_test_impl,
    expect_failure = True,
    attrs = {
        "expected_message": attr.string(mandatory = True),
    },
)

def _shared_library_deps_linking_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    linked_dynamic_basenames = []

    # `to_list()` traverses `linker_inputs` in its declared `"topological"`
    # order (dependents before their dependencies).
    for linker_input in target[CcInfo].linking_context.linker_inputs.to_list():
        asserts.equals(env, [], linker_input.user_link_flags)
        for lib in linker_input.libraries:
            asserts.equals(env, None, lib.static_library)
            asserts.equals(env, None, lib.pic_static_library)
            asserts.equals(env, [], lib.objects)
            asserts.equals(env, [], lib.pic_objects)

            # Interface-only `cc_import(system_provided = True)` libraries can
            # have `dynamic_library == None`, which does not occur in these tests.
            asserts.true(env, lib.dynamic_library != None)
            if lib.dynamic_library != None:
                linked_dynamic_basenames.append(lib.dynamic_library.basename)

    # `asserts.equals()` checks element-by-element list equality, enforcing both
    # the exact set of forwarded shared libraries and their topological order.
    asserts.equals(
        env,
        ctx.attr.expected_linked_shared_libs_in_topological_order,
        linked_dynamic_basenames,
    )
    return analysistest.end(env)

_shared_library_deps_linking_test = analysistest.make(
    _shared_library_deps_linking_test_impl,
    doc = "Verifies that an `idk_cc_shared_library()` filters static/object entries and forwards shared-library `deps` in topological order (dependents before their dependencies).",
    attrs = {
        "expected_linked_shared_libs_in_topological_order": attr.string_list(
            doc = "Expected `.so` basenames in `CcInfo.linking_context` in topological order (dependents before their dependencies).",
            mandatory = True,
        ),
    },
)

def _host_tool_molecule_cross_compile_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    actual_atom_ids = sorted([
        atom[FuchsiaIdkAtomInfo].id
        for atom in target[FuchsiaIdkMoleculeInfo].atoms_depset.to_list()
    ])

    if ctx.attr.expect_cross_compile:
        expected_cpus = ["arm64", "x64"]
    else:
        expected_cpus = [ctx.attr._exec_platform[CurrentPlatformInfo].cpu]

    expected_atom_ids = sorted([
        ctx.attr.expected_id_template % cpu
        for cpu in expected_cpus
    ])
    asserts.equals(env, expected_atom_ids, actual_atom_ids)
    return analysistest.end(env)

_IDK_CROSS_COMPILE_HOST_TOOLS_FLAG = str(Label("//build/bazel/config/variables:idk_cross_compile_host_tools"))

def _make_host_tool_molecule_cross_compile_test(cross_compile):
    return analysistest.make(
        _host_tool_molecule_cross_compile_test_impl,
        doc = "Verifies the host CPU architectures produced by a host-tool IDK molecule transition.",
        config_settings = {
            _IDK_CROSS_COMPILE_HOST_TOOLS_FLAG: cross_compile,
        },
        attrs = {
            "expect_cross_compile": attr.bool(
                doc = "Whether the molecule is expected to include host tools for all supported host CPUs.",
                mandatory = True,
            ),
            "expected_id_template": attr.string(
                doc = "Format string with a single `%s` placeholder for the host CPU architecture.",
                mandatory = True,
            ),
            "_exec_platform": attr.label(
                default = "@@//build/bazel:current_platform",
                providers = [CurrentPlatformInfo],
                cfg = "exec",
            ),
        },
    )

_host_tool_molecule_cross_compile_disabled_test = _make_host_tool_molecule_cross_compile_test(False)
_host_tool_molecule_cross_compile_enabled_test = _make_host_tool_molecule_cross_compile_test(True)

def analysis_test_suite(
        name,
        visibility = None):
    """Defines analysis tests for the IDK macros.

    Args:
        name: Name of the test suite.
        visibility: Visibility of the test suite.
    """

    # For these specific test atoms, `testonly` is False to bypass the allowlist
    # exemption for atoms in this Bazel package.

    # An atom that is not in the appropriate allowlist.
    idk_atom(
        name = "test_atom_not_in_allowlist_idk",
        testonly = False,
        api_area = "Developer",
        category = "partner",
        id = "sdk://pkg/test_not_in_allowlist",
        idk_name = "test_not_in_allowlist",
        meta_dest = "/pkg/test_not_in_allowlist",
        stable = True,
        type = "data",
        target_compatible_with = ["@platforms//os:fuchsia"],
        tags = ["manual"],
    )

    failure_test(
        name = "not_in_allowlist_failure_test",
        target_under_test = ":test_atom_not_in_allowlist_idk",
        expected_message = "Target `//build/bazel/bazel_idk/tests:test_atom_not_in_allowlist_idk` is not in the allowlist for type='data', category='partner', stable='True'",
        size = "small",
        target_compatible_with = ["@platforms//os:fuchsia"],
    )

    # An atom configuration for which there is no corresponding allowlist.
    idk_atom(
        name = "test_atom_no_allowlist_idk",
        testonly = False,
        api_area = "Developer",
        category = "prebuilt",  # There is no allowlist for prebuilt data atoms.
        id = "sdk://pkg/test_no_allowlist",
        idk_name = "test_no_allowlist",
        meta_dest = "/pkg/test_no_allowlist",
        stable = True,
        type = "data",
        target_compatible_with = ["@platforms//os:fuchsia"],
        tags = ["manual"],
    )

    failure_test(
        name = "no_allowlist_failure_test",
        target_under_test = ":test_atom_no_allowlist_idk",
        expected_message = "No allowlist for type='data', category='prebuilt', stable='True'. Does target `//build/bazel/bazel_idk/tests:test_atom_no_allowlist_idk` have the correct values? Add a new allowlist when adding support for other categories or stability.",
        size = "small",
        target_compatible_with = ["@platforms//os:fuchsia"],
    )

    # NOTE: We cannot test cases of attribute combinations that do not have an
    # allowlist for most atom types because their macros call
    # `verify_target_is_in_allowlist()`, causing loading to fail.

    # Verify that `idk_cc_shared_library()` filters static/object entries and
    # forwards transitive shared-library dependencies in topological order.
    idk_cc_shared_library(
        name = "test_shared_library_dep_leaf",
        testonly = True,
        srcs = ["dependency.cc"],
        hdrs = ["include/dependency.h"],
        api_area = "Developer",
        api_file_path = "different_file_name_shared_library.api",
        category = "partner",
        idk_name = "test_shared_library_dep_leaf",
        tags = ["manual"],
        target_compatible_with = ["@platforms//os:fuchsia"],
    )

    idk_cc_shared_library(
        name = "test_shared_library_dep_mid",
        testonly = True,
        srcs = ["dependency.cc"],
        hdrs = ["include/dependency.h"],
        api_area = "Developer",
        api_file_path = "different_file_name_shared_library.api",
        category = "partner",
        idk_name = "test_shared_library_dep_mid",
        tags = ["manual"],
        target_compatible_with = ["@platforms//os:fuchsia"],
        deps = [":test_shared_library_dep_leaf"],
    )

    idk_cc_shared_library(
        name = "test_shared_library_dep_top",
        testonly = True,
        srcs = ["some_library.cc"],
        hdrs = ["include/lib/test_lib/test_header.h"],
        api_area = "Developer",
        api_file_path = "different_file_name_shared_library.api",
        category = "partner",
        idk_name = "test_shared_library_dep_top",
        tags = ["manual"],
        target_compatible_with = ["@platforms//os:fuchsia"],
        deps = [
            ":test_shared_library_dep_mid",
            ":test_source_set_dependency",
        ],
    )

    _shared_library_deps_linking_test(
        name = "shared_library_deps_linking_test",
        expected_linked_shared_libs_in_topological_order = [
            "libtest_shared_library_dep_top.so",
            "libtest_shared_library_dep_mid.so",
            "libtest_shared_library_dep_leaf.so",
        ],
        size = "small",
        target_compatible_with = ["@platforms//os:fuchsia"],
        target_under_test = ":test_shared_library_dep_top",
    )

    # Override `idk_cross_compile_host_tools` to True to verify that this
    # molecule still builds only for the current host CPU.
    _host_tool_molecule_cross_compile_enabled_test(
        name = "host_tool_molecule_for_current_host_cpu_test",
        expect_cross_compile = False,
        expected_id_template = "sdk://tools/%s/ffx_tools/ffx-test-tool",
        size = "small",
        target_compatible_with = ["@platforms//os:fuchsia"],
        target_under_test = ":test_host_tools_for_current_host_cpu_idk",
    )

    _host_tool_molecule_cross_compile_disabled_test(
        name = "host_tool_molecule_for_configured_host_cpus_no_cross_compile_test",
        expect_cross_compile = False,
        expected_id_template = "sdk://tools/%s/ffx_tools/ffx-test-tool",
        size = "small",
        target_compatible_with = ["@platforms//os:fuchsia"],
        target_under_test = ":test_host_tools_for_configured_host_cpus_idk",
    )

    _host_tool_molecule_cross_compile_enabled_test(
        name = "host_tool_molecule_for_configured_host_cpus_cross_compile_test",
        expect_cross_compile = True,
        expected_id_template = "sdk://tools/%s/ffx_tools/ffx-test-tool",
        size = "small",
        target_compatible_with = ["@platforms//os:fuchsia"],
        target_under_test = ":test_host_tools_for_configured_host_cpus_idk",
    )

    native.test_suite(
        name = name,
        tests = [
            ":not_in_allowlist_failure_test",
            ":no_allowlist_failure_test",
            ":shared_library_deps_linking_test",
            ":host_tool_molecule_for_current_host_cpu_test",
            ":host_tool_molecule_for_configured_host_cpus_no_cross_compile_test",
            ":host_tool_molecule_for_configured_host_cpus_cross_compile_test",
        ],
        visibility = visibility,
    )
