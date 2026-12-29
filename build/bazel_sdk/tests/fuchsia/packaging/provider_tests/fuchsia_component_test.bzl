# Copyright 2023 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

# buildifier: disable=module-docstring
load("@bazel_skylib//lib:unittest.bzl", "analysistest", "asserts")
load("@rules_fuchsia//fuchsia:defs.bzl", "fuchsia_component", "fuchsia_component_manifest", "fuchsia_driver_component", "fuchsia_package")
load("@rules_fuchsia//fuchsia/private:providers.bzl", "FuchsiaComponentInfo")
load("@rules_fuchsia//fuchsia_rules_common/packages:providers.bzl", "FuchsiaPackageInfo")
load("//fuchsia/packaging:common_utils.bzl", "failure_test")
load("//test_utils:make_file.bzl", "make_fake_component_manifest", "make_file")

def _local_name(name):
    """ Returns a name scoped to this file to avoid conflicts when putting into a BUILD file"""
    return "fuchsia_component_test_suite-{name}".format(name = name)

def _local_target(name):
    return ":{}".format(_local_name(name))

## Test rule definitions
def _provider_test_impl(ctx):
    env = analysistest.begin(ctx)

    target_under_test = analysistest.target_under_test(env)
    component_info = target_under_test[FuchsiaComponentInfo]

    asserts.equals(
        env,
        ctx.attr.component_name,
        component_info.name,
    )

    asserts.equals(
        env,
        ctx.attr.run_tag,
        component_info.run_tag,
    )

    asserts.equals(
        env,
        ctx.attr.is_driver,
        component_info.is_driver,
    )

    asserts.equals(
        env,
        component_info.manifest.basename,
        ctx.attr.manifest_basename,
    )

    return analysistest.end(env)

_provider_test = analysistest.make(
    _provider_test_impl,
    attrs = {
        "component_name": attr.string(),
        "run_tag": attr.string(),
        "is_driver": attr.bool(),
        "manifest_basename": attr.string(),
    },
)

def _check_component_name_test_impl(ctx):
    env = analysistest.begin(ctx)

    target_under_test = analysistest.target_under_test(env)
    packaged_components = target_under_test[FuchsiaPackageInfo].packaged_components

    # We only support a single component for this specific test
    asserts.equals(
        env,
        len(packaged_components),
        1,
    )

    component_info = packaged_components[0].component_info

    asserts.equals(
        env,
        component_info.name,
        ctx.attr.component_name,
    )

    asserts.equals(
        env,
        component_info.manifest.basename,
        ctx.attr.cm_file_name,
    )

    return analysistest.end(env)

_check_component_name_test = analysistest.make(
    _check_component_name_test_impl,
    attrs = {
        "component_name": attr.string(),
        "cm_file_name": attr.string(),
    },
)

def _debugdata_shard_test_impl(ctx):
    env = analysistest.begin(ctx)

    actions = analysistest.target_actions(env)
    merge_actions = [a for a in actions if a.mnemonic == "CmcMerge"]
    compile_actions = [a for a in actions if a.mnemonic == "CmcCompile"]
    asserts.equals(env, 1, len(compile_actions))
    compile_argv = compile_actions[0].argv

    if not ctx.attr.expected_shard:
        asserts.equals(env, 0, len(merge_actions))
        asserts.true(
            env,
            ctx.file.source_manifest.path in compile_argv,
            "Expected the source manifest to be compiled, got: {}".format(compile_argv),
        )
        return analysistest.end(env)

    asserts.equals(env, 1, len(merge_actions))
    if not merge_actions:
        return analysistest.end(env)

    merged = merge_actions[0].outputs.to_list()[0]
    merge_srcs = merge_actions[0].argv[4:]
    asserts.equals(env, 2, len(merge_srcs))
    asserts.equals(env, ctx.file.source_manifest.path, merge_srcs[0])
    asserts.true(
        env,
        merge_srcs[1].endswith("/" + ctx.attr.expected_shard),
        "Expected the SDK's {}, got: {}".format(ctx.attr.expected_shard, merge_srcs[1]),
    )

    asserts.true(
        env,
        merged.path in compile_argv,
        "Expected the merged manifest to be compiled, got: {}".format(compile_argv),
    )
    include_paths = [
        compile_argv[i + 1]
        for i, arg in enumerate(compile_argv)
        if arg == "--includepath"
    ]
    asserts.true(
        env,
        ctx.file.source_manifest.dirname in include_paths,
        "Expected the source manifest directory in the include paths, got: {}".format(include_paths),
    )

    return analysistest.end(env)

