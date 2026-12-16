# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Macro and rule for importing a Bazel-built `fx_cc_shared_library_only()` via `cc_import()`."""

load("@rules_cc//cc:cc_import.bzl", "cc_import")
load("@rules_cc//cc/common:cc_common.bzl", "cc_common")
load("@rules_cc//cc/common:cc_info.bzl", "CcInfo")
load("@rules_cc//cc/common:cc_shared_library_hint_info.bzl", "CcSharedLibraryHintInfo")
load("@rules_cc//cc/common:cc_shared_library_info.bzl", "CcSharedLibraryInfo")

visibility([
    "//build/bazel/rules/cc/tests/...",
    "//build/bazel/rules/idk/...",
])

def _is_dynamic_only(library):
    """Returns True if `library` represents a dynamic-only `LibraryToLink`.

    Matches `@rules_cc`'s `_is_dynamic_only()` in `cc_shared_library_impl.bzl`.
    Such an entry provides only a dynamic or interface library (for example,
    from `cc_import()`, including `system_provided = True` stubs where
    `dynamic_library` is `None` and `interface_library` is set). Checking only
    whether `dynamic_library` or `interface_library` is set would falsely match
    `cc_library()` targets: when dynamic linking is enabled
    (`linkstatic = False`), `@rules_cc`'s `cc_library()` emits both static
    archives (`static_library` / `pic_static_library`) and a nodeps
    `dynamic_library` on the same `LibraryToLink`, and that code is already
    statically linked into the shared library.

    `objects` and `pic_objects` are included as a defensive guard for internal
    `@rules_cc` entries; they cannot be set without `static_library` /
    `pic_static_library` via public `@rules_cc` APIs and therefore cannot
    easily be exercised in tests.
    """
    return not (
        library.static_library or
        library.pic_static_library or
        library.objects or
        library.pic_objects
    )

def _extract_shared_library_linking_context(deps):
    """Returns a `LinkingContext` containing only shared libraries from `deps`.

    Static libraries and object files in `deps` are already linked into the
    built shared library, so forwarding them would link second copies into
    dependents. `user_link_flags` in `deps` applied to linking the shared
    library itself and are intentionally dropped. `additional_inputs` are
    preserved only for purely dynamic, flag-free `LinkerInput`s (such as
    default `cc_link_stub_from_ifs_file()` targets whose
    `INPUT(AS_NEEDED(...))` wrapper script references the underlying ELF stub
    via `additional_inputs`). Only dynamic/shared library `LibraryToLink`
    entries are forwarded so dependents link against public shared-library
    dependencies.
    """
    deps_linking_context = cc_common.merge_linking_contexts(
        linking_contexts = [dep[CcInfo].linking_context for dep in deps],
    )
    linker_inputs = []
    for linker_input in deps_linking_context.linker_inputs.to_list():
        shared_libraries = [
            library
            for library in linker_input.libraries
            if _is_dynamic_only(library)
        ]
        if shared_libraries:
            dynamic_only_input = (
                len(shared_libraries) == len(linker_input.libraries) and
                not linker_input.user_link_flags
            )
            linker_inputs.append(
                cc_common.create_linker_input(
                    owner = linker_input.owner,
                    libraries = depset(shared_libraries),
                    additional_inputs = depset(linker_input.additional_inputs) if dynamic_only_input else depset(),
                ),
            )
    return cc_common.create_linking_context(
        linker_inputs = depset(linker_inputs, order = "topological"),
    )

