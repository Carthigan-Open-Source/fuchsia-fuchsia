# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Analysis tests for `fx_cc_binary(disable_instrumentation = True)` packaging."""

load("@bazel_skylib//lib:unittest.bzl", "analysistest", "asserts")
load(
    "@fuchsia_rules_common//debug_symbols:providers.bzl",
    "FuchsiaUnstrippedBinariesInfo",
)
load(
    "@fuchsia_rules_common//packages:providers.bzl",
    "FuchsiaPackageInfo",
    "PackagedRuntimeInfo",
    "TransitionedBinaryInfo",
)

visibility("private")

# Flagless platform matching the build's target_cpu so Fuchsia platform `flags`
# (e.g. `enabled_features` on release or sanitizer builders) do not override
# `enabled_features` set below.
_TEST_PLATFORM = str(Label("//build/bazel/rules/packages/tests:flagless_fuchsia_platform"))
_ENABLED_FEATURES_FLAG = str(Label("@fuchsia_rules_common//build_flags:enabled_features"))
_FEATURES_FLAG = "//command_line_option:features"
_PLATFORMS_FLAG = "//command_line_option:platforms"

def _uninstrumented_binary_runtime_info_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    asserts.true(
        env,
        TransitionedBinaryInfo in target,
        "Expected TransitionedBinaryInfo on fx_cc_binary(disable_instrumentation = True).",
    )
    packaging_info = target[TransitionedBinaryInfo].packaging_info
    asserts.true(
        env,
        packaging_info != None,
        "Expected TransitionedBinaryInfo.packaging_info on fx_cc_binary(disable_instrumentation = True).",
    )
    asserts.equals(
        env,
        "lib",
        packaging_info.shared_lib_dest,
        "Expected uninstrumented shared_lib_dest 'lib' under outer ASan config.",
    )
    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

uninstrumented_binary_runtime_info_test = analysistest.make(
    _uninstrumented_binary_runtime_info_test_impl,
    config_settings = {
        _PLATFORMS_FLAG: _TEST_PLATFORM,
        _ENABLED_FEATURES_FLAG: ["asan"],
        _FEATURES_FLAG: [],
    },
)

uninstrumented_binary_runtime_info_features_test = analysistest.make(
    _uninstrumented_binary_runtime_info_test_impl,
    config_settings = {
        _PLATFORMS_FLAG: _TEST_PLATFORM,
        _ENABLED_FEATURES_FLAG: [],
        _FEATURES_FLAG: ["asan"],
    },
)

def _uninstrumented_packaged_binary_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    binary_unstripped_dests = [
        b.dest
        for b in target[FuchsiaUnstrippedBinariesInfo].binaries
    ]
    asserts.false(
        env,
        "lib/ld.so.1" in binary_unstripped_dests,
        "Expected runtime ld.so.1 to stay out of FuchsiaUnstrippedBinariesInfo (so driver_binary allowlist checks do not see it), got: {}".format(binary_unstripped_dests),
    )

    asserts.true(
        env,
        PackagedRuntimeInfo in target,
        "Expected PackagedRuntimeInfo on fx_packaged_binary.",
    )
    runtime_info = target[PackagedRuntimeInfo]
    runtime_unstripped_dests = [
        b.dest
        for b in runtime_info.unstripped_binaries
    ]
    runtime_resource_dests = [
        r.dest
        for r in runtime_info.resources
    ]
    all_dests = binary_unstripped_dests + runtime_unstripped_dests + runtime_resource_dests

    if ctx.attr.expected_bin_dest:
        asserts.true(
            env,
            ctx.attr.expected_bin_dest in binary_unstripped_dests,
            "Expected '{}' in FuchsiaUnstrippedBinariesInfo, got: {}".format(
                ctx.attr.expected_bin_dest,
                binary_unstripped_dests,
            ),
        )
    asserts.true(
        env,
        "lib/ld.so.1" in runtime_unstripped_dests,
        "Expected uninstrumented lib/ld.so.1 in runtime unstripped binaries, got: {}".format(runtime_unstripped_dests),
    )
    asserts.true(
        env,
        "lib/libc++.so.2" in runtime_resource_dests,
        "Expected uninstrumented lib/libc++.so.2 in runtime package resources, got: {}".format(runtime_resource_dests),
    )
    sanitizer_dests = [
        d
        for d in all_dests
        if any([tag in d for tag in ("asan", "hwasan", "ubsan")])
    ]
    asserts.equals(
        env,
        [],
        sanitizer_dests,
        "Expected no sanitizer runtime paths for uninstrumented fx_packaged_binary, got: {}".format(sanitizer_dests),
    )
    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

uninstrumented_packaged_binary_test = analysistest.make(
    _uninstrumented_packaged_binary_test_impl,
    attrs = {
        "expected_bin_dest": attr.string(default = ""),
    },
    config_settings = {
        _PLATFORMS_FLAG: _TEST_PLATFORM,
        _ENABLED_FEATURES_FLAG: ["asan"],
        _FEATURES_FLAG: [],
    },
)

def _mixed_instrumentation_package_default_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    dests = [r.dest for r in target[FuchsiaPackageInfo].package_resources]
    for expected in (
        "bin/example_normal",
        "bin/example_uninstrumented",
        "lib/ld.so.1",
        "lib/libc++.so.2",
        "lib/libfdio.so",
    ):
        asserts.true(
            env,
            expected in dests,
            "Expected '{}' in mixed package resources under default config, got: {}".format(expected, sorted(dests)),
        )
    asan_dests = [d for d in dests if "asan" in d]
    asserts.equals(
        env,
        [],
        asan_dests,
        "Expected no ASan paths under uninstrumented default config, got: {}".format(sorted(asan_dests)),
    )
    asserts.equals(
        env,
        len(dests),
        len(set(dests)),
        "Expected no duplicate package resource destinations under default config, got: {}".format(sorted(dests)),
    )
    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

mixed_instrumentation_package_default_test = analysistest.make(
    _mixed_instrumentation_package_default_test_impl,
    config_settings = {
        _PLATFORMS_FLAG: _TEST_PLATFORM,
        _ENABLED_FEATURES_FLAG: [],
        _FEATURES_FLAG: [],
    },
)

def _mixed_instrumentation_package_asan_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    dests = [r.dest for r in target[FuchsiaPackageInfo].package_resources]
    for expected in (
        "bin/example_normal",
        "bin/example_uninstrumented",
        "lib/ld.so.1",
        "lib/libc++.so.2",
        "lib/libfdio.so",
        "lib/asan/ld.so.1",
        "lib/asan/libc++.so.2",
        "lib/asan/libfdio.so",
    ):
        asserts.true(
            env,
            expected in dests,
            "Expected '{}' in mixed package resources under enabled_features = ['asan'], got: {}".format(expected, sorted(dests)),
        )
    asserts.equals(
        env,
        len(dests),
        len(set(dests)),
        "Expected no duplicate package resource destinations under ASan config, got: {}".format(sorted(dests)),
    )
    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

mixed_instrumentation_package_asan_test = analysistest.make(
    _mixed_instrumentation_package_asan_test_impl,
    config_settings = {
        _PLATFORMS_FLAG: _TEST_PLATFORM,
        _ENABLED_FEATURES_FLAG: ["asan"],
        _FEATURES_FLAG: [],
    },
)
