# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Macros for defining Fuchsia C++ shared libraries."""

load(
    "@fuchsia_rules_common//:transition_utils.bzl",
    "EXCLUDE_TOOLCHAIN_TAGS_ATTRS",
    "TRANSITIVE_FEATURES_ATTRS",
)
load(
    "//build/bazel/rules/cc:shared_library.bzl",
    "shared_library_gn_outputs",
)
load(
    ":built_cc_shared_library_import.bzl",
    "built_cc_shared_library_import",
)
load(":fx_cc_library.bzl", "fx_cc_library")
load(":fx_cc_shared_library_only.bzl", "fx_cc_shared_library_only")
load(":shared_library_name.bzl", "get_shared_library_name_and_soname")

visibility(["//build/bazel/rules/cc"])

def _fx_cc_shared_library_common_impl(
        *,
        name,
        visibility,
        import_built_shared_library,
        allow_use_in_gn,
        shared_lib_name,
        deps,
        user_link_flags,
        additional_linker_inputs,
        version_script,
        aspect_hints,
        build_flags,
        deprecation,
        disable_build_flags,
        disable_instrumentation,
        exclude_toolchain_tags,
        features,
        transitive_features,
        tags,
        target_compatible_with,
        testonly,
        toolchains,
        **kwargs):
    """Shared implementation for `fx_cc_shared_library()` and `fx_cc_shared_library_no_import()`."""
    if disable_instrumentation or exclude_toolchain_tags:
        # TODO(https://fxbug.dev/592686226): Support `disable_instrumentation = True`
        # and `exclude_toolchain_tags` once they are also propagated to
        # `{name}.cc_library` (or `fx_cc_library()` supports them).
        fail("`disable_instrumentation` and `exclude_toolchain_tags` are not yet supported on `fx_cc_shared_library()` or `fx_cc_shared_library_no_import()`.")

    if import_built_shared_library and transitive_features:
        # TODO(https://fxbug.dev/592685302): Support `transitive_features` on
        # `fx_cc_shared_library()` by transitioning on `{name}` rather than
        # `{name}.cc_shared_library`.
        # `transitive_features` must only be applied once at the primary
        # `{name}` target to avoid transitioning twice.
        fail("`transitive_features` is not yet supported on `fx_cc_shared_library()`.")

    # Compute the file name here so `name + ".cc_shared_library"` does not default to
    # `lib{name}.cc_shared_library.so` inside `fx_cc_shared_library_only()`.
    shared_lib_name, _ = get_shared_library_name_and_soname(
        target_name = name,
        shared_lib_name = shared_lib_name,
        supports_shared_lib_name = True,
    )

    cc_library_name = name + ".cc_library"

    # Forward `tags` to all targets, adding `"manual"` only to private
    # subtargets so wildcard builds (`//pkg:all`, `//pkg/...`) do not build them
    # directly (e.g., in an untransitioned configuration).
    subtarget_tags = list(tags) if tags else []
    if "manual" not in subtarget_tags:
        subtarget_tags.append("manual")

    # The following attributes are intentionally not passed to `fx_cc_library()`
    # (named parameters above exclude them from `**kwargs`):
    # - `user_link_flags`, `additional_linker_inputs`, and `version_script`
    #   apply only to linking the `.so`.
    # - `disable_instrumentation` is rejected above until `fx_cc_library()`
    #   supports it.
    # - `transitive_features` is applied by `fx_cc_shared_library_only()` (when
    #   `import_built_shared_library = False`), which transitions `{name}.cc_library`.
    # - `aspect_hints` and `deprecation` apply only to the primary `{name}` target.
    fx_cc_library(
        name = cc_library_name,
        deps = deps,
        build_flags = build_flags,
        disable_build_flags = disable_build_flags,
        features = features,
        tags = subtarget_tags,
        target_compatible_with = target_compatible_with,
        testonly = testonly,
        toolchains = toolchains,
        **kwargs
    )

    if import_built_shared_library:
        cc_shared_library_name = name + ".cc_shared_library"
        cc_shared_library_tags = subtarget_tags

        # The following are only applied to the primary target (`name`).
        cc_shared_library_visibility = None
        cc_shared_library_aspect_hints = None
        cc_shared_library_deprecation = None

        # TODO(https://fxbug.dev/592685302): Move this up with the other
        # primary-target-only variables if appropriate once the bug is resolved.
        cc_shared_library_transitive_features = []
    else:
        cc_shared_library_name = name
        cc_shared_library_tags = tags
        cc_shared_library_visibility = visibility
        cc_shared_library_aspect_hints = aspect_hints
        cc_shared_library_deprecation = deprecation
        cc_shared_library_transitive_features = transitive_features

    if version_script != None:
        user_link_flags = user_link_flags + [
            "-Wl,--version-script=$(execpath %s)" % version_script,
        ]
        additional_linker_inputs = (
            [version_script] if additional_linker_inputs == None else additional_linker_inputs + [version_script]
        )

    fx_cc_shared_library_only(
        name = cc_shared_library_name,
        shared_lib_name = shared_lib_name,
        deps = [":" + cc_library_name],
        # Forward `user_link_flags` and `additional_linker_inputs` (including
        # any entry folded in from `version_script`) here so they apply only to
        # linking the `.so` (and do not propagate to dependents).
        user_link_flags = user_link_flags,
        additional_linker_inputs = additional_linker_inputs,
        aspect_hints = cc_shared_library_aspect_hints,
        build_flags = build_flags,
        deprecation = cc_shared_library_deprecation,
        disable_build_flags = disable_build_flags,
        disable_instrumentation = disable_instrumentation,
        exclude_toolchain_tags = exclude_toolchain_tags,
        features = features,
        transitive_features = cc_shared_library_transitive_features,
        tags = cc_shared_library_tags,
        target_compatible_with = target_compatible_with,
        testonly = testonly,
        toolchains = toolchains,
        visibility = cc_shared_library_visibility,
    )

    if import_built_shared_library:
        built_cc_shared_library_import(
            name = name,
            cc_library = ":" + cc_library_name,
            shared_library = ":" + cc_shared_library_name,
            deps = deps,
            aspect_hints = aspect_hints,
            deprecation = deprecation,
            tags = tags,
            target_compatible_with = target_compatible_with,
            testonly = testonly,
            visibility = visibility,
        )

        if allow_use_in_gn:
            shared_library_gn_outputs(
                name = name + ".gn_outputs",
                shared_library = ":" + cc_shared_library_name,
                deprecation = deprecation,
                tags = tags,
                target_compatible_with = target_compatible_with,
                testonly = testonly,
                visibility = visibility,
            )

