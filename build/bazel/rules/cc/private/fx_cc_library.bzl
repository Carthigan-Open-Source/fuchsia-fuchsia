# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Macro for defining a Fuchsia C++ library."""

load(
    "@fuchsia_rules_common//build_flags:cc.bzl",
    "BUILD_FLAGS_CC_MACRO_ATTRS",
    "wrap_cc_macro_args_with_build_flags",
)
load("@rules_cc//cc:cc_rules_extension_support.bzl", _cc_library_for_inherit_attrs = "cc_library")
load("@rules_cc//cc:defs.bzl", "cc_library")
load(":forwarding_headers.bzl", "forwarding_headers")

visibility(["//build/bazel/rules/cc"])

def _select_coverage(if_coverage, otherwise):
    """Selects a value based on whether C++ coverage is enabled."""
    return select({
        Label("//build/bazel/config/variant_features:coverage-cts_true"): if_coverage,
        Label("//build/bazel/config/variant_features:coverage_true"): if_coverage,
        "//conditions:default": otherwise,
    })

def _fx_cc_library_impl(
        name,
        configs,  # buildifier: disable=unused-variable - For GN conversion only.
        friend,  # buildifier: disable=unused-variable - For GN conversion only.
        public_configs,  # buildifier: disable=unused-variable - For GN conversion only.
        build_flags,
        disable_build_flags,
        include_prefix,
        strip_include_prefix,
        **kwargs):
    """Implementation for the fx_cc_library() macro."""

    if include_prefix:
        # `cc_library()` implements `include_prefix` with symlinks under
        # `bazel-out/`, which hide checked-in headers from coverage. See
        # `forwarding_headers()`.
        forwarding_headers_name = name + ".forwarding_headers"
        forwarding_headers(
            name = forwarding_headers_name,
            hdrs = (kwargs.get("hdrs") or []) + (kwargs.get("textual_hdrs") or []),
            include_prefix = include_prefix,
            strip_include_prefix = strip_include_prefix,
            tags = ["manual"],
            target_compatible_with = kwargs.get("target_compatible_with"),
            testonly = kwargs.get("testonly"),
        )
        kwargs["deps"] = (kwargs.get("deps") or []) + _select_coverage(
            [":" + forwarding_headers_name],
            [],
        )
        kwargs["include_prefix"] = _select_coverage(None, include_prefix)
        kwargs["strip_include_prefix"] = _select_coverage(None, strip_include_prefix or None)
    elif strip_include_prefix:
        kwargs["strip_include_prefix"] = strip_include_prefix

    wrapped_kwargs = wrap_cc_macro_args_with_build_flags(
        kwargs = kwargs,
        name = name,
        cc_rule_name = "cc_library",
        build_flags = build_flags,
        disable_build_flags = disable_build_flags,
        target_type = "cxx_common",
    )

    cc_library(
        name = name,
        **wrapped_kwargs
    )

fx_cc_library = macro(
    doc = """Wrapper for cc_library() libraries for Fuchsia.

    Toolchain overrides can be specified using build_flags and
    disable_build_flags. These will not affect dependencies.
    """,
    implementation = _fx_cc_library_impl,
    inherit_attrs = _cc_library_for_inherit_attrs,
    attrs = {
        "configs": attr.string_list(
            doc = "Unused in Bazel, for GN conversion only.",
            default = [],
        ),
        "friend": attr.string_list(
            doc = "Unused in Bazel, for GN conversion only.",
            default = [],
        ),
        "include_prefix": attr.string(
            doc = """Same as `cc_library(include_prefix = ...)`.

            In coverage builds, checked-in headers are exposed in a way that
            keeps them instrumented and reported at their checkout paths.
            """,
            configurable = False,
        ),
        "public_configs": attr.string_list(
            doc = "Unused in Bazel, for GN conversion only.",
            default = [],
        ),
        "strip_include_prefix": attr.string(
            doc = "Same as `cc_library(strip_include_prefix = ...)`.",
            configurable = False,
        ),
    } | BUILD_FLAGS_CC_MACRO_ATTRS,
)
