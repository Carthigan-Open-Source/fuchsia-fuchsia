# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Tests that rustc_staticlib() links the shared Rust libstd on Fuchsia."""

load("@bazel_skylib//lib:unittest.bzl", "analysistest", "asserts")
load(
    "@fuchsia_rules_common//debug_symbols:providers.bzl",
    "FuchsiaDebugSymbolInfo",
    "FuchsiaUnstrippedBinariesInfo",
)
load("@fuchsia_rules_common//packages:providers.bzl", "FuchsiaPackageResourcesInfo")
load("//build/bazel/rules/cc:fx_cc_library.bzl", "fx_cc_library")
load(
    "//build/bazel/rules/cc/private:fx_cc_shared_library_only.bzl",
    "fx_cc_shared_library_only",
)
load("//build/bazel/rules/packages:fx_packaged_binary.bzl", "fx_packaged_binary")
load("//build/bazel/rules/rust:rustc_staticlib.bzl", "rustc_staticlib")

visibility("private")

_DYNAMIC_LIBSTD_RUSTC_FLAGS = [
    "-Zstaticlib-allow-rdylib-deps",
    "-Zstaticlib-prefer-dynamic",
]

def _staticlib_rustc_flags_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    rustc_actions = [a for a in target.actions if a.mnemonic == "Rustc"]
    asserts.equals(env, 1, len(rustc_actions), "Expected 1 Rustc action.")

    if rustc_actions:
        argv = rustc_actions[0].argv
        for flag in _DYNAMIC_LIBSTD_RUSTC_FLAGS:
            asserts.equals(
                env,
                ctx.attr.expect_dynamic_libstd,
                flag in argv,
                "Expected {} in Rustc argv to be {}, got {}.".format(
                    flag,
                    ctx.attr.expect_dynamic_libstd,
                    argv,
                ),
            )

    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

_staticlib_rustc_flags_test = analysistest.make(
    _staticlib_rustc_flags_test_impl,
    attrs = {
        "expect_dynamic_libstd": attr.bool(mandatory = True),
    },
)

def _is_libstd(path):
    basename = path.split("/")[-1]
    return basename.startswith("libstd-") and basename.endswith(".so")

def _staticlib_libstd_link_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    link_actions = [a for a in target.actions if a.mnemonic == "CppLink"]
    asserts.equals(env, 1, len(link_actions), "Expected 1 CppLink action.")

    if link_actions:
        inputs = [f.basename for f in link_actions[0].inputs.to_list()]
        asserts.true(
            env,
            any([_is_libstd(name) for name in inputs]),
            "Expected the shared Rust libstd-<hash>.so to be a link input of " +
            "a C++ shared library depending on a rustc_staticlib(), got {}.".format(inputs),
        )

    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

_staticlib_libstd_link_test = analysistest.make(
    _staticlib_libstd_link_test_impl,
)

def _packaged_libstd_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    # The prebuilt libstd is packaged as a resource, not stripped from runfiles.
    resources = target[FuchsiaPackageResourcesInfo].resources if FuchsiaPackageResourcesInfo in target else []
    resource_dests = [r.dest for r in resources]
    asserts.equals(
        env,
        1,
        len([dest for dest in resource_dests if dest.startswith("lib/") and _is_libstd(dest)]),
        "Expected one lib/libstd-<hash>.so resource, got {}.".format(resource_dests),
    )

    # Its debug symbols come from the prebuilt Rust toolchain.
    build_id_dirs = [
        f.path
        for dirs in target[FuchsiaDebugSymbolInfo].build_id_dirs_mapping.values()
        for f in dirs.to_list()
    ]
    asserts.true(
        env,
        any([
            "fuchsia_prebuilt_rust" in path and path.endswith("lib/debug/.build-id")
            for path in build_id_dirs
        ]),
        "Expected the prebuilt Rust .build-id directory, got {}.".format(build_id_dirs),
    )

    # It is excluded from the stripped runtime libraries, which also back
    # `PackagedBinaryInfo.linked_shared_lib_dests`.
    unstripped_dests = [b.dest for b in target[FuchsiaUnstrippedBinariesInfo].binaries]
    asserts.false(
        env,
        any([_is_libstd(dest) for dest in unstripped_dests]),
        "Expected no libstd-<hash>.so among stripped binaries, got {}.".format(unstripped_dests),
    )
    asserts.true(
        env,
        any([dest.endswith("/libfdio.so") for dest in unstripped_dests]),
        "Expected other runtime libraries such as libfdio.so to stay among stripped binaries, got {}.".format(unstripped_dests),
    )

    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