_FX_CC_SHARED_LIBRARY_COMMON_ATTRS = {
    "shared_lib_name": attr.string(
        doc = """The name of the output shared library file (including extension) and default `DT_SONAME`.

        Defaults to `name` verbatim (without prepending `lib`) if it ends
        with `.so` or contains `.so.`, and `lib<name>.so` otherwise. When
        omitted, `name` must not start with `lib` unless it ends with `.so` or
        contains `.so.` (which would otherwise produce `liblib...`). Unlike
        `@rules_cc`'s `cc_shared_library()`, `-Wl,-soname=<soname>` is
        automatically passed using the basename of `shared_lib_name`.

        Warning: Any `-Wl,-soname=...` flag in `user_link_flags` or
        `build_flags` will override this default `DT_SONAME` without
        changing the output filename, causing them to mismatch. Use
        `shared_lib_name` rather than `-Wl,-soname=` flags unless a mismatch
        is explicitly required.
        """,
        default = "",
        configurable = False,
    ),
    "user_link_flags": attr.string_list(
        doc = """Linker flags passed only when linking the shared library (not propagated to dependents).

        Unlike `cc_library()`'s `linkopts`, these flags apply only to linking
        the `.so` itself and are not propagated via `CcInfo`.
        """,
        default = [],
    ),
    "version_script": attr.label(
        doc = """Optional linker version script passed via `-Wl,--version-script=...`.

        Equivalent to adding the label to `additional_linker_inputs` and
        `"-Wl,--version-script=$(execpath <version_script>)"` to
        `user_link_flags`. Applied only when linking the shared library (not
        propagated to dependents).
        """,
        allow_single_file = True,
        default = None,
        configurable = False,
    ),
    # Static-archive-only attributes from `fx_cc_library()` are not
    # meaningful on shared libraries; `@rules_cc`'s `cc_shared_library()`
    # automatically links its direct `deps` with whole-archive semantics.
    "alwayslink": None,
    # Suppress `linkopts` in favor of `user_link_flags` to make it explicit
    # that linker flags apply only to linking the `.so` and do not propagate
    # to dependents.
    "linkopts": None,
    "linkstatic": None,
    # `BUILD_FLAGS_CC_MACRO_ATTRS` attributes are already inherited from
    # `fx_cc_library()`.
} | EXCLUDE_TOOLCHAIN_TAGS_ATTRS | TRANSITIVE_FEATURES_ATTRS

