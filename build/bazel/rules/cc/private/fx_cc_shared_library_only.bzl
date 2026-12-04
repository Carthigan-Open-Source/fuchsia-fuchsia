# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Macro wrapping `@rules_cc`'s `cc_shared_library()` for Fuchsia."""

load(
    "@fuchsia_rules_common//:transition_utils.bzl",
    "TRANSITIVE_FEATURES_ATTRS",
    "cc_shared_library_apply_transitive_features",
)
load(
    "@fuchsia_rules_common//build_flags:cc.bzl",
    "BUILD_FLAGS_CC_MACRO_ATTRS",
    "wrap_cc_macro_args_with_build_flags",
)
load(
    "@rules_cc//cc:cc_rules_extension_support.bzl",
    _cc_shared_library_for_inherit_attrs = "cc_shared_library",
)
load("@rules_cc//cc:defs.bzl", "cc_library", "cc_shared_library")
load(
    "//build/bazel/rules/cc:instrumentation.bzl",
    "CC_INSTRUMENTATION_ATTRS",
)
load(":shared_library_name.bzl", "get_shared_library_name_and_soname")

visibility([
    "//build/bazel/rules/build_flags/tests/cc/...",
    "//build/bazel/rules/cc/tests/...",
    "//build/bazel/rules/idk/...",
    "//build/bazel/rules/packages/tests/...",
    "//build/bazel/rules/rust/tests/...",
    # TODO(https://fxbug.dev/590592070): Remove once
    # `//build/bazel/rules/cc:fx_cc_shared_library.bzl` points to
    # `private/fx_cc_shared_library.bzl`.
    "//build/bazel/rules/cc",
])

def _fx_cc_shared_library_only_impl(
        name,
        visibility,
        shared_lib_name,
        gn_public_configs,  # buildifier: disable=unused-variable - For GN conversion only.
        gn_public_deps,  # buildifier: disable=unused-variable - For GN conversion only.
        build_flags,
        disable_build_flags,
        disable_instrumentation,
        features,
        transitive_features,
        **kwargs):
    """Implementation for the fx_cc_shared_library_only() macro."""

    if type(transitive_features) != "list":
        fail("In %s, transitive_features is not configurable and must be a list of strings, got %s" % (name, type(transitive_features)))

    if disable_instrumentation:
        # TODO(https://fxbug.dev/592686226): Support `disable_instrumentation = True`
        # on `fx_cc_shared_library_only()` once inner runtime library propagation
        # is wired for transitioned shared libraries.
        fail("In %s, `disable_instrumentation = True` is not yet supported on `fx_cc_shared_library_only()`." % name)

    shared_lib_name, soname = get_shared_library_name_and_soname(
        target_name = name,
        shared_lib_name = shared_lib_name,
    )

    if transitive_features:
        cc_shlib_name = name + ".actual"
        cc_shlib_visibility = ["//visibility:private"]
        cc_shared_library_apply_transitive_features(
            name = name,
            actual = ":" + cc_shlib_name,
            feature_names = transitive_features,
            tags = kwargs.get("tags"),
            target_compatible_with = kwargs.get("target_compatible_with"),
            testonly = kwargs.get("testonly"),
            visibility = visibility,
        )
    else:
        cc_shlib_name = name
        cc_shlib_visibility = visibility

    kwargs["shared_lib_name"] = shared_lib_name
    kwargs["features"] = features

    # Always attach an empty private `cc_library` so omitted, empty, or
    # conditional `select()` values resolving to `[]` never leave `deps` empty.
    empty_dep_name = name + ".empty_dep"
    cc_library(
        name = empty_dep_name,
        tags = kwargs.get("tags"),
        target_compatible_with = kwargs.get("target_compatible_with"),
        testonly = kwargs.get("testonly"),
        visibility = ["//visibility:private"],
    )
    deps = kwargs.get("deps")
    kwargs["deps"] = [":" + empty_dep_name] if deps == None else deps + [":" + empty_dep_name]

    wrapped_kwargs = wrap_cc_macro_args_with_build_flags(
        kwargs = kwargs,
        name = cc_shlib_name,
        cc_rule_name = "cc_shared_library",
        build_flags = build_flags,
        disable_build_flags = disable_build_flags,
        target_type = "cxx_shared_library",
    )

    if transitive_features:
        inner_tags = list(wrapped_kwargs.get("tags") or [])
        if "manual" not in inner_tags:
            inner_tags.append("manual")
        wrapped_kwargs["tags"] = inner_tags

    # Prepend default -Wl,-soname=<soname> before the build_flags response file
    # and user_link_flags so that custom soname flags in build_flags(ldflags = ...)
    # or user_link_flags appear later on the linker command line and override it.
    wrapped_kwargs["user_link_flags"] = [
        "-Wl,-soname={}".format(soname),
    ] + (wrapped_kwargs.get("user_link_flags") or [])

    cc_shared_library(
        name = cc_shlib_name,
        visibility = cc_shlib_visibility,
        **wrapped_kwargs
    )