_ENABLED_FEATURES_FLAG = str(Label("@rules_fuchsia//fuchsia_rules_common/build_flags:enabled_features"))
_FUCHSIA_X64_PLATFORM = str(Label("@rules_fuchsia//fuchsia/constraints/platforms:fuchsia_x64"))

def _debugdata_config_settings(enabled_features, features = [], collect_code_coverage = False):
    """Returns settings that select a variant only through the arguments."""
    return {
        # Without a Fuchsia platform, the target under test is incompatible
        # and Bazel skips the test.
        "//command_line_option:platforms": _FUCHSIA_X64_PLATFORM,
        "//command_line_option:collect_code_coverage": collect_code_coverage,
        "//command_line_option:features": features,
        _ENABLED_FEATURES_FLAG: enabled_features,
    }

def _make_debugdata_shard_test(enabled_features, **kwargs):
    return analysistest.make(
        _debugdata_shard_test_impl,
        attrs = {
            "expected_shard": attr.string(
                doc = "The file name of the merged shard, or empty if nothing is merged.",
                mandatory = True,
            ),
            "source_manifest": attr.label(allow_single_file = [".cml"], mandatory = True),
        },
        config_settings = _debugdata_config_settings(enabled_features, **kwargs),
    )

def _coverage_shard_conflict_test_impl(ctx):
    env = analysistest.begin(ctx)

    # Bazel fails the analysis of this test if the merged manifests conflict.
    files = analysistest.target_under_test(env)[DefaultInfo].files.to_list()
    asserts.equals(
        env,
        ctx.attr.expected_cm_file_names,
        sorted({f.basename: None for f in files}.keys()),
    )

    return analysistest.end(env)

_coverage_shard_conflict_test = analysistest.make(
    _coverage_shard_conflict_test_impl,
    attrs = {
        "expected_cm_file_names": attr.string_list(mandatory = True),
    },
    config_settings = _debugdata_config_settings(["coverage"]),
)

_no_features_shard_test = _make_debugdata_shard_test([])
_coverage_shard_test = _make_debugdata_shard_test(["coverage"])
_coverage_cts_shard_test = _make_debugdata_shard_test(["coverage-cts"])
_coverage_rust_shard_test = _make_debugdata_shard_test(["coverage-rust"])
_bazel_feature_shard_test = _make_debugdata_shard_test([], features = ["coverage"])
_disabled_bazel_feature_shard_test = _make_debugdata_shard_test(["coverage"], features = ["-coverage"])
_profile_shard_test = _make_debugdata_shard_test(["profile"])
_profile_rust_shard_test = _make_debugdata_shard_test(["profile-rust"])
_profile_and_coverage_shard_test = _make_debugdata_shard_test(["profile"], collect_code_coverage = True)
_disabled_profile_shard_test = _make_debugdata_shard_test(["profile"], features = ["-profile"])

def _test_provider():
    make_fake_component_manifest(
        name = _local_name("manifest_component"),
        component_name = "component",
        tags = ["manual"],
    )

    make_fake_component_manifest(
        name = _local_name("manifest_driver"),
        component_name = "driver",
        tags = ["manual"],
    )

    fuchsia_component(
        name = _local_name("component"),
        tags = ["manual"],
        manifest = _local_target("manifest_component"),
    )

    make_file(
        name = _local_name("lib"),
        filename = "driver.so",
        content = "",
    )

    make_file(
        name = _local_name("bind"),
        filename = "bind",
        content = "",
    )

    fuchsia_driver_component(
        name = _local_name("driver"),
        tags = ["manual"],
        manifest = _local_target("manifest_driver"),
        driver_lib = _local_target("lib"),
        bind_bytecode = _local_target("bind"),
    )

    _provider_test(
        name = "test_component_providers",
        target_under_test = _local_target("component"),
        component_name = "component",
        is_driver = False,
        manifest_basename = "component.cm",
        run_tag = _local_name("component"),
    )

    _provider_test(
        name = "test_driver_component_providers",
        target_under_test = _local_target("driver"),
        component_name = "driver",
        is_driver = True,
        manifest_basename = "driver.cm",
        run_tag = _local_name("driver"),
    )