def _fx_cc_shared_library_no_import_impl(name, visibility, **kwargs):
    """Implementation for the fx_cc_shared_library_no_import() macro."""
    _fx_cc_shared_library_common_impl(
        name = name,
        visibility = visibility,
        import_built_shared_library = False,
        allow_use_in_gn = False,
        **kwargs
    )

fx_cc_shared_library_no_import = macro(
    doc = """Defines a Fuchsia C++ shared library that is only referenced as a file and not depended on by targets requiring `CcInfo`.

    Compiles sources into a private `fx_cc_library()` (`{name}.cc_library`) and
    links it into an `fx_cc_shared_library_only()` target (`{name}`) providing
    `DefaultInfo` (the `.so` file) and `CcSharedLibraryInfo`, automatically
    setting `DT_SONAME` to the basename of `shared_lib_name` (unlike
    `@rules_cc`'s `cc_shared_library()`).

    Linking and dependencies:
      * Pass a linker version script via `version_script`, or other linker
        flags and extra linker inputs via `user_link_flags` and
        `additional_linker_inputs`, which are forwarded only to the
        shared-library link step (not to `{name}.cc_library` or dependents).
        `cc_library()`'s `linkopts` is not supported; use `user_link_flags`
        instead.
        TODO(https://fxbug.dev/590592070): Consider which (or both) of the
        linking-related attributes (`user_link_flags` and `linkopts`) should be
        exposed (`cc_driver_common()` and `bazel2gn` may also need updates
        depending on this decision).
      * `cc_shared_library()`'s `dynamic_deps` is not supported because it is
        unnecessary as long as all (direct and indirect) shared library
        dependencies are defined with `fx_cc_shared_library()`, which ensures
        such dependencies are propagated. List direct shared library
        dependencies in `deps` or `implementation_deps`. Since this macro does
        not expose `CcInfo`, nothing is re-exported to dependents.
      * `@rules_cc`'s `cc_shared_library()` links only its direct `deps`
        (`{name}.cc_library`) with whole-archive semantics, not transitive
        `deps` or `implementation_deps`. Pass sources directly via `srcs`
        rather than wrapping a static `fx_cc_library()` with no `srcs` (an
        existing `fx_cc_library()` wrapped without `srcs` requires
        `alwayslink = True` or unreferenced objects will be dropped).
        TODO(https://fxbug.dev/590592070): Consider whether to support wrapping
        a static library without `srcs` directly.
      * `implementation_deps` is only used when compiling `{name}.cc_library`
        (and linking the `.so`).

    Use this macro only for shared objects that are referenced as files and
    never depended on via `CcInfo` in C++ `deps` or Rust `link_deps` (such as
    `dlopen()`-loaded driver modules in `cc_driver_common()`). Most shared
    libraries should use `fx_cc_shared_library()` instead.
    """,
    implementation = _fx_cc_shared_library_no_import_impl,
    inherit_attrs = fx_cc_library,
    attrs = _FX_CC_SHARED_LIBRARY_COMMON_ATTRS | {
        # Runtime `data` dependencies are not forwarded through `DefaultInfo`
        # on `fx_cc_shared_library_no_import()`.
        "data": None,
        # Note: Header and include attributes inherited from `fx_cc_library()`
        # (such as `hdrs`, `includes`, and `defines`) are only used when
        # compiling `{name}.cc_library` and are not exposed to dependents.
    },
)

