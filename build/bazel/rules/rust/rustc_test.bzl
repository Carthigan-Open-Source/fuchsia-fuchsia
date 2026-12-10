# Copyright 2025 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""A macro for defining a Rust test with Fuchsia-specific lint config by default."""

load(
    "@fuchsia_rules_common//:transition_utils.bzl",
    "EXCLUDE_TOOLCHAIN_TAGS_ATTRS",
    "TRANSITIVE_FEATURES_ATTRS",
    "resolve_exclude_toolchain_tags",
)
load("@fuchsia_rules_common//build_flags:rust.bzl", "BUILD_FLAGS_RUST_MACRO_ATTRS")
load("@rules_rust//rust:defs.bzl", "rust_test")
load(
    "//build/bazel/rules/rust:common.bzl",
    "with_fuchsia_rust_link_exec_properties",
    "with_fuchsia_rust_stdlib_link_deps",
    "with_fuchsia_rust_tags",
    "with_fuchsia_rust_test_aspect_hints",
    "with_fuchsia_rustc_flags",
    "wrap_fuchsia_rust_executable_build_flags",
)
load(
    "//build/bazel/rules/rust:transition.bzl",
    "add_manual_tag",
    "wrap_rust_target_with_transition",
)

def _rustc_test_impl(
        name,
        lint_config,
        disable_clippy,
        rustc_flags,
        build_flags,
        disable_instrumentation,
        exclude_toolchain_tags,
        transitive_features,
        visibility,
        **kwargs):
    if lint_config == None:
        lint_config = "//build/config/rust/lints:clippy_warn_default"

    kwargs["tags"] = with_fuchsia_rust_tags(kwargs.get("tags"), disable_clippy)
    kwargs["rustc_flags"] = with_fuchsia_rustc_flags(rustc_flags)
    kwargs["link_deps"] = with_fuchsia_rust_stdlib_link_deps(kwargs.get("link_deps"))
    kwargs["exec_properties"] = with_fuchsia_rust_link_exec_properties(kwargs.get("exec_properties"))
    kwargs["aspect_hints"] = with_fuchsia_rust_test_aspect_hints(kwargs.get("aspect_hints"))

    resolved_exclude_tags = resolve_exclude_toolchain_tags(
        exclude_toolchain_tags = exclude_toolchain_tags,
        disable_instrumentation = disable_instrumentation,
    )
    transitive_features = transitive_features or []
    is_transitioned = bool(transitive_features or resolved_exclude_tags)

    if is_transitioned:
        outer_tags = kwargs.get("tags")
        test_raw_kwargs = dict(kwargs)
        test_raw_kwargs["tags"] = add_manual_tag(outer_tags)
        if test_raw_kwargs.get("crate") == None:
            test_raw_kwargs["crate_name"] = test_raw_kwargs.get("crate_name") or name.replace("-", "_")
        rust_target_name = name + ".actual"
        rust_target_visibility = ["//visibility:private"]
    else:
        outer_tags = None
        test_raw_kwargs = kwargs
        rust_target_name = name
        rust_target_visibility = visibility

    wrapped_kwargs = wrap_fuchsia_rust_executable_build_flags(
        kwargs = test_raw_kwargs,
        name = rust_target_name,
        rust_rule_name = "rust_test",
        build_flags = build_flags,
    )

    if is_transitioned and wrapped_kwargs.get("crate") == None:
        # Preserve `CARGO_PKG_NAME` as the public target `name` rather than
        # `<name>.actual`, while still allowing callers to override it.
        existing_rustc_env = wrapped_kwargs.get("rustc_env")
        wrapped_kwargs["rustc_env"] = (
            {"CARGO_PKG_NAME": name} if existing_rustc_env == None else {"CARGO_PKG_NAME": name} | existing_rustc_env
        )

    rust_test(
        name = rust_target_name,
        lint_config = lint_config,
        visibility = rust_target_visibility,
        **wrapped_kwargs
    )

    if is_transitioned:
        wrap_rust_target_with_transition(
            kind = "test",
            name = name,
            actual = ":" + rust_target_name,
            feature_names = transitive_features,
            exclude_toolchain_tags = resolved_exclude_tags,
            kwargs = kwargs,
            tags = outer_tags,
            visibility = visibility,
        )

rustc_test = macro(
    doc = """Define a rust_test() target with Fuchsia-specific features

    Applies Fuchsia-specific Rust flags.

    lint_config is set to "//build/config/rust/lints:clippy_warn_default",
    unless specified by the user.

    IMPORTANT: The resulting Bazel test target is *not* visible to Fuchsia test
    runners. It must be exposed via a secondary mechanism. For example using
    wrap_host_rust_test() for host build configurations, or using it in a test
    component for Fuchsia ones. Note that `args` set here reach the test binary
    under `bazel test`, but Bazel does not record them in providers, so
    wrap_host_rust_test() cannot see them; repeat them in its `test_args`.
    """,
    implementation = _rustc_test_impl,
    inherit_attrs = rust_test,
    attrs = {
        "disable_clippy": attr.bool(
            doc = "If true, disables clippy lints on this target.",
            default = False,
            configurable = False,
        ),
        "crate_name": attr.string(
            doc = "Optional name of the crate.",
            default = "",
            configurable = False,
        ),
        # Internal @rules_rust escape hatch superseded by rustc_build_flags_target.
        "replace_crate_rustc_flags_files": None,
    } | BUILD_FLAGS_RUST_MACRO_ATTRS | EXCLUDE_TOOLCHAIN_TAGS_ATTRS | TRANSITIVE_FEATURES_ATTRS,
)
