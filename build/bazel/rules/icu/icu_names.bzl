# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Helper functions for ICU flavor-aware Bazel symbolic macros."""

load("@fuchsia_icu_config//:constants.bzl", "icu_commits")

visibility([
    "//build/bazel/rules/icu/...",
    "//bundles/assembly/...",
    "//third_party/rust_crates/compat/icu/...",
])

def icu_flavored_name(name, icu_flavor):
    """Returns `<name>.icu_<icu_flavor>_<commit>`."""
    return "%s.icu_%s_%s" % (name, icu_flavor, icu_commits[icu_flavor])

# buildifier: disable=unnamed-macro - Helper returning a transformed Label.
def icu_flavored_label(label, icu_flavor):
    """Returns a `Label` in the same package suffixed with `.icu_<icu_flavor>_<commit>`."""
    resolved = label if type(label) == "Label" else native.package_relative_label(label)
    return resolved.same_package_label(icu_flavored_name(resolved.name, icu_flavor))

# buildifier: disable=unnamed-macro - Helper computing visibility for flavored targets.
def icu_flavored_visibility(visibility):
    """Computes visibility for `.icu_<flavor>_<commit>` targets created by ICU symbolic macros.

    In Bazel symbolic macros, `d.same_package_label(...)` creates `Label`s whose
    provenance is `//build/bazel/rules/icu`, so flavored companion targets must
    include `//build/bazel/rules/icu:__subpackages__` in their visibility while
    preserving the caller's package-level visibility restrictions (and keeping
    the primary unflavored target's `visibility` unmodified so unauthorized
    callers are still rejected).

    Args:
      visibility: The caller's `visibility` list or `None`.

    Returns:
      A visibility label list for the flavored companion targets.
    """
    pkg_name = native.package_name()
    macro_vis = Label("//build/bazel/rules/icu:__subpackages__")
    if visibility == None:
        return [
            Label("//{}:__pkg__".format(pkg_name)),
            macro_vis,
        ]
    if Label("//visibility:public") in visibility:
        return visibility
    filtered = [v for v in visibility if v != Label("//visibility:private")]
    if not filtered:
        filtered = [Label("//{}:__pkg__".format(pkg_name))]
    if macro_vis not in filtered:
        filtered = filtered + [macro_vis]
    return filtered

# buildifier: disable=unnamed-macro - Helper combining configurable and plain dependency lists.
def icu_combine_deps(base_deps, extra_deps = [], *, icu_flavor = None, add_icu_lib = False):
    """Combines configurable `base_deps` (`None`, `list`, or `select()`) with plain `extra_deps`.

    Avoids truthiness, iteration, length, or equality checks on `SelectorList`
    values. `base_deps` is forwarded unchanged: unlike the legacy macros, this
    does not strip `//src/lib/icu:*` labels from it, so callers must list those
    in the macro's `icu_*` attributes instead.

    Args:
      base_deps: Configurable base dependency list (`None`, `list`, or `select()`).
      extra_deps: Additional label list to append.
      icu_flavor: Optional ICU flavor (`"default"` or `"latest"`) used with `add_icu_lib`.
      add_icu_lib: Whether to append `//src/lib/icu:icu_<flavor>` when `icu_flavor` is set.

    Returns:
      Combined dependency list, `SelectorList`, or `None`.
    """
    tail = list(extra_deps)
    if icu_flavor != None and add_icu_lib:
        icu_lib = Label("//src/lib/icu:icu_%s" % icu_flavor)
        if icu_lib not in tail:
            tail.append(icu_lib)

    if base_deps == None:
        return tail if tail else None

    # `base_deps` is usually a configurable `SelectorList`: concatenate with `+` only.
    return (base_deps + tail) if tail else base_deps
