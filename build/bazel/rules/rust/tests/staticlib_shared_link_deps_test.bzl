# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Tests that cc_shared_library() links the shared deps of rustc_staticlib() crates."""

load("@bazel_skylib//lib:unittest.bzl", "analysistest", "asserts")
load("@rules_cc//cc:cc_import.bzl", "cc_import")
load("@rules_cc//cc:cc_library.bzl", "cc_library")
load("@rules_cc//cc:cc_shared_library.bzl", "cc_shared_library")
load("//build/bazel/rules/cc:fx_cc_library.bzl", "fx_cc_library")
load(
    "//build/bazel/rules/cc/private:fx_cc_shared_library_only.bzl",
    "fx_cc_shared_library_only",
)
load("//build/bazel/rules/rust:rustc_library.bzl", "rustc_library")
load("//build/bazel/rules/rust:rustc_staticlib.bzl", "rustc_staticlib")

visibility("private")

def _staticlib_shared_link_deps_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)

    link_actions = [a for a in target.actions if a.mnemonic == "CppLink"]
    asserts.equals(env, 1, len(link_actions), "Expected 1 CppLink action.")

    if link_actions:
        # Ignore toolchain and sysroot files.
        inputs = [
            f.basename
            for f in link_actions[0].inputs.to_list()
            if f.owner and f.owner.package == target.label.package
        ]
        asserts.true(
            env,
            any(["staticlib_shared_cc_dep" in name for name in inputs]),
            "Expected the shared library that a Rust crate of the " +
            "rustc_staticlib() links against to be a link input, got {}.".format(inputs),
        )

    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

_staticlib_shared_link_deps_test = analysistest.make(
    _staticlib_shared_link_deps_test_impl,
)

def staticlib_shared_link_deps_test_suite(name):
    """Defines fixtures and tests for rustc_staticlib() in cc_shared_library().

    A C++ shared library depends on a `rustc_staticlib()` whose Rust crate
    dependency calls into a C++ shared library through `link_deps`. Building
    `:shlib_with_rust_staticlib` (linked with `-z defs`) fails with undefined
    symbols if that shared library is dropped from the link.

    Args:
      name: Name of the generated test_suite target.
    """
    cc_library(
        name = "staticlib_shared_cc_impl",
        srcs = ["staticlib_shared_dep.cc"],
    )

    cc_shared_library(
        name = "staticlib_shared_cc_so",
        shared_lib_name = "libstaticlib_shared_cc_dep.so",
        deps = [":staticlib_shared_cc_impl"],
    )

    cc_import(
        name = "staticlib_shared_cc_dep",
        shared_library = ":staticlib_shared_cc_so",
    )

    rustc_library(
        name = "staticlib_rlib_with_shared_dep",
        srcs = ["staticlib_rlib_with_shared_dep.rs"],
        edition = "2024",
        link_deps = [":staticlib_shared_cc_dep"],
    )

    rustc_staticlib(
        name = "staticlib_with_shared_dep",
        srcs = ["staticlib_with_shared_dep.rs"],
        edition = "2024",
        deps = [":staticlib_rlib_with_shared_dep"],
    )

    fx_cc_library(
        name = "staticlib_cc_caller",
        srcs = ["staticlib_cc_caller.cc"],
        deps = [":staticlib_with_shared_dep"],
    )

    fx_cc_shared_library_only(
        name = "shlib_with_rust_staticlib",
        user_link_flags = ["-Wl,-z,defs"],
        deps = [":staticlib_cc_caller"],
    )

    _staticlib_shared_link_deps_test(
        name = "staticlib_shared_link_deps_test",
        target_under_test = ":shlib_with_rust_staticlib",
    )

    native.test_suite(
        name = name,
        visibility = ["//visibility:private"],
        tests = [
            ":staticlib_shared_link_deps_test",
        ],
    )
