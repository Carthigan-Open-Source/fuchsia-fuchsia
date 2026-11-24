# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""icu_source_set() symbolic macro definition."""

load("@fuchsia_icu_config//:constants.bzl", "icu_flavors")
load("//build/bazel/rules/cc:fx_cc_library.bzl", "fx_cc_library")
load(
    "//build/bazel/rules/icu:icu_names.bzl",
    "icu_combine_deps",
    "icu_flavored_label",
    "icu_flavored_name",
    "icu_flavored_visibility",
)

visibility(["//..."])

def _icu_source_set_impl(
        name,
        visibility,
        srcs,
        hdrs,
        deps,
        implementation_deps,
        icu_deps,
        icu_public_deps,
        alwayslink,
        **kwargs):
    cc_srcs = []
    cc_hdrs = list(hdrs)
    for s in srcs:
        if s.name.endswith(".h"):
            if s not in cc_hdrs:
                cc_hdrs.append(s)
        else:
            cc_srcs.append(s)

    flavored_vis = icu_flavored_visibility(visibility)
    for icu_flavor in icu_flavors:
        flavored_icu_public_deps = [icu_flavored_label(d, icu_flavor) for d in icu_public_deps]
        flavored_icu_deps = [icu_flavored_label(d, icu_flavor) for d in icu_deps]
        fx_cc_library(
            name = icu_flavored_name(name, icu_flavor),
            srcs = cc_srcs,
            hdrs = cc_hdrs,
            deps = icu_combine_deps(
                deps,
                flavored_icu_public_deps,
                icu_flavor = icu_flavor,
                add_icu_lib = bool(icu_public_deps),
            ),
            implementation_deps = icu_combine_deps(
                implementation_deps,
                flavored_icu_deps,
                icu_flavor = icu_flavor,
                add_icu_lib = bool(icu_deps),
            ),
            alwayslink = alwayslink,
            visibility = flavored_vis,
            **kwargs
        )

    fx_cc_library(
        name = name,
        srcs = cc_srcs,
        hdrs = cc_hdrs,
        deps = icu_combine_deps(deps, icu_public_deps),
        implementation_deps = icu_combine_deps(implementation_deps, icu_deps),
        alwayslink = alwayslink,
        visibility = visibility,
        **kwargs
    )

icu_source_set = macro(
    doc = """Defines an ICU flavor-aware C++ source set (`fx_cc_library` with `alwayslink = True`).

    Bazel counterpart of `icu_source_set()` in `//build/icu/icu_source_set.gni`.
    Generates an unflavored target `<name>` and `<name>.icu_<flavor>_<commit>`
    for each configured ICU flavor.

    List `//src/lib/icu:*` dependencies in `icu_deps` or `icu_public_deps`
    (as in `//src/lib/icu/BUILD.gn`), not `deps` or `implementation_deps`:
    those are forwarded unchanged to every flavor. The legacy macro silently
    stripped `//src/lib/icu:*` labels from them.
    """,
    implementation = _icu_source_set_impl,
    inherit_attrs = fx_cc_library,
    attrs = {
        "srcs": attr.label_list(
            doc = "Source files (`.cc` and `.h`; `.h` files in `srcs` are exported in `hdrs`).",
            allow_files = True,
            default = [],
            configurable = False,
        ),
        "hdrs": attr.label_list(
            doc = "Public header files.",
            allow_files = True,
            default = [],
            configurable = False,
        ),
        "icu_deps": attr.label_list(
            doc = "Private ICU-flavored dependencies.",
            default = [],
            configurable = False,
        ),
        "icu_public_deps": attr.label_list(
            doc = "Public ICU-flavored dependencies.",
            default = [],
            configurable = False,
        ),
        "alwayslink": attr.bool(
            doc = "Passed to `fx_cc_library` (defaults to `True`).",
            default = True,
            configurable = False,
        ),
        "aspect_hints": attr.label_list(
            doc = "Hints for aspects.",
        ),
    },
)
