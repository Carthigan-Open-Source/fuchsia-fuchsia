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

def _get_main_targets_for_headers(target_labels, exclude_labels = []):
    """Converts any header targets to their library targets.

For example, a target "//zircon/system/ulib/foo:headers" will be converted to
"//zircon/system/ulib/foo", and a target "//zircon/system/ulib/bar:bar.headers"
will be converted to "//zircon/system/ulib/bar:bar". Other targets will be
unmodified.

    Args:
        target_labels: A list of target labels, some of which may be header targets.
        exclude_labels: A list of targets to exclude from the result if they
            were converted from a header target. This can be used to avoid
            adding a conflicting duplicate target while still allowing other
            conflicts to be caught.

    Returns:
        A new list of target labels with header targets replaced by their
        library targets.
    """

    # The deps lists can sometimes be None rather than empty.
    if target_labels == None:
        return None
    if exclude_labels == None:
        exclude_labels = []

    # The labels for the main targets of labels in `target_labels`.
    main_target_labels = []

    for target_label in target_labels:
        main_target_label = _get_main_target_for_headers(target_label)
        if main_target_label != target_label and main_target_label in exclude_labels:
            # It was a header target and the new label is in the exclude list. Skip it.
            continue
        main_target_labels.append(main_target_label)

    return main_target_labels

def _get_main_target_for_as_needed(target_label):
    if target_label.name.endswith(".as-needed"):
        return Label("//" + target_label.package + ":" + target_label.name[:-len(".as-needed")])
    return target_label

def _get_main_targets_for_as_needed(target_labels):
    """Converts any as-needed targets to their library targets.

For example, a target "//zircon/system/ulib/bar:bar.as-needed"
will be converted to "//zircon/system/ulib/bar:bar". Other targets will be
unmodified.

    Args:
        target_labels: A list of target labels, some of which may be as-needed targets.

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

    # Convert any ":<library>.as-needed" targets in the private deps to the
    # library target.
    kwargs["implementation_deps"] = _get_main_targets_for_as_needed(kwargs["implementation_deps"])
    fuchsia_impl_deps = []
    if "fuchsia_implementation_deps" in kwargs:
        kwargs["fuchsia_implementation_deps"] = _get_main_targets_for_as_needed(kwargs["fuchsia_implementation_deps"])
        fuchsia_impl_deps = kwargs["fuchsia_implementation_deps"] or []

    all_impl_deps = (kwargs["implementation_deps"] or []) + fuchsia_impl_deps

    # Convert any ":headers" or ":<library>.headers" targets in the public deps
    # to the library target.
    # Unlike other deps, "fuchsia_deps" is not supported by all of the macros.
    kwargs["deps"] = _get_main_targets_for_headers(kwargs["deps"], kwargs["implementation_deps"])
    if "fuchsia_deps" in kwargs:
        kwargs["fuchsia_deps"] = _get_main_targets_for_headers(kwargs["fuchsia_deps"], all_impl_deps)
    if "non_fuchsia_deps" in kwargs:
        kwargs["non_fuchsia_deps"] = _get_main_targets_for_headers(kwargs["non_fuchsia_deps"], kwargs["implementation_deps"])

    # TODO(https://fxbug.dev/429377203): Add "//zircon/system/public" to
    # kwargs["deps"] when not Fuchsia.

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
