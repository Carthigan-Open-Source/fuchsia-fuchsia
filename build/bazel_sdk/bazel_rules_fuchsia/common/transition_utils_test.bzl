# Copyright 2024 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Unit-tests for transition_utils.bzl."""

load("@bazel_skylib//lib:unittest.bzl", "asserts", "unittest")
load(
    "//common:transition_utils.bzl",
    "compute_transitioned_features",
    "normalize_features_list",
    "remove_command_line_option_values",
    "resolve_exclude_toolchain_tags",
    "set_command_line_option_value",
)

def _test_set_command_line_option_value(env):
    cases = [
        (["foo1"], ["foo1", "--arg=new"]),
        (["foo2", "--arg=new"], ["foo2", "--arg=new"]),
        (["foo3", "--arg=old"], ["foo3", "--arg=new"]),
        (["--arg=old", "foo4", "--arg=new"], ["--arg=new", "foo4", "--arg=new"]),
    ]
    for input, expected in cases:
        asserts.equals(env, expected, set_command_line_option_value(input, "--arg=", "new"))

def _test_remove_command_line_option_values(env):
    cases = [
        (["foo5"], ["foo5"]),
        (["foo6", "--arg=new"], ["foo6"]),
        (["--arg=old", "foo7", "--arg=new", "bar"], ["foo7", "bar"]),
    ]
    for input, expected in cases:
        asserts.equals(env, expected, remove_command_line_option_values(input, "--arg="))

def _test_normalize_features_list(env):
    cases = [
        (["foo"], ["foo"]),
        (["foo", "bar"], ["bar", "foo"]),
        (["foo", "foo"], ["foo"]),
        (["-foo", "-foo"], ["-foo"]),
        (["foo", "-foo"], ["-foo"]),
        (["foo", "-foo", "foo"], ["foo"]),
        (["foo", "-foo", "foo", "-foo"], ["-foo"]),
        (["foo", "bar", "-foo"], ["-foo", "bar"]),
        (["-foo", "bar", "foo", "-bar"], ["-bar", "foo"]),
        (["-foo", "bar", "-bar", "foo"], ["-bar", "foo"]),
        (["", "foo", ""], ["foo"]),
    ]
    for input, expected in cases:
        asserts.equals(env, expected, normalize_features_list(input))

