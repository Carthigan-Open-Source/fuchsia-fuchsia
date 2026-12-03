# Copyright 2025 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Defines helper functions and attributes for Zircon C++ library rules."""

visibility([
    "//build/bazel/rules/cc/...",
    "//build/bazel/rules/idk/private/...",
])

def _get_main_target_for_headers(target_label):
    if target_label.name == "headers":
        return Label("//" + target_label.package)
    if target_label.name.endswith(".headers"):
        return Label("//" + target_label.package + ":" + target_label.name[:-len(".headers")])
    return target_label

def _get_main_targets_and_converted_for_headers(target_labels):
    """Converts any header targets to their library targets in a single pass.

For example, a target "//zircon/system/ulib/foo:headers" will be converted to
"//zircon/system/ulib/foo", and a target "//zircon/system/ulib/bar:bar.headers"
will be converted to "//zircon/system/ulib/bar:bar". Other targets will be
unmodified.

    Args:
        target_labels: A list of target labels, some of which may be header targets.

    Returns:
        A `(main_target_labels, converted_labels)` tuple where
        `main_target_labels` is a new list of target labels with header targets
        replaced by their library targets (or `None` when `target_labels` is
        `None`), and `converted_labels` is the list of library labels that were
        rewritten from header targets.
    """

    # The deps lists can sometimes be None rather than empty.
    if target_labels == None:
        return None, []

    # The labels for the main targets of labels in `target_labels`.
    main_target_labels = []
    converted_labels = []

    for target_label in target_labels:
        main_target_label = _get_main_target_for_headers(target_label)
        main_target_labels.append(main_target_label)
        if main_target_label != target_label:
            converted_labels.append(main_target_label)

    return main_target_labels, converted_labels

def _get_main_target_for_as_needed(target_label):
    if target_label.name.endswith(".as-needed"):
        return Label("//" + target_label.package + ":" + target_label.name[:-len(".as-needed")])
    return target_label

def _get_main_targets_for_as_needed(target_labels, exclude_labels = [], converted_public_labels = []):
    """Converts any as-needed targets to their library targets.

For example, a target "//zircon/system/ulib/bar:bar.as-needed"
will be converted to "//zircon/system/ulib/bar:bar". Other targets will be
unmodified.

    Args:
        target_labels: A list of target labels, some of which may be as-needed targets.
        exclude_labels: A list of public dependency targets to exclude from the
            result when the converted label is already covered publicly.
        converted_public_labels: A list of labels in `exclude_labels` that were
            converted from header targets, so matching private dependencies are
            also dropped in favor of the public dependency.

    Returns:
        A new list of target labels with as-needed targets replaced by their
        library targets.
    """

    # The deps lists can sometimes be None rather than empty.
    if target_labels == None:
        return None

    # The labels for the main targets of labels in `target_labels`.
    main_target_labels = []

    for target_label in target_labels:
        main_target_label = _get_main_target_for_as_needed(target_label)
        if main_target_label in exclude_labels and (
            main_target_label != target_label or main_target_label in converted_public_labels
        ):
            # Already covered by a public dependency; keep public visibility.
            continue
        main_target_labels.append(main_target_label)

    return main_target_labels