_packaged_libstd_test = analysistest.make(
    _packaged_libstd_test_impl,
)

def staticlib_dynamic_libstd_test_suite(name):
    """Defines fixtures and tests for rustc_staticlib() `dynamic_libstd`.

    On Fuchsia, a `rustc_staticlib()` with `dynamic_libstd = True` (the
    default) must leave libstd out of its archive and make its C/C++ consumers
    link the shared libstd-<hash>.so, like GN `rustc_staticlib()`. Building
    `:shlib_with_dynamic_libstd_staticlib` (linked with `-z defs`) also fails
    with undefined std symbols if libstd is neither bundled nor linked.

    Args:
      name: Name of the generated filegroup of Fuchsia build-only tests.
    """
    rustc_staticlib(
        name = "staticlib_dynamic_libstd",
        srcs = ["staticlib_dynamic_libstd.rs"],
        edition = "2024",
        target_compatible_with = ["@platforms//os:fuchsia"],
        visibility = ["//visibility:private"],
    )

    rustc_staticlib(
        name = "staticlib_static_libstd",
        srcs = ["staticlib_dynamic_libstd.rs"],
        dynamic_libstd = False,
        edition = "2024",
        target_compatible_with = ["@platforms//os:fuchsia"],
        visibility = ["//visibility:private"],
    )

    fx_cc_library(
        name = "staticlib_dynamic_libstd_cc_caller",
        srcs = ["staticlib_dynamic_libstd_cc_caller.cc"],
        target_compatible_with = ["@platforms//os:fuchsia"],
        visibility = ["//visibility:private"],
        deps = [":staticlib_dynamic_libstd"],
    )

    fx_cc_shared_library_only(
        name = "shlib_with_dynamic_libstd_staticlib",
        target_compatible_with = ["@platforms//os:fuchsia"],
        user_link_flags = ["-Wl,-z,defs"],
        visibility = ["//visibility:private"],
        deps = [":staticlib_dynamic_libstd_cc_caller"],
    )

    fx_packaged_binary(
        name = "packaged_shlib_with_dynamic_libstd_staticlib",
        binary = ":shlib_with_dynamic_libstd_staticlib",
        binary_name = "libshlib_with_dynamic_libstd_staticlib.so",
        install_root = "lib/",
        target_compatible_with = ["@platforms//os:fuchsia"],
        visibility = ["//visibility:private"],
    )

    _staticlib_rustc_flags_test(
        name = "staticlib_dynamic_libstd_rustc_flags_test",
        expect_dynamic_libstd = True,
        target_compatible_with = ["@platforms//os:fuchsia"],
        target_under_test = ":staticlib_dynamic_libstd",
        visibility = ["//visibility:private"],
    )

    _staticlib_rustc_flags_test(
        name = "staticlib_static_libstd_rustc_flags_test",
        expect_dynamic_libstd = False,
        target_compatible_with = ["@platforms//os:fuchsia"],
        target_under_test = ":staticlib_static_libstd",
        visibility = ["//visibility:private"],
    )

    _staticlib_libstd_link_test(
        name = "staticlib_dynamic_libstd_link_test",
        target_compatible_with = ["@platforms//os:fuchsia"],
        target_under_test = ":shlib_with_dynamic_libstd_staticlib",
        visibility = ["//visibility:private"],
    )

    _packaged_libstd_test(
        name = "staticlib_dynamic_libstd_packaged_test",
        target_compatible_with = ["@platforms//os:fuchsia"],
        target_under_test = ":packaged_shlib_with_dynamic_libstd_staticlib",
        visibility = ["//visibility:private"],
    )

    # Analysis tests above call fail() on assertion failures, so building them
    # is the test, like `:shlib_with_dynamic_libstd_staticlib` itself.
    # TODO(https://fxbug.dev/580033745): Run these with `fx bazel test` instead.
    native.filegroup(
        name = name,
        testonly = True,
        srcs = [
            ":shlib_with_dynamic_libstd_staticlib",
            ":staticlib_dynamic_libstd_link_test",
            ":staticlib_dynamic_libstd_packaged_test",
            ":staticlib_dynamic_libstd_rustc_flags_test",
            ":staticlib_static_libstd_rustc_flags_test",
        ],
        target_compatible_with = ["@platforms//os:fuchsia"],
        visibility = ["//visibility:private"],
    )