def _test_setting_component_names():
    # 1) Check that the component name is taken from the basename of the `.cml`
    # manifest file passed to `fuchsia_component_manifest()` when
    # `component_name` is not passed to it or `fuchsia_component()`.
    fuchsia_component_manifest(
        name = "component_manifest_for_foo_cml_without_component_name_attribute",
        src = "meta/foo.cml",
        # `component_name` is not specified.
    )
    fuchsia_component(
        name = "component_without_name_specified_named_foo",
        manifest = ":component_manifest_for_foo_cml_without_component_name_attribute",
        # `component_name` is not specified.
    )
    fuchsia_package(
        name = "package_to_wrap_component_foo",
        components = [
            ":component_without_name_specified_named_foo",
        ],
        fuchsia_api_level = "HEAD",
    )
    _check_component_name_test(
        name = "check_component_name_taken_from_compiled_manifest_without_component_name_attribute",
        target_under_test = ":package_to_wrap_component_foo",
        component_name = "foo",
        cm_file_name = "foo.cm",
    )

    # 2) Check that the component name is taken from the `component_name`
    # attribute passed to `fuchsia_component_manifest()` when `component_name`
    # is not passed to `fuchsia_component()`.
    fuchsia_component_manifest(
        name = "component_manifest_for_foo_cml_with_component_name_A",
        src = "meta/foo.cml",
        component_name = "component_A",
    )
    fuchsia_component(
        name = "component_without_name_specified_named_component_A",
        manifest = ":component_manifest_for_foo_cml_with_component_name_A",
        # `component_name` is not specified.
    )
    fuchsia_package(
        name = "package_to_wrap_component_A",
        components = [
            ":component_without_name_specified_named_component_A",
        ],
        fuchsia_api_level = "HEAD",
    )
    _check_component_name_test(
        name = "check_component_name_taken_from_compiled_manifest_with_component_name_attribute",
        target_under_test = ":package_to_wrap_component_A",
        component_name = "component_A",
        cm_file_name = "component_A.cm",
    )

    # 3) Check that specifying `component_name` on `fuchsia_component()` fails
    # when `manifest` is a `fuchsia_component_manifest()` target without
    # `component_name`.
    fuchsia_component(
        name = "component_with_name_specified_named_component_R",
        manifest = ":component_manifest_for_foo_cml_without_component_name_attribute",
        component_name = "component_R",
    )
    fuchsia_package(
        name = "package_to_wrap_component_R",
        components = [
            ":component_with_name_specified_named_component_R",
        ],
        fuchsia_api_level = "HEAD",
        tags = ["manual"],
    )
    failure_test(
        name = "check_component_name_attribute_fails_with_compiled_manifest_without_component_name_attribute",
        target_under_test = ":package_to_wrap_component_R",
        expected_failure_message = "`component_name` must not be set when `manifest` is a `fuchsia_component_manifest` target.",
    )

    # 4) Check that specifying `component_name` on `fuchsia_component()` fails
    # when `manifest` is a `fuchsia_component_manifest()` target with
    # `component_name`.
    fuchsia_component(
        name = "component_with_name_specified_named_component_S",
        manifest = ":component_manifest_for_foo_cml_with_component_name_A",
        component_name = "component_S",
    )
    fuchsia_package(
        name = "package_to_wrap_component_S",
        components = [
            ":component_with_name_specified_named_component_S",
        ],
        fuchsia_api_level = "HEAD",
        tags = ["manual"],
    )
    failure_test(
        name = "check_component_name_attribute_fails_with_compiled_manifest_with_component_name_attribute",
        target_under_test = ":package_to_wrap_component_S",
        expected_failure_message = "`component_name` must not be set when `manifest` is a `fuchsia_component_manifest` target.",
    )

    # 5) Check that the component name is taken from the basename of the
    # uncompiled `.cml` manifest file passed as the `manifest` attribute to
    # `fuchsia_component()` when `component_name` is not passed.
    make_file(
        name = "generated_component_manifest_component_B",
        filename = "component_B.cml",
        tags = ["manual"],
    )
    fuchsia_component(
        name = "component_with_name_specified_named_component_B",
        manifest = ":generated_component_manifest_component_B",
        # `component_name` is not specified.
    )
    fuchsia_package(
        name = "package_to_wrap_component_B",
        components = [
            ":component_with_name_specified_named_component_B",
        ],
        fuchsia_api_level = "HEAD",
    )
    _check_component_name_test(
        name = "check_component_name_taken_from_uncompiled_cml_manifest_file_when_component_name_attribute_not_specified",
        target_under_test = ":package_to_wrap_component_B",
        component_name = "component_B",
        cm_file_name = "component_B.cm",
    )

    # 6) Check that the component name is taken from the `component_name`
    # attribute passed to `fuchsia_component()` when an uncompiled `.cml`
    # manifest file is passed as the `manifest` attribute.
    make_file(
        name = "generated_component_manifest_component_C",
        filename = "component_C.cml",
        tags = ["manual"],
    )
    fuchsia_component(
        name = "component_with_name_specified_named_component_D",
        manifest = ":generated_component_manifest_component_C",
        component_name = "component_D",
    )
    fuchsia_package(
        name = "package_to_wrap_component_D",
        components = [
            ":component_with_name_specified_named_component_D",
        ],
        fuchsia_api_level = "HEAD",
    )
    _check_component_name_test(
        name = "check_component_name_taken_from_component_name_attribute_not_from_uncompiled_cml_manifest_file",
        target_under_test = ":package_to_wrap_component_D",
        component_name = "component_D",
        cm_file_name = "component_D.cm",
    )

