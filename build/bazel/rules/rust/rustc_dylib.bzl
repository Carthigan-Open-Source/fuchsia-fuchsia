# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""A macro for defining a Rust dylib with optional unit tests."""

load(
    "@fuchsia_rules_common//:transition_utils.bzl",
    "EXCLUDE_TOOLCHAIN_TAGS_ATTRS",
    "TRANSITIVE_FEATURES_ATTRS",
    "resolve_exclude_toolchain_tags",
)
load(
    "@fuchsia_rules_common//build_flags:rust.bzl",
    "BUILD_FLAGS_RUST_MACRO_ATTRS",
    "wrap_rust_macro_args_with_build_flags",
)
load(
    "@fuchsia_rules_common//packages:providers.bzl",
    "TransitionedBinaryInfo",
)
load("@rules_cc//cc/common:cc_common.bzl", "cc_common")
load("@rules_cc//cc/common:cc_info.bzl", "CcInfo")
load("@rules_rust//rust:defs.bzl", "rust_dylib_library")
load("@rules_rust//rust:rust_common.bzl", "BuildInfo", "rust_common")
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

def _nonstatic_linker_inputs(linker_inputs):
    """Drops static libraries and user link flags, keeping shared libraries and dynamic-only additional inputs."""
    result = []
    for linker_input in linker_inputs:
        dylibs = [lib for lib in linker_input.libraries if not (lib.static_library or lib.pic_static_library)]
        if dylibs:
            dynamic_only_input = (
                len(dylibs) == len(linker_input.libraries) and
                not linker_input.user_link_flags and
                all([not (lib.objects or lib.pic_objects) for lib in dylibs])
            )
            result.append(cc_common.create_linker_input(
                owner = linker_input.owner,
                libraries = depset(dylibs),
                additional_inputs = depset(linker_input.additional_inputs) if dynamic_only_input else depset(),
            ))
    return result

# TODO(https://fxbug.dev/579828353): Remove this work-around once @rules_rust no
# longer propagates the static native deps of a rust_dylib_library() to its
# dependents.
def _rustc_dylib_link_boundary_impl(ctx):
    dylib = ctx.attr.crate
    crate_info = dylib[rust_common.crate_info]
    dep_info = dylib[rust_common.dep_info]
    cc_info = dylib[CcInfo]

    # A Rust dylib already bundles its static native dependencies (C/C++
    # archives, rlibs and, with link_std_dylib = False, the static std).
    # rules_rust still propagates all of them to dependents, which relink them
    # into every binary. Match cdylib's include_final_link_requirements = False
    # by forwarding only shared libraries.
    dep_info_fields = {
        field: getattr(dep_info, field)
        for field in dir(dep_info)
        if field not in ("to_json", "to_proto")
    }
    dep_info_fields["transitive_noncrates"] = depset(
        _nonstatic_linker_inputs(dep_info.transitive_noncrates.to_list()),
    )
    filtered_cc_info = CcInfo(
        compilation_context = cc_info.compilation_context,
        linking_context = cc_common.create_linking_context(
            linker_inputs = depset(_nonstatic_linker_inputs(cc_info.linking_context.linker_inputs.to_list())),
        ),
    )
    providers = [
        rust_common.crate_group_info(
            dep_variant_infos = depset([rust_common.dep_variant_info(
                crate_info = crate_info,
                dep_info = rust_common.dep_info(**dep_info_fields),
                build_info = dylib[BuildInfo] if BuildInfo in dylib else None,
                cc_info = filtered_cc_info,
                crate_group_info = None,
            )]),
        ),
        filtered_cc_info,
        DefaultInfo(
            files = dylib[DefaultInfo].files,
            runfiles = dylib[DefaultInfo].default_runfiles,
        ),
        coverage_common.instrumented_files_info(ctx, dependency_attributes = ["crate"]),
    ]
    if OutputGroupInfo in dylib:
        providers.append(dylib[OutputGroupInfo])
    if TransitionedBinaryInfo in dylib:
        providers.append(dylib[TransitionedBinaryInfo])
    return providers