def _test_compute_transitioned_features(env):
    # Identity fast-path: no excluded tags match, no feature_names.
    f, ef = compute_transitioned_features(
        cur_features = ["asan"],
        cur_enabled_features = ["asan"],
        feature_names = [],
        exclude_toolchain_tags = ["heapdump"],
    )
    asserts.equals(env, ["asan"], f)
    asserts.equals(env, ["asan"], ef)

    # Empty exclude_toolchain_tags and feature_names: fast path.
    f, ef = compute_transitioned_features(
        cur_features = ["asan", "ubsan"],
        cur_enabled_features = ["asan", "ubsan"],
        feature_names = [],
        exclude_toolchain_tags = [],
    )
    asserts.equals(env, ["asan", "ubsan"], f)
    asserts.equals(env, ["asan", "ubsan"], ef)

    # Excluded "instrumented" matches asan & ubsan, preserves non-variant ml_inliner,
    # adds -asan, -ubsan to features.
    f, ef = compute_transitioned_features(
        cur_features = ["asan"],
        cur_enabled_features = ["asan", "ubsan", "ml_inliner"],
        feature_names = [],
        exclude_toolchain_tags = ["instrumented"],
    )
    asserts.equals(env, ["-asan", "-ubsan"], f)
    asserts.equals(env, ["ml_inliner"], ef)

    # GN's `_hwasan_variant` does NOT carry the "asan" tag, so excluding
    # "asan" must NOT strip "hwasan".
    f, ef = compute_transitioned_features(
        cur_features = ["hwasan"],
        cur_enabled_features = ["hwasan"],
        feature_names = [],
        exclude_toolchain_tags = ["asan"],
    )
    asserts.equals(env, ["hwasan"], f)
    asserts.equals(env, ["hwasan"], ef)

    # Excluding "hwasan" or "instrumented" DOES strip "hwasan".
    for tag in ["hwasan", "instrumented"]:
        f, ef = compute_transitioned_features(
            cur_features = ["hwasan"],
            cur_enabled_features = ["hwasan"],
            feature_names = [],
            exclude_toolchain_tags = [tag],
        )
        asserts.equals(env, ["-hwasan"], f)
        asserts.equals(env, [], ef)

    # Standalone "ubsan" and "cfi" carry "custom-runtime" and are stripped.
    for standalone in ["ubsan", "cfi"]:
        f, ef = compute_transitioned_features(
            cur_features = [standalone],
            cur_enabled_features = [standalone],
            feature_names = [],
            exclude_toolchain_tags = ["custom-runtime"],
        )
        asserts.equals(env, ["-" + standalone], f)
        asserts.equals(env, [], ef)

    # Composite ubsan variants (asan-ubsan, hwasan-ubsan, ubsan-sancov,
    # ubsan-fuzzer) do NOT carry "custom-runtime" in GN, so excluding
    # "custom-runtime" must NOT strip them.
    for composite in [
        ["asan", "ubsan"],
        ["hwasan", "ubsan"],
        ["ubsan", "sancov"],
        ["ubsan", "fuzzer"],
    ]:
        f, ef = compute_transitioned_features(
            cur_features = composite,
            cur_enabled_features = composite,
            feature_names = [],
            exclude_toolchain_tags = ["custom-runtime"],
        )
        asserts.equals(env, composite, f)
        asserts.equals(env, composite, ef)

    # Order-independent canonical sorting of new_enabled.
    f, ef = compute_transitioned_features(
        cur_features = [],
        cur_enabled_features = ["ubsan"],
        feature_names = ["asan"],
        exclude_toolchain_tags = [],
    )
    asserts.equals(env, ["asan"], f)
    asserts.equals(env, ["asan", "ubsan"], ef)

    # Implied tag: "lto" matches "thinlto".
    f, ef = compute_transitioned_features(
        cur_features = ["thinlto"],
        cur_enabled_features = ["thinlto"],
        feature_names = [],
        exclude_toolchain_tags = ["lto"],
    )
    asserts.equals(env, ["-thinlto"], f)
    asserts.equals(env, [], ef)

    # exclusion of "instrumentation-runtime" does NOT strip coverage, coverage-cts,
    # coverage-rust, profile, profile-rust, or standalone ubsan.
    for kept_feature in ["coverage", "coverage-cts", "coverage-rust", "profile", "profile-rust", "ubsan"]:
        f, ef = compute_transitioned_features(
            cur_features = [kept_feature],
            cur_enabled_features = [kept_feature],
            feature_names = [],
            exclude_toolchain_tags = ["instrumentation-runtime"],
        )
        asserts.equals(env, [kept_feature], f)
        asserts.equals(env, [kept_feature], ef)

    # exclusion of "instrumentation-runtime" DOES strip asan, sancov, fuzzer, heapdump.
    for stripped_feature in ["asan", "sancov", "fuzzer", "heapdump"]:
        f, ef = compute_transitioned_features(
            cur_features = [stripped_feature],
            cur_enabled_features = [stripped_feature],
            feature_names = [],
            exclude_toolchain_tags = ["instrumentation-runtime"],
        )
        asserts.equals(env, ["-" + stripped_feature], f)
        asserts.equals(env, [], ef)

    # "needs-writable-globals" strips coverage, profile, asan, sancov, but keeps coverage-cts and ubsan.
    for stripped_feature in ["coverage", "profile", "asan", "sancov"]:
        f, ef = compute_transitioned_features(
            cur_features = [stripped_feature],
            cur_enabled_features = [stripped_feature],
            feature_names = [],
            exclude_toolchain_tags = ["needs-writable-globals"],
        )
        asserts.equals(env, ["-" + stripped_feature], f)
        asserts.equals(env, [], ef)
    for kept_feature in ["coverage-cts", "ubsan"]:
        f, ef = compute_transitioned_features(
            cur_features = [kept_feature],
            cur_enabled_features = [kept_feature],
            feature_names = [],
            exclude_toolchain_tags = ["needs-writable-globals"],
        )
        asserts.equals(env, [kept_feature], f)
        asserts.equals(env, [kept_feature], ef)

    # "needs-compiler-abi" strips asan, fuzzer, sancov, heapdump, but keeps coverage, profile, ubsan.
    for stripped_feature in ["asan", "fuzzer", "sancov", "heapdump"]:
        f, ef = compute_transitioned_features(
            cur_features = [stripped_feature],
            cur_enabled_features = [stripped_feature],
            feature_names = [],
            exclude_toolchain_tags = ["needs-compiler-abi"],
        )
        asserts.equals(env, ["-" + stripped_feature], f)
        asserts.equals(env, [], ef)
    for kept_feature in ["coverage", "profile", "ubsan"]:
        f, ef = compute_transitioned_features(
            cur_features = [kept_feature],
            cur_enabled_features = [kept_feature],
            feature_names = [],
            exclude_toolchain_tags = ["needs-compiler-abi"],
        )
        asserts.equals(env, [kept_feature], f)
        asserts.equals(env, [kept_feature], ef)

    # "lsan" strips asan and hwasan.
    for stripped_feature in ["asan", "hwasan"]:
        f, ef = compute_transitioned_features(
            cur_features = [stripped_feature],
            cur_enabled_features = [stripped_feature],
            feature_names = [],
            exclude_toolchain_tags = ["lsan"],
        )
        asserts.equals(env, ["-" + stripped_feature], f)
        asserts.equals(env, [], ef)

    # "uses-shlibs" strips heapdump; "fuchsia-only" strips hwasan and heapdump.
    f, ef = compute_transitioned_features(
        cur_features = ["heapdump"],
        cur_enabled_features = ["heapdump"],
        feature_names = [],
        exclude_toolchain_tags = ["uses-shlibs"],
    )
    asserts.equals(env, ["-heapdump"], f)
    asserts.equals(env, [], ef)
    for stripped_feature in ["hwasan", "heapdump"]:
        f, ef = compute_transitioned_features(
            cur_features = [stripped_feature],
            cur_enabled_features = [stripped_feature],
            feature_names = [],
            exclude_toolchain_tags = ["fuchsia-only"],
        )
        asserts.equals(env, ["-" + stripped_feature], f)
        asserts.equals(env, [], ef)

    # Auxiliary "no_coverage_clang" and companion CLI variant "thinlto" are
    # stripped alongside coverage, while non-variant CLI "ml_inliner" is preserved.
    f, ef = compute_transitioned_features(
        cur_features = ["coverage", "no_coverage_clang", "thinlto", "ml_inliner"],
        cur_enabled_features = ["coverage", "instrumented"],
        feature_names = [],
        exclude_toolchain_tags = ["coverage"],
    )
    asserts.equals(env, ["-coverage", "-instrumented", "-no_coverage_clang", "-thinlto", "ml_inliner"], f)
    asserts.equals(env, [], ef)

    # Last-wins precedence: re-enabled `["-asan", "asan"]` is treated as active and excluded.
    f, ef = compute_transitioned_features(
        cur_features = ["-asan", "asan"],
        cur_enabled_features = [],
        feature_names = [],
        exclude_toolchain_tags = ["asan"],
    )
    asserts.equals(env, ["-asan"], f)
    asserts.equals(env, [], ef)

    # Last-wins precedence: disabled `["asan", "-asan"]` is inactive and hits fast-path.
    f, ef = compute_transitioned_features(
        cur_features = ["asan", "-asan"],
        cur_enabled_features = ["asan"],
        feature_names = [],
        exclude_toolchain_tags = ["asan"],
    )
    asserts.equals(env, ["asan", "-asan"], f)
    asserts.equals(env, ["asan"], ef)

    # Companion/composite pure-CLI `--features` variants are all stripped symmetrically.
    for cli_features, exclude_tags, expected in [
        (["asan", "instrumented"], ["asan"], ["-asan", "-instrumented"]),
        (["thinlto", "lto"], ["lto"], ["-lto", "-thinlto"]),
        (["asan", "ubsan"], ["asan"], ["-asan", "-ubsan"]),
    ]:
        f, ef = compute_transitioned_features(
            cur_features = cli_features,
            cur_enabled_features = [],
            feature_names = [],
            exclude_toolchain_tags = exclude_tags,
        )
        asserts.equals(env, expected, f)
        asserts.equals(env, [], ef)

def _test_resolve_exclude_toolchain_tags(env):
    asserts.equals(env, [], resolve_exclude_toolchain_tags(exclude_toolchain_tags = [], disable_instrumentation = False))
    asserts.equals(env, ["instrumented"], resolve_exclude_toolchain_tags(exclude_toolchain_tags = [], disable_instrumentation = True))
    asserts.equals(env, ["asan", "instrumented"], resolve_exclude_toolchain_tags(exclude_toolchain_tags = ["asan"], disable_instrumentation = True))
    asserts.equals(env, ["asan", "heapdump"], resolve_exclude_toolchain_tags(exclude_toolchain_tags = ["heapdump", "asan"], disable_instrumentation = False))

def _transition_utils_test(ctx):
    env = unittest.begin(ctx)
    _test_normalize_features_list(env)
    _test_set_command_line_option_value(env)
    _test_remove_command_line_option_values(env)
    _test_compute_transitioned_features(env)
    _test_resolve_exclude_toolchain_tags(env)
    return unittest.end(env)

transition_utils_test = unittest.make(_transition_utils_test)
