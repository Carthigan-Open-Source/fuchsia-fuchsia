# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Macro for defining a Fuchsia C++ binary."""

load(
    "@fuchsia_rules_common//:transition_utils.bzl",
    "CC_APPLY_TRANSITIVE_FEATURES_ATTRS",
    "TRANSITIVE_FEATURES_ATTRS",
    "cc_apply_transitive_features_impl",
    "normalize_features_list",
)
load(
    "@fuchsia_rules_common//build_flags:cc.bzl",
    "BUILD_FLAGS_CC_MACRO_ATTRS",
    "wrap_cc_macro_args_with_build_flags",
)
load("@rules_cc//cc:cc_rules_extension_support.bzl", _cc_binary_for_inherit_attrs = "cc_binary")
load("@rules_cc//cc:defs.bzl", "cc_binary")
load("@rules_cc//cc/common:cc_info.bzl", "CcInfo")
load("@rules_cc//cc/common:cc_shared_library_info.bzl", "CcSharedLibraryInfo")
load(
    "//build/bazel/rules/cc:instrumentation.bzl",
    "CC_INSTRUMENTATION_ATTRS",
    "INSTRUMENTATION_FEATURES",
)
load(
    "//build/bazel/rules/cc/private:shared_library_name.bzl",
    "get_shared_library_name_and_soname",
)
load(
    "//build/bazel/rules/packages:providers.bzl",
    "BinaryRuntimeInfo",
)

_FEATURES_FLAG = "//command_line_option:features"
_ENABLED_FEATURES_FLAG = "@fuchsia_rules_common//build_flags:enabled_features"

def _cc_transitive_features_transition_impl(settings, attr):
    cur_features = settings[_FEATURES_FLAG]
    enabled_features = settings[_ENABLED_FEATURES_FLAG]

    if not attr.disable_instrumentation:
        if not attr.feature_names:
            return {_FEATURES_FLAG: cur_features}
        return {_FEATURES_FLAG: normalize_features_list(cur_features + attr.feature_names)}

    combined = cur_features + attr.feature_names
    feature_state = {}
    for f in combined:
        if f.startswith("-"):
            feature_state[f[1:]] = False
        else:
            feature_state[f] = True

    active_from_combined = [
        f
        for f in INSTRUMENTATION_FEATURES
        if feature_state.get(f, False)
    ]
    active_from_enabled = [
        f
        for f in INSTRUMENTATION_FEATURES
        if f in enabled_features and feature_state.get(f, True)
    ]

    if not active_from_combined and not active_from_enabled and not attr.feature_names:
        return {_FEATURES_FLAG: cur_features}

    # Strip positive instrumentation features from --features and negate any
    # active instrumentation features enabled via `enabled_features`. We negate
    # via `//command_line_option:features` rather than removing them from
    # `enabled_features` because `platform(flags = ...)` re-applies
    # `enabled_features` after Starlark transitions
    # (https://github.com/bazelbuild/bazel/issues/22453).
    stripped = [f for f in combined if f not in active_from_combined]
    negated = ["-" + f for f in active_from_enabled]
    return {_FEATURES_FLAG: normalize_features_list(stripped + negated)}

_cc_transitive_features_transition = transition(
    implementation = _cc_transitive_features_transition_impl,
    inputs = [_FEATURES_FLAG, _ENABLED_FEATURES_FLAG],
    outputs = [_FEATURES_FLAG],
)

def _fx_cc_apply_transitive_features_impl(ctx):
    providers = cc_apply_transitive_features_impl(ctx)
    if BinaryRuntimeInfo not in ctx.attr.actual[0]:
        providers.append(ctx.attr._binary_runtime_info[0][BinaryRuntimeInfo])
    return providers

_fx_cc_apply_transitive_features = rule(
    doc = "Apply transitive feature flags and/or disable active instrumentation for an `fx_cc_binary()` target and its dependencies.",
    implementation = _fx_cc_apply_transitive_features_impl,
    executable = True,
    attrs = CC_APPLY_TRANSITIVE_FEATURES_ATTRS | {
        "actual": attr.label(
            mandatory = True,
            doc = "Label to actual target to build under the transitioned build configuration.",
            providers = [[DefaultInfo, CcInfo], [DefaultInfo, CcSharedLibraryInfo]],
            cfg = _cc_transitive_features_transition,
        ),
        "disable_instrumentation": attr.bool(
            doc = "When True, disable any active instrumentation features in the transitioned configuration.",
            default = False,
        ),
        "feature_names": attr.string_list(
            default = [],
            doc = "A list of feature flag names, each item can be prefixed with '-' to disable it instead of enabling it.",
        ),
        "_binary_runtime_info": attr.label(
            default = "//build/bazel/rules/packages:binary_runtime_info",
            doc = "Target evaluated under the same feature transition providing BinaryRuntimeInfo.",
            providers = [BinaryRuntimeInfo],
            cfg = _cc_transitive_features_transition,
        ),
    },
)