_rustc_dylib_link_boundary = rule(
    implementation = _rustc_dylib_link_boundary_impl,
    doc = "Forwards a rust_dylib_library to dependents without its bundled static native deps.",
    attrs = {
        # Named `crate` so that rules_rust aspects (clippy, rustfmt,
        # rust-analyzer) traverse into the real dylib when requested.
        "crate": attr.label(
            mandatory = True,
            providers = [rust_common.crate_info, rust_common.dep_info, CcInfo],
        ),
    },
    provides = [rust_common.crate_group_info, CcInfo],
)

def _rustc_dylib_impl(
        name,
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
        output_name,  # buildifier: disable=unused-variable
        public_deps,
        visibility,
        **kwargs):
    # `output_name` is only consumed by the GN rustc_dylib() template generated
    # by bazel2gn. rules_rust always names dylibs `lib<crate_name>-<hash>.so`.

    # rules_rust propagates link dependencies transitively, so `public_deps`
    # are regular native link dependencies in Bazel. They only differ in GN.
    if public_deps:
        kwargs["link_deps"] = (kwargs.get("link_deps") or []) + public_deps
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

    dylib_name = "{}.dylib".format(name)
    actual_dylib_name = dylib_name + ".actual"
    is_transitioned = bool(transitive_features or resolved_exclude_tags)
    pkg_visibility = ["//{}:__pkg__".format(native.package_name())]

    if is_transitioned:
        outer_tags = kwargs.get("tags")
        library_raw_kwargs = kwargs | {"tags": add_manual_tag(outer_tags)}
        build_flags_owner = actual_dylib_name
        rust_target_name = actual_dylib_name
        rust_target_visibility = ["//visibility:private"]
    else:
        outer_tags = None
        library_raw_kwargs = kwargs
        build_flags_owner = name
        rust_target_name = dylib_name
        rust_target_visibility = pkg_visibility

    library_kwargs = wrap_rust_macro_args_with_build_flags(
        kwargs = library_raw_kwargs,
        name = build_flags_owner,
        rust_rule_name = "rust_dylib_library",
        build_flags = build_flags,
        disable_build_flags = disable_build_flags,
        target_type = "rust_shared_library",
        fast_path_link_dep = Label("//build/bazel/rules/rust:default_rust_shared_library_link_deps"),
    )

    if not library_kwargs.get("crate_name"):
        library_kwargs["crate_name"] = name.replace("-", "_")

    # Preserve `CARGO_PKG_NAME` as the public target `name` rather than
    # `<name>.dylib`, while still allowing callers to override it.
    existing_rustc_env = library_kwargs.get("rustc_env")
    library_kwargs["rustc_env"] = (
        {"CARGO_PKG_NAME": name} if existing_rustc_env == None else {"CARGO_PKG_NAME": name} | existing_rustc_env
    )

    rust_dylib_library(
        name = rust_target_name,
        lint_config = lint_config,
        # The Fuchsia Rust toolchain already passes -Cprefer-dynamic to every
        # crate, so libstd is dynamically linked. Setting this to True would
        # also add libstd-<hash>.so to the dylib's runfiles, which causes it
        # to be installed twice by fx_packaged_binary().
        link_std_dylib = False,
        visibility = rust_target_visibility,
        **(library_kwargs | {
            "exec_properties": with_fuchsia_rust_link_exec_properties(library_kwargs.get("exec_properties")),
            "link_deps": with_fuchsia_rust_stdlib_link_deps(library_kwargs.get("link_deps")),
        })
    )

    if is_transitioned:
        wrap_rust_target_with_transition(
            kind = "shared_library",
            name = dylib_name,
            actual = ":" + actual_dylib_name,
            feature_names = transitive_features,
            exclude_toolchain_tags = resolved_exclude_tags,
            kwargs = kwargs,
            tags = outer_tags,
            visibility = pkg_visibility,
        )

    _rustc_dylib_link_boundary(
        name = name,
        crate = ":" + dylib_name,
        tags = kwargs.get("tags"),
        target_compatible_with = kwargs.get("target_compatible_with"),
        testonly = kwargs.get("testonly"),
        visibility = visibility,
    )

    if with_unit_tests:
        has_crate_build_flags = bool(build_flags or disable_build_flags)
        test_kwargs = wrap_fuchsia_rust_executable_build_flags(
            kwargs = kwargs,
            name = "{}_test".format(name),
            rust_rule_name = "rust_test",
            build_flags = [],
            disable_build_flags = disable_build_flags,
            wrapped_crate = (
                ":" + (actual_dylib_name if (transitive_features or resolved_exclude_tags) else dylib_name) if has_crate_build_flags else None
            ),
        )

        # Not supported by rust_test(), see rustc_library.bzl.
        test_kwargs.pop("disable_pipelining", None)

        generate_unit_tests(
            name = name,
            with_host_unit_tests = False,
            with_unit_tests = with_unit_tests,
            test_deps = test_deps,
            crate = ":" + (actual_dylib_name if (transitive_features or resolved_exclude_tags) else dylib_name),
            lint_config = test_lint_config,
            transitive_features = transitive_features,
            exclude_toolchain_tags = resolved_exclude_tags,
            visibility = visibility,
            **test_kwargs
        )

