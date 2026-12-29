# Copyright 2025 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""A macro for defining a Rust binary with optional unit tests."""

load(
    "@fuchsia_rules_common//:transition_utils.bzl",
    "EXCLUDE_TOOLCHAIN_TAGS_ATTRS",
    "TRANSITIVE_FEATURES_ATTRS",
    "resolve_exclude_toolchain_tags",
)
load(
    "@fuchsia_rules_common//build_flags:rust.bzl",
    "BUILD_FLAGS_RUST_MACRO_ATTRS",
)
load("@rules_rust//rust:defs.bzl", "rust_binary")
load(
    "//build/bazel/rules/rust:common.bzl",
    "with_fuchsia_rust_link_exec_properties",
    "with_fuchsia_rust_stdlib_link_deps",
    "with_fuchsia_rust_tags",
    "with_fuchsia_rustc_flags",
    "wrap_fuchsia_rust_executable_build_flags",
)
load("//build/bazel/rules/rust:generate_unit_tests.bzl", "generate_unit_tests")
load(
    "//build/bazel/rules/rust:transition.bzl",
    "add_manual_tag",
    "wrap_rust_target_with_transition",
)

def _rustc_binary_impl(
        name,
        binary_name,
        crate_name,
        with_host_unit_tests,
        with_unit_tests,
        test_deps,
        lint_config,
        disable_clippy,
        rustc_flags,
        build_flags,
        disable_build_flags,
        disable_instrumentation,
        exclude_toolchain_tags,
        transitive_features,
        visibility,
        **kwargs):
    if lint_config == None:
        lint_config = (
            "//build/config/rust/lints:clippy_warn_default" if kwargs.get("testonly") else "//build/config/rust/lints:clippy_warn_production"
        )
        test_lint_config = "//build/config/rust/lints:clippy_warn_default"
    else:
        test_lint_config = lint_config

    kwargs["tags"] = with_fuchsia_rust_tags(kwargs.get("tags"), disable_clippy)
    kwargs["rustc_flags"] = with_fuchsia_rustc_flags(rustc_flags)

    resolved_exclude_tags = resolve_exclude_toolchain_tags(
        exclude_toolchain_tags = exclude_toolchain_tags,
        disable_instrumentation = disable_instrumentation,
    )
    transitive_features = transitive_features or []
    has_crate_build_flags = bool(build_flags or disable_build_flags)
    is_transitioned = bool(transitive_features or resolved_exclude_tags)

    binary_raw_kwargs = dict(kwargs)
    effective_crate_name = crate_name or binary_name.replace("-", "_")
    if is_transitioned:
        inner_name = name + ".actual"
        outer_tags = kwargs.get("tags")
        binary_raw_kwargs["crate_name"] = effective_crate_name or name.replace("-", "_")
        binary_raw_kwargs["tags"] = add_manual_tag(outer_tags)
        rust_target_name = inner_name
        rust_target_visibility = ["//visibility:private"]
    else:
        if binary_name:
            binary_raw_kwargs["binary_name"] = binary_name
        if effective_crate_name:
            binary_raw_kwargs["crate_name"] = effective_crate_name
        outer_tags = None
        rust_target_name = name
        rust_target_visibility = visibility

    binary_kwargs = wrap_fuchsia_rust_executable_build_flags(
        kwargs = binary_raw_kwargs,
        name = rust_target_name,
        rust_rule_name = "rust_binary",
        build_flags = build_flags,
        disable_build_flags = disable_build_flags,
    )

    if is_transitioned:
        # Preserve `CARGO_PKG_NAME` as the public target `name` rather than
        # `<name>.actual`, while still allowing callers to override it.
        existing_rustc_env = binary_kwargs.get("rustc_env")
        binary_kwargs["rustc_env"] = (
            {"CARGO_PKG_NAME": name} if existing_rustc_env == None else {"CARGO_PKG_NAME": name} | existing_rustc_env
        )

    rust_binary(
        name = rust_target_name,
        lint_config = lint_config,
        visibility = rust_target_visibility,
        **(binary_kwargs | {
            "exec_properties": with_fuchsia_rust_link_exec_properties(binary_kwargs.get("exec_properties")),
            "link_deps": with_fuchsia_rust_stdlib_link_deps(binary_kwargs.get("link_deps")),
        })
    )

    if is_transitioned:
        wrap_rust_target_with_transition(
            kind = "binary",
            name = name,
            actual = ":" + rust_target_name,
            output_name = binary_name or None,
            feature_names = transitive_features,
            exclude_toolchain_tags = resolved_exclude_tags,
            kwargs = kwargs,
            tags = outer_tags,
            visibility = visibility,
        )
    test_crate = ":" + rust_target_name

    if with_host_unit_tests or with_unit_tests:
        test_raw_kwargs = dict(kwargs)

        # The following values are set for rust_binary() but are not supported by rust_test()
        # so remove them from kwargs to avoid Bazel error messages.
        test_raw_kwargs.pop("output_licenses", None)
        test_raw_kwargs.pop("crate_type", None)
        test_raw_kwargs.pop("linker_script", None)
        test_raw_kwargs.pop("out_binary", None)

        test_kwargs = wrap_fuchsia_rust_executable_build_flags(
            kwargs = test_raw_kwargs,
            name = "{}_test".format(name),
            rust_rule_name = "rust_test",
            build_flags = [],
            disable_build_flags = disable_build_flags,
            wrapped_crate = test_crate if has_crate_build_flags else None,
        )

        if is_transitioned:
            generate_unit_tests(
                name = name,
                with_host_unit_tests = with_host_unit_tests,
                with_unit_tests = with_unit_tests,
                test_deps = test_deps,
                crate = test_crate,
                lint_config = test_lint_config,
                transitive_features = transitive_features,
                exclude_toolchain_tags = resolved_exclude_tags,
                visibility = visibility,
                **test_kwargs
            )
        else:
            generate_unit_tests(
                name = name,
                with_host_unit_tests = with_host_unit_tests,
                with_unit_tests = with_unit_tests,
                test_deps = test_deps,
                lint_config = test_lint_config,
                visibility = visibility,
                **test_kwargs
            )