def _test_coverage_shard():
    fuchsia_component_manifest(
        name = "component_manifest_for_coverage_shard",
        src = "meta/foo.cml",
    )
    _no_features_shard_test(
        name = "check_coverage_shard_not_merged_without_features",
        target_under_test = ":component_manifest_for_coverage_shard",
        source_manifest = "meta/foo.cml",
        expected_shard = "",
    )
    _coverage_shard_test(
        name = "check_coverage_shard_merged_for_coverage",
        target_under_test = ":component_manifest_for_coverage_shard",
        source_manifest = "meta/foo.cml",
        expected_shard = "coverage.shard.cml",
    )
    _coverage_cts_shard_test(
        name = "check_coverage_shard_merged_for_coverage_cts",
        target_under_test = ":component_manifest_for_coverage_shard",
        source_manifest = "meta/foo.cml",
        expected_shard = "coverage.shard.cml",
    )
    _coverage_rust_shard_test(
        name = "check_coverage_shard_merged_for_coverage_rust",
        target_under_test = ":component_manifest_for_coverage_shard",
        source_manifest = "meta/foo.cml",
        expected_shard = "coverage.shard.cml",
    )

    # `--features` turns coverage on or off, like in the C++ toolchain.
    _bazel_feature_shard_test(
        name = "check_coverage_shard_merged_for_bazel_feature",
        target_under_test = ":component_manifest_for_coverage_shard",
        source_manifest = "meta/foo.cml",
        expected_shard = "coverage.shard.cml",
    )
    _disabled_bazel_feature_shard_test(
        name = "check_coverage_shard_not_merged_for_disabled_bazel_feature",
        target_under_test = ":component_manifest_for_coverage_shard",
        source_manifest = "meta/foo.cml",
        expected_shard = "",
    )

    # A plain `.cml` file is compiled by a target that `fuchsia_component()`
    # generates.
    fuchsia_component(
        name = "component_for_coverage_shard",
        manifest = "meta/foo.cml",
        tags = ["manual"],
    )
    _coverage_shard_test(
        name = "check_coverage_shard_merged_for_uncompiled_cml_manifest_file",
        target_under_test = ":component_for_coverage_shard_ensure_compiled_manifest",
        source_manifest = "meta/foo.cml",
        expected_shard = "coverage.shard.cml",
    )

    # Merged manifests in one package must not conflict. The two targets above
    # compile the same manifest. The others compile a manifest with the same
    # basename, and a source and a generated manifest with the same path.
    fuchsia_component_manifest(
        name = "component_manifest_for_coverage_shard_same_basename",
        src = "meta/other/foo.cml",
        component_name = "same_basename",
    )
    fuchsia_component_manifest(
        name = "component_manifest_for_coverage_shard_source",
        src = "same_path.cml",
        component_name = "source",
    )
    fuchsia_component_manifest(
        name = "component_manifest_for_coverage_shard_generated",
        content = "{}",
        component_name = "same_path",
    )
    native.filegroup(
        name = "component_manifests_for_coverage_shard",
        srcs = [
            ":component_for_coverage_shard_ensure_compiled_manifest",
            ":component_manifest_for_coverage_shard",
            ":component_manifest_for_coverage_shard_generated",
            ":component_manifest_for_coverage_shard_same_basename",
            ":component_manifest_for_coverage_shard_source",
        ],
        tags = ["manual"],
    )
    _coverage_shard_conflict_test(
        name = "check_coverage_shard_merged_without_conflicts",
        target_under_test = ":component_manifests_for_coverage_shard",
        expected_cm_file_names = [
            "foo.cm",
            "same_basename.cm",
            "same_path.cm",
            "source.cm",
        ],
    )