def _augment_cc_import_impl(ctx):
    cc_import_info = ctx.attr.cc_import[CcInfo]

    linking_context = cc_common.merge_linking_contexts(
        linking_contexts = [
            cc_import_info.linking_context,
            _extract_shared_library_linking_context(ctx.attr.deps),
        ],
    )

    # TODO(https://fxbug.dev/478896548): Remove `imported_dynamic_libs` once on
    # Bazel 9, where `@rules_cc`'s Starlark `cc_import()` already places its own
    # `dynamic_library` in `ctx.attr.cc_import[DefaultInfo].default_runfiles`.
    # Collecting dynamic-only libraries from `cc_library`'s `linking_context`
    # also covers raw `cc_import()` targets in `deps` or `implementation_deps`,
    # whose `default_runfiles` are empty on Bazel 8.
    # Entries already present from `built_cc_shared_library_import()` deps
    # deduplicate in `ctx.runfiles()`, and `system_provided = True` stubs have
    # `dynamic_library == None`.
    #
    # IMPORTANT: Do not replace this with `[ctx.file.shared_library]`.
    # `get_runfiles_shared_lib_binary_info()` in
    # `@fuchsia_rules_common//:utils.bzl` deduplicates `_solib_` symlinks by
    # `(f.basename, f.owner, f.root.path)`, and `library.dynamic_library` is
    # owned by the `cc_import()` target (such as `:<name>.cc_import`) rather
    # than the `shared_library` target.
    imported_dynamic_libs = [
        library.dynamic_library
        for lc in [
            linking_context,
            ctx.attr.cc_library[CcInfo].linking_context,
        ]
        for linker_input in lc.linker_inputs.to_list()
        for library in linker_input.libraries
        if _is_dynamic_only(library) and library.dynamic_library
    ]

    # Even on Bazel 9, `cc_import()` only reads `ctx.file.shared_library` (a
    # single `File`) and ignores `DefaultInfo` runfiles of the built shared
    # library, and `@rules_cc`'s `cc_shared_library()` ignores `DefaultInfo`
    # runfiles of its `deps`. By contrast, `cc_library()` (`cc_library_impl.bzl`)
    # merges `dep[DefaultInfo].default_runfiles` across both `deps` and
    # `implementation_deps`.
    #
    # Merging `ctx.attr.cc_library[DefaultInfo].default_runfiles` here therefore
    # propagates runtime `.so` files from private `implementation_deps` across
    # any number of `.so -> .so` hops: once `libC` places `libC.so` in its
    # `DefaultInfo` runfiles, `libB`'s `cc_library` inherits `libC.so`, `libB`
    # merges `libB`'s `cc_library` runfiles alongside `libB.so`, `libA`'s
    # `cc_library` inherits `[libB.so, libC.so]`, and `libA` exposes
    # `[libA.so, libB.so, libC.so]` to any C++ or Rust consumer.
    runfiles = ctx.runfiles(files = imported_dynamic_libs).merge_all(
        [
            ctx.attr.cc_import[DefaultInfo].default_runfiles,
            ctx.attr.cc_library[DefaultInfo].default_runfiles,
        ] + [
            # Also merge `deps` directly in case `cc_library` is a custom
            # `CcInfo` target that does not forward runfiles from `deps`.
            dep[DefaultInfo].default_runfiles
            for dep in ctx.attr.deps
        ],
    )

    # Extract `cc_import()`'s `_solib_` symlink to `shared_library` (owned by
    # `:<name>.cc_import`). `DefaultInfo.files` must expose this exact `File`
    # rather than `ctx.file.shared_library` (owned by `ctx.attr.shared_library`)
    # so `DefaultInfo.files` and `default_runfiles` contain the same `File`
    # object and `File.owner`; otherwise passing this target in `data` of a C++
    # or Rust target packaged via `fx_package()` prevents `_solib_`
    # deduplication in `get_runfiles_shared_lib_binary_info()` and fails
    # packaging with duplicate `lib/<name>.so` entries.
    cc_import_dynamic_lib = (
        cc_import_info.linking_context.linker_inputs.to_list()[0]
            .libraries[0]
            .dynamic_library
    )

    return [
        DefaultInfo(
            files = depset([cc_import_dynamic_lib]),
            runfiles = runfiles,
        ),
        CcInfo(
            # Reuse `cc_library`'s `compilation_context` directly so public
            # `hdrs`, internal headers in `srcs` (e.g., `hdrs_for_internal_use`
            # in IDK macros), package-qualified `includes`, `defines`, and
            # public `deps` headers are propagated identically to
            # `fx_cc_library()`, without leaking private `implementation_deps`
            # headers.
            compilation_context = ctx.attr.cc_library[CcInfo].compilation_context,
            linking_context = linking_context,
        ),
        # Intentionally omit `OutputGroupInfo`: `cc_import()` provides none,
        # Bazel propagates `_validation` output groups automatically across
        # dependency edges, and forwarding `cc_library[OutputGroupInfo]` would
        # expose `cc_library`'s static `archive` and `compilation_outputs`
        # groups.
        coverage_common.instrumented_files_info(
            ctx,
            dependency_attributes = [
                "cc_import",
                "cc_library",
                "shared_library",
                "deps",
            ],
        ),
        # Restrict `cc_shared_library()`'s `graph_structure_aspect`
        # (`attr_aspects = ["*"]`) to `"cc_import"` and `"deps"` so downstream
        # shared libraries do not traverse `cc_library` into this library's
        # private `implementation_deps`, which are already linked into
        # `shared_library`.
        CcSharedLibraryHintInfo(attributes = ["cc_import", "deps"]),
    ]