fx_cc_shared_library_only = macro(
    doc = """Wrapper for `@rules_cc`'s `cc_shared_library()` for Fuchsia.

    This macro is equivalent to the other `fx_cc_*()` wrapper macros, applying
    Fuchsia's `build_flags`, instrumentation, `transitive_features`, and default
    `DT_SONAME` to a `cc_shared_library()` target. It has the `_only` suffix
    because `fx_cc_shared_library()` (which also defines the underlying
    `fx_cc_library()` and imports the built shared library) is most often the
    appropriate macro to use.

    Toolchain overrides can be specified using `build_flags` and
    `disable_build_flags`. These will not affect dependencies.

    If both `transitive_features` and `features` are defined,
    `transitive_features` is applied first to change the build configuration
    used to build the native target, then `features` will be applied to the
    `cc_shared_library()` itself (overriding any `transitive_features` values),
    but not to its dependencies.
    """,
    implementation = _fx_cc_shared_library_only_impl,
    inherit_attrs = _cc_shared_library_for_inherit_attrs,
    attrs = {
        # Override the configurable `shared_lib_name` inherited from
        # cc_shared_library(): symbolic macros see configurable values as
        # select() objects, but shared_lib_name and soname must be known at
        # loading time.
        "shared_lib_name": attr.string(
            doc = """The name of the output shared library file (including extension) and default `DT_SONAME`.

            Unlike `@rules_cc`'s `cc_shared_library()`, `-Wl,-soname=<soname>`
            is automatically passed using the basename of `shared_lib_name`.

            Warning: Any `-Wl,-soname=...` flag in `user_link_flags` or
            `build_flags` will override this default `DT_SONAME` without
            changing the output filename, causing them to mismatch. Use
            `shared_lib_name` rather than `-Wl,-soname=` flags unless a mismatch
            is explicitly required.
            """,
            default = "",
            configurable = False,
        ),
        # TODO(https://fxbug.dev/590592070): Remove `gn_public_configs` and
        # `gn_public_deps` once `fx_cc_shared_library.bzl` points to
        # `private/fx_cc_shared_library.bzl`.
        "gn_public_configs": attr.string_list(
            doc = """Unused in Bazel, for GN conversion only.

            Converted to GN `public_configs` of the `shared_library()`.
            """,
            default = [],
        ),
        "gn_public_deps": attr.string_list(
            doc = """Unused in Bazel, for GN conversion only.

            Converted to GN `public_deps` of the `shared_library()`, for
            example to forward a headers target to GN dependents, which
            include the library's headers through their dependency on the GN
            `shared_library()`. Bazel dependents of a `cc_shared_library()`
            can't get headers from it, and must depend on the headers
            themselves.
            """,
            default = [],
        ),
    } | CC_INSTRUMENTATION_ATTRS | BUILD_FLAGS_CC_MACRO_ATTRS | TRANSITIVE_FEATURES_ATTRS,
)