rustc_dylib = macro(
    doc = """`rust_dylib_library` wrapper with Fuchsia-specific features.

Builds a Rust `dylib` crate, i.e. a shared library using the unstable Rust ABI
that other Rust crates can depend on. Rust dylibs are only supported when
targeting Fuchsia, so targets using this macro should set
`target_compatible_with = ["@platforms//os:fuchsia"]`.

Apply Fuchsia-specific Rust flags.

Generate a test target when with_unit_tests is enabled. The test target will
be named "<name>_test" and will include extra dependencies from test_deps.
Standalone `rustc_test()` targets testing this crate directly should set
`crate = ":<name>.dylib"`, as `:<name>` is a link-boundary wrapper rule that
prevents static archives bundled into the dylib from being relinked into
dependents.

The default lint_config value is //build/config/rust/lints:clippy_warn_production
for non-testonly targets, and //build/config/rust/lints:clippy_warn_default when
testonly = True is set on the target or for the generated test target.
If specified by the caller, lint_config is applied to both main and test targets.

Also used to allow easier syncing between Bazel and GN targets, where this
maps to the GN rustc_dylib() template.
""",
    implementation = _rustc_dylib_impl,
    inherit_attrs = rust_dylib_library,
    attrs = {
        # Always False, see comment in _rustc_dylib_impl().
        "link_std_dylib": None,
        "with_unit_tests": attr.bool(
            doc = "If true, a `rust_test` target will be created.",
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
        "public_deps": attr.label_list(
            doc = """Native (e.g. C/C++) dependencies that are also exposed to dependents in GN.

In Bazel, these are equivalent to `link_deps`, since rules_rust propagates link
dependencies transitively. In the GN rustc_dylib() template generated by
bazel2gn, these are forwarded as GN `public_deps`, which is required for
non-Rust shared libraries that dependents of the dylib also need to link
against (see https://fxbug.dev/42137337).""",
            default = [],
        ),
        "output_name": attr.string(
            doc = """Base name of the shared library in GN, i.e. lib<output_name>.so.

Only used by the GN rustc_dylib() template generated by bazel2gn. rules_rust
does not support renaming dylibs, which are always named
`lib<crate_name>-<hash>.so` in Bazel.""",
            configurable = False,
        ),
        "crate_name": attr.string(
            doc = "Optional name of the crate.",
            default = "",
            configurable = False,
        ),
    } | BUILD_FLAGS_RUST_MACRO_ATTRS | EXCLUDE_TOOLCHAIN_TAGS_ATTRS | TRANSITIVE_FEATURES_ATTRS,
)