_augment_cc_import = rule(
    implementation = _augment_cc_import_impl,
    doc = """Augments a `cc_import()` target with provider metadata from the `cc_library` underlying `shared_library`.

    Specifically, it adds `cc_library`'s compilation context (headers,
    `defines`, and `includes`), forwards filtered dynamic-only public `deps` in
    `linking_context`, merges runtime shared-library runfiles (both
    `shared_library` itself and transitive dependencies) in `DefaultInfo`, and
    exposes `shared_library` in `DefaultInfo.files`.

    `cc_import()` is designed for external precompiled libraries and treats
    `shared_library` as an opaque file, so it neither inherits compilation or
    public-link metadata from the `cc_library` compiled into `shared_library`
    nor propagates transitive runtime shared libraries from `cc_library`'s
    `implementation_deps` (or `shared_library` itself in `default_runfiles` on
    Bazel 8). This rule addresses that gap by combining `cc_import()`'s
    shared-library linking output with the providers of the in-build
    `cc_library` and its public `deps`.
    """,
    attrs = {
        "cc_import": attr.label(
            doc = "The underlying `cc_import()` target for `shared_library`.",
            mandatory = True,
            providers = [CcInfo],
        ),
        # Note: `component_manifests.bzl` and `assert_no_deps.bzl` currently
        # reach `cc_library` indirectly through `shared_library` -> `deps`,
        # while `collect_fidl_library_data.bzl` (`fidl_ir_json_aspect`)
        # traverses neither `shared_library` nor `cc_library`.
        # TODO(https://fxbug.dev/591924660): Traverse `"cc_library"` directly
        # in Fuchsia aspects (`component_manifests.bzl`, `assert_no_deps.bzl`,
        # and `collect_fidl_library_data.bzl`).
        "cc_library": attr.label(
            doc = "The underlying `fx_cc_library()` target compiled into `shared_library`.",
            mandatory = True,
            providers = [CcInfo],
        ),
        "shared_library": attr.label(
            doc = "The `fx_cc_shared_library_only()` target producing the `.so` file.",
            allow_single_file = True,
            mandatory = True,
            providers = [CcSharedLibraryInfo],
        ),
        "deps": attr.label_list(
            doc = """Public dependencies of `cc_library` whose shared libraries should be linked by dependents.

            Must match the caller-specified public `deps` of `cc_library`
            (excluding the internal `.build_flags` / `.final_build_flags`
            helper targets that `fx_cc_library()` appends to `cc_library`'s
            underlying `deps` for compile flags): `_augment_cc_import` forwards
            dynamic-only link inputs from this attribute and advertises `deps`
            (not `cc_library`) via `CcSharedLibraryHintInfo` so downstream
            `cc_shared_library()` targets do not traverse `cc_library`'s
            private `implementation_deps`. Omitting a public shared dependency
            drops it from dependents' links; adding an extra shared dependency
            produces an unintended direct `DT_NEEDED` entry (since `--as-needed`
            is not passed by default) without adding its headers to
            `compilation_context`.
            """,
            providers = [CcInfo],
        ),
    },
    provides = [CcInfo, CcSharedLibraryHintInfo],
)