def _fx_cc_binary_impl(
        name,
        linkshared,
        public_configs,  # buildifier: disable=unused-variable - For GN conversion only.
        gn_output_name,  # buildifier: disable=unused-variable - For GN conversion only.
        disable_syslog_backend,  # buildifier: disable=unused-variable - For GN conversion only.
        build_flags,
        disable_build_flags,
        disable_instrumentation,
        features,
        transitive_features,
        **kwargs):
    """Implementation for the fx_cc_binary() macro."""

    if type(transitive_features) != "list":
        fail("In %s, transitive_features is not configurable and must be a list of strings, got %s" % (name, type(transitive_features)))

    shared_lib_name, soname = get_shared_library_name_and_soname(
        target_name = name,
        shared_lib_name = None,
        supports_shared_lib_name = False,
    ) if linkshared else (None, None)

    use_transition = bool(transitive_features) or disable_instrumentation
    if use_transition:
        if linkshared:
            # Place the inner cc_binary in a `<name>.actual/` subdirectory with
            # the original basename so @rules_cc produces `<name>.actual/lib<name>.so`
            # rather than `lib<name>.actual.so`.
            cc_binary_name = "{}.actual/{}".format(name, name.split("/")[-1])
        else:
            cc_binary_name = name + ".actual"
        cc_binary_visibility = ["//visibility:private"]
        _fx_cc_apply_transitive_features(
            name = name,
            actual = ":" + cc_binary_name,
            disable_instrumentation = disable_instrumentation,
            feature_names = transitive_features,
            output_name = shared_lib_name,
            tags = kwargs.get("tags"),
            target_compatible_with = kwargs.get("target_compatible_with"),
            testonly = kwargs.get("testonly"),
            visibility = kwargs.pop("visibility", None),
        )
    else:
        cc_binary_name = name
        cc_binary_visibility = kwargs.pop("visibility", None)

    wrapped_kwargs = wrap_cc_macro_args_with_build_flags(
        kwargs = kwargs | {"features": features, "linkshared": linkshared},
        name = cc_binary_name,
        cc_rule_name = "cc_binary",
        # LINT.IfChange(fdio_config)
        # Link default executable dependencies (libfdio.so, Scudo default
        # options, and active variant runtime options) into executables. These
        # are no-ops for shared libraries (executable_link_deps are ignored for
        # them) and when the corresponding OS or variant feature is inactive.
        # Targets can opt out with disable_build_flags.
        build_flags = [
            Label("//build/config/fuchsia:fdio_config"),
            Label("//build/config/fuchsia:maybe_scudo_default_options"),
            Label("//build/config:default_variant_executable_deps"),
        ] + build_flags,
        # LINT.ThenChange(//build/bazel/config/BUILD.gn:fdio_config)
        disable_build_flags = disable_build_flags,

        # cc_binary() produces a shared library if linkshared=True, or
        # an executable if it is False (the default).
        target_type = "cxx_shared_library" if linkshared else "cxx_executable",
    )

    if use_transition:
        inner_tags = list(wrapped_kwargs.get("tags") or [])
        if "manual" not in inner_tags:
            inner_tags.append("manual")
        wrapped_kwargs["tags"] = inner_tags

    if linkshared:
        # Prepend default -Wl,-soname=<soname> before the build_flags response
        # file and linkopts so that custom soname flags in build_flags(ldflags = ...)
        # or linkopts appear later on the linker command line and override it.
        wrapped_kwargs["linkopts"] = [
            "-Wl,-soname={}".format(soname),
        ] + (wrapped_kwargs.get("linkopts") or [])

    cc_binary(
        name = cc_binary_name,
        visibility = cc_binary_visibility,
        **wrapped_kwargs
    )

fx_cc_binary = macro(
    doc = """Wrapper for cc_binary() binaries for Fuchsia.

    Toolchain overrides can be specified using build_flags and
    disable_build_flags. These will not affect dependencies.

    If both transitive_features and features are defined, transitive_features
    is applied first to change the build configuration used to build the native
    target, then features will be applied to the cc_binary() itself (overriding
    any transitive_features values), but not to its dependencies.
    """,
    implementation = _fx_cc_binary_impl,
    inherit_attrs = _cc_binary_for_inherit_attrs,
    attrs = {
        # Override the configurable `linkshared` inherited from cc_binary():
        # symbolic macros see configurable values as select() objects (which
        # are always truthy), but target_type must be known at loading time.
        "linkshared": attr.bool(
            doc = "Produce a shared library instead of an executable.",
            default = False,
            configurable = False,
        ),
        "public_configs": attr.string_list(
            doc = "Unused in Bazel, for GN conversion only.",
            default = [],
        ),
        "gn_output_name": attr.string(
            doc = """Unused in Bazel, for GN conversion only.

            Sets `output_name` on the GN target that bazel2gn generates, e.g.
            to avoid duplicate output files in GN's flat `$root_out_dir`. The
            Bazel binary is always named after the target; use
            `fx_packaged_binary(binary_name = ...)` to choose its name in a
            Fuchsia package.
            """,
            default = "",
            configurable = False,
        ),
        "disable_syslog_backend": attr.bool(
            doc = """Unused in Bazel, for GN conversion only.

            In GN, this asserts that the executable does not depend on the
            syslog backend. Bazel binaries do not get an implicit syslog
            backend dependency.
            """,
            default = False,
            configurable = False,
        ),
    } | CC_INSTRUMENTATION_ATTRS | BUILD_FLAGS_CC_MACRO_ATTRS | TRANSITIVE_FEATURES_ATTRS,
)