# LINT.IfChange
def apply_common_zx_library_modifications(kwargs):
    """
    Apply common modifications for zx_libraries.

    Modifies the dependencies and defines as appropriate. The modifications are
    based on the implementation of the GN template `zx_library()`.

    When not using a Zircon-specific toolchain, the following modifications are made:
    * Any ":headers" or ":<library>.headers" targets that appear in public
    dependencies will be rewritten into a dependency on the library itself.
    For example:
            deps = [ "//zircon/system/ulib/foo:headers", "//zircon/system/ulib/bar:bar.headers" ]
        will be replaced by:
            deps = [ "//zircon/system/ulib/foo", "//zircon/system/ulib/bar" ]
    * Any ":<library>.as-needed" targets that appear in private dependencies
    will be rewritten into a dependency on the library itself.
    For example:
            implementation_deps = [ "//zircon/system/ulib/bar:bar.as-needed" ]
        will be replaced by:
            implementation_deps = [ "//zircon/system/ulib/bar" ]
    * When not Fuchsia, add a public dependency on "//zircon/system/public".
    * Define "_ALL_SOURCE".

    Args:
        kwargs: The keyword arguments to modify.

    Returns:
        The modified keyword arguments.
    """

    # TODO(https://fxbug.dev/456186319): When adding support for building
    # Zircon, do apply these modifications when using a Zircon-specific toolchain.

    # Convert any ":headers" or ":<library>.headers" targets in public deps
    # without filtering against private deps so public header propagation and
    # prebuilt IDK atom deps are preserved.
    kwargs["deps"], converted_public_deps = _get_main_targets_and_converted_for_headers(
        kwargs["deps"],
    )
    public_deps = kwargs["deps"] or []

    # Unlike unconditional `deps`, `fuchsia_deps` is not supported by all of the macros.
    fuchsia_public_deps = []
    converted_fuchsia_public_deps = []
    if "fuchsia_deps" in kwargs:
        kwargs["fuchsia_deps"], converted_fuchsia_public_deps = _get_main_targets_and_converted_for_headers(
            kwargs["fuchsia_deps"],
        )
        fuchsia_public_deps = kwargs["fuchsia_deps"] or []

    non_fuchsia_public_deps = []
    converted_non_fuchsia_public_deps = []
    if "non_fuchsia_deps" in kwargs:
        kwargs["non_fuchsia_deps"], converted_non_fuchsia_public_deps = _get_main_targets_and_converted_for_headers(
            kwargs["non_fuchsia_deps"],
        )
        non_fuchsia_public_deps = kwargs["non_fuchsia_deps"] or []

    # Targets present in both `fuchsia_deps` and `non_fuchsia_deps` cover all
    # platforms publicly, so rewritten overlaps can be dropped from
    # unconditional `implementation_deps`.
    both_platform_public_deps = [
        lbl
        for lbl in fuchsia_public_deps
        if lbl in non_fuchsia_public_deps
    ]
    converted_both_platform_public_deps = [
        lbl
        for lbl in both_platform_public_deps
        if lbl in converted_fuchsia_public_deps or lbl in converted_non_fuchsia_public_deps
    ]

    # Convert any ":<library>.as-needed" targets in private deps to the library
    # target, skipping rewritten overlaps already covered publicly while
    # preserving raw duplicate targets.
    kwargs["implementation_deps"] = _get_main_targets_for_as_needed(
        kwargs["implementation_deps"],
        public_deps + both_platform_public_deps,
        converted_public_deps + converted_both_platform_public_deps,
    )

    if "fuchsia_implementation_deps" in kwargs:
        kwargs["fuchsia_implementation_deps"] = _get_main_targets_for_as_needed(
            kwargs["fuchsia_implementation_deps"],
            public_deps + fuchsia_public_deps,
            converted_public_deps + converted_fuchsia_public_deps,
        )

    # When not targeting Fuchsia, add a public dependency on
    # "//zircon/system/public" unless it is already present in `deps` or
    # `non_fuchsia_deps`. Adding to `non_fuchsia_deps` rather than `deps` avoids
    # breaking IDK macros' `get_idk_deps(deps + ...)` (there is no `_idk` atom
    # for `//zircon/system/public`) and avoids an extra graph edge on Fuchsia.
    zircon_public_label = Label("//zircon/system/public")
    non_fuchsia_deps = list(non_fuchsia_public_deps)
    if zircon_public_label not in public_deps and zircon_public_label not in non_fuchsia_deps:
        non_fuchsia_deps.append(zircon_public_label)
    kwargs["non_fuchsia_deps"] = non_fuchsia_deps

    if kwargs["defines"] == None:
        kwargs["defines"] = []

    # The `defines` attribute is configurable, so `append()` cannot be used.
    # buildifier: disable=list-append
    kwargs["defines"] += ["_ALL_SOURCE"]

    return kwargs

# LINT.ThenChange(//build/zircon/zx_library.gni)

def fold_zx_platform_deps(kwargs):
    """Folds platform-specific zx dep attributes into `deps` and `implementation_deps` via `select()`.

    Args:
      kwargs: Macro keyword arguments dictionary, mutated to fold
        `fuchsia_deps`, `non_fuchsia_deps`, and `fuchsia_implementation_deps`.

    Returns:
      The updated `kwargs` dictionary.
    """
    fuchsia_deps = kwargs.pop("fuchsia_deps", []) or []
    non_fuchsia_deps = kwargs.pop("non_fuchsia_deps", []) or []
    if fuchsia_deps or non_fuchsia_deps:
        base_deps = kwargs.get("deps") or []
        kwargs["deps"] = base_deps + select({
            "@platforms//os:fuchsia": fuchsia_deps,
            "//conditions:default": non_fuchsia_deps,
        })

    fuchsia_impl_deps = kwargs.pop("fuchsia_implementation_deps", []) or []
    if fuchsia_impl_deps:
        base_impl_deps = kwargs.get("implementation_deps") or []
        kwargs["implementation_deps"] = base_impl_deps + select({
            "@platforms//os:fuchsia": fuchsia_impl_deps,
            "//conditions:default": [],
        })

    return kwargs

# `apply_common_zx_library_modifications()` rewrites the labels in these
# attributes, which requires plain lists. Inherited attributes of symbolic macros
# are configurable, which turns even plain lists into `select()`s.
NON_CONFIGURABLE_DEPS_ATTRS = {
    "deps": attr.label_list(
        doc = "Public dependencies. See `fx_cc_library()`.",
        configurable = False,
    ),
    "fuchsia_deps": attr.label_list(
        doc = "Public dependencies only when targeting Fuchsia. GN equivalent: `public_deps +=` inside `if (is_fuchsia) {}`.",
        default = [],
        configurable = False,
    ),
    "non_fuchsia_deps": attr.label_list(
        doc = "Public dependencies only when not targeting Fuchsia. GN equivalent: `public_deps +=` inside `if (!is_fuchsia) {}`.",
        default = [],
        configurable = False,
    ),
    "implementation_deps": attr.label_list(
        doc = "Private dependencies. See `fx_cc_library()`.",
        configurable = False,
    ),
    "fuchsia_implementation_deps": attr.label_list(
        doc = "Private dependencies only when targeting Fuchsia. GN equivalent: `deps +=` inside `if (is_fuchsia) {}`.",
        default = [],
        configurable = False,
    ),
}