rustc_binary = macro(
    doc = """`rust_binary` wrapper with Fuchsia-specific features.

Applies Fuchsia-specific Rust flags.

Generate a test target when either of with_host_unit_tests or
with_unit_tests is enabled. The test target will be named "<name>_test"
and will include extra dependencies from test_deps.

The default lint_config value is //build/config/rust/lints:clippy_warn_production
for non-testonly targets, and //build/config/rust/lints:clippy_warn_default when
testonly = True is set on the target or for the generated test target.
If specified by the caller, lint_config is applied to both main and test targets.

Also used to allow easier syncing between Bazel and GN targets.
See details in https://fxbug.dev/407441714.
""",
    implementation = _rustc_binary_impl,
    inherit_attrs = rust_binary,
    attrs = {
        "with_host_unit_tests": attr.bool(
            doc = "If true, a `host_rustc_test` target will be created. Incompatible with with_unit_tests.",
            default = False,
            configurable = False,
        ),
        "with_unit_tests": attr.bool(
            doc = "If true, a `rust_test` target will be created. Incompatible with with_host_unit_tests.",
            default = False,
            configurable = False,
        ),
        "test_deps": attr.label_list(
            doc = "Extra dependencies for the test target.",
            default = [],
        ),
        "disable_clippy": attr.bool(
            doc = "If true, disables clippy lints on this target.",
            default = False,
            configurable = False,
        ),
        "binary_name": attr.string(
            doc = "Optional name of the output binary. Also sets the default `crate_name` (with `-` replaced by `_`) when `crate_name` is omitted, matching GN `rustc_binary()`.",
            default = "",
            configurable = False,
        ),
        "crate_name": attr.string(
            doc = "Optional name of the crate. Defaults to `binary_name` (or target `name`) with `-` replaced by `_`.",
            default = "",
            configurable = False,
        ),
    } | BUILD_FLAGS_RUST_MACRO_ATTRS | EXCLUDE_TOOLCHAIN_TAGS_ATTRS | TRANSITIVE_FEATURES_ATTRS,
)