def _fx_cc_shared_library_impl(name, visibility, allow_use_in_gn, **kwargs):
    """Implementation for the fx_cc_shared_library() macro."""
    _fx_cc_shared_library_common_impl(
        name = name,
        visibility = visibility,
        import_built_shared_library = True,
        allow_use_in_gn = allow_use_in_gn,
        **kwargs
    )

fx_cc_shared_library = macro(
    doc = """Defines a Fuchsia C++ shared library usable directly in C++ `deps` and Rust `link_deps`.

    Defines:
      * `{name}.cc_library`: a private `fx_cc_library()` compiling the
        library's sources, headers, `defines`, and dependencies.
      * `{name}.cc_shared_library`: a private `fx_cc_shared_library_only()`
        target linking `{name}.cc_library` into `shared_lib_name` and
        automatically setting `DT_SONAME` to its basename (unlike `@rules_cc`'s
        `cc_shared_library()`).
      * `{name}`: a `built_cc_shared_library_import()` target exposing the
        built `.so` in `DefaultInfo.files`, transitive runtime shared libraries
        in `DefaultInfo.default_runfiles`, and headers and dynamic link inputs
        in `CcInfo`.
      * `{name}.gn_outputs` (when `allow_use_in_gn = True`): a
        `shared_library_gn_outputs()` target exposing the stripped `.so`,
        unstripped `.so`, link stub, and `.ifs` file for `bazel_shared_library()`
        in GN.

    Linking and dependencies:
      * Pass a linker version script via `version_script`, or other linker
        flags and extra linker inputs via `user_link_flags` and
        `additional_linker_inputs`, which are forwarded only to
        `{name}.cc_shared_library` (not to `{name}.cc_library` or dependents via
        `CcInfo`). `cc_library()`'s `linkopts` is not supported; use
        `user_link_flags` instead.
        TODO(https://fxbug.dev/590592070): Consider which (or both) of the
        linking-related attributes (`user_link_flags` and `linkopts`) should be
        exposed (`cc_driver_common()` and `bazel2gn` may also need updates
        depending on this decision).
      * `cc_shared_library()`'s `dynamic_deps` is not supported because it is
        unnecessary as long as all (direct and indirect) shared library
        dependencies are defined with `fx_cc_shared_library()`, which ensures
        such dependencies are propagated. List direct shared library
        dependencies in `deps` (re-exported in `CcInfo`) or
        `implementation_deps` (private to this library's compilation and
        linking, with runtime `.so`s propagated via
        `DefaultInfo.default_runfiles`).
      * `@rules_cc`'s `cc_shared_library()` links only its direct `deps`
        (`{name}.cc_library`) with whole-archive semantics, not transitive
        `deps` or `implementation_deps`. Pass sources directly via `srcs`
        rather than wrapping a static `fx_cc_library()` with no `srcs` (an
        existing `fx_cc_library()` wrapped without `srcs` requires
        `alwayslink = True` or unreferenced objects will be dropped).
        TODO(https://fxbug.dev/590592070): Consider whether to support wrapping
        a static library without `srcs` directly.
      * `implementation_deps` is only used when compiling `{name}.cc_library`
        (and linking the `.so`); it is not exposed in `CcInfo` to dependents.

    Toolchain overrides can be specified using `build_flags` and
    `disable_build_flags` (applied to compilation and linking of this library,
    without affecting dependencies).

    Note on `deps` vs. `implementation_deps` and `DT_NEEDED`:
    Fuchsia's C++ toolchain does not pass `--as-needed` by default, so any
    shared library in `deps` is linked into dependents and produces a direct
    `DT_NEEDED` entry. When this library's public headers only need types or
    constants from another shared library `B` and never reference symbols from
    `libB.so` in inline functions or templates, depend on a header-only target
    (such as `:headers` via `fx_cc_library_headers()`) in `deps` and place `B`
    in `implementation_deps`.
    """,
    implementation = _fx_cc_shared_library_impl,
    inherit_attrs = fx_cc_library,
    attrs = _FX_CC_SHARED_LIBRARY_COMMON_ATTRS | {
        "allow_use_in_gn": attr.bool(
            doc = """If `True`, also defines `{name}.gn_outputs` via
            `shared_library_gn_outputs()` so the Bazel-built shared library can
            be imported into GN with `bazel_shared_library()`.
            """,
            default = False,
            configurable = False,
        ),
    },
)