def _test_profile_shard():
    fuchsia_component_manifest(
        name = "component_manifest_for_profile_shard",
        src = "meta/foo.cml",
    )
    _profile_shard_test(
        name = "check_profile_shard_merged_for_profile",
        target_under_test = ":component_manifest_for_profile_shard",
        source_manifest = "meta/foo.cml",
        expected_shard = "profile.shard.cml",
    )
    _profile_rust_shard_test(
        name = "check_profile_shard_merged_for_profile_rust",
        target_under_test = ":component_manifest_for_profile_shard",
        source_manifest = "meta/foo.cml",
        expected_shard = "profile.shard.cml",
    )

    # The profile shard wins if coverage is also enabled.
    _profile_and_coverage_shard_test(
        name = "check_profile_shard_merged_for_profile_and_coverage",
        target_under_test = ":component_manifest_for_profile_shard",
        source_manifest = "meta/foo.cml",
        expected_shard = "profile.shard.cml",
    )
    _disabled_profile_shard_test(
        name = "check_profile_shard_not_merged_for_disabled_bazel_feature",
        target_under_test = ":component_manifest_for_profile_shard",
        source_manifest = "meta/foo.cml",
        expected_shard = "",
    )

def fuchsia_component_test_suite(name, **kwargs):
    """Declares every test case in this file and a test suite that wraps them.

    Args:
        name: The name of the test suite.
        **kwargs: Additional arguments for the test suite.
    """
    _test_provider()
    _test_setting_component_names()
    _test_coverage_shard()
    _test_profile_shard()

    native.test_suite(
        name = name,
        tests = [
            # _test_provider
            ":test_component_providers",
            ":test_driver_component_providers",

            # _test_setting_component_names
            ":check_component_name_taken_from_compiled_manifest_without_component_name_attribute",
            ":check_component_name_taken_from_compiled_manifest_with_component_name_attribute",
            ":check_component_name_attribute_fails_with_compiled_manifest_without_component_name_attribute",
            ":check_component_name_attribute_fails_with_compiled_manifest_with_component_name_attribute",
            ":check_component_name_taken_from_uncompiled_cml_manifest_file_when_component_name_attribute_not_specified",
            ":check_component_name_taken_from_component_name_attribute_not_from_uncompiled_cml_manifest_file",

            # _test_coverage_shard
            ":check_coverage_shard_not_merged_without_features",
            ":check_coverage_shard_merged_for_coverage",
            ":check_coverage_shard_merged_for_coverage_cts",
            ":check_coverage_shard_merged_for_coverage_rust",
            ":check_coverage_shard_merged_for_uncompiled_cml_manifest_file",
            ":check_coverage_shard_merged_for_bazel_feature",
            ":check_coverage_shard_not_merged_for_disabled_bazel_feature",
            ":check_coverage_shard_merged_without_conflicts",

            # _test_profile_shard
            ":check_profile_shard_merged_for_profile",
            ":check_profile_shard_merged_for_profile_rust",
            ":check_profile_shard_merged_for_profile_and_coverage",
            ":check_profile_shard_not_merged_for_disabled_bazel_feature",
        ],
        **kwargs
    )