def _built_cc_shared_library_import_impl(
        name,
        visibility,
        shared_library,
        tags,
        target_compatible_with,
        testonly,
        **kwargs):
    cc_import_target_name = name + ".cc_import"
    cc_import(
        name = cc_import_target_name,
        shared_library = shared_library,
        tags = tags,
        target_compatible_with = target_compatible_with,
        testonly = testonly,
    )

    _augment_cc_import(
        name = name,
        cc_import = ":" + cc_import_target_name,
        shared_library = shared_library,
        tags = tags,
        target_compatible_with = target_compatible_with,
        testonly = testonly,
        visibility = visibility,
        **kwargs
    )

built_cc_shared_library_import = macro(
    doc = """Imports an `fx_cc_shared_library_only()` built in the current build via `cc_import()` and augments its providers for C++ and Rust dependents in the current build.

    `name` is the primary library target label referenced by other in-tree
    targets depending on the library in `deps` (or `link_deps`).

    Delegates importing `shared_library` into `CcInfo` to `@rules_cc`'s
    `cc_import()`, then augments the resulting providers using the in-build
    `cc_library` and public `deps` so the shared library can be consumed via
    normal `deps` without Bazel `dynamic_deps` or `data` side-channels:
    - Reuses `CcInfo.compilation_context` directly from `cc_library`, preserving
      public `hdrs`, internal headers (e.g., `hdrs_for_internal_use` added to
      `srcs` by IDK macros), `defines`, and `includes` (without re-specifying
      header attributes or the Bazel 8 `cc_import.includes` workaround).
    - Merges `cc_import()`'s `linking_context` with only dynamic libraries from
      public `deps`, dropping static archives, object files, and linker flags
      already linked into `shared_library`.
    - Populates `DefaultInfo` `default_runfiles` with `shared_library` itself
      (matching Bazel 9's Starlark `cc_import()`).
    - Propagates transitive runtime shared libraries in `DefaultInfo`
      `default_runfiles` (unlike `cc_import()`, including in Bazel 9, which
      ignores transitive runtime libraries of a built `shared_library`) by
      merging `cc_library[DefaultInfo].default_runfiles` and `deps` runfiles
      across arbitrary chains of shared libraries.
    - Exposes `shared_library` (via `cc_import()`'s `_solib_` symlink) in
      `DefaultInfo.files` (unlike `cc_import()`, which leaves `DefaultInfo.files`
      empty), so building this target directly (for example,
      `fx bazel build //path/to:lib`) builds the `.so` file instead of being a
      no-op, and targets and attributes that consume the `.so` file directly
      (such as `fx_packaged_binary()`, `filegroup()`, `copy_file()`,
      `$(location ...)`, and `cc_import()`'s `interface_library`) can reference
      this target without needing a separate subtarget. Using `cc_import()`'s
      symlink keeps `DefaultInfo.files` aligned with `default_runfiles` so
      passing this target in `data` (e.g., for `dlopen()`) deduplicates cleanly
      during `fx_package()` packaging.

    Note on `deps` vs. `implementation_deps` and `DT_NEEDED`:
    Fuchsia's C++ toolchain does not pass `--as-needed` by default, so any
    shared library in `deps` is linked into dependents and produces a direct
    `DT_NEEDED` entry. When this library's public headers only need types or
    constants from another shared library `B` and never reference symbols from
    `libB.so` in inline functions or templates, depend on a header-only target
    (such as `:headers` via `fx_cc_library_headers()`) in `deps` and place `B`
    in `cc_library`'s `implementation_deps`.
    """,
    implementation = _built_cc_shared_library_import_impl,
    inherit_attrs = _augment_cc_import,
    attrs = {
        "cc_import": None,
        # TODO(https://fxbug.dev/478896548): Remove once on Bazel 9. In Bazel 8,
        # `BaseRuleClasses` marks `aspect_hints` undocumented, so `inherit_attrs`
        # (`StarlarkRuleClassFunctions.java`) skips it; see
        # https://fxbug.dev/563978780.
        "aspect_hints": attr.label_list(
            doc = "Hints for aspects.",
        ),
    },
)
